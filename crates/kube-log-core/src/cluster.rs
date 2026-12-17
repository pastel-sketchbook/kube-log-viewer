//! Pure cluster domain models and the [`ClusterGateway`] boundary port.
//!
//! This module contains **no** `kube` or `k8s_openapi` imports — Kubernetes
//! transport and OpenAPI translation live strictly behind the ACL in
//! [`crate::k8s`].

use std::future::Future;
use std::pin::Pin;

use anyhow::Result;
use tokio::sync::watch;
pub use tokio_stream::wrappers::UnboundedReceiverStream;

/// Object-safe boxed future alias for async [`ClusterGateway`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------------------
// Cluster domain models
// ---------------------------------------------------------------------------

/// Structured pod summary translated from the Kubernetes API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodInfo {
    pub name: String,
    pub status: String,
    pub ready: String,
    pub restarts: i32,
    pub containers: Vec<String>,
}

/// A single item yielded by a pod watcher stream.
#[derive(Debug, Clone)]
pub enum PodWatchItem {
    /// A full snapshot of the current pod list.
    Updated(Vec<PodInfo>),
    /// A watch-level error (e.g. API server disconnect).
    Error(String),
}

/// A single item yielded by a log stream.
#[derive(Debug, Clone)]
pub enum LogStreamItem {
    /// A non-empty log line from the pod.
    Line(String),
    /// A stream-level error (e.g. I/O failure mid-stream).
    Error(String),
}

/// Configuration for a log stream request.
///
/// Use the explicit intent constructors ([`Self::live_tail`], [`Self::batch`],
/// [`Self::follow`]) rather than relying on an implicit default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogStreamConfig {
    /// Whether to keep the connection open for new lines.
    pub follow: bool,
    /// Number of most-recent lines to return (`None` = API default).
    pub tail_lines: Option<i64>,
    /// Only return log lines newer than this many seconds ago.
    pub since_seconds: Option<i64>,
    /// Prepend a Kubernetes-generated RFC 3339 timestamp to each log line.
    pub timestamps: bool,
}

impl LogStreamConfig {
    /// Live-streaming tail configuration (used by interactive TUI viewing).
    pub fn live_tail(tail_lines: i64) -> Self {
        Self {
            follow: true,
            tail_lines: Some(tail_lines),
            since_seconds: None,
            timestamps: true,
        }
    }

    /// One-shot batch fetch configuration (closes once historical lines finish).
    pub fn batch(tail_lines: Option<i64>, since_seconds: Option<i64>) -> Self {
        Self {
            follow: false,
            tail_lines,
            since_seconds,
            timestamps: true,
        }
    }

    /// Continuous follow configuration with optional tail/time bounds.
    pub fn follow(tail_lines: Option<i64>, since_seconds: Option<i64>) -> Self {
        Self {
            follow: true,
            tail_lines,
            since_seconds,
            timestamps: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Cluster gateway port
// ---------------------------------------------------------------------------

/// Boundary port abstracting Kubernetes cluster discovery and log streaming.
///
/// Production code uses [`crate::k8s::KubeClusterGateway`]; tests inject an
/// in-memory implementation to verify CLI and TUI behavior without a live
/// cluster.
pub trait ClusterGateway: Send + Sync {
    /// Load available context names and the active context from kubeconfig.
    fn load_contexts(&self) -> Result<(Vec<String>, String)>;

    /// List sorted namespace names in the given context.
    fn list_namespaces<'a>(&'a self, context: &'a str) -> BoxFuture<'a, Result<Vec<String>>>;

    /// List pods in the given context and namespace.
    fn list_pods<'a>(
        &'a self,
        context: &'a str,
        namespace: &'a str,
    ) -> BoxFuture<'a, Result<Vec<PodInfo>>>;

    /// Watch pods in the given context and namespace until cancelled.
    fn watch_pods<'a>(
        &'a self,
        context: &'a str,
        namespace: &'a str,
        cancel_rx: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<UnboundedReceiverStream<PodWatchItem>>>;

    /// Open a log stream for a pod (and optional container) until EOF or cancellation.
    fn stream_logs<'a>(
        &'a self,
        context: &'a str,
        namespace: &'a str,
        pod_name: &'a str,
        container: Option<&'a str>,
        cancel_rx: watch::Receiver<bool>,
        config: &'a LogStreamConfig,
    ) -> BoxFuture<'a, Result<UnboundedReceiverStream<LogStreamItem>>>;

    /// Clear any cached clients/credentials (e.g. after re-authentication).
    fn invalidate_cache<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// Suggest namespace names similar to `input` by case-insensitive substring match.
pub fn suggest_similar_namespaces(all_namespaces: &[String], input: &str) -> Vec<String> {
    let lower = input.to_lowercase();
    all_namespaces
        .iter()
        .filter(|ns| {
            let ns_lower = ns.to_lowercase();
            ns_lower.contains(&lower) || lower.contains(&ns_lower)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_stream_config_constructors_encode_intent() {
        let live = LogStreamConfig::live_tail(500);
        assert!(live.follow);
        assert_eq!(live.tail_lines, Some(500));
        assert_eq!(live.since_seconds, None);
        assert!(live.timestamps);

        let batch = LogStreamConfig::batch(None, Some(900));
        assert!(!batch.follow);
        assert_eq!(batch.tail_lines, None);
        assert_eq!(batch.since_seconds, Some(900));
        assert!(batch.timestamps);

        let follow = LogStreamConfig::follow(Some(200), Some(60));
        assert!(follow.follow);
        assert_eq!(follow.tail_lines, Some(200));
        assert_eq!(follow.since_seconds, Some(60));
        assert!(follow.timestamps);
    }

    #[test]
    fn suggest_similar_namespaces_matches_substrings_case_insensitively() {
        let namespaces = vec![
            "default".to_string(),
            "payments".to_string(),
            "payments-staging".to_string(),
            "kube-system".to_string(),
        ];

        assert_eq!(
            suggest_similar_namespaces(&namespaces, "pay"),
            vec!["payments", "payments-staging"]
        );
        assert_eq!(
            suggest_similar_namespaces(&namespaces, "PAYMENTS-PROD"),
            vec!["payments"]
        );
        assert!(suggest_similar_namespaces(&namespaces, "unrelated").is_empty());
    }
}
