use anyhow::{Context as _, Result};
use futures::AsyncBufReadExt;
use futures::StreamExt;
use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, LogParams};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{debug, info, instrument, warn};

use super::create_client;
pub use crate::cluster::{LogStreamConfig, LogStreamItem};

/// Connect to a pod using an existing client and return a stream of log items.
#[instrument(
    skip(client, cancel_rx, config),
    fields(context, namespace, pod_name, container)
)]
pub(crate) async fn stream_logs_with_client(
    client: Client,
    context: &str,
    namespace: &str,
    pod_name: &str,
    container: Option<&str>,
    cancel_rx: watch::Receiver<bool>,
    config: &LogStreamConfig,
) -> Result<UnboundedReceiverStream<LogStreamItem>> {
    info!(follow = config.follow, tail_lines = ?config.tail_lines, since_seconds = ?config.since_seconds, "starting log stream");

    let pod_api: Api<Pod> = Api::namespaced(client, namespace);

    let params = LogParams {
        follow: config.follow,
        tail_lines: config.tail_lines,
        timestamps: config.timestamps,
        container: container.map(|s| s.to_string()),
        since_seconds: config.since_seconds,
        ..Default::default()
    };

    let stream = pod_api
        .log_stream(pod_name, &params)
        .await
        .with_context(|| {
            format!(
                "failed to start log stream for pod '{pod_name}' in namespace '{namespace}' (context '{context}')"
            )
        })?;

    let (tx, rx) = mpsc::unbounded_channel();
    let mut cancel_rx = cancel_rx;

    tokio::spawn(async move {
        let mut lines = stream.lines();
        let mut line_count: u64 = 0;

        loop {
            // Cancellation safety: `lines.next()` is polled repeatedly and the
            // cancellation branch only observes a watch value before exiting.
            tokio::select! {
                line = lines.next() => {
                    match line {
                        Some(Ok(text)) => {
                            if !text.is_empty() {
                                line_count += 1;
                                if tx.send(LogStreamItem::Line(text)).is_err() {
                                    // Receiver dropped — stop producing.
                                    break;
                                }
                            }
                        }
                        Some(Err(e)) => {
                            warn!(error = %e, "log stream error");
                            let _ = tx.send(LogStreamItem::Error(format!("Log stream error: {e}")));
                            break;
                        }
                        None => {
                            debug!(line_count, "log stream ended naturally");
                            break;
                        }
                    }
                }
                result = cancel_rx.changed() => {
                    if result.is_err() || *cancel_rx.borrow() {
                        info!(line_count, "log stream cancelled");
                        break;
                    }
                }
            }
        }
    });

    Ok(UnboundedReceiverStream::new(rx))
}

/// Connect to a pod and return a stream of log items.
#[instrument(
    skip(cancel_rx, config),
    fields(context, namespace, pod_name, container)
)]
pub async fn stream_logs(
    context: &str,
    namespace: &str,
    pod_name: &str,
    container: Option<&str>,
    cancel_rx: watch::Receiver<bool>,
    config: &LogStreamConfig,
) -> Result<UnboundedReceiverStream<LogStreamItem>> {
    let client = create_client(Some(context))
        .await
        .with_context(|| format!("failed to create client for context '{context}'"))?;
    stream_logs_with_client(
        client, context, namespace, pod_name, container, cancel_rx, config,
    )
    .await
}
