// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Core types for the log aggregator

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

/// A single parsed log line ready for storage
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLine {
    /// ISO 8601 timestamp with millisecond precision
    pub ts: DateTime<Utc>,
    /// stdout or stderr
    pub stream: LogStream,
    /// Normalized log level
    pub level: LogLevel,
    /// Raw log message string
    pub msg: String,
    /// Extracted key-value pairs from structured log lines
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<serde_json::Value>,
    /// Docker container ID
    pub container_id: String,
    /// Service name from Docker label
    pub service: String,
    /// Environment (ID as string) from Docker label
    pub env: String,
    /// Platform integer project ID from Docker label. `0` (sentinel) for
    /// external-service logs, which key on `external_service_id` instead.
    pub project_id: i32,
    /// Set for imported/managed external-service containers (Postgres, Redis,
    /// …). `None` for deployment/application containers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_service_id: Option<i32>,
    /// Active deployment ID (deployments.id) at time of log
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_id: Option<i32>,
    /// Worker node the container ran on. `None` = control-plane-local container
    /// (collected from the local Docker daemon). `Some` = a remote worker node,
    /// set by the remote log collector. Serde-defaulted so existing chunk files
    /// written before this field existed deserialize cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<i32>,
    /// Human-readable node name (denormalized for display in search results).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
}

/// Log output stream
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    Stdout,
    Stderr,
}

impl std::fmt::Display for LogStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogStream::Stdout => write!(f, "stdout"),
            LogStream::Stderr => write!(f, "stderr"),
        }
    }
}

/// Normalized log level
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "UPPERCASE")]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

/// Every spelling [`LogLevel::parse`] accepts, per level.
///
/// A table rather than a `match` on an uppercased copy of the input: matching
/// in place keeps the parser's per-token level check free of allocation.
const LEVEL_SPELLINGS: &[(LogLevel, &[&str])] = &[
    (
        LogLevel::Error,
        &["ERROR", "ERR", "FATAL", "CRITICAL", "CRIT"],
    ),
    (LogLevel::Warn, &["WARN", "WARNING"]),
    (LogLevel::Info, &["INFO", "INFORMATION"]),
    (LogLevel::Debug, &["DEBUG", "DBG"]),
    (LogLevel::Trace, &["TRACE", "TRC"]),
];

impl LogLevel {
    /// Returns true if this level should be indexed in the log_events hypertable
    pub fn is_indexable(&self) -> bool {
        matches!(self, LogLevel::Error | LogLevel::Warn)
    }

    /// Parse a log level from a string, case-insensitive (ASCII).
    ///
    /// Accepted spellings are [`LEVEL_SPELLINGS`]: `ERROR`, `ERR`, `FATAL`,
    /// `CRITICAL`, `CRIT`, `WARN`, `WARNING`, `INFO`, `INFORMATION`, `DEBUG`,
    /// `DBG`, `TRACE`, `TRC`. Anything else is `None` — callers decide whether
    /// that is a rejected filter (the handlers return 400) or simply "this
    /// token is not a level" (the line parser keeps looking).
    ///
    /// Hot path: the line parser calls this once per leading token of every
    /// non-JSON ingested line, so it compares in place with
    /// `eq_ignore_ascii_case` (which short-circuits on length) instead of
    /// allocating an uppercased `String` per call, as it used to. Every level
    /// name is ASCII, so ASCII-only folding accepts exactly the same spellings.
    pub fn parse(s: &str) -> Option<LogLevel> {
        LEVEL_SPELLINGS
            .iter()
            .find(|(_, spellings)| spellings.iter().any(|n| s.eq_ignore_ascii_case(n)))
            .map(|(level, _)| *level)
    }
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogLevel::Trace => write!(f, "TRACE"),
            LogLevel::Debug => write!(f, "DEBUG"),
            LogLevel::Info => write!(f, "INFO"),
            LogLevel::Warn => write!(f, "WARN"),
            LogLevel::Error => write!(f, "ERROR"),
        }
    }
}

/// Metadata about a stored chunk (mirrors the log_chunks DB row)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkMeta {
    pub id: Uuid,
    pub project_id: i32,
    /// Set for external-service chunks — see [`LogLine::external_service_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_service_id: Option<i32>,
    pub env: String,
    pub service: String,
    pub container_id: String,
    pub deploy_id: Option<i32>,
    /// Worker node the chunk's container ran on (`None` = control-plane-local).
    pub node_id: Option<i32>,
    /// Human-readable node name (denormalized for display).
    pub node_name: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub storage_key: String,
    pub line_count: i32,
    pub compressed_size_bytes: i32,
    pub has_errors: bool,
    /// Byte offset of every 100th line (uncompressed) for partial retrieval
    pub line_offsets: Vec<i32>,
    /// `1` = legacy single-frame `.ndjson.zst`, `2` = block-structured
    /// object-storage format (ADR-046 §1). Defaulted so chunk-meta JSON
    /// written before this field existed still deserializes as v1.
    #[serde(default = "default_format_version")]
    pub format_version: u16,
    /// OR of every line's level bit (see `chunk::level_bit`). Defaulted to
    /// "all bits set" so old JSON — which never tracked this — is never
    /// pruned by a level filter.
    #[serde(default = "default_level_mask")]
    pub level_mask: u16,
    /// Lines per level (Trace..Error); empty when unknown (v1 chunks).
    #[serde(default)]
    pub level_counts: Vec<u32>,
    /// Byte offset of the v2 footer, or `None` for v1 chunks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer_offset: Option<u64>,
    /// Total footer length in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer_len: Option<u32>,
    /// Length of the bloom section in bytes; `0` means no bloom was built.
    #[serde(default)]
    pub bloom_len: u32,
}

fn default_format_version() -> u16 {
    1
}

fn default_level_mask() -> u16 {
    0b1_1111
}

/// Enrichment context applied to every log line from a container
#[derive(Debug, Clone)]
pub struct ContainerContext {
    pub project_id: i32,
    /// Set for imported/managed external-service containers — see
    /// [`LogLine::external_service_id`].
    pub external_service_id: Option<i32>,
    pub env: String,
    pub service: String,
    pub container_id: String,
    pub deploy_id: Option<i32>,
}

/// Search filter parameters
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogSearchFilter {
    pub project_id: i32,
    /// When set, scope the search to an imported/managed external service
    /// instead of a project. `project_id` is ignored in this mode (external
    /// -service chunks carry the sentinel `project_id = 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_service_id: Option<i32>,
    pub start_time: DateTime<Utc>,
    pub end_time: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub levels: Vec<LogLevel>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub envs: Vec<String>,
    /// Filter to specific containers (by Docker container ID). Empty = all
    /// containers in the project. This is what powers "filter by container /
    /// show all" — a multi-node deployment's history spans many containers, and
    /// each chunk is tagged with exactly one container_id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub container_ids: Vec<String>,
    /// Filter to specific worker nodes (by node_id). Empty = all nodes
    /// (including control-plane-local logs, which carry `node_id = NULL`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_ids: Vec<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Opaque keyset cursor from the previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Page size (default: 200, server-capped at 1000)
    #[serde(default = "default_page_size")]
    pub page_size: u32,
    /// grep -C: number of raw context lines to include before AND after each
    /// match. 0 (default) returns matches only — wire shape unchanged. The
    /// surrounding lines ignore the level/text/field filters (they're raw
    /// neighbors, the whole point of context) and are clamped to
    /// `MAX_CONTEXT_LINES` server-side.
    #[serde(default)]
    pub context_lines: u32,
}

fn default_page_size() -> u32 {
    crate::store::DEFAULT_PAGE_SIZE
}

/// Upper bound on `context_lines` (each side) to keep response size bounded.
pub const MAX_CONTEXT_LINES: u32 = 50;

/// A distinct log source (container) seen in the queried scope. Used to populate
/// the history filter dropdowns with the *full* set of containers/nodes for the
/// project + env + deployment + time window — independent of the active
/// container/node/service filter, so the user can switch between them.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LogSource {
    pub container_id: String,
    pub service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
}

/// Search result page
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogSearchResult {
    pub lines: Vec<LogSearchLine>,
    /// Opaque cursor for the next (older) page. `None` means this is the last
    /// page (or, when [`Self::partial`] is set, that the budget ran out
    /// before this page could be resumed further).
    pub next_cursor: Option<String>,
    /// `true` when the store's time/byte budget ran out before this page
    /// could be proven complete. `lines` still holds every match that is
    /// already final; `next_cursor` (when present) resumes exactly where
    /// processing stopped — never a silently truncated page.
    #[serde(default)]
    pub partial: bool,
    /// Set when [`Self::partial`] is `true`: every chunk ending after this
    /// timestamp has been searched, nothing older has yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_back_to: Option<DateTime<Utc>>,
    /// Distinct containers/nodes/services available in the queried scope (the
    /// full universe for the filter dropdowns). Populated only on the first page
    /// (no cursor); empty on "load older" pages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_sources: Vec<LogSource>,
}

/// A single line in search results.
///
/// Identity is `(timestamp, container_id, line_id)` — the store's own sort
/// order, which is also the pagination key. `line_id` is serialized as a
/// **string**: it is seeded from a 64-bit chunk/line encoding well past the
/// 2^53 an IEEE-754 double can represent exactly, so a JSON number would
/// silently lose its low digits in every JavaScript client.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LogSearchLine {
    #[schema(value_type = String)]
    pub timestamp: DateTime<Utc>,
    pub level: LogLevel,
    /// stdout or stderr.
    pub stream: LogStream,
    pub service: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<serde_json::Value>,
    /// Decimal string form of the line's `line_id`. See the type docs.
    pub line_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_id: Option<i32>,
    /// Container this line came from — lets the UI tag/group lines by container
    /// in a combined ("show all") multi-container view, and is the second
    /// component of the line's identity.
    #[serde(default)]
    pub container_id: String,
    /// Worker node the line came from (`None` = control-plane-local).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<i32>,
    /// Human-readable node name for display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    /// Raw surrounding lines (grep -C). `None` unless `context_lines > 0` was
    /// requested. Overlapping windows between nearby matches are merged: the
    /// shared neighbors appear on the earlier match only, so the frontend can
    /// render one continuous block without duplicated lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<LineContext>,
}

/// Raw surrounding lines for a single match (grep -C style).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LineContext {
    /// Lines immediately before the match, oldest-first.
    pub before: Vec<ContextLine>,
    /// Lines immediately after the match, oldest-first.
    pub after: Vec<ContextLine>,
}

/// Context lines request — the surrounding-lines view for one log line,
/// identified by its keyset position.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextRequest {
    pub timestamp: DateTime<Utc>,
    pub container_id: String,
    /// Decimal string form of the target line's `line_id`.
    pub line_id: String,
    /// Number of lines before and after to return (default: 25, max 50)
    #[serde(default = "default_context_lines")]
    pub lines: u32,
}

fn default_context_lines() -> u32 {
    25
}

/// Context lines response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextResponse {
    pub lines: Vec<ContextLine>,
    /// The index of the target line within the returned lines
    pub target_index: usize,
}

/// A line in context response
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ContextLine {
    #[schema(value_type = String)]
    pub timestamp: DateTime<Utc>,
    pub level: LogLevel,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<serde_json::Value>,
    /// Decimal string form of this line's `line_id` — see [`LogSearchLine`].
    pub line_id: String,
    /// Whether this line matched the original search
    pub is_match: bool,
}

/// Live tail filter
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TailFilter {
    pub project_id: i32,
    /// When set, tail an imported/managed external service instead of a
    /// project (external-service lines carry `project_id = 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_service_id: Option<i32>,
    pub service: String,
    pub env: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub levels: Vec<LogLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Service tag
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceTag {
    pub project_id: i32,
    pub service: String,
    pub key: String,
    pub value: String,
}

/// Storage configuration.
///
/// Re-exported from `temps_core::LogStorageConfig`, the shared type that also
/// drives `temps-deployment-logs`' build/deploy-log archival -- one
/// `TEMPS_LOG_STORAGE_BACKEND` / `TEMPS_LOG_S3_*` env-var set configures
/// where Temps puts both aggregated container logs (this crate) and
/// build/deploy job logs. See `temps_core::log_storage_config` for the
/// rationale on why the type lives there instead of here.
pub use temps_core::LogStorageConfig as StorageConfig;

/// Retention configuration per project
#[derive(Debug, Clone)]
pub struct RetentionConfig {
    /// How long to keep raw chunks in S3/filesystem (default: 30 days)
    pub chunk_retention_days: u32,
    /// How long to keep log_events in TimescaleDB (managed by TimescaleDB retention policy: 7 days)
    pub event_retention_days: u32,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            chunk_retention_days: 30,
            event_retention_days: 7,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_log_level_parse() {
        assert_eq!(LogLevel::parse("ERROR"), Some(LogLevel::Error));
        assert_eq!(LogLevel::parse("error"), Some(LogLevel::Error));
        assert_eq!(LogLevel::parse("ERR"), Some(LogLevel::Error));
        assert_eq!(LogLevel::parse("FATAL"), Some(LogLevel::Error));
        assert_eq!(LogLevel::parse("WARN"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("warning"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("INFO"), Some(LogLevel::Info));
        assert_eq!(LogLevel::parse("DEBUG"), Some(LogLevel::Debug));
        assert_eq!(LogLevel::parse("TRACE"), Some(LogLevel::Trace));
        assert_eq!(LogLevel::parse("unknown"), None);
    }

    #[test]
    fn every_level_spelling_parses_in_any_ascii_case() {
        // The table is the contract: the handlers quote it in their 400s and
        // the line parser tries it per token, so a dropped spelling silently
        // changes what a level filter means.
        for (level, spellings) in LEVEL_SPELLINGS {
            for spelling in *spellings {
                assert_eq!(LogLevel::parse(spelling), Some(*level), "{spelling}");
                assert_eq!(
                    LogLevel::parse(&spelling.to_lowercase()),
                    Some(*level),
                    "{spelling} lowercased"
                );
                // Mixed case, and a near miss that must not match.
                assert_eq!(
                    LogLevel::parse(&format!("{spelling}N")),
                    None,
                    "{spelling}N"
                );
            }
        }
        assert_eq!(LogLevel::parse("Warning"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("wArN"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse(""), None);
        assert_eq!(
            LogLevel::parse("  WARN  "),
            None,
            "callers trim, parse does not"
        );
    }

    #[test]
    fn test_log_level_is_indexable() {
        assert!(LogLevel::Error.is_indexable());
        assert!(LogLevel::Warn.is_indexable());
        assert!(!LogLevel::Info.is_indexable());
        assert!(!LogLevel::Debug.is_indexable());
        assert!(!LogLevel::Trace.is_indexable());
    }

    #[test]
    fn test_log_level_display() {
        assert_eq!(LogLevel::Error.to_string(), "ERROR");
        assert_eq!(LogLevel::Warn.to_string(), "WARN");
        assert_eq!(LogLevel::Info.to_string(), "INFO");
        assert_eq!(LogLevel::Debug.to_string(), "DEBUG");
        assert_eq!(LogLevel::Trace.to_string(), "TRACE");
    }

    #[test]
    fn test_log_stream_display() {
        assert_eq!(LogStream::Stdout.to_string(), "stdout");
        assert_eq!(LogStream::Stderr.to_string(), "stderr");
    }

    #[test]
    fn test_default_retention_config() {
        let config = RetentionConfig::default();
        assert_eq!(config.chunk_retention_days, 30);
        assert_eq!(config.event_retention_days, 7);
    }

    #[test]
    fn test_log_line_serialization() {
        let line = LogLine {
            ts: Utc::now(),
            stream: LogStream::Stdout,
            level: LogLevel::Info,
            msg: "test message".to_string(),
            fields: Some(serde_json::json!({"key": "value"})),
            container_id: "abc123".to_string(),
            service: "web".to_string(),
            env: "2".to_string(),
            project_id: 42,
            external_service_id: None,
            deploy_id: None,
            node_id: None,
            node_name: None,
        };

        let json = serde_json::to_string(&line).expect("should serialize");
        let parsed: LogLine = serde_json::from_str(&json).expect("should deserialize");
        assert_eq!(parsed.msg, "test message");
        assert_eq!(parsed.level, LogLevel::Info);
        assert_eq!(parsed.stream, LogStream::Stdout);
        assert_eq!(parsed.project_id, 42);
    }
}
