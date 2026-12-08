//! Log export formatting and file writing for the TUI.
//!
//! Supports Plain Text (`.log`), JSON (`.json`), and CSV (`.csv`). Uses
//! [`kube_log_core::record::parse_json_object`] so Kubernetes-timestamped JSON
//! lines export as structured JSON objects and CSV columns rather than falling
//! back to `_raw`.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result};
use jiff::ZonedDateTime;
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;

use kube_log_core::record::parse_json_object;

/// Supported log export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    PlainText,
    Json,
    Csv,
}

impl ExportFormat {
    /// File extension for this format (without the leading dot).
    pub fn extension(self) -> &'static str {
        match self {
            Self::PlainText => "log",
            Self::Json => "json",
            Self::Csv => "csv",
        }
    }
}

/// Export format picker options.
pub const EXPORT_FORMAT_OPTIONS: &[(&str, ExportFormat)] = &[
    ("Plain Text (.log)", ExportFormat::PlainText),
    ("JSON (.json)", ExportFormat::Json),
    ("CSV (.csv)", ExportFormat::Csv),
];

/// Generate the export filename for the given format and timestamp.
///
/// Shared between actual file export and the popup filename preview so both
/// stay consistent.
pub fn export_filename(format: ExportFormat, at: &ZonedDateTime) -> String {
    let ext = format.extension();
    let ts = at.strftime("%Y%m%d-%H%M%S");
    format!("kube-log-viewer-export-{ts}.{ext}")
}

/// Metadata included in the header of every exported file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportMetadata {
    pub context: String,
    pub namespace: String,
    pub pod_names: Vec<String>,
    pub exported_at: ZonedDateTime,
}

impl ExportMetadata {
    /// Format as plain-text header lines (prefixed with `# `).
    pub fn as_comment_lines(&self) -> String {
        let pods = if self.pod_names.is_empty() {
            "(none)".to_string()
        } else {
            self.pod_names.join(", ")
        };
        format!(
            "# Context:   {}\n# Namespace: {}\n# Pod(s):    {}\n# Exported:  {}\n",
            self.context,
            self.namespace,
            pods,
            self.exported_at.strftime("%Y-%m-%d %H:%M:%S %z"),
        )
    }
}

/// Complete, self-contained export request produced by the workspace session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportRequest {
    pub format: ExportFormat,
    pub meta: ExportMetadata,
    pub lines: Vec<(String, String)>,
    pub include_source_prefix: bool,
}

/// Write an [`ExportRequest`] to `path` in the requested format.
pub async fn write_export(path: &Path, req: &ExportRequest) -> Result<()> {
    match req.format {
        ExportFormat::PlainText => {
            write_plain_text(path, &req.meta, &req.lines, req.include_source_prefix).await
        }
        ExportFormat::Json => write_json(path, &req.meta, &req.lines).await,
        ExportFormat::Csv => write_csv(path, &req.meta, &req.lines).await,
    }
}

/// Write logs as plain text with a comment header.
pub async fn write_plain_text(
    path: &Path,
    meta: &ExportMetadata,
    lines: &[(String, String)],
    include_source_prefix: bool,
) -> Result<()> {
    let mut file = tokio::fs::File::create(path)
        .await
        .with_context(|| format!("failed to create {}", path.display()))?;

    file.write_all(meta.as_comment_lines().as_bytes())
        .await
        .context("failed to write header")?;
    file.write_all(b"#\n")
        .await
        .context("failed to write header separator")?;

    for (source, line) in lines {
        if include_source_prefix && !source.is_empty() {
            file.write_all(format!("[{source}] {line}\n").as_bytes())
                .await
                .context("failed to write log line")?;
        } else {
            file.write_all(format!("{line}\n").as_bytes())
                .await
                .context("failed to write log line")?;
        }
    }

    file.flush().await.context("failed to flush export file")?;
    Ok(())
}

/// Write logs as a JSON array with a `_metadata` preamble object.
pub async fn write_json(
    path: &Path,
    meta: &ExportMetadata,
    lines: &[(String, String)],
) -> Result<()> {
    let metadata = json!({
        "context": meta.context,
        "namespace": meta.namespace,
        "pods": meta.pod_names,
        "exported_at": meta.exported_at.strftime("%Y-%m-%dT%H:%M:%S%z").to_string(),
    });

    let mut entries: Vec<Value> = Vec::with_capacity(lines.len());
    for (source, raw) in lines {
        match parse_json_object(raw) {
            Some((_ts_prefix, mut map)) => {
                if !source.is_empty() {
                    map.insert("_source".to_string(), Value::String(source.clone()));
                }
                entries.push(Value::Object(map));
            }
            None => {
                let mut map = Map::new();
                if !source.is_empty() {
                    map.insert("_source".to_string(), Value::String(source.clone()));
                }
                map.insert("_raw".to_string(), Value::String(raw.clone()));
                entries.push(Value::Object(map));
            }
        }
    }

    let output = json!({
        "_metadata": metadata,
        "lines": entries,
    });

    let json_str =
        serde_json::to_string_pretty(&output).context("failed to serialize export JSON")?;
    tokio::fs::write(path, json_str.as_bytes())
        .await
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

/// Write logs as CSV with a comment header and union-of-keys columns.
pub async fn write_csv(
    path: &Path,
    meta: &ExportMetadata,
    lines: &[(String, String)],
) -> Result<()> {
    let mut all_keys = BTreeSet::new();
    let mut parsed: Vec<Option<Map<String, Value>>> = Vec::with_capacity(lines.len());
    for (_source, raw) in lines {
        match parse_json_object(raw) {
            Some((_ts_prefix, map)) => {
                for key in map.keys() {
                    all_keys.insert(key.clone());
                }
                parsed.push(Some(map));
            }
            None => {
                parsed.push(None);
            }
        }
    }

    let columns: Vec<String> = std::iter::once("_source".to_string())
        .chain(all_keys)
        .chain(std::iter::once("_raw".to_string()))
        .collect();

    let mut file = tokio::fs::File::create(path)
        .await
        .with_context(|| format!("failed to create {}", path.display()))?;

    file.write_all(meta.as_comment_lines().as_bytes())
        .await
        .context("failed to write CSV header")?;
    file.write_all(b"#\n")
        .await
        .context("failed to write CSV header separator")?;

    let header: Vec<String> = columns.iter().map(|c| csv_escape(c)).collect();
    file.write_all(format!("{}\n", header.join(",")).as_bytes())
        .await
        .context("failed to write CSV column header")?;

    for (i, (source, raw)) in lines.iter().enumerate() {
        let row: Vec<String> = columns
            .iter()
            .map(|col| {
                if col == "_source" {
                    return csv_escape(source);
                }
                if col == "_raw" {
                    if parsed[i].is_none() {
                        return csv_escape(raw);
                    }
                    return String::new();
                }
                match &parsed[i] {
                    Some(map) => match map.get(col) {
                        Some(Value::String(s)) => csv_escape(s),
                        Some(Value::Null) => String::new(),
                        Some(v) => csv_escape(&v.to_string()),
                        None => String::new(),
                    },
                    None => String::new(),
                }
            })
            .collect();
        file.write_all(format!("{}\n", row.join(",")).as_bytes())
            .await
            .context("failed to write CSV data row")?;
    }

    file.flush().await.context("failed to flush CSV file")?;
    Ok(())
}

/// Escape a value for CSV: wrap in quotes if it contains comma, quote, or newline.
fn csv_escape(value: &str) -> String {
    if value.contains(',') || value.contains('"') || value.contains('\n') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_meta(pods: Vec<&str>) -> ExportMetadata {
        ExportMetadata {
            context: "k8s-dev".to_string(),
            namespace: "production".to_string(),
            pod_names: pods.into_iter().map(String::from).collect(),
            exported_at: ZonedDateTime::now(),
        }
    }

    #[test]
    fn csv_escape_quotes_special_characters() {
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_escape("line1\nline2"), "\"line1\nline2\"");
    }

    #[test]
    fn export_metadata_comment_lines_contains_all_fields() {
        let meta = sample_meta(vec!["web-1", "api-2"]);
        let header = meta.as_comment_lines();
        assert!(header.contains("# Context:   k8s-dev"));
        assert!(header.contains("# Namespace: production"));
        assert!(header.contains("# Pod(s):    web-1, api-2"));
        assert!(header.contains("# Exported:  "));
    }

    #[test]
    fn export_filename_uses_format_extension() {
        let now = ZonedDateTime::now();
        assert!(export_filename(ExportFormat::PlainText, &now).ends_with(".log"));
        assert!(export_filename(ExportFormat::Json, &now).ends_with(".json"));
        assert!(export_filename(ExportFormat::Csv, &now).ends_with(".csv"));
    }

    #[tokio::test]
    async fn write_plain_text_supports_single_and_merged_modes() {
        let dir = std::env::temp_dir().join("klv-test-plain-v2");
        std::fs::create_dir_all(&dir).unwrap();
        let meta = sample_meta(vec!["pod-a", "pod-b"]);
        let lines = vec![
            ("pod-a".to_string(), "from a".to_string()),
            ("pod-b".to_string(), "from b".to_string()),
        ];

        let single_path = dir.join("single.log");
        write_plain_text(&single_path, &meta, &lines, false)
            .await
            .unwrap();
        let single_content = std::fs::read_to_string(&single_path).unwrap();
        assert!(single_content.contains("from a\n"));
        assert!(!single_content.contains("[pod-a]"));

        let merged_path = dir.join("merged.log");
        write_plain_text(&merged_path, &meta, &lines, true)
            .await
            .unwrap();
        let merged_content = std::fs::read_to_string(&merged_path).unwrap();
        assert!(merged_content.contains("[pod-a] from a\n"));
        assert!(merged_content.contains("[pod-b] from b\n"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_json_and_csv_extract_k8s_timestamped_json_payloads() {
        let dir = std::env::temp_dir().join("klv-test-structured-v2");
        std::fs::create_dir_all(&dir).unwrap();
        let meta = sample_meta(vec!["pod-x"]);
        let lines = vec![
            (
                "pod-x".to_string(),
                r#"2026-03-06T10:15:23.000Z {"level":"error","msg":"db timeout"}"#.to_string(),
            ),
            ("pod-x".to_string(), "plain non-json line".to_string()),
        ];

        // JSON export parses K8s-prefixed JSON into structured fields instead of `_raw`.
        let json_path = dir.join("out.json");
        write_json(&json_path, &meta, &lines).await.unwrap();
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
        assert_eq!(parsed["lines"][0]["level"], "error");
        assert_eq!(parsed["lines"][0]["msg"], "db timeout");
        assert_eq!(parsed["lines"][0]["_source"], "pod-x");
        assert!(parsed["lines"][0].get("_raw").is_none());
        assert_eq!(parsed["lines"][1]["_raw"], "plain non-json line");

        // CSV export extracts structured columns for K8s-prefixed JSON lines.
        let csv_path = dir.join("out.csv");
        write_csv(&csv_path, &meta, &lines).await.unwrap();
        let csv_content = std::fs::read_to_string(&csv_path).unwrap();
        assert!(csv_content.contains("_source,level,msg,_raw"));
        assert!(csv_content.contains("pod-x,error,db timeout,"));
        assert!(csv_content.contains("pod-x,,,plain non-json line"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
