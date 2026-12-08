//! Unified log record parsing shared across CLI classification, TUI rendering,
//! and log export.
//!
//! Ensures ANSI stripping, timestamp extraction, case-insensitive JSON field
//! decoding, and log-level detection happen consistently in one place.

use jiff::Timestamp;
use serde_json::{Map, Value};

use crate::parse::{self, LEVEL_KEYS, MSG_KEYS, TIME_KEYS, TIMESTAMP_RE};

// ---------------------------------------------------------------------------
// Log level detection
// ---------------------------------------------------------------------------

/// Normalized log severity level detected from JSON metadata or free text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Debug,
    Trace,
    Info,
}

impl LogLevel {
    /// Canonical uppercase label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
            Self::Info => "INFO",
        }
    }
}

/// Detect a log severity level from arbitrary log text (case-insensitive).
///
/// Checks `DEBUG` and `TRACE` before `INFO` so lines like
/// `"DEBUG: detailed trace info"` resolve to `Debug` rather than `Info`.
pub fn detect_log_level(text: &str) -> Option<LogLevel> {
    let upper = text.to_uppercase();
    if upper.contains("ERROR") || upper.contains("FATAL") || upper.contains("PANIC") {
        Some(LogLevel::Error)
    } else if upper.contains("WARN") {
        Some(LogLevel::Warn)
    } else if upper.contains("DEBUG") {
        Some(LogLevel::Debug)
    } else if upper.contains("TRACE") {
        Some(LogLevel::Trace)
    } else if upper.contains("INFO") {
        Some(LogLevel::Info)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// JSON payload extraction
// ---------------------------------------------------------------------------

/// Strip an optional leading Kubernetes timestamp prefix and parse a JSON
/// object payload.
///
/// Returns `(timestamp_prefix, json_object_map)` if the line (or the suffix
/// after its leading timestamp) is a valid JSON object.
pub fn parse_json_object(line: &str) -> Option<(&str, Map<String, Value>)> {
    let (ts_prefix, json_part) = match TIMESTAMP_RE.find(line) {
        Some(m) if line[m.end()..].starts_with('{') => (&line[..m.end()], &line[m.end()..]),
        _ if line.starts_with('{') => ("", line),
        _ => return None,
    };

    match serde_json::from_str::<Value>(json_part) {
        Ok(Value::Object(map)) => Some((ts_prefix, map)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Parsed log record
// ---------------------------------------------------------------------------

/// Structured representation of a single raw Kubernetes log line.
#[derive(Debug, Clone)]
pub struct ParsedLogRecord {
    /// Raw line with ANSI escape sequences and orphaned SGR fragments removed.
    pub clean_raw: String,
    /// Parsed UTC timestamp from leading K8s prefix or JSON time field.
    pub timestamp: Option<Timestamp>,
    /// Extracted uppercase log level from JSON (`level`/`severity`/etc.), if any.
    pub level: Option<String>,
    /// Extracted message from JSON (`msg`/`message`), if any.
    pub msg: Option<String>,
    /// Remaining structured JSON fields (excluding time/level/msg keys), if any.
    pub fields: Option<Map<String, Value>>,
}

impl ParsedLogRecord {
    /// Parse a raw Kubernetes log line into a [`ParsedLogRecord`].
    ///
    /// 1. Strips ANSI escape sequences.
    /// 2. Extracts the leading timestamp prefix (if present).
    /// 3. Parses any JSON object payload (case-insensitive well-known keys).
    /// 4. Falls back to JSON timestamp field when no leading prefix timestamp exists.
    pub fn parse(raw: &str) -> Self {
        let clean_raw = parse::strip_ansi_escape_sequences(raw).into_owned();

        let mut timestamp = TIMESTAMP_RE
            .find(&clean_raw)
            .and_then(|m| parse::parse_log_timestamp(m.as_str().trim()));

        let Some((_ts_prefix, obj)) = parse_json_object(&clean_raw) else {
            return Self {
                clean_raw,
                timestamp,
                level: None,
                msg: None,
                fields: None,
            };
        };

        let mut level = None;
        let mut msg = None;
        let mut remaining = Map::new();

        for (key, val) in obj {
            let key_lower = key.to_lowercase();
            if LEVEL_KEYS.contains(&key_lower.as_str()) {
                if level.is_none()
                    && let Some(s) = val.as_str()
                    && !s.is_empty()
                {
                    level = Some(s.to_uppercase());
                }
            } else if MSG_KEYS.contains(&key_lower.as_str()) {
                if msg.is_none()
                    && let Some(s) = val.as_str()
                    && !s.is_empty()
                {
                    msg = Some(s.to_string());
                }
            } else if TIME_KEYS.contains(&key_lower.as_str()) {
                if timestamp.is_none()
                    && let Some(s) = val.as_str()
                {
                    timestamp = parse::parse_log_timestamp(s);
                }
            } else {
                remaining.insert(key, val);
            }
        }

        let fields = if remaining.is_empty() {
            None
        } else {
            Some(remaining)
        };

        Self {
            clean_raw,
            timestamp,
            level,
            msg,
            fields,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_strips_ansi_extracts_k8s_timestamp_and_case_insensitive_json() {
        let raw = "\x1b[31m2026-03-06T10:15:23.000Z {\"LEVEL\":\"error\",\"MSG\":\"db timeout\",\"service\":\"payments\"}\x1b[0m";
        let record = ParsedLogRecord::parse(raw);

        assert!(!record.clean_raw.contains('\x1b'));
        assert!(record.timestamp.is_some());
        assert_eq!(record.level.as_deref(), Some("ERROR"));
        assert_eq!(record.msg.as_deref(), Some("db timeout"));
        let fields = record.fields.expect("remaining fields");
        assert_eq!(
            fields.get("service").and_then(Value::as_str),
            Some("payments")
        );
        assert!(!fields.contains_key("LEVEL"));
        assert!(!fields.contains_key("MSG"));
    }

    #[test]
    fn parse_extracts_timestamp_from_json_time_field_when_no_prefix() {
        let raw = r#"{"TIME":"2026-03-06T10:15:23Z","severity":"warn","message":"retrying"}"#;
        let record = ParsedLogRecord::parse(raw);

        assert!(record.timestamp.is_some());
        assert_eq!(record.level.as_deref(), Some("WARN"));
        assert_eq!(record.msg.as_deref(), Some("retrying"));
        assert!(record.fields.is_none());
    }

    #[test]
    fn parse_plain_text_preserves_clean_raw_and_timestamp() {
        let raw = "2026-03-06T10:15:23Z \x1b[32mINFO\x1b[0m server listening";
        let record = ParsedLogRecord::parse(raw);

        assert_eq!(
            record.clean_raw,
            "2026-03-06T10:15:23Z INFO server listening"
        );
        assert!(record.timestamp.is_some());
        assert!(record.level.is_none());
        assert!(record.msg.is_none());
        assert!(record.fields.is_none());
    }

    #[test]
    fn parse_json_object_handles_k8s_prefix_and_plain_json() {
        let (prefix, map) =
            parse_json_object(r#"2026-03-06T10:00:00Z {"status":500,"path":"/api"}"#)
                .expect("should parse prefixed json");
        assert_eq!(prefix, "2026-03-06T10:00:00Z ");
        assert_eq!(map.get("status").and_then(Value::as_i64), Some(500));

        let (prefix2, map2) =
            parse_json_object(r#"{"status":200}"#).expect("should parse bare json");
        assert_eq!(prefix2, "");
        assert_eq!(map2.get("status").and_then(Value::as_i64), Some(200));

        assert!(parse_json_object("not json at all").is_none());
        assert!(parse_json_object("[1, 2, 3]").is_none());
    }

    #[test]
    fn detect_log_level_prefers_debug_over_incidental_info_word() {
        assert_eq!(
            detect_log_level("DEBUG: detailed trace info"),
            Some(LogLevel::Debug)
        );
        assert_eq!(
            detect_log_level("some ERROR happened"),
            Some(LogLevel::Error)
        );
        assert_eq!(detect_log_level("WARN: low disk"), Some(LogLevel::Warn));
        assert_eq!(detect_log_level("INFO starting up"), Some(LogLevel::Info));
        assert_eq!(detect_log_level("TRACE sql query"), Some(LogLevel::Trace));
        assert_eq!(detect_log_level("no level here"), None);
    }
}
