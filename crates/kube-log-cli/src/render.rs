//! Output formatting for `kube-log` CLI commands.
//!
//! All functions accept generic [`Write`] sinks so command orchestration can be
//! tested deterministically without capturing process stdout/stderr.

use std::io::Write;

use anyhow::{Context, Result};
use kube_log_core::cluster::PodInfo;
use kube_log_core::types::ClassifiedLine;

/// Write a pretty-printed JSON value followed by a newline and flush.
fn write_pretty_json<W: Write>(
    writer: &mut W,
    value: &impl serde::Serialize,
    label: &str,
) -> Result<()> {
    let json = serde_json::to_string_pretty(value)
        .with_context(|| format!("failed to serialize {label}"))?;
    writeln!(writer, "{json}").with_context(|| format!("failed to write {label}"))?;
    writer.flush().context("failed to flush output")?;
    Ok(())
}

/// Write a pod inventory list as pretty JSON.
pub fn write_pods_json<W: Write>(writer: &mut W, pods: &[PodInfo]) -> Result<()> {
    let output: Vec<serde_json::Value> = pods
        .iter()
        .map(|p| {
            serde_json::json!({
                "name": p.name,
                "status": p.status,
                "ready": p.ready,
                "restarts": p.restarts,
                "containers": p.containers,
            })
        })
        .collect();
    write_pretty_json(writer, &output, "pod list")
}

/// Write kubeconfig contexts and active context as pretty JSON.
pub fn write_contexts_json<W: Write>(
    writer: &mut W,
    current: &str,
    contexts: &[String],
) -> Result<()> {
    let output = serde_json::json!({
        "current": current,
        "contexts": contexts,
    });
    write_pretty_json(writer, &output, "contexts")
}

/// Write namespace list as pretty JSON.
pub fn write_namespaces_json<W: Write>(writer: &mut W, namespaces: &[String]) -> Result<()> {
    write_pretty_json(writer, &namespaces, "namespaces")
}

/// Write a single classified log line as a flushed JSONL record.
pub fn write_classified_jsonl<W: Write>(writer: &mut W, line: &ClassifiedLine) -> Result<()> {
    let json = serde_json::to_string(line).context("failed to serialize classified line")?;
    writeln!(writer, "{json}").context("failed to write classified line")?;
    writer.flush().context("failed to flush output")?;
    Ok(())
}

/// Write a mid-stream error event as a flushed JSONL record.
pub fn write_stream_error_jsonl<W: Write>(
    writer: &mut W,
    pod_name: &str,
    message: &str,
) -> Result<()> {
    let error_json = serde_json::json!({
        "error": "stream_error",
        "message": message,
        "pod": pod_name,
    });
    let json = serde_json::to_string(&error_json).context("failed to serialize stream error")?;
    writeln!(writer, "{json}").context("failed to write stream error")?;
    writer.flush().context("failed to flush output")?;
    Ok(())
}

/// Write a structured JSON warning to the error sink so stderr stays
/// machine-parseable for LLM consumers.
pub fn write_warning_json<W: Write>(err_writer: &mut W, message: &str) {
    let warning = serde_json::json!({
        "warning": message,
    });
    let serialized = serde_json::to_string(&warning).unwrap_or_else(|_| message.to_string());
    let _ = writeln!(err_writer, "{serialized}");
    let _ = err_writer.flush();
}
