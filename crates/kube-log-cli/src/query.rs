//! Query orchestration for `kube-log` CLI subcommands.
//!
//! Coordinates [`ClusterGateway`] calls with the core classify → filter →
//! reduce → export pipeline and writes results to injected [`Write`] sinks.

use std::io::Write;

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use jiff::Timestamp;
use tokio::sync::watch;

use kube_log_core::classify::Classifier;
use kube_log_core::cluster::{
    ClusterGateway, LogStreamConfig, LogStreamItem, PodInfo, suggest_similar_namespaces,
};
use kube_log_core::container_selection::select_app_containers;
use kube_log_core::export;
use kube_log_core::filter;
use kube_log_core::reduce;
use kube_log_core::types::{ClassifiedLine, FilterConfig, PipelineOutput, PodSummary};

use crate::cli::{LogsArgs, NamespacesArgs, PodsArgs};
use crate::render;

/// Executes CLI queries against an injected [`ClusterGateway`].
pub struct LogQueryRunner<'a> {
    gateway: &'a dyn ClusterGateway,
}

impl<'a> LogQueryRunner<'a> {
    pub fn new(gateway: &'a dyn ClusterGateway) -> Self {
        Self { gateway }
    }

    /// Resolve the K8s context: explicit `--context` flag or kubeconfig current context.
    fn resolve_context(&self, explicit: Option<&str>) -> Result<String> {
        if let Some(ctx) = explicit {
            return Ok(ctx.to_string());
        }
        let (_contexts, current) = self
            .gateway
            .load_contexts()
            .context("failed to load kubeconfig to determine current context")?;
        if current.is_empty() {
            bail!("no current context in kubeconfig and --context not specified");
        }
        Ok(current)
    }

    /// Resolve the namespace: explicit `--namespace` flag or `"default"`.
    fn resolve_namespace(explicit: Option<&str>) -> String {
        explicit.unwrap_or("default").to_string()
    }

    /// Suggest similar namespaces when the target namespace has no pods.
    async fn suggest_namespaces(&self, context: &str, input: &str) -> Vec<String> {
        let Ok(all_ns) = self.gateway.list_namespaces(context).await else {
            return Vec::new();
        };
        suggest_similar_namespaces(&all_ns, input)
    }

    /// Execute the `logs` subcommand: fetch → classify → filter → reduce → export.
    ///
    /// Accepts explicit `now` (wall clock for deterministic time-range cutoffs)
    /// and `cancel_rx` (cooperative cancellation for `--follow` mode) so query
    /// orchestration stays decoupled from OS signals and ambient system time.
    pub async fn execute_logs<W: Write, E: Write>(
        &self,
        args: LogsArgs,
        now: Timestamp,
        cancel_rx: watch::Receiver<bool>,
        writer: &mut W,
        err_writer: &mut E,
    ) -> Result<()> {
        let context = self.resolve_context(args.context.as_deref())?;
        let namespace = Self::resolve_namespace(args.namespace.as_deref());
        let filter_config = args.filter_config();
        let output_format = args.output_format();
        let time_range = args.parse_time_range()?;
        let search = args.search.as_deref();

        let all_pods = self
            .gateway
            .list_pods(&context, &namespace)
            .await
            .with_context(|| {
                format!("failed to list pods in namespace '{namespace}' (context '{context}')")
            })?;

        let pod_names: Vec<String> = if args.pod.is_empty() {
            if all_pods.is_empty() {
                let suggestions = self.suggest_namespaces(&context, &namespace).await;
                if suggestions.is_empty() {
                    bail!("no pods found in namespace '{namespace}' (context '{context}')");
                } else {
                    bail!(
                        "no pods found in namespace '{namespace}' (context '{context}'). Did you mean: {}",
                        suggestions.join(", ")
                    );
                }
            }
            all_pods.iter().map(|p| p.name.clone()).collect()
        } else {
            args.pod.clone()
        };

        if args.follow {
            return self
                .execute_logs_follow(
                    &args,
                    &context,
                    &namespace,
                    &filter_config,
                    &pod_names,
                    &all_pods,
                    now,
                    cancel_rx,
                    writer,
                    err_writer,
                )
                .await;
        }

        let mut classifier = Classifier::new();
        let mut all_classified: Vec<ClassifiedLine> = Vec::new();
        let mut pod_summaries: Vec<PodSummary> = Vec::new();

        for pod_name in &pod_names {
            let pod_info = all_pods.iter().find(|p| p.name == *pod_name);

            if let Some(info) = pod_info {
                pod_summaries.push(PodSummary {
                    name: info.name.clone(),
                    status: info.status.clone(),
                    restarts: info.restarts,
                });
            }

            let containers = select_app_containers(args.container.as_deref(), pod_info);
            let container_targets: Vec<Option<&str>> = if containers.is_empty() {
                vec![None]
            } else {
                containers.iter().map(|c| Some(c.as_str())).collect()
            };

            for container in &container_targets {
                let stream_config = LogStreamConfig::batch(
                    args.effective_tail_lines(),
                    time_range.map(|dur| dur.as_secs()),
                );

                let (cancel_tx, cancel_rx) = watch::channel(false);
                let mut stream = self
                    .gateway
                    .stream_logs(
                        &context,
                        &namespace,
                        pod_name,
                        *container,
                        cancel_rx,
                        &stream_config,
                    )
                    .await
                    .with_context(|| match container {
                        Some(c) => {
                            format!(
                                "failed to start log stream for pod '{pod_name}' container '{c}'"
                            )
                        }
                        None => format!("failed to start log stream for pod '{pod_name}'"),
                    })?;

                let mut line_count: u64 = 0;
                let max_lines = args.effective_max_lines();
                let cutoff = time_range.map(|dur| now - dur);

                while let Some(item) = stream.next().await {
                    match item {
                        LogStreamItem::Line(text) => {
                            if !matches_search(&text, search) {
                                continue;
                            }

                            let classified = classifier.classify(&text, pod_name, *container);
                            if !matches_time_cutoff(classified.timestamp, cutoff) {
                                continue;
                            }

                            all_classified.push(classified);
                            line_count += 1;

                            if let Some(cap) = max_lines
                                && line_count >= cap
                            {
                                break;
                            }
                        }
                        LogStreamItem::Error(e) => {
                            tracing::warn!(
                                pod = pod_name,
                                container = *container,
                                error = %e,
                                "log stream error"
                            );
                            break;
                        }
                    }
                }

                let _ = cancel_tx.send(true);
            }
        }

        let (filtered_items, filter_stats) = filter::filter(all_classified.clone(), &filter_config);

        let kept_lines: Vec<ClassifiedLine> = filtered_items
            .iter()
            .filter_map(|item| match item {
                filter::FilteredItem::Line(line) => Some(line.clone()),
                filter::FilteredItem::Collapsed(_) => None,
            })
            .collect();

        let summary = reduce::reduce(&all_classified, &filter_stats, pod_summaries);
        let hint = export::generate_hint(&context, &namespace, &filter_config, &summary);
        let pipeline_output = PipelineOutput {
            hint,
            summary,
            lines: kept_lines,
        };

        export::export(writer, output_format, &pipeline_output, &filtered_items)
            .context("failed to write output")?;
        writer.flush().context("failed to flush output")?;

        Ok(())
    }

    /// Stream logs continuously in JSON-lines format until EOF or `cancel_rx` triggers.
    #[allow(clippy::too_many_arguments)]
    async fn execute_logs_follow<W: Write, E: Write>(
        &self,
        args: &LogsArgs,
        context: &str,
        namespace: &str,
        filter_config: &FilterConfig,
        pod_names: &[String],
        all_pods: &[PodInfo],
        now: Timestamp,
        mut cancel_rx: watch::Receiver<bool>,
        writer: &mut W,
        err_writer: &mut E,
    ) -> Result<()> {
        if pod_names.len() > 1 {
            bail!(
                "--follow currently supports a single pod (multi-pod follow not yet implemented). Use --pod to select one."
            );
        }
        let pod_name = &pod_names[0];

        let mut classifier = Classifier::new();
        let search = args.search.as_deref();
        let time_range = args.parse_time_range()?;
        let cutoff = time_range.map(|dur| now - dur);

        let pod_info = all_pods.iter().find(|p| p.name == *pod_name);
        let containers = select_app_containers(args.container.as_deref(), pod_info);

        let container: Option<&str> = if containers.is_empty() {
            None
        } else {
            if containers.len() > 1 {
                render::write_warning_json(
                    err_writer,
                    &format!(
                        "pod '{pod_name}' has {} application containers ({}); following '{}'. Use --container to select a different one.",
                        containers.len(),
                        containers.join(", "),
                        containers[0],
                    ),
                );
            }
            Some(containers[0].as_str())
        };

        let follow_config = LogStreamConfig::follow(
            args.effective_tail_lines(),
            time_range.map(|dur| dur.as_secs()),
        );

        let mut stream = self
            .gateway
            .stream_logs(
                context,
                namespace,
                pod_name,
                container,
                cancel_rx.clone(),
                &follow_config,
            )
            .await
            .with_context(|| format!("failed to start log stream for pod '{pod_name}'"))?;

        loop {
            // Cancellation safety: both `stream.next()` and `cancel_rx.changed()`
            // can be dropped safely without losing state.
            tokio::select! {
                biased;
                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() {
                        break;
                    }
                }
                maybe_item = stream.next() => {
                    let Some(item) = maybe_item else {
                        break;
                    };
                    match item {
                        LogStreamItem::Line(text) => {
                            if !matches_search(&text, search) {
                                continue;
                            }

                            let classified = classifier.classify(&text, pod_name, container);
                            if !matches_time_cutoff(classified.timestamp, cutoff) {
                                continue;
                            }

                            if !filter_config.should_include(&classified.class) {
                                continue;
                            }

                            render::write_classified_jsonl(writer, &classified)?;
                        }
                        LogStreamItem::Error(e) => {
                            tracing::warn!(pod = pod_name, error = %e, "log stream error");
                            render::write_stream_error_jsonl(writer, pod_name, &e)?;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Execute the `pods` subcommand: list pods as JSON.
    pub async fn execute_pods<W: Write>(&self, args: PodsArgs, writer: &mut W) -> Result<()> {
        let context = self.resolve_context(args.context.as_deref())?;
        let namespace = Self::resolve_namespace(args.namespace.as_deref());

        let pods = self
            .gateway
            .list_pods(&context, &namespace)
            .await
            .with_context(|| {
                format!("failed to list pods in namespace '{namespace}' (context '{context}')")
            })?;

        render::write_pods_json(writer, &pods)
    }

    /// Execute the `contexts` subcommand: list kubeconfig contexts as JSON.
    pub async fn execute_contexts<W: Write>(&self, writer: &mut W) -> Result<()> {
        let (contexts, current) = self
            .gateway
            .load_contexts()
            .context("failed to load kubeconfig contexts")?;

        render::write_contexts_json(writer, &current, &contexts)
    }

    /// Execute the `namespaces` subcommand: list namespaces as JSON.
    pub async fn execute_namespaces<W: Write>(
        &self,
        args: NamespacesArgs,
        writer: &mut W,
    ) -> Result<()> {
        let context = self.resolve_context(args.context.as_deref())?;

        let namespaces = self
            .gateway
            .list_namespaces(&context)
            .await
            .with_context(|| format!("failed to list namespaces for context '{context}'"))?;

        render::write_namespaces_json(writer, &namespaces)
    }
}

fn matches_search(text: &str, query: Option<&str>) -> bool {
    match query {
        Some(q) => text.contains(q),
        None => true,
    }
}

fn matches_time_cutoff(ts: Option<Timestamp>, cutoff: Option<Timestamp>) -> bool {
    match (ts, cutoff) {
        (Some(t), Some(c)) => t >= c,
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// Contract Tests (in-memory ClusterGateway, zero network I/O)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use tokio::sync::mpsc;
    use tokio_stream::wrappers::UnboundedReceiverStream;

    use super::*;
    use crate::cli::FormatArg;
    use kube_log_core::cluster::{BoxFuture, PodWatchItem};

    struct FakeClusterGateway {
        contexts: Vec<String>,
        current_context: String,
        namespaces: Vec<String>,
        pods_by_ns: HashMap<String, Vec<PodInfo>>,
        logs_by_target: HashMap<(String, Option<String>), Vec<LogStreamItem>>,
        streamed_targets: Mutex<Vec<(String, Option<String>)>>,
    }

    impl FakeClusterGateway {
        fn new() -> Self {
            Self {
                contexts: vec!["aks-dev".into(), "aks-prod".into()],
                current_context: "aks-dev".into(),
                namespaces: vec![
                    "default".into(),
                    "payments".into(),
                    "payments-staging".into(),
                ],
                pods_by_ns: HashMap::new(),
                logs_by_target: HashMap::new(),
                streamed_targets: Mutex::new(Vec::new()),
            }
        }
    }

    impl ClusterGateway for FakeClusterGateway {
        fn load_contexts(&self) -> Result<(Vec<String>, String)> {
            Ok((self.contexts.clone(), self.current_context.clone()))
        }

        fn list_namespaces<'a>(&'a self, _context: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
            let ns = self.namespaces.clone();
            Box::pin(async move { Ok(ns) })
        }

        fn list_pods<'a>(
            &'a self,
            _context: &'a str,
            namespace: &'a str,
        ) -> BoxFuture<'a, Result<Vec<PodInfo>>> {
            let pods = self.pods_by_ns.get(namespace).cloned().unwrap_or_default();
            Box::pin(async move { Ok(pods) })
        }

        fn watch_pods<'a>(
            &'a self,
            _context: &'a str,
            _namespace: &'a str,
            _cancel_rx: watch::Receiver<bool>,
        ) -> BoxFuture<'a, Result<UnboundedReceiverStream<PodWatchItem>>> {
            let (_tx, rx) = mpsc::unbounded_channel();
            Box::pin(async move { Ok(UnboundedReceiverStream::new(rx)) })
        }

        fn stream_logs<'a>(
            &'a self,
            _context: &'a str,
            _namespace: &'a str,
            pod_name: &'a str,
            container: Option<&'a str>,
            _cancel_rx: watch::Receiver<bool>,
            _config: &'a LogStreamConfig,
        ) -> BoxFuture<'a, Result<UnboundedReceiverStream<LogStreamItem>>> {
            self.streamed_targets
                .lock()
                .expect("test lock")
                .push((pod_name.to_string(), container.map(str::to_string)));
            let items = self
                .logs_by_target
                .get(&(pod_name.to_string(), container.map(str::to_string)))
                .cloned()
                .unwrap_or_default();
            let (tx, rx) = mpsc::unbounded_channel();
            for item in items {
                let _ = tx.send(item);
            }
            Box::pin(async move { Ok(UnboundedReceiverStream::new(rx)) })
        }
    }

    fn default_logs_args() -> LogsArgs {
        LogsArgs {
            context: None,
            namespace: Some("payments".into()),
            pod: vec![],
            container: None,
            lines: None,
            follow: false,
            time_range: None,
            search: None,
            summary: false,
            all: false,
            verbose: false,
            include: None,
            format: FormatArg::Json,
        }
    }

    fn fixed_now() -> Timestamp {
        "2026-03-06T10:15:00Z"
            .parse::<Timestamp>()
            .expect("valid test timestamp")
    }

    fn no_cancel() -> watch::Receiver<bool> {
        let (_tx, rx) = watch::channel(false);
        rx
    }

    #[tokio::test]
    async fn batch_query_skips_sidecars_populates_summary_and_hint() {
        let mut gw = FakeClusterGateway::new();
        gw.pods_by_ns.insert(
            "payments".into(),
            vec![PodInfo {
                name: "api-1".into(),
                status: "Running".into(),
                ready: "2/2".into(),
                restarts: 1,
                containers: vec!["istio-proxy".into(), "api".into()],
            }],
        );
        gw.logs_by_target.insert(
            ("api-1".into(), Some("api".into())),
            vec![
                LogStreamItem::Line("2026-03-06T10:00:00Z ERROR db connection refused".into()),
                LogStreamItem::Line("2026-03-06T10:00:01Z GET /healthz 200 kube-probe/1.32".into()),
                LogStreamItem::Line("2026-03-06T10:00:02Z INFO processed order 101".into()),
                LogStreamItem::Line("2026-03-06T10:00:03Z INFO processed order 102".into()),
                LogStreamItem::Line("2026-03-06T10:00:04Z INFO processed order 103".into()),
            ],
        );

        let runner = LogQueryRunner::new(&gw);
        let mut out = Vec::new();
        let mut err = Vec::new();
        runner
            .execute_logs(
                default_logs_args(),
                fixed_now(),
                no_cancel(),
                &mut out,
                &mut err,
            )
            .await
            .expect("batch query succeeds");

        // Only the application container was queried (istio-proxy skipped).
        let targets = gw.streamed_targets.lock().expect("lock").clone();
        assert_eq!(targets, vec![("api-1".into(), Some("api".into()))]);

        let parsed: serde_json::Value = serde_json::from_slice(&out).expect("valid json");
        assert_eq!(parsed["summary"]["total_lines"], 5);
        assert_eq!(parsed["summary"]["error_count"], 1);
        assert_eq!(parsed["summary"]["suppressed_lines"], 3); // 1 healthcheck + 2 repeated
        assert_eq!(parsed["summary"]["pods"][0]["name"], "api-1");
        assert_eq!(parsed["summary"]["pods"][0]["restarts"], 1);
        assert!(
            parsed["_hint"]
                .as_str()
                .expect("hint")
                .contains("Troubleshoot mode")
        );
        assert!(err.is_empty());
    }

    #[tokio::test]
    async fn batch_query_all_mode_reflects_all_mode_in_hint() {
        let mut gw = FakeClusterGateway::new();
        gw.pods_by_ns.insert(
            "payments".into(),
            vec![PodInfo {
                name: "api-1".into(),
                status: "Running".into(),
                ready: "1/1".into(),
                restarts: 0,
                containers: vec!["api".into()],
            }],
        );
        gw.logs_by_target.insert(
            ("api-1".into(), Some("api".into())),
            vec![LogStreamItem::Line(
                "2026-03-06T10:00:01Z GET /healthz 200 kube-probe/1.32".into(),
            )],
        );

        let runner = LogQueryRunner::new(&gw);
        let mut out = Vec::new();
        let mut err = Vec::new();
        runner
            .execute_logs(
                LogsArgs {
                    all: true,
                    ..default_logs_args()
                },
                fixed_now(),
                no_cancel(),
                &mut out,
                &mut err,
            )
            .await
            .expect("all-mode query succeeds");

        let parsed: serde_json::Value = serde_json::from_slice(&out).expect("valid json");
        assert_eq!(parsed["summary"]["suppressed_lines"], 0);
        assert_eq!(parsed["lines"].as_array().expect("lines").len(), 1);
        assert!(parsed["_hint"].as_str().expect("hint").contains("All mode"));
    }

    #[tokio::test]
    async fn batch_query_time_range_filters_deterministically_against_injected_clock() {
        let mut gw = FakeClusterGateway::new();
        gw.pods_by_ns.insert(
            "payments".into(),
            vec![PodInfo {
                name: "api-1".into(),
                status: "Running".into(),
                ready: "1/1".into(),
                restarts: 0,
                containers: vec!["api".into()],
            }],
        );
        gw.logs_by_target.insert(
            ("api-1".into(), Some("api".into())),
            vec![
                LogStreamItem::Line("2026-03-06T10:00:00Z ERROR old failure".into()),
                LogStreamItem::Line("2026-03-06T10:14:00Z ERROR recent failure".into()),
            ],
        );

        let runner = LogQueryRunner::new(&gw);
        let mut out = Vec::new();
        let mut err = Vec::new();
        runner
            .execute_logs(
                LogsArgs {
                    time_range: Some("10m".into()),
                    ..default_logs_args()
                },
                fixed_now(),
                no_cancel(),
                &mut out,
                &mut err,
            )
            .await
            .expect("time-range query succeeds");

        let parsed: serde_json::Value = serde_json::from_slice(&out).expect("valid json");
        assert_eq!(parsed["summary"]["total_lines"], 1);
        assert_eq!(parsed["lines"].as_array().expect("lines").len(), 1);
        assert!(
            parsed["lines"][0]["raw"]
                .as_str()
                .expect("raw")
                .contains("recent failure")
        );
    }

    #[tokio::test]
    async fn empty_namespace_with_typo_returns_actionable_suggestions() {
        let gw = FakeClusterGateway::new();
        let runner = LogQueryRunner::new(&gw);
        let mut out = Vec::new();
        let mut err = Vec::new();

        let result = runner
            .execute_logs(
                LogsArgs {
                    namespace: Some("pay".into()),
                    ..default_logs_args()
                },
                fixed_now(),
                no_cancel(),
                &mut out,
                &mut err,
            )
            .await;

        let err_msg = result
            .expect_err("should fail when namespace empty")
            .to_string();
        assert!(err_msg.contains("pay"));
        assert!(err_msg.contains("payments, payments-staging"));
    }

    #[tokio::test]
    async fn follow_mode_streams_filtered_jsonl_and_warns_json_on_multi_app_containers() {
        let mut gw = FakeClusterGateway::new();
        gw.pods_by_ns.insert(
            "payments".into(),
            vec![PodInfo {
                name: "web-1".into(),
                status: "Running".into(),
                ready: "2/2".into(),
                restarts: 0,
                containers: vec!["web".into(), "worker".into()],
            }],
        );
        gw.logs_by_target.insert(
            ("web-1".into(), Some("web".into())),
            vec![
                LogStreamItem::Line("2026-03-06T10:00:00Z GET /healthz 200 kube-probe".into()),
                LogStreamItem::Line("2026-03-06T10:00:01Z ERROR payment failed".into()),
            ],
        );

        let runner = LogQueryRunner::new(&gw);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        runner
            .execute_logs(
                LogsArgs {
                    follow: true,
                    pod: vec!["web-1".into()],
                    ..default_logs_args()
                },
                fixed_now(),
                cancel_rx,
                &mut out,
                &mut err,
            )
            .await
            .expect("follow succeeds");

        // Only the error line is emitted to stdout as JSONL.
        let out_str = String::from_utf8(out).expect("utf8");
        let lines: Vec<&str> = out_str.lines().collect();
        assert_eq!(lines.len(), 1);
        let record: serde_json::Value = serde_json::from_str(lines[0]).expect("valid jsonl");
        assert_eq!(record["class"]["type"], "error");

        // Multi-container warning on stderr is structured JSON.
        let err_str = String::from_utf8(err).expect("utf8");
        let warn_json: serde_json::Value = serde_json::from_str(err_str.trim()).expect("json warn");
        assert!(
            warn_json["warning"]
                .as_str()
                .expect("warning text")
                .contains("following 'web'")
        );
    }

    #[tokio::test]
    async fn follow_mode_stops_cleanly_on_injected_cancellation() {
        struct LiveFollowGateway {
            hold_tx: Mutex<Option<mpsc::UnboundedSender<LogStreamItem>>>,
        }

        impl ClusterGateway for LiveFollowGateway {
            fn load_contexts(&self) -> Result<(Vec<String>, String)> {
                Ok((vec!["aks-dev".into()], "aks-dev".into()))
            }

            fn list_namespaces<'a>(
                &'a self,
                _context: &'a str,
            ) -> BoxFuture<'a, Result<Vec<String>>> {
                Box::pin(async { Ok(vec!["payments".into()]) })
            }

            fn list_pods<'a>(
                &'a self,
                _context: &'a str,
                _namespace: &'a str,
            ) -> BoxFuture<'a, Result<Vec<PodInfo>>> {
                Box::pin(async {
                    Ok(vec![PodInfo {
                        name: "web-1".into(),
                        status: "Running".into(),
                        ready: "1/1".into(),
                        restarts: 0,
                        containers: vec!["web".into()],
                    }])
                })
            }

            fn watch_pods<'a>(
                &'a self,
                _context: &'a str,
                _namespace: &'a str,
                _cancel_rx: watch::Receiver<bool>,
            ) -> BoxFuture<'a, Result<UnboundedReceiverStream<PodWatchItem>>> {
                let (_tx, rx) = mpsc::unbounded_channel();
                Box::pin(async move { Ok(UnboundedReceiverStream::new(rx)) })
            }

            fn stream_logs<'a>(
                &'a self,
                _context: &'a str,
                _namespace: &'a str,
                _pod_name: &'a str,
                _container: Option<&'a str>,
                _cancel_rx: watch::Receiver<bool>,
                _config: &'a LogStreamConfig,
            ) -> BoxFuture<'a, Result<UnboundedReceiverStream<LogStreamItem>>> {
                let (tx, rx) = mpsc::unbounded_channel();
                let _ = tx.send(LogStreamItem::Line(
                    "2026-03-06T10:14:00Z ERROR before cancel".into(),
                ));
                // Keep sender alive so stream never reaches EOF on its own.
                *self.hold_tx.lock().expect("lock") = Some(tx);
                Box::pin(async move { Ok(UnboundedReceiverStream::new(rx)) })
            }
        }

        let gw = LiveFollowGateway {
            hold_tx: Mutex::new(None),
        };
        let runner = LogQueryRunner::new(&gw);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = cancel_tx.send(true);
        });

        let mut out = Vec::new();
        let mut err = Vec::new();
        runner
            .execute_logs(
                LogsArgs {
                    follow: true,
                    pod: vec!["web-1".into()],
                    ..default_logs_args()
                },
                fixed_now(),
                cancel_rx,
                &mut out,
                &mut err,
            )
            .await
            .expect("follow returns cleanly on cancel");

        let out_str = String::from_utf8(out).expect("utf8");
        assert!(out_str.contains("before cancel"));
    }

    #[tokio::test]
    async fn follow_mode_rejects_multiple_pods() {
        let gw = FakeClusterGateway::new();
        let runner = LogQueryRunner::new(&gw);
        let mut out = Vec::new();
        let mut err = Vec::new();

        let result = runner
            .execute_logs(
                LogsArgs {
                    follow: true,
                    pod: vec!["pod-a".into(), "pod-b".into()],
                    ..default_logs_args()
                },
                fixed_now(),
                no_cancel(),
                &mut out,
                &mut err,
            )
            .await;

        assert!(
            result
                .expect_err("multi-pod follow rejected")
                .to_string()
                .contains("single pod")
        );
    }

    #[tokio::test]
    async fn inventory_commands_emit_expected_json_schemas() {
        let mut gw = FakeClusterGateway::new();
        gw.pods_by_ns.insert(
            "payments".into(),
            vec![PodInfo {
                name: "api-1".into(),
                status: "Running".into(),
                ready: "1/1".into(),
                restarts: 0,
                containers: vec!["api".into()],
            }],
        );
        let runner = LogQueryRunner::new(&gw);

        // pods
        let mut pods_out = Vec::new();
        runner
            .execute_pods(
                PodsArgs {
                    context: None,
                    namespace: Some("payments".into()),
                },
                &mut pods_out,
            )
            .await
            .expect("pods succeeds");
        let pods_json: serde_json::Value = serde_json::from_slice(&pods_out).expect("pods json");
        assert_eq!(pods_json[0]["name"], "api-1");

        // contexts
        let mut ctx_out = Vec::new();
        runner
            .execute_contexts(&mut ctx_out)
            .await
            .expect("contexts succeeds");
        let ctx_json: serde_json::Value = serde_json::from_slice(&ctx_out).expect("ctx json");
        assert_eq!(ctx_json["current"], "aks-dev");
        assert_eq!(ctx_json["contexts"].as_array().expect("arr").len(), 2);

        // namespaces
        let mut ns_out = Vec::new();
        runner
            .execute_namespaces(NamespacesArgs { context: None }, &mut ns_out)
            .await
            .expect("namespaces succeeds");
        let ns_json: serde_json::Value = serde_json::from_slice(&ns_out).expect("ns json");
        assert_eq!(ns_json.as_array().expect("arr").len(), 3);
    }
}
