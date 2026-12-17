//! Dynamic shell completion functions for K8s resources.
//!
//! Each completer queries live cluster state (or local kubeconfig) to provide
//! tab-completion candidates. These are wired into clap args via
//! `ArgValueCompleter`.

use std::ffi::OsStr;

use clap_complete::engine::CompletionCandidate;
use kube_log_core::cluster::ClusterGateway;
use kube_log_core::k8s::KubeClusterGateway;

/// Complete `--context` values from `~/.kube/config` (local file, no network).
pub fn context_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let gateway = KubeClusterGateway::new();
    complete_contexts(&gateway, current)
}

/// Complete context names through the [`ClusterGateway`] port.
pub fn complete_contexts(
    gateway: &dyn ClusterGateway,
    current: &OsStr,
) -> Vec<CompletionCandidate> {
    let Ok((contexts, _current)) = gateway.load_contexts() else {
        return vec![];
    };
    let prefix = current.to_string_lossy();
    contexts
        .into_iter()
        .filter(|c| c.starts_with(prefix.as_ref()))
        .map(CompletionCandidate::new)
        .collect()
}

/// Complete `--namespace` values by querying the K8s API.
pub fn namespace_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let gateway = KubeClusterGateway::new();
    let args: Vec<String> = std::env::args().collect();
    namespace_completer_with_gateway(&gateway, &args, current)
}

/// Complete `--namespace` values synchronously on a current-thread Tokio
/// runtime using an injected [`ClusterGateway`].
pub fn namespace_completer_with_gateway(
    gateway: &dyn ClusterGateway,
    args: &[String],
    current: &OsStr,
) -> Vec<CompletionCandidate> {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return vec![];
    };

    let context = resolve_context_from_args(gateway, args);
    rt.block_on(complete_namespaces(gateway, &context, current))
}

/// Complete namespace names through the [`ClusterGateway`] port.
pub async fn complete_namespaces(
    gateway: &dyn ClusterGateway,
    context: &str,
    current: &OsStr,
) -> Vec<CompletionCandidate> {
    let Ok(namespaces) = gateway.list_namespaces(context).await else {
        return vec![];
    };

    filter_namespaces(&namespaces, current)
}

/// Filter namespace names by prefix and convert to [`CompletionCandidate`]s.
fn filter_namespaces(namespaces: &[String], current: &OsStr) -> Vec<CompletionCandidate> {
    let prefix = current.to_string_lossy();
    namespaces
        .iter()
        .filter(|ns| ns.starts_with(prefix.as_ref()))
        .map(|ns| CompletionCandidate::new(ns.as_str()))
        .collect()
}

/// Complete `--pod` values by querying the K8s API.
///
/// Scans `std::env::args()` for an already-typed `--namespace`/`-n` flag so
/// that `kube-log logs -n kube-system --pod <TAB>` completes pods from the
/// correct namespace. Falls back to "default" if the flag is absent.
pub fn pod_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return vec![];
    };

    let gateway = KubeClusterGateway::new();
    let args: Vec<String> = std::env::args().collect();
    let context = resolve_context_from_args(&gateway, &args);
    let namespace = resolve_namespace_from_args(&args);

    rt.block_on(complete_pods(&gateway, &context, &namespace, current))
}

/// Complete pod names through the [`ClusterGateway`] port.
pub async fn complete_pods(
    gateway: &dyn ClusterGateway,
    context: &str,
    namespace: &str,
    current: &OsStr,
) -> Vec<CompletionCandidate> {
    let Ok(pods) = gateway.list_pods(context, namespace).await else {
        return vec![];
    };

    let prefix = current.to_string_lossy();
    pods.into_iter()
        .filter(|p| p.name.starts_with(prefix.as_ref()))
        .map(|p| {
            let help = format!("{} ({} restarts)", p.status, p.restarts);
            CompletionCandidate::new(p.name).help(Some(help.into()))
        })
        .collect()
}

/// Resolve the K8s context from already-typed CLI args or kubeconfig via `gateway`.
fn resolve_context_from_args(gateway: &dyn ClusterGateway, args: &[String]) -> String {
    if let Some(ctx) = extract_flag_value(args, &["--context"]) {
        return ctx;
    }
    gateway
        .load_contexts()
        .map(|(_, current)| current)
        .unwrap_or_default()
}

/// Resolve the namespace from already-typed CLI args, falling back to `"default"`.
fn resolve_namespace_from_args(args: &[String]) -> String {
    extract_flag_value(args, &["--namespace", "-n"]).unwrap_or_else(|| "default".to_string())
}

/// Core logic for extracting a flag value from an argument list.
///
/// Separated from [`extract_flag_value_from_args`] so unit tests can pass
/// an explicit slice instead of relying on `std::env::args()`.
fn extract_flag_value(args: &[String], flag_names: &[&str]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];

        for &flag in flag_names {
            // --flag=value
            if flag.starts_with("--")
                && let Some(val) = arg
                    .strip_prefix(flag)
                    .and_then(|rest| rest.strip_prefix('='))
                && !val.is_empty()
            {
                return Some(val.to_string());
            }

            // Exact match: --flag value / -f value
            if arg == flag
                && let Some(val) = args.get(i + 1)
                && !val.starts_with('-')
            {
                return Some(val.clone());
            }

            // -fvalue (short flag glued to value, e.g. -nkube-system)
            if flag.starts_with('-')
                && !flag.starts_with("--")
                && flag.len() == 2
                && arg.starts_with(flag)
                && arg.len() > flag.len()
            {
                return Some(arg[flag.len()..].to_string());
            }
        }

        i += 1;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate_values(candidates: &[CompletionCandidate]) -> Vec<String> {
        candidates
            .iter()
            .map(|c| c.get_value().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn filter_namespaces_matches_prefix() {
        let namespaces = vec![
            "analytics".into(),
            "another-ns".into(),
            "default".into(),
            "kube-system".into(),
        ];

        let results = filter_namespaces(&namespaces, OsStr::new("an"));
        let names = candidate_values(&results);

        assert_eq!(names, vec!["analytics", "another-ns"]);
    }

    #[test]
    fn filter_namespaces_empty_prefix_returns_all() {
        let namespaces = vec!["default".into(), "kube-system".into(), "monitoring".into()];

        let results = filter_namespaces(&namespaces, OsStr::new(""));
        let names = candidate_values(&results);

        assert_eq!(names, vec!["default", "kube-system", "monitoring"]);
    }

    #[test]
    fn filter_namespaces_no_match_returns_empty() {
        let namespaces = vec!["default".into(), "kube-system".into()];

        let results = filter_namespaces(&namespaces, OsStr::new("zzz"));
        assert!(results.is_empty());
    }

    #[test]
    fn filter_namespaces_exact_match() {
        let namespaces = vec!["default".into(), "kube-system".into()];

        let results = filter_namespaces(&namespaces, OsStr::new("default"));
        let names = candidate_values(&results);

        assert_eq!(names, vec!["default"]);
    }

    #[test]
    fn filter_namespaces_case_sensitive() {
        let namespaces = vec!["Analytics".into(), "analytics".into()];

        let results = filter_namespaces(&namespaces, OsStr::new("an"));
        let names = candidate_values(&results);

        // K8s namespaces are lowercase, but the filter is case-sensitive.
        assert_eq!(names, vec!["analytics"]);
    }

    #[test]
    fn filter_namespaces_empty_list() {
        let namespaces: Vec<String> = vec![];

        let results = filter_namespaces(&namespaces, OsStr::new("an"));
        assert!(results.is_empty());
    }

    // -- extract_flag_value ---------------------------------------------------
    // Tests exercise the shared `extract_flag_value` directly with explicit
    // arg slices (avoids depending on `std::env::args()`).

    fn args(strs: &[&str]) -> Vec<String> {
        strs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn extract_flag_long_space_separated() {
        let a = args(&["kube-log", "logs", "--namespace", "kube-system", "--pod"]);
        let result = extract_flag_value(&a, &["--namespace", "-n"]);
        assert_eq!(result, Some("kube-system".to_string()));
    }

    #[test]
    fn extract_flag_long_equals() {
        let a = args(&["kube-log", "logs", "--namespace=staging", "--pod"]);
        let result = extract_flag_value(&a, &["--namespace", "-n"]);
        assert_eq!(result, Some("staging".to_string()));
    }

    #[test]
    fn extract_flag_short_space_separated() {
        let a = args(&["kube-log", "logs", "-n", "monitoring", "--pod"]);
        let result = extract_flag_value(&a, &["--namespace", "-n"]);
        assert_eq!(result, Some("monitoring".to_string()));
    }

    #[test]
    fn extract_flag_short_glued() {
        let a = args(&["kube-log", "logs", "-nkube-system", "--pod"]);
        let result = extract_flag_value(&a, &["--namespace", "-n"]);
        assert_eq!(result, Some("kube-system".to_string()));
    }

    #[test]
    fn extract_flag_absent_returns_none() {
        let a = args(&["kube-log", "logs", "--pod", "my-pod"]);
        let result = extract_flag_value(&a, &["--namespace", "-n"]);
        assert_eq!(result, None);
    }

    #[test]
    fn extract_flag_context_long() {
        let a = args(&["kube-log", "logs", "--context", "prod", "-n", "default"]);
        let result = extract_flag_value(&a, &["--context"]);
        assert_eq!(result, Some("prod".to_string()));
    }

    #[test]
    fn extract_flag_value_looks_like_flag_skipped() {
        // If the "value" starts with '-', it's probably another flag, not a value.
        let a = args(&["kube-log", "logs", "-n", "--pod", "my-pod"]);
        let result = extract_flag_value(&a, &["--namespace", "-n"]);
        assert_eq!(result, None);
    }

    // -- ClusterGateway completion contracts (zero kubeconfig/network I/O) ---

    struct CompletionFakeGateway;

    impl ClusterGateway for CompletionFakeGateway {
        fn load_contexts(&self) -> anyhow::Result<(Vec<String>, String)> {
            Ok((
                vec!["aks-dev".into(), "aks-prod".into(), "gke-staging".into()],
                "aks-dev".into(),
            ))
        }

        fn list_namespaces<'a>(
            &'a self,
            _context: &'a str,
        ) -> kube_log_core::cluster::BoxFuture<'a, anyhow::Result<Vec<String>>> {
            Box::pin(async {
                Ok(vec![
                    "default".into(),
                    "payments".into(),
                    "payments-staging".into(),
                ])
            })
        }

        fn list_pods<'a>(
            &'a self,
            _context: &'a str,
            namespace: &'a str,
        ) -> kube_log_core::cluster::BoxFuture<
            'a,
            anyhow::Result<Vec<kube_log_core::cluster::PodInfo>>,
        > {
            let pods = if namespace == "payments" {
                vec![
                    kube_log_core::cluster::PodInfo {
                        name: "api-1".into(),
                        status: "Running".into(),
                        ready: "1/1".into(),
                        restarts: 2,
                        containers: vec!["api".into()],
                    },
                    kube_log_core::cluster::PodInfo {
                        name: "worker-1".into(),
                        status: "Running".into(),
                        ready: "1/1".into(),
                        restarts: 0,
                        containers: vec!["worker".into()],
                    },
                ]
            } else {
                vec![]
            };
            Box::pin(async move { Ok(pods) })
        }

        fn watch_pods<'a>(
            &'a self,
            _context: &'a str,
            _namespace: &'a str,
            _cancel_rx: tokio::sync::watch::Receiver<bool>,
        ) -> kube_log_core::cluster::BoxFuture<
            'a,
            anyhow::Result<
                tokio_stream::wrappers::UnboundedReceiverStream<
                    kube_log_core::cluster::PodWatchItem,
                >,
            >,
        > {
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
            Box::pin(async move { Ok(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)) })
        }

        fn stream_logs<'a>(
            &'a self,
            _context: &'a str,
            _namespace: &'a str,
            _pod_name: &'a str,
            _container: Option<&'a str>,
            _cancel_rx: tokio::sync::watch::Receiver<bool>,
            _config: &'a kube_log_core::cluster::LogStreamConfig,
        ) -> kube_log_core::cluster::BoxFuture<
            'a,
            anyhow::Result<
                tokio_stream::wrappers::UnboundedReceiverStream<
                    kube_log_core::cluster::LogStreamItem,
                >,
            >,
        > {
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
            Box::pin(async move { Ok(tokio_stream::wrappers::UnboundedReceiverStream::new(rx)) })
        }
    }

    #[test]
    fn complete_contexts_filters_through_cluster_gateway() {
        let gw = CompletionFakeGateway;
        let matches = complete_contexts(&gw, OsStr::new("aks-"));
        assert_eq!(candidate_values(&matches), vec!["aks-dev", "aks-prod"]);

        assert_eq!(
            resolve_context_from_args(&gw, &args(&["kube-log", "logs"])),
            "aks-dev"
        );
        assert_eq!(
            resolve_context_from_args(&gw, &args(&["kube-log", "--context", "aks-prod"])),
            "aks-prod"
        );
    }

    #[tokio::test]
    async fn complete_namespaces_and_pods_through_cluster_gateway() {
        let gw = CompletionFakeGateway;

        let ns = complete_namespaces(&gw, "aks-dev", OsStr::new("pay")).await;
        assert_eq!(candidate_values(&ns), vec!["payments", "payments-staging"]);

        let pods = complete_pods(&gw, "aks-dev", "payments", OsStr::new("api")).await;
        assert_eq!(candidate_values(&pods), vec!["api-1"]);
        assert_eq!(
            pods[0].get_help().map(|h| h.to_string()),
            Some("Running (2 restarts)".to_string())
        );
    }
}
