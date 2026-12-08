//! Application container selection policy.
//!
//! Filters out well-known infrastructure sidecars (service meshes, secret
//! injectors, log shippers, DB proxies) when auto-selecting containers in
//! multi-container pods.

use crate::cluster::PodInfo;

/// Container names typically injected by service meshes, secret managers,
/// or platform tooling.
pub const KNOWN_SIDECARS: &[&str] = &[
    // Istio
    "istio-init",
    "istio-proxy",
    // Envoy standalone
    "envoy",
    "envoy-proxy",
    // Linkerd
    "linkerd-init",
    "linkerd-proxy",
    // Vault agent injector
    "vault-agent",
    "vault-agent-init",
    // AWS App Mesh
    "appmesh-envoy",
    // Datadog
    "datadog-agent",
    // Fluentd / Fluent Bit sidecar logging
    "fluentd",
    "fluent-bit",
    // CloudSQL proxy (GCP)
    "cloud-sql-proxy",
    "cloudsql-proxy",
];

/// Determine which container(s) to target for log streaming.
///
/// - If `explicit` is `Some`, returns that single container.
/// - If `pod_info` has no container metadata, returns an empty `Vec` (allowing
///   the K8s API to infer the single default container).
/// - If the pod has one container, returns it.
/// - If the pod has multiple containers, filters out [`KNOWN_SIDECARS`] and
///   returns the remaining application containers (falling back to the full
///   list if every container is a known sidecar).
pub fn select_app_containers(explicit: Option<&str>, pod_info: Option<&PodInfo>) -> Vec<String> {
    if let Some(c) = explicit {
        return vec![c.to_string()];
    }

    let containers = match pod_info {
        Some(info) if !info.containers.is_empty() => &info.containers,
        _ => return Vec::new(),
    };

    if containers.len() == 1 {
        return containers.clone();
    }

    let filtered: Vec<String> = containers
        .iter()
        .filter(|name| !KNOWN_SIDECARS.contains(&name.as_str()))
        .cloned()
        .collect();

    if filtered.is_empty() {
        containers.clone()
    } else {
        filtered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod_with_containers(name: &str, containers: Vec<&str>) -> PodInfo {
        PodInfo {
            name: name.to_string(),
            status: "Running".to_string(),
            ready: format!("{}/{}", containers.len(), containers.len()),
            restarts: 0,
            containers: containers.into_iter().map(String::from).collect(),
        }
    }

    #[test]
    fn explicit_container_wins_over_pod_info() {
        let pod = pod_with_containers("my-pod", vec!["app", "istio-proxy"]);
        let result = select_app_containers(Some("istio-proxy"), Some(&pod));
        assert_eq!(result, vec!["istio-proxy"]);
    }

    #[test]
    fn single_container_returns_it() {
        let pod = pod_with_containers("my-pod", vec!["app"]);
        let result = select_app_containers(None, Some(&pod));
        assert_eq!(result, vec!["app"]);
    }

    #[test]
    fn multi_container_filters_sidecars() {
        let pod = pod_with_containers("my-pod", vec!["istio-init", "my-app", "istio-proxy"]);
        let result = select_app_containers(None, Some(&pod));
        assert_eq!(result, vec!["my-app"]);
    }

    #[test]
    fn multi_container_keeps_multiple_app_containers() {
        let pod = pod_with_containers("my-pod", vec!["istio-init", "web", "worker", "istio-proxy"]);
        let result = select_app_containers(None, Some(&pod));
        assert_eq!(result, vec!["web", "worker"]);
    }

    #[test]
    fn all_sidecar_pod_returns_full_list() {
        let pod = pod_with_containers(
            "sidecar-only",
            vec!["istio-init", "istio-proxy", "vault-agent"],
        );
        let result = select_app_containers(None, Some(&pod));
        assert_eq!(result, vec!["istio-init", "istio-proxy", "vault-agent"]);
    }

    #[test]
    fn no_pod_info_returns_empty() {
        let result = select_app_containers(None, None);
        assert!(result.is_empty());
    }

    #[test]
    fn empty_containers_returns_empty() {
        let pod = pod_with_containers("empty-pod", vec![]);
        let result = select_app_containers(None, Some(&pod));
        assert!(result.is_empty());
    }

    #[test]
    fn linkerd_vault_and_cloud_sql_sidecars_are_filtered() {
        let linkerd =
            pod_with_containers("p1", vec!["linkerd-init", "api-server", "linkerd-proxy"]);
        assert_eq!(
            select_app_containers(None, Some(&linkerd)),
            vec!["api-server"]
        );

        let vault = pod_with_containers("p2", vec!["vault-agent-init", "backend", "vault-agent"]);
        assert_eq!(select_app_containers(None, Some(&vault)), vec!["backend"]);

        let sql = pod_with_containers("p3", vec!["cloud-sql-proxy", "django-app"]);
        assert_eq!(select_app_containers(None, Some(&sql)), vec!["django-app"]);
    }
}
