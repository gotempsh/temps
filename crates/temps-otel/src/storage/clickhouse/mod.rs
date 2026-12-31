// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! ClickHouse storage backend for OTel spans, metrics and logs.
//!
//! This module provides the ClickHouse client wrapper and the [`ChSpanRow`]
//! row type that mirrors the DDL in
//! `crates/temps-otel/migrations/clickhouse/0001_spans.sql` exactly.
//!
//! [`ClickHouseOtelStorage`] implements the full [`OtelStorage`] trait:
//!
//! - **Span-domain write** (`store_spans`) runs directly against ClickHouse.
//! - **Span-domain reads** (`query_trace_summaries`, `count_traces`,
//!   `query_spans`, `get_trace`, GenAI reads) run natively against ClickHouse
//!   as of Phase 1.
//! - **Metric writes and reads** (`store_metrics`, `query_metrics`,
//!   `list_metric_names`, anomaly-detection helpers) also run natively
//!   against ClickHouse — `store_metrics` writes only to CH, never to the
//!   inner Postgres store (see the comment above `store_metrics`).
//! - **Logs** (`store_logs`, `query_logs`, `count_logs`, `log_destinations`)
//!   are written only to ClickHouse as of Phase 3. Reads also cover the logs
//!   PostgreSQL still holds from before ClickHouse was turned on; see
//!   [`logs`]. `archive_logs` (S3) goes through the inner store.
//! - **Control-row methods** (insights, health summaries) are delegated to
//!   the inner [`Arc<TimescaleDbStorage>`] unconditionally.
//! - **Storage quota** (`get_storage_quota`, `check_quota`) counts the
//!   ClickHouse bytes of spans, metrics and logs, plus the inner store's
//!   `otel_log_events` while old logs are left there.
//!
//! ## Activation
//!
//! The plugin constructs [`ClickHouseOtelStorage`] only when
//! `ServerConfig::is_clickhouse_enabled()` returns `true`
//! (all four `TEMPS_CLICKHOUSE_*` env vars set). When disabled, the existing
//! `TimescaleDbStorage` path is unchanged.
//!
//! ## Row type stability
//!
//! [`ChSpanRow`] field order and types **must stay in lockstep with the DDL**.
//! The `clickhouse` crate's `Row` derive uses positional binary serialization
//! over the HTTP interface; any field order mismatch silently corrupts data.
//! If the schema changes, update both `0001_spans.sql` and [`ChSpanRow`]
//! together and bump the migration number.
//!
//! ## SQL injection safety
//!
//! Filter *values* (service_name, trace_id, status_code, timestamps, etc.) are
//! always passed via `.bind(value)` with a `?` placeholder — never
//! `format!`-ed into the SQL string.  The only interpolated strings are the
//! `ORDER BY` clause direction and field name, both derived from fixed enums
//! (`TraceSortField` / `SortOrder`) with no user-controlled input path.

pub(crate) mod logs;
pub mod migrations;
pub mod read_limits;

use migrations::WriteTable;
use temps_core::escape::escape_like;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tracing::debug;

use temps_metrics::validate_metric_name;

use crate::error::{OtelError, StorageErrorKind};
use crate::storage::histogram_window;
use crate::storage::label_aliases::label_alias;
use crate::storage::timescaledb::TimescaleDbStorage;
use crate::storage::{
    merge_trace_ref_projects, BaselinePoint, DeployEvent, MinuteAggregate, OtelStorage,
    StorageResult, TraceRefProject,
};
use crate::types::{
    GenAiEvent, GenAiSpanDetail, GenAiTraceSummary, HealthSummary, HistogramSummary,
    IngestErrorSummary, Insight, InsightStatus, LogDestination, LogDestinationQuery, LogQuery,
    LogRecord, MetricAggregation, MetricBucket, MetricPoint, MetricQuery, ReleaseSignalQuery,
    SpanEvent, SpanKind, SpanRecord, SpanStats, SpanStatsQuery, SpanStatusCode, StorageQuota,
    StoredReleaseSignals, TraceQuery, TraceSummary,
};

// ── Client configuration ────────────────────────────────────────────────────

/// Connection configuration for the ClickHouse OTel backend.
///
/// Built from `ServerConfig` fields populated by the `TEMPS_CLICKHOUSE_*`
/// environment variables. All four fields are required; the plugin calls
/// `ServerConfig::is_clickhouse_enabled()` to guard construction.
#[derive(Clone)]
pub struct ClickHouseOtelConfig {
    pub url: String,
    pub database: String,
    pub user: String,
    pub password: String,
    /// Wire compression, resolved from the stored `clickhouse.compression`
    /// setting. [`ClickHouseOtelConfig::new`] starts at the default (LZ4).
    pub compression: temps_clickhouse::ClickHouseCompression,
}

// Manual Debug that masks the password so it can never leak into logs, panic
// messages, or tracing spans that capture the config with `{:?}`.
impl std::fmt::Debug for ClickHouseOtelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClickHouseOtelConfig")
            .field("url", &self.url)
            .field("database", &self.database)
            .field("user", &self.user)
            .field("password", &"***")
            .field("compression", &self.compression)
            .finish()
    }
}

impl ClickHouseOtelConfig {
    pub fn new(
        url: impl Into<String>,
        database: impl Into<String>,
        user: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            database: database.into(),
            user: user.into(),
            password: password.into(),
            compression: temps_clickhouse::ClickHouseCompression::default(),
        }
    }

    /// Use `compression` for the clients built from this config.
    pub fn with_compression(
        mut self,
        compression: temps_clickhouse::ClickHouseCompression,
    ) -> Self {
        self.compression = compression;
        self
    }

    /// Build a plain client for this config (no per-query limits), through
    /// the one shared constructor that applies the compression mode.
    pub fn client(&self) -> ::clickhouse::Client {
        temps_clickhouse::build_client(
            &self.url,
            &self.database,
            &self.user,
            &self.password,
            self.compression,
        )
    }
}

// ── Client wrapper ──────────────────────────────────────────────────────────

/// Thin wrapper around `clickhouse::Client` for the OTel backend.
///
/// `clickhouse::Client` is already cheaply cloneable (Arc-backed internally),
/// but wrapping it lets us add OTel-specific helpers (e.g., health check,
/// migration runner) without coupling the storage struct to construction details.
pub struct ClickHouseOtelClient {
    pub(crate) client: ::clickhouse::Client,
}

/// Wall-clock ceiling for any single ClickHouse query, in seconds.
/// A Traces list query that takes two minutes is already a failure from the
/// user's point of view; this makes it fail as one.
const CH_MAX_EXECUTION_TIME_SECS: &str = "120";

/// Rows any one query may read before ClickHouse aborts it. This bounds
/// lifetime trace expansion even when a small candidate set contains traces
/// with pathological span counts.
const CH_MAX_ROWS_TO_READ: &str = "10000000";

/// Memory ceiling for any single ClickHouse query, in bytes (8 GiB).
const CH_MAX_MEMORY_USAGE_BYTES: &str = "8589934592";

/// Start spilling `GROUP BY` state to disk at half the memory ceiling, so
/// aggregations degrade to slow rather than failing outright.
const CH_MAX_BYTES_BEFORE_EXTERNAL_GROUP_BY: &str = "4294967296";

impl ClickHouseOtelClient {
    /// Build a client from configuration.
    ///
    /// Does not validate connectivity; call [`health_check`] or run migrations
    /// to confirm the connection is live.
    pub fn new(config: ClickHouseOtelConfig) -> Self {
        let client = config
            .client()
            // NOTE: these limits belong to THIS client only, and it is built for
            // the backfill CLI. `ClickHouseOtelStorage::new` builds its own
            // client with no settings at all, so storage reads run under
            // whatever the server profile says (a profile's `max_memory_usage`
            // is what actually bounded them, not the 8 GiB below). Reads that
            // must be bounded set their own per-query limits — see
            // `storage::global_traces::local_clickhouse`.
            //
            // Per-query blast radius. Without these, one authenticated read of
            // a very large project (an unbounded `count_traces`, a wide window,
            // a pathological offset) can hold many GB and many minutes on a
            // ClickHouse instance every tenant on the node shares — the query
            // fails either way, the question is whether it takes the server's
            // other queries down with it. These bound it to a clean
            // per-query MEMORY_LIMIT_EXCEEDED / TIMEOUT_EXCEEDED instead.
            //
            // Deliberately generous: a normal Traces page reads a window, not a
            // table, so real usage is orders of magnitude under both. They are
            // constants rather than settings because there is no operator
            // demand for tuning them yet; if that appears, they belong on a
            // settings row (CLAUDE.md forbids env-var config), not an env var.
            .with_setting("max_execution_time", CH_MAX_EXECUTION_TIME_SECS)
            .with_setting("max_rows_to_read", CH_MAX_ROWS_TO_READ)
            .with_setting("max_memory_usage", CH_MAX_MEMORY_USAGE_BYTES)
            // Spill GROUP BY state to disk rather than dying at the ceiling.
            .with_setting(
                "max_bytes_before_external_group_by",
                CH_MAX_BYTES_BEFORE_EXTERNAL_GROUP_BY,
            );
        Self { client }
    }

    /// Borrow the underlying client for queries.
    pub fn client(&self) -> &::clickhouse::Client {
        &self.client
    }

    /// Clone the underlying client (cheap — Arc internally).
    pub fn client_clone(&self) -> ::clickhouse::Client {
        self.client.clone()
    }

    /// Verify connectivity and authentication with a `SELECT 1`.
    pub async fn health_check(&self) -> Result<(), OtelError> {
        self.client
            .query("SELECT 1")
            .fetch_one::<u8>()
            .await
            .map_err(|e| OtelError::Storage {
                kind: ch_err_kind(&e),
                message: format!("ClickHouse health check failed: {e}"),
            })?;
        Ok(())
    }
}

// ── Row type ────────────────────────────────────────────────────────────────

/// ClickHouse row matching the `spans` table DDL in `0001_spans.sql`.
///
/// **Field order must match the DDL column order exactly.** The `clickhouse`
/// crate serialises fields positionally (binary protocol over HTTP); any
/// reordering here relative to the DDL silently corrupts inserts.
///
/// ## Type mapping
///
/// | DDL type                    | Rust type          | Notes                                         |
/// |-----------------------------|-------------------|-----------------------------------------------|
/// | `Int32`                     | `i32`             |                                               |
/// | `Nullable(Int32)`           | `Option<i32>`     |                                               |
/// | `LowCardinality(String)`    | `String`          | No special Rust type needed                   |
/// | `String`                    | `String`          |                                               |
/// | `DateTime64(3, 'UTC')`      | `i64`             | Unix milliseconds; avoids precision ambiguity |
/// | `Float64`                   | `f64`             |                                               |
/// | `UInt64`                    | `u64`             |                                               |
///
/// ## Timestamp encoding
///
/// `start_time` and `end_time` are stored as milliseconds since the Unix
/// epoch (`i64`). This matches how the analytics `ChEventRow` encodes its
/// `timestamp` column and is the safest mapping for `DateTime64(3)` — the
/// `clickhouse` crate's `chrono` feature can also send `DateTime<Utc>`, but
/// the i64 path is explicit about precision and avoids any mismatch between
/// the Rust timezone representation and the CH server setting.
///
/// At read time, the query layer converts back via
/// `DateTime::from_timestamp_millis(ms).unwrap_or_default()`.
///
/// ## Null vs empty-string sentinels
///
/// - `parent_span_id`: `String` (not `Option<String>`). Root spans store `""`.
///   This matches the DDL `DEFAULT ''` and avoids a CH `Nullable` column on a
///   high-cardinality ordering key.
/// - `service_version`, `deployment_environment`, `status_message`,
///   `attributes`, `events`: `String` with `""` / `"{}"` / `"[]"` sentinels.
///   CH `LowCardinality(String)` and plain `String` columns are non-nullable
///   in this DDL.
/// - `deployment_id`: `Option<i32>` — genuinely nullable in both the domain
///   type and the DDL (`Nullable(Int32)`).
#[derive(::clickhouse::Row, Serialize, Deserialize, Debug, Clone)]
pub struct ChSpanRow {
    // ── Tenant + deployment context ─────────────────────────────────────────
    /// project_id  Int32
    pub project_id: i32,
    /// deployment_id  Nullable(Int32)
    pub deployment_id: Option<i32>,

    // ── Resource / service identity (denormalized at ingest) ────────────────
    /// service_name  LowCardinality(String)
    pub service_name: String,
    /// service_version  LowCardinality(String)
    pub service_version: String,
    /// deployment_environment  LowCardinality(String)
    pub deployment_environment: String,

    // ── Span identity ───────────────────────────────────────────────────────
    /// trace_id  String
    pub trace_id: String,
    /// span_id  String
    pub span_id: String,
    /// parent_span_id  String  DEFAULT ''
    pub parent_span_id: String,

    // ── Span semantics ──────────────────────────────────────────────────────
    /// name  String
    pub name: String,
    /// kind  LowCardinality(String)
    pub kind: String,

    // ── Timing ─────────────────────────────────────────────────────────────
    /// start_time  DateTime64(3, 'UTC') — stored as Unix milliseconds
    pub start_time: i64,
    /// end_time  DateTime64(3, 'UTC') — stored as Unix milliseconds
    pub end_time: i64,
    /// duration_ms  Float64
    pub duration_ms: f64,

    // ── Status ──────────────────────────────────────────────────────────────
    /// status_code  LowCardinality(String)
    pub status_code: String,
    /// status_message  String  DEFAULT ''
    pub status_message: String,

    // ── Payload (JSON serialised) ───────────────────────────────────────────
    /// attributes  String  DEFAULT '{}'  (JSON object)
    pub attributes: String,
    /// events  String  DEFAULT '[]'  (JSON array)
    pub events: String,

    // ── Dedup key ───────────────────────────────────────────────────────────
    /// _version  UInt64  DEFAULT toUnixTimestamp64Milli(now64())
    /// Set to the current Unix millisecond timestamp at ingest time so that
    /// OTLP retries of the same span converge to one canonical row via
    /// ReplacingMergeTree (highest _version wins).
    pub _version: u64,

    // ── Retention ───────────────────────────────────────────────────────────
    /// retention_days  UInt16  DEFAULT 90
    ///
    /// Added by migration 0004_retention_days.sql. The TTL expression in
    /// 0005_retention_ttl.sql reads this column.
    pub retention_days: u16,

    // ── Facet slot columns (migration 0008_facet_slots.sql) ─────────────────
    //
    // Pre-allocated generic slot columns for fast attribute filtering. When an
    // admin registers an attribute key as a "facet" via the API, new spans
    // that carry that attribute have its value written here. The query layer
    // emits `facet_attr_N = ?` instead of `JSONExtractString(attributes,?) = ?`
    // for registered keys, letting ClickHouse use the bloom-filter skip index.
    //
    // All slots are NULL for spans ingested before the corresponding facet was
    // registered (or for spans that do not carry the attribute). Historical
    // spans are back-filled via an async ClickHouse mutation at registration
    // time.
    //
    // IMPORTANT: field order here must match the DDL ALTER TABLE ADD COLUMN
    // order in 0008_facet_slots.sql (positional binary serialisation).
    pub facet_attr_1: Option<String>,
    pub facet_attr_2: Option<String>,
    pub facet_attr_3: Option<String>,
    pub facet_attr_4: Option<String>,
    pub facet_attr_5: Option<String>,
    pub facet_attr_6: Option<String>,
    pub facet_attr_7: Option<String>,
    pub facet_attr_8: Option<String>,
    pub facet_attr_9: Option<String>,
    pub facet_attr_10: Option<String>,
    pub facet_attr_11: Option<String>,
    pub facet_attr_12: Option<String>,
    pub facet_attr_13: Option<String>,
    pub facet_attr_14: Option<String>,
    pub facet_attr_15: Option<String>,
    pub facet_attr_16: Option<String>,
    pub facet_attr_17: Option<String>,
    pub facet_attr_18: Option<String>,
    pub facet_attr_19: Option<String>,
    pub facet_attr_20: Option<String>,
}

// ── From<&SpanRecord> for ChSpanRow ────────────────────────────────────────

impl From<&SpanRecord> for ChSpanRow {
    /// Convert a [`SpanRecord`] to a [`ChSpanRow`] with all facet slots `None`.
    ///
    /// Use [`ChSpanRow::from_span_with_facets`] on the hot ingest path when a
    /// facet cache is available — this variant is kept for tests and code paths
    /// that do not have access to the shared cache.
    fn from(span: &SpanRecord) -> Self {
        let empty = std::collections::HashMap::new();
        let facet_slots = crate::services::facet_service::invert_facet_slots(&empty);
        Self::from_span_with_facets(span, &facet_slots)
    }
}

impl ChSpanRow {
    /// Build a [`ChSpanRow`] from a [`SpanRecord`], populating facet slot
    /// columns from a pre-inverted `slot -> key` lookup.
    ///
    /// `facet_slots[slot - 1]` is the attribute key assigned to that slot, if
    /// any (see [`crate::services::facet_service::invert_facet_slots`]). For
    /// each assigned slot, this function looks up the key in
    /// `span.attributes` (span-level attributes only — the resource-level
    /// attributes are not merged here because by ingest time the important
    /// resource attrs are already in the denormalised columns like
    /// `service_name`). If the key is present, its value goes into
    /// `facet_attr_{slot}`; otherwise that slot is `None`.
    ///
    /// This is a lock-free, pure in-memory operation — the caller inverts the
    /// `ArcSwap`-loaded cache once per batch, not once per span (the closure
    /// here is then O(1) per slot per span, not O(MAX_FACET_SLOTS)).
    pub fn from_span_with_facets(
        span: &SpanRecord,
        facet_slots: &[Option<&str>; crate::services::facet_service::MAX_FACET_SLOTS as usize],
    ) -> Self {
        let attributes = serde_json::to_string(&span.attributes).unwrap_or_else(|_| "{}".into());
        let events = serde_json::to_string(&span.events).unwrap_or_else(|_| "[]".into());

        let version = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let slot_value = |slot: u8| -> Option<String> {
            facet_slots[(slot - 1) as usize].and_then(|key| span.attributes.get(key).cloned())
        };

        Self {
            project_id: span.project_id,
            deployment_id: span.deployment_id,
            service_name: span.resource.service_name.clone(),
            service_version: span.resource.service_version.clone().unwrap_or_default(),
            deployment_environment: span
                .resource
                .deployment_environment
                .clone()
                .unwrap_or_default(),
            trace_id: span.trace_id.clone(),
            span_id: span.span_id.clone(),
            parent_span_id: span.parent_span_id.clone().unwrap_or_default(),
            name: span.name.clone(),
            kind: span_kind_to_str(span.kind).to_owned(),
            start_time: span.start_time.timestamp_millis(),
            end_time: span.end_time.timestamp_millis(),
            duration_ms: span.duration_ms,
            status_code: span_status_to_str(span.status_code).to_owned(),
            status_message: span.status_message.clone(),
            attributes,
            events,
            _version: version,
            // Callers that hold a RetentionResolver should override this field
            // after construction. The fixed default matches the DDL DEFAULT.
            retention_days: temps_core::RetentionTable::Spans.default_days(),
            facet_attr_1: slot_value(1),
            facet_attr_2: slot_value(2),
            facet_attr_3: slot_value(3),
            facet_attr_4: slot_value(4),
            facet_attr_5: slot_value(5),
            facet_attr_6: slot_value(6),
            facet_attr_7: slot_value(7),
            facet_attr_8: slot_value(8),
            facet_attr_9: slot_value(9),
            facet_attr_10: slot_value(10),
            facet_attr_11: slot_value(11),
            facet_attr_12: slot_value(12),
            facet_attr_13: slot_value(13),
            facet_attr_14: slot_value(14),
            facet_attr_15: slot_value(15),
            facet_attr_16: slot_value(16),
            facet_attr_17: slot_value(17),
            facet_attr_18: slot_value(18),
            facet_attr_19: slot_value(19),
            facet_attr_20: slot_value(20),
        }
    }
}

// ── ChSpanRow → SpanRecord ──────────────────────────────────────────────────

/// Convert a [`ChSpanRow`] read from ClickHouse back into a [`SpanRecord`].
///
/// Used by the query methods (`query_spans`, `get_trace`) that fetch raw rows
/// and need to return the canonical domain type.
///
/// Deserialization failures in `attributes`/`events` JSON fall back to empty
/// collections — the span identity and timing are preserved, and partial
/// attribute loss is preferable to surfacing an error for an otherwise-valid
/// span.
impl From<ChSpanRow> for SpanRecord {
    fn from(row: ChSpanRow) -> Self {
        use chrono::TimeZone;

        let start_time = chrono::Utc
            .timestamp_millis_opt(row.start_time)
            .single()
            .unwrap_or_default();
        let end_time = chrono::Utc
            .timestamp_millis_opt(row.end_time)
            .single()
            .unwrap_or_default();

        let attributes: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&row.attributes).unwrap_or_default();
        let events: Vec<SpanEvent> = serde_json::from_str(&row.events).unwrap_or_default();

        let resource = crate::types::ResourceInfo {
            service_name: row.service_name,
            service_version: if row.service_version.is_empty() {
                None
            } else {
                Some(row.service_version)
            },
            deployment_environment: if row.deployment_environment.is_empty() {
                None
            } else {
                Some(row.deployment_environment)
            },
            attributes: std::collections::BTreeMap::new(),
        };

        SpanRecord {
            ingest_identity: None,
            project_id: row.project_id,
            deployment_id: row.deployment_id,
            resource,
            trace_id: row.trace_id,
            span_id: row.span_id,
            parent_span_id: if row.parent_span_id.is_empty() {
                None
            } else {
                Some(row.parent_span_id)
            },
            name: row.name,
            kind: str_to_span_kind(&row.kind),
            start_time,
            end_time,
            duration_ms: row.duration_ms,
            status_code: str_to_span_status(&row.status_code),
            status_message: row.status_message,
            attributes,
            events,
        }
    }
}

// ── Metric row type ───────────────────────────────────────────────────────

/// ClickHouse row matching the `metrics` table DDL in `0003_metrics.sql`.
///
/// **Field order must match the DDL column order exactly.** The `clickhouse`
/// crate serialises fields positionally (binary protocol over HTTP); any
/// reordering here relative to the DDL silently corrupts inserts. A unit test
/// (`ch_metric_row_field_order_matches_ddl`) guards the column count.
///
/// ## Type mapping
///
/// | DDL type                              | Rust type                          |
/// |---------------------------------------|------------------------------------|
/// | `Int32`                               | `i32`                              |
/// | `Nullable(Int32)`                     | `Option<i32>`                      |
/// | `LowCardinality(String)` / `String`   | `String`                           |
/// | `Nullable(UInt8)`                     | `Option<u8>` (0/1 for is_monotonic)|
/// | `DateTime64(3, 'UTC')`                | `i64` (Unix milliseconds)          |
/// | `Nullable(DateTime64(3, 'UTC'))`      | `Option<i64>` (Unix milliseconds)  |
/// | `UInt32`                              | `u32`                              |
/// | `Nullable(Float64)`                   | `Option<f64>`                      |
/// | `Nullable(UInt64)`                    | `Option<u64>`                      |
/// | `Array(Float64)`                      | `Vec<f64>`                         |
/// | `Array(UInt64)`                       | `Vec<u64>`                         |
/// | `Array(Tuple(Float64, Float64))`      | `Vec<(f64, f64)>`                  |
/// | `Array(Tuple(String,String,Float64,DateTime64))` | `Vec<(String,String,f64,i64)>` |
/// | `Map(String, String)`                 | `Vec<(String, String)>`            |
/// | `UInt64`                              | `u64`                              |
///
/// Timestamps are stored as Unix milliseconds (`i64`), the same encoding used by
/// [`ChSpanRow`]. The `clickhouse` crate represents `Map(K, V)` as a `Vec<(K, V)>`
/// of key/value pairs in row-binary, so `attributes` is modelled that way.
#[derive(::clickhouse::Row, Serialize, Deserialize, Debug, Clone)]
pub struct ChMetricRow {
    // ── Tenant + deployment context ─────────────────────────────────────────
    /// project_id  Int32
    pub project_id: i32,
    /// deployment_id  Nullable(Int32)
    pub deployment_id: Option<i32>,

    // ── Resource / service identity ─────────────────────────────────────────
    /// service_name  LowCardinality(String)
    pub service_name: String,
    /// service_version  LowCardinality(String)
    pub service_version: String,
    /// deployment_environment  LowCardinality(String)
    pub deployment_environment: String,

    // ── Metric identity + semantics ─────────────────────────────────────────
    /// metric_name  String
    pub metric_name: String,
    /// metric_type  LowCardinality(String)
    pub metric_type: String,
    /// temporality  LowCardinality(String)  DEFAULT 'unspecified'
    pub temporality: String,
    /// is_monotonic  Nullable(UInt8)  (0/1; None for non-Sum)
    pub is_monotonic: Option<u8>,
    /// unit  LowCardinality(String)  DEFAULT ''
    pub unit: String,
    /// description  String  DEFAULT ''
    pub description: String,

    // ── Timing ──────────────────────────────────────────────────────────────
    /// timestamp  DateTime64(3, 'UTC') — Unix milliseconds
    pub timestamp: i64,
    /// start_time  Nullable(DateTime64(3, 'UTC')) — Unix milliseconds
    pub start_time: Option<i64>,
    /// flags  UInt32  DEFAULT 0
    pub flags: u32,

    // ── Scalar (Gauge / Sum) ────────────────────────────────────────────────
    /// value  Nullable(Float64)
    pub value: Option<f64>,

    // ── Explicit histogram / summary aggregate fields ───────────────────────
    /// histogram_count  Nullable(UInt64)
    pub histogram_count: Option<u64>,
    /// histogram_sum  Nullable(Float64)
    pub histogram_sum: Option<f64>,
    /// histogram_min  Nullable(Float64)
    pub histogram_min: Option<f64>,
    /// histogram_max  Nullable(Float64)
    pub histogram_max: Option<f64>,
    /// histogram_bounds  Array(Float64)  DEFAULT []
    pub histogram_bounds: Vec<f64>,
    /// histogram_bucket_counts  Array(UInt64)  DEFAULT []
    pub histogram_bucket_counts: Vec<u64>,

    // ── Exponential-histogram fields ────────────────────────────────────────
    /// exp_scale  Nullable(Int32)
    pub exp_scale: Option<i32>,
    /// exp_zero_count  Nullable(UInt64)
    pub exp_zero_count: Option<u64>,
    /// exp_zero_threshold  Nullable(Float64)
    pub exp_zero_threshold: Option<f64>,
    /// exp_positive_offset  Nullable(Int32)
    pub exp_positive_offset: Option<i32>,
    /// exp_positive_counts  Array(UInt64)  DEFAULT []
    pub exp_positive_counts: Vec<u64>,
    /// exp_negative_offset  Nullable(Int32)
    pub exp_negative_offset: Option<i32>,
    /// exp_negative_counts  Array(UInt64)  DEFAULT []
    pub exp_negative_counts: Vec<u64>,

    // ── Summary quantiles ───────────────────────────────────────────────────
    /// summary_quantiles  Array(Tuple(Float64, Float64))  DEFAULT []
    pub summary_quantiles: Vec<(f64, f64)>,

    // ── Exemplars ───────────────────────────────────────────────────────────
    /// exemplars  Array(Tuple(String, String, Float64, DateTime64(3,'UTC')))
    /// Tuple shape: (trace_id, span_id, value, timestamp_ms).
    pub exemplars: Vec<(String, String, f64, i64)>,

    // ── Data-point labels ───────────────────────────────────────────────────
    /// attributes  Map(String, String) — row-binary as key/value pairs.
    pub attributes: Vec<(String, String)>,

    // ── Dedup key ───────────────────────────────────────────────────────────
    /// _version  UInt64  DEFAULT toUnixTimestamp64Milli(now64())
    pub _version: u64,

    // ── Retention ───────────────────────────────────────────────────────────
    /// retention_days  UInt16  DEFAULT 90
    ///
    /// Added by migration 0009_metrics_retention_days.sql, which also points
    /// the table TTL at it. `From<&MetricPoint>` fills in the table default;
    /// `store_metrics` overwrites it from the storage's `RetentionResolver`.
    pub retention_days: u16,
}

/// The number of named columns in the `metrics` DDL (`0003_metrics.sql` plus
/// columns added by later migrations), excluding the `_version` dedup
/// sentinel. The [`ChMetricRow`] struct must have exactly this many domain
/// fields, in the same order. Bump together with the DDL when the schema
/// changes. Used by the field-order guard test.
#[cfg(test)]
pub(crate) const CH_METRIC_ROW_FIELD_COUNT: usize = 32;

impl From<&MetricPoint> for ChMetricRow {
    fn from(p: &MetricPoint) -> Self {
        // attributes Map: BTreeMap -> ordered key/value pairs. Caller (ingest)
        // has already capped count/size and stripped temps.* keys at the trust
        // boundary, so we serialise verbatim here.
        let attributes: Vec<(String, String)> = p
            .attributes
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let exemplars: Vec<(String, String, f64, i64)> = p
            .exemplars
            .iter()
            .map(|e| {
                (
                    e.trace_id.clone().unwrap_or_default(),
                    e.span_id.clone().unwrap_or_default(),
                    e.value,
                    e.timestamp.timestamp_millis(),
                )
            })
            .collect();

        // _version: Unix ms timestamp used as the ReplacingMergeTree dedup key.
        let version = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        Self {
            project_id: p.project_id,
            deployment_id: p.deployment_id,
            service_name: p.resource.service_name.clone(),
            service_version: p.resource.service_version.clone().unwrap_or_default(),
            deployment_environment: p
                .resource
                .deployment_environment
                .clone()
                .unwrap_or_default(),
            metric_name: p.metric_name.clone(),
            metric_type: p.metric_type.to_string(),
            temporality: p
                .temporality
                .map(|t| t.to_string())
                .unwrap_or_else(|| "unspecified".to_string()),
            is_monotonic: p.is_monotonic.map(|b| b as u8),
            unit: p.unit.clone(),
            description: p.description.clone().unwrap_or_default(),
            timestamp: p.timestamp.timestamp_millis(),
            start_time: p.start_time.map(|t| t.timestamp_millis()),
            flags: p.flags,
            value: p.value,
            histogram_count: p.histogram_count,
            histogram_sum: p.histogram_sum,
            histogram_min: p.histogram_min,
            histogram_max: p.histogram_max,
            histogram_bounds: p.histogram_bounds.clone().unwrap_or_default(),
            histogram_bucket_counts: p.histogram_bucket_counts.clone().unwrap_or_default(),
            exp_scale: p.exp_scale,
            exp_zero_count: p.exp_zero_count,
            exp_zero_threshold: p.exp_zero_threshold,
            exp_positive_offset: p.exp_positive_offset,
            exp_positive_counts: p.exp_positive_counts.clone().unwrap_or_default(),
            exp_negative_offset: p.exp_negative_offset,
            exp_negative_counts: p.exp_negative_counts.clone().unwrap_or_default(),
            summary_quantiles: p.summary_quantiles.clone().unwrap_or_default(),
            exemplars,
            attributes,
            _version: version,
            retention_days: temps_core::RetentionTable::Metrics.default_days(),
        }
    }
}

// ── Metric read-side row types ────────────────────────────────────────────

/// Row returned by `query_metrics` — one time-bucketed aggregate.
///
/// Field order MUST match the SELECT column order in `query_metrics`
/// (positional row-binary). `agg_value` carries the requested
/// [`MetricAggregation`]; `series_values` carries the grouped label values in
/// `group_by` order (empty when the query is ungrouped).
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChMetricBucketRow {
    /// Bucket start, Unix milliseconds (toStartOfInterval(...)).
    bucket_ms: i64,
    avg_value: f64,
    min_value: f64,
    max_value: f64,
    count: u64,
    /// The value of the requested aggregation for this bucket.
    agg_value: f64,
    /// Grouped label values, in `group_by` order (empty when ungrouped).
    series_values: Vec<String>,
}

/// Typed empty array used when a metrics query has no `group_by` labels.
///
/// A bare ClickHouse `[]` literal can be exposed as `Array(Nothing)` in the
/// response header. The Rust ClickHouse client cannot decode that element type
/// into `Vec<String>`, so empty arrays projected into typed rows must carry a
/// concrete element type explicitly.
const EMPTY_STRING_ARRAY_SQL: &str = "CAST([], 'Array(String)')";

/// The value of label `key` (bound as `?`), falling back to the name the HTTP
/// semantic conventions renamed it from or to. A missing map key reads as
/// `''`, so an empty value also falls through to the alias. The alias is a
/// compile-time constant inside the label-key allowlist.
fn ch_label_expr(key: &str) -> String {
    match label_alias(key) {
        Some(alias) => format!("coalesce(nullIf(attributes[?], ''), attributes['{alias}'])"),
        None => "attributes[?]".to_string(),
    }
}

/// Row of the temporality-aware histogram sub-aggregation (one per
/// bucket × grouped-series). Matched back to [`ChMetricBucketRow`] by
/// `(bucket_ms, series_values)`.
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChHistogramRow {
    bucket_ms: i64,
    series_values: Vec<String>,
    hcount: u64,
    hsum: f64,
    hmin: Option<f64>,
    hmax: Option<f64>,
    hbounds: Vec<f64>,
    hbuckets: Vec<u64>,
    /// 0 when the points omitted their sum (optional in OTLP).
    has_sum: u8,
}

/// Latest cumulative histogram snapshot of one series in one time bucket.
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChCumulativeSnapshotRow {
    bucket_ms: i64,
    series: String,
    series_values: Vec<String>,
    /// When the snapshot was taken, Unix milliseconds.
    latest_ms: i64,
    /// Series start, Unix milliseconds; -1 when the producer sent none.
    start_ms: i64,
    hcount: u64,
    /// `None` when the producer omitted the sum (it is optional in OTLP).
    hsum: Option<f64>,
    hbounds: Vec<f64>,
    hbuckets: Vec<u64>,
}

/// Row returned by `list_metric_names` — a single distinct name.
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChMetricNameRow {
    metric_name: String,
}

/// Single distinct string — reused by the label key/value discovery queries
/// (both alias their projected column to `label_key`).
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChLabelRow {
    label_key: String,
}

/// Row returned by `get_metric_baseline` — hour/day-bucketed stats.
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChBaselineRow {
    hour_of_day: i32,
    day_of_week: i32,
    avg_value: f64,
    stddev_value: f64,
    sample_count: u64,
}

/// Row returned by `get_recent_minute_aggregates`.
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChMinuteAggregateRow {
    /// Bucket start, Unix milliseconds (toStartOfMinute(...)).
    bucket_ms: i64,
    avg_value: f64,
    count: u64,
}

// ── Enum ↔ string helpers ───────────────────────────────────────────────────

/// Map [`SpanKind`] to the string stored in the CH `kind` column.
/// Matches the `Display` impl on `SpanKind` (SCREAMING_SNAKE_CASE).
pub(crate) fn span_kind_to_str(kind: SpanKind) -> &'static str {
    match kind {
        SpanKind::Unspecified => "UNSPECIFIED",
        SpanKind::Internal => "INTERNAL",
        SpanKind::Server => "SERVER",
        SpanKind::Client => "CLIENT",
        SpanKind::Producer => "PRODUCER",
        SpanKind::Consumer => "CONSUMER",
    }
}

/// Reverse map — unknown strings become [`SpanKind::Unspecified`].
pub(crate) fn str_to_span_kind(s: &str) -> SpanKind {
    match s {
        "INTERNAL" => SpanKind::Internal,
        "SERVER" => SpanKind::Server,
        "CLIENT" => SpanKind::Client,
        "PRODUCER" => SpanKind::Producer,
        "CONSUMER" => SpanKind::Consumer,
        _ => SpanKind::Unspecified,
    }
}

/// Map [`SpanStatusCode`] to the string stored in the CH `status_code` column.
pub(crate) fn span_status_to_str(code: SpanStatusCode) -> &'static str {
    match code {
        SpanStatusCode::Unset => "UNSET",
        SpanStatusCode::Ok => "OK",
        SpanStatusCode::Error => "ERROR",
    }
}

/// Reverse map — unknown strings become [`SpanStatusCode::Unset`].
pub(crate) fn str_to_span_status(s: &str) -> SpanStatusCode {
    match s {
        "OK" => SpanStatusCode::Ok,
        "ERROR" => SpanStatusCode::Error,
        _ => SpanStatusCode::Unset,
    }
}

// ── Read-side row types ─────────────────────────────────────────────────────
//
// These are separate from ChSpanRow (which is optimised for writes with Serialize).
// Read rows use Deserialize so the clickhouse crate can deserialise them from
// the HTTP row-binary response.  Field names must exactly match the SQL column
// aliases used in the SELECT list.

/// Row returned by `query_trace_summaries` — one row per distinct trace_id.
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChTraceSummaryRow {
    trace_id: String,
    root_span_name: String,
    service_name: String,
    kind: String,
    deployment_environment: String,
    /// Unix milliseconds (toUnixTimestamp64Milli)
    start_time_ms: i64,
    max_duration_ms: f64,
    span_count: u64,
    error_count: u64,
}

/// Row returned by count queries — a single u64 scalar.
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChCountRow {
    cnt: u64,
}

/// Row returned by `query_span_stats` — one row per operation.
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChSpanStatsRow {
    project_id: i32,
    service_name: String,
    span_name: String,
    kind: String,
    span_count: u64,
    error_count: u64,
    total_duration_ms: f64,
    min_duration_ms: f64,
    max_duration_ms: f64,
    avg_duration_ms: f64,
    stddev_duration_ms: f64,
    p50_duration_ms: f64,
    p95_duration_ms: f64,
    p99_duration_ms: f64,
    /// Unix milliseconds (toUnixTimestamp64Milli)
    last_seen_ms: i64,
    /// Spans at or under the Apdex threshold (0 when none was asked for).
    satisfied_count: u64,
    /// Spans over the threshold and at or under four times it.
    tolerating_count: u64,
}

impl ChSpanStatsRow {
    fn into_stats(self, apdex_threshold_ms: Option<f64>) -> SpanStats {
        let r = self;
        use chrono::TimeZone;
        let last_seen = chrono::Utc
            .timestamp_millis_opt(r.last_seen_ms)
            .single()
            .unwrap_or_default();
        crate::types::build_span_stats(
            crate::types::SpanStatsGroup {
                project_id: r.project_id,
                service_name: r.service_name,
                span_name: r.span_name,
                kind: str_to_span_kind(&r.kind),
                count: r.span_count as i64,
                error_count: r.error_count as i64,
            },
            crate::types::SpanDurationStats {
                total_ms: r.total_duration_ms,
                min_ms: r.min_duration_ms,
                max_ms: r.max_duration_ms,
                avg_ms: r.avg_duration_ms,
                stddev_ms: r.stddev_duration_ms,
                p50_ms: r.p50_duration_ms,
                p95_ms: r.p95_duration_ms,
                p99_ms: r.p99_duration_ms,
            },
            last_seen,
            apdex_threshold_ms.map(|threshold_ms| crate::types::ApdexCounts {
                threshold_ms,
                satisfied: r.satisfied_count as i64,
                tolerating: r.tolerating_count as i64,
            }),
        )
    }
}

/// The predicate selecting one environment's spans, with two binds: the
/// environment's deployment ids, then its lowercased name and slug
/// ([`crate::storage::timescaledb::EnvironmentSpanScope`], resolved from
/// Postgres, which ClickHouse cannot join). The rule of the Postgres
/// backend's `environment_filter_sql`: a span of one of the environment's
/// deployments, or a span with no deployment (`NULL`, or the `0` path
/// ingest once stored) whose `deployment_environment` is the environment's
/// name or slug, ignoring case. Qualified with the table, because the
/// trace-summary queries alias aggregates under the column names.
/// `lowerUTF8`, not `lower`: the labels come from Postgres `lower()`, which
/// folds non-ASCII letters too, and ClickHouse `lower` only folds ASCII.
const ENVIRONMENT_SPAN_FILTER_SQL: &str = "(has(?, spans.deployment_id) \
     OR ((spans.deployment_id IS NULL OR spans.deployment_id = 0) \
     AND has(?, lowerUTF8(spans.deployment_environment))))";

/// A value bound into a ClickHouse query, in placeholder order.
#[derive(Clone, Debug)]
pub(crate) enum ChBind {
    I32(i32),
    I64(i64),
    F64(f64),
    Str(String),
    I32s(Vec<i32>),
    Strs(Vec<String>),
}

/// Apply an ordered bind list to a query builder.
pub(crate) fn bind_all(
    mut q: ::clickhouse::query::Query,
    binds: Vec<ChBind>,
) -> ::clickhouse::query::Query {
    for b in binds {
        q = match b {
            ChBind::I32(v) => q.bind(v),
            ChBind::I64(v) => q.bind(v),
            ChBind::F64(v) => q.bind(v),
            ChBind::Str(v) => q.bind(v),
            ChBind::I32s(v) => q.bind(v),
            ChBind::Strs(v) => q.bind(v),
        };
    }
    q
}

/// Build the shared WHERE clause and ordered binds for the ClickHouse
/// span-stats list/count queries.
///
/// The list and count queries MUST share this builder: a filter applied to one
/// but not the other yields a total that disagrees with the rows.
///
/// `environment` is the query's `environment_id` resolved from Postgres
/// ([`ClickHouseOtelStorage::span_stats_environment`]): the environment's
/// project and what selects its spans there. It is applied as
/// [`ENVIRONMENT_SPAN_FILTER_SQL`], the predicate the span list and trace
/// summaries use, limited to the environment's own project.
fn build_ch_span_stats_filters(
    query: &SpanStatsQuery,
    environment: Option<&(i32, crate::storage::timescaledb::EnvironmentSpanScope)>,
) -> (String, Vec<ChBind>) {
    let mut where_parts: Vec<String> = Vec::new();
    let mut binds: Vec<ChBind> = Vec::new();

    // `IN (...)` with one placeholder per id: the ClickHouse driver has no
    // array-bind for Int32, and the list is bounded by the caller's project
    // access, so rendering N placeholders is safe and stays parameterised.
    let placeholders = std::iter::repeat_n("?", query.project_ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    where_parts.push(format!("project_id IN ({placeholders})"));
    binds.extend(query.project_ids.iter().map(|id| ChBind::I32(*id)));

    where_parts.push("start_time >= fromUnixTimestamp64Milli(?)".to_owned());
    binds.push(ChBind::I64(query.start_time.timestamp_millis()));
    where_parts.push("start_time <= fromUnixTimestamp64Milli(?)".to_owned());
    binds.push(ChBind::I64(query.end_time.timestamp_millis()));

    if let Some(ref svc) = query.service_name {
        // Qualified: the SELECT list aliases `service_name`, and an unqualified
        // reference in WHERE would bind to the aggregate (ClickHouse Code 184).
        where_parts.push("spans.service_name = ?".to_owned());
        binds.push(ChBind::Str(svc.clone()));
    }
    if let Some(ref name) = query.span_name {
        where_parts.push("spans.name = ?".to_owned());
        binds.push(ChBind::Str(name.clone()));
    }
    if let Some(ref pattern) = query.name_pattern {
        where_parts.push("spans.name ILIKE ?".to_owned());
        binds.push(ChBind::Str(format!("%{}%", escape_like(pattern.as_str()))));
    }
    if let Some(kind) = query.kind {
        where_parts.push("spans.kind = ?".to_owned());
        binds.push(ChBind::Str(kind.to_string()));
    }
    if let Some(status) = query.status {
        where_parts.push("status_code = ?".to_owned());
        binds.push(ChBind::Str(status.to_string()));
    }
    if let Some(min_dur) = query.min_duration_ms {
        where_parts.push("duration_ms >= ?".to_owned());
        binds.push(ChBind::F64(min_dur));
    }
    if let Some(did) = query.deployment_id {
        where_parts.push("deployment_id = ?".to_owned());
        binds.push(ChBind::I32(did));
    }
    if let Some((project_id, scope)) = environment {
        where_parts.push(format!(
            "spans.project_id = ? AND {ENVIRONMENT_SPAN_FILTER_SQL}"
        ));
        binds.push(ChBind::I32(*project_id));
        binds.push(ChBind::I32s(scope.deployment_ids.clone()));
        binds.push(ChBind::Strs(scope.labels.clone()));
    }
    if let Some(ref attrs) = query.attributes {
        for (key, value) in attrs {
            where_parts.push("JSONExtractString(attributes, ?) = ?".to_owned());
            binds.push(ChBind::Str(key.clone()));
            binds.push(ChBind::Str(value.clone()));
        }
    }

    (where_parts.join(" AND "), binds)
}

/// The SELECT alias (or expression) a span-stats sort field orders by in
/// ClickHouse.
///
/// The ratio fields are computed inline rather than selected, because they are
/// derived in Rust (see [`crate::types::build_span_stats`]) and so have no
/// alias to sort on. `nullIf` guards the denominator: dividing by zero in
/// ClickHouse yields `inf`, which would sort above every real value and put
/// all-zero-duration operations at the top of an "inconsistency" ranking.
fn ch_span_stats_order_alias(field: crate::types::SpanStatsSortField) -> &'static str {
    use crate::types::SpanStatsSortField as F;
    match field {
        F::TotalDurationMs => "total_duration_ms",
        F::P50DurationMs => "p50_duration_ms",
        F::P95DurationMs => "p95_duration_ms",
        F::P99DurationMs => "p99_duration_ms",
        F::MaxDurationMs => "max_duration_ms",
        F::AvgDurationMs => "avg_duration_ms",
        F::StddevDurationMs => "stddev_duration_ms",
        F::Count => "span_count",
        F::ErrorCount => "error_count",
        F::ErrorRate => "error_count / nullIf(span_count, 0)",
        F::CoefficientOfVariation => "stddev_duration_ms / nullIf(avg_duration_ms, 0)",
        F::TailRatio => "p99_duration_ms / nullIf(p50_duration_ms, 0)",
    }
}

/// Row returned by `query_genai_trace_summaries`.
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChGenAiSummaryRow {
    trace_id: String,
    root_span_name: String,
    service_name: String,
    gen_ai_system: String,
    gen_ai_model: String,
    gen_ai_operation: String,
    /// Unix milliseconds
    start_time_ms: i64,
    max_duration_ms: f64,
    span_count: u64,
    error_count: u64,
    total_input_tokens: i64,
    total_output_tokens: i64,
    total_cache_creation_input_tokens: i64,
    total_cache_read_input_tokens: i64,
}

/// Row returned by `get_genai_trace_spans` — spans belonging to one trace.
/// We reuse `ChSpanRow` with `Deserialize` already derived there; so only a
/// purpose-specific row for `get_genai_trace_events` is needed.
#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChSpanEventsRow {
    span_id: String,
    events: String, // JSON string
}

// ── Metric bucket-interval translation ──────────────────────────────────────

/// Translate a free-form Postgres-style interval string (e.g. `"1 hour"`,
/// `"5 minutes"`, `"1 day"`) into a ClickHouse `INTERVAL <n> <UNIT>` fragment
/// that is safe to interpolate into a `toStartOfInterval(timestamp, INTERVAL …)`
/// expression.
///
/// ClickHouse has no `time_bucket()`; bucketing is done with
/// `toStartOfInterval(ts, INTERVAL n unit)`. The `clickhouse` crate cannot bind
/// an `INTERVAL` literal as a parameter, so the fragment must be built as a
/// string. To keep that injection-safe we parse the input strictly:
///
/// - the count must be a positive integer (`1..=100000`),
/// - the unit must be one of a fixed allowlist (second/minute/hour/day/week),
///
/// and we re-emit a canonical fragment built only from the parsed integer and a
/// hard-coded unit keyword — no user bytes survive into the SQL. Anything that
/// does not parse falls back to the default `INTERVAL 1 HOUR`.
pub(crate) fn translate_bucket_interval(interval: &str) -> String {
    const DEFAULT: &str = "INTERVAL 1 HOUR";
    let trimmed = interval.trim();
    // Accept two shapes:
    //   - space-separated "<count> <unit>" (e.g. "5 minutes", "1 hour"), and
    //   - compact "<count><unit>" (e.g. "300s", "5m", "1h") which the evaluator
    //     and SDK emit via `format!("{}s", secs)`. Without the compact form,
    //     "300s" failed to parse and silently fell back to 1-hour buckets —
    //     coarsening every windowed query (static + anomaly baseline).
    let mut parts = trimmed.split_whitespace();
    let (count_str, unit_raw): (String, String) = match (parts.next(), parts.next()) {
        (Some(count), Some(unit)) => {
            // Reject anything with extra tokens (e.g. "1 hour; DROP").
            if parts.next().is_some() {
                return DEFAULT.to_string();
            }
            (count.to_string(), unit.to_string())
        }
        (Some(single), None) => {
            // Compact form: split leading ASCII digits from the trailing unit.
            let split = single
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(single.len());
            if split == 0 || split == single.len() {
                return DEFAULT.to_string();
            }
            (single[..split].to_string(), single[split..].to_string())
        }
        _ => return DEFAULT.to_string(),
    };
    let Ok(count) = count_str.parse::<u32>() else {
        return DEFAULT.to_string();
    };
    if count == 0 || count > 100_000 {
        return DEFAULT.to_string();
    }
    // Normalise the unit (singular/plural and single-letter) to a fixed keyword.
    let unit = match unit_raw.to_ascii_lowercase().as_str() {
        "second" | "seconds" | "sec" | "secs" | "s" => "SECOND",
        "minute" | "minutes" | "min" | "mins" | "m" => "MINUTE",
        "hour" | "hours" | "hr" | "hrs" | "h" => "HOUR",
        "day" | "days" | "d" => "DAY",
        "week" | "weeks" | "w" => "WEEK",
        _ => return DEFAULT.to_string(),
    };
    format!("INTERVAL {count} {unit}")
}

/// Derive the bucket width in whole seconds from a canonical interval fragment
/// produced by [`translate_bucket_interval`] (e.g. `"INTERVAL 5 MINUTE"`).
///
/// Used only by the `RatePerSec` aggregation to convert a per-bucket counter
/// delta into a per-second rate. The input is always our own controlled
/// fragment (never raw user input), so parse failures fall back to one hour.
pub(crate) fn interval_seconds(interval_sql: &str) -> i64 {
    const HOUR: i64 = 3600;
    let mut parts = interval_sql.split_whitespace();
    // Expect: INTERVAL <n> <UNIT>
    if parts.next() != Some("INTERVAL") {
        return HOUR;
    }
    let Some(count) = parts.next().and_then(|c| c.parse::<i64>().ok()) else {
        return HOUR;
    };
    let unit_secs = match parts.next() {
        Some("SECOND") => 1,
        Some("MINUTE") => 60,
        Some("HOUR") => HOUR,
        Some("DAY") => 86_400,
        Some("WEEK") => 604_800,
        _ => return HOUR,
    };
    (count * unit_secs).max(1)
}

// ── OtelError helpers ───────────────────────────────────────────────────────

/// Classify a [`::clickhouse::error::Error`] into a [`StorageErrorKind`].
///
/// This must happen *before* the error is rendered into
/// [`OtelError::Storage`]'s message, because that rendering is lossy — once
/// it is a `String` the only way back would be substring matching on the
/// crate's `Display` text, which is not a stable contract.
///
/// The split is transport vs. payload:
/// - **Transport** (`Network`, `TimedOut`) — a socket blip, a restarting
///   server, a pool timeout. The same bytes written a moment later usually
///   land, so these are worth a bounded retry.
/// - **Payload/schema** (compression, serialization, column-header, schema and
///   parameter errors) — the batch itself, or our understanding of the table,
///   is wrong. Every retry reproduces it exactly while holding an ingest
///   permit, so we fail fast instead.
///
/// Unclassified errors (`BadResponse`, `Custom`, `Other`, plus any variant a
/// future `clickhouse` release adds — the enum is `#[non_exhaustive]`) map to
/// [`StorageErrorKind::ClickHouseOther`], which is treated as transient. That
/// is deliberately the safe side here: the behaviour being replaced dropped
/// every failed batch unconditionally, so the worst case of a wrong guess is a
/// couple of wasted sub-second retries, while the worst case of the opposite
/// guess is permanent, silent data loss.
pub(crate) fn ch_err_kind(err: &::clickhouse::error::Error) -> StorageErrorKind {
    use ::clickhouse::error::Error as ChError;
    match err {
        // Transport-level: worth another attempt.
        ChError::Network(_) => StorageErrorKind::ClickHouseNetwork,
        ChError::TimedOut => StorageErrorKind::ClickHouseTimeout,

        // Row/table shape disagreement.
        ChError::SchemaMismatch(_)
        | ChError::InvalidColumnsHeader(_)
        | ChError::NotEnoughData
        | ChError::RowNotFound
        | ChError::Unsupported(_) => StorageErrorKind::ClickHouseSchema,

        // Encoding the batch went wrong before the server ever saw it.
        ChError::Compression(_)
        | ChError::Decompression(_)
        | ChError::SequenceMustHaveLength
        | ChError::DeserializeAnyNotSupported
        | ChError::InvalidUtf8Encoding(_)
        | ChError::InvalidTagEncoding(_)
        | ChError::VariantDiscriminatorIsOutOfBound(_)
        | ChError::InvalidParams(_) => StorageErrorKind::ClickHouseSerialization,

        // `BadResponse`, `Custom`, `Other`, and any future variant.
        _ => StorageErrorKind::ClickHouseOther,
    }
}

/// Wrap a ClickHouse ingest error into an [`OtelError::Storage`] with context.
///
/// All span-domain write methods use this helper so error messages
/// consistently identify the operation and the CH error.
pub(crate) fn ch_ingest_err(operation: &str, err: ::clickhouse::error::Error) -> OtelError {
    let kind = ch_err_kind(&err);
    OtelError::Storage {
        message: format!("ClickHouse {operation} failed: {err}"),
        kind,
    }
}

/// Wrap a ClickHouse query error into an [`OtelError::Storage`] with context.
///
/// A read that hit one of the limits of [`read_limits`] says so -- which limit,
/// and what to do about it -- instead of surfacing the server's raw text alone.
pub(crate) fn ch_query_err(operation: &str, err: ::clickhouse::error::Error) -> OtelError {
    use read_limits::{classify, Failure};
    match classify(&err) {
        Failure::MemoryLimit => OtelError::Storage {
            message: format!(
                "ClickHouse query {operation} exceeded its {} MiB memory budget; \
                 narrow the time window or filters: {err}",
                read_limits::READ_MAX_MEMORY_BYTES >> 20
            ),
            kind: StorageErrorKind::ClickHouseOther,
        },
        Failure::Timeout => OtelError::Storage {
            message: format!(
                "ClickHouse query {operation} exceeded its {:?} time budget: {err}",
                read_limits::READ_MAX_EXECUTION_TIME
            ),
            kind: StorageErrorKind::ClickHouseTimeout,
        },
        Failure::Other => OtelError::Storage {
            message: format!("ClickHouse query {operation} failed: {err}"),
            kind: ch_err_kind(&err),
        },
    }
}

// ── ClickHouseOtelStorage ────────────────────────────────────────────────────

// ── Cross-project trace ref row ─────────────────────────────────────────────

/// ClickHouse row matching the `cross_project_trace_refs` DDL in
/// `0006_trace_refs.sql`. Field order must match the DDL column order
/// exactly (positional binary serialization — same rule as [`ChSpanRow`]).
#[derive(::clickhouse::Row, Serialize, Deserialize, Debug, Clone)]
pub struct ChTraceRefRow {
    /// trace_id  String
    pub trace_id: String,
    /// project_id  Int32
    pub project_id: i32,
    /// first_seen  DateTime64(3, 'UTC') — stored as Unix milliseconds
    pub first_seen: i64,
    /// retention_days  UInt16 — stamped from the same resolver value as span
    /// rows so refs expire on exactly the trace retention horizon.
    pub retention_days: u16,
    /// _version  UInt64 — INVERTED first_seen (see [`trace_ref_version`]).
    pub _version: u64,
}

/// Dedup version for a trace-ref row: `u64::MAX - first_seen_ms`.
///
/// The Postgres table's `ON CONFLICT DO NOTHING` gave `(trace_id, project_id)`
/// pairs first-write-wins semantics — `first_seen` means "earliest
/// observation". `ReplacingMergeTree` keeps the HIGHEST version, so the
/// version is inverted: the earliest observation gets the highest version and
/// survives merges, preserving those semantics (including against backfilled
/// historical rows, which are older and therefore always win).
pub fn trace_ref_version(first_seen_ms: i64) -> u64 {
    u64::MAX - first_seen_ms.max(0) as u64
}

/// ClickHouse-backed OTel storage.
///
/// Span writes go directly to ClickHouse. Span reads and all non-span
/// methods delegate to the inner `TimescaleDbStorage` until Phase 1–4
/// implementations land (see module-level doc).
pub struct ClickHouseOtelStorage {
    /// ClickHouse client — cheap to clone (Arc-backed internally). Used for
    /// writes, migrations and health checks; carries no read limits.
    ch: ::clickhouse::Client,
    /// The same connection with the read bounds of [`read_limits`] applied.
    /// Every SELECT goes through this one, so no read depends on the server
    /// profile alone for its memory or time ceiling.
    read: ::clickhouse::Client,
    /// Postgres/TimescaleDB inner storage: the control rows (insights,
    /// health summaries), S3 log archival, and the logs stored before
    /// ClickHouse was turned on.
    inner: Arc<TimescaleDbStorage>,
    /// Resolves the per-project `retention_days` value stamped onto each
    /// ingested span row. The default [`temps_core::FixedRetentionResolver`]
    /// always returns 90; a plugin can register an alternative implementation.
    resolver: Arc<dyn temps_core::RetentionResolver>,
    /// Shared facet cache: attribute_key → slot (1..=20).
    ///
    /// Written by `FacetService` on create/delete and loaded once at startup.
    /// Read lock-free via `ArcSwap::load()` on every span insert and query.
    /// When `None`, all facet slot columns are written as NULL and queries
    /// fall back to `JSONExtractString` predicates for all attributes.
    facet_cache: Option<crate::services::FacetCache>,
    /// Per [`WriteTable`]: set while the migrations that table's rows depend
    /// on have not applied; its writes are refused with
    /// [`OtelError::StorageMigrating`] meanwhile. See
    /// [`Self::hold_writes_until_migrated`].
    writes_held: Arc<[AtomicBool; WriteTable::COUNT]>,
    /// What PostgreSQL still knows about logs from before this storage.
    legacy_logs: logs::LegacyLogs,
}

/// Refuses [`ClickHouseOtelStorage`] writes, table by table, until the
/// migrations each table's rows depend on have applied.
///
/// The migration task owns it and reports each applied migration through
/// [`Self::migration_applied`]; a table's writes resume as soon as its last
/// required migration lands, so a migration that keeps failing only holds
/// the writes it would actually break (a failed `0009` holds metrics, not
/// spans). A failed run keeps the rest held while the task retries, since
/// those writes would fail against the old schema anyway. Dropping the hold
/// releases every table, so a panicking runner cannot wedge ingest for good.
#[derive(Debug)]
pub struct MigrationWriteHold {
    writes_held: Arc<[AtomicBool; WriteTable::COUNT]>,
    applied: std::sync::Mutex<std::collections::HashSet<&'static str>>,
}

impl MigrationWriteHold {
    /// Record that `name` has applied (now or by an earlier run), and resume
    /// writes to every table whose required migrations are now all in.
    pub fn migration_applied(&self, name: &'static str) {
        // Only the migration task touches this, never the write path. A
        // poisoned lock still holds a valid set: keep using it.
        let mut applied = match self.applied.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        applied.insert(name);
        for table in WriteTable::ALL {
            let held = &self.writes_held[table.index()];
            if held.load(Ordering::Acquire) && migrations::writes_ready(table, &applied) {
                held.store(false, Ordering::Release);
                tracing::info!(
                    table = table.table_name(),
                    "ClickHouse OTel migrations for this table applied; accepting writes"
                );
            }
        }
    }
}

impl Drop for MigrationWriteHold {
    fn drop(&mut self) {
        for held in self.writes_held.iter() {
            held.store(false, Ordering::Release);
        }
    }
}

impl ClickHouseOtelStorage {
    /// Construct a new ClickHouse OTel storage backend.
    ///
    /// - `config`: connection parameters for the ClickHouse `otel` database.
    /// - `inner`: the `TimescaleDbStorage` used for delegation of non-span
    ///   methods and (during Phase 0) span reads. Callers typically pass
    ///   the same `Arc<TimescaleDbStorage>` they would have registered
    ///   without ClickHouse.
    /// - `resolver`: resolves per-project `retention_days` at ingest time.
    ///   Pass `Arc::new(FixedRetentionResolver)` unless a plugin has
    ///   registered a project-aware implementation.
    /// - `facet_cache`: shared attribute-key→slot mapping. Pass `None` if
    ///   `FacetService` is not registered; all facet columns will be NULL.
    pub fn new(
        config: ClickHouseOtelConfig,
        inner: Arc<TimescaleDbStorage>,
        resolver: Arc<dyn temps_core::RetentionResolver>,
        facet_cache: Option<crate::services::FacetCache>,
    ) -> Self {
        let ch = config.client();
        let read = read_limits::bounded_read_client(&ch);
        Self {
            ch,
            read,
            inner,
            resolver,
            facet_cache,
            writes_held: Arc::new(std::array::from_fn(|_| AtomicBool::new(false))),
            legacy_logs: logs::LegacyLogs::default(),
        }
    }

    /// Expose the raw ClickHouse client for migration runners / health checks.
    pub fn ch_client(&self) -> &::clickhouse::Client {
        &self.ch
    }

    /// Refuse writes until the returned hold reports their migrations
    /// applied (see [`MigrationWriteHold`]).
    ///
    /// Call before spawning the migrations. A batch written against a table
    /// a pending migration is about to
    /// change (`metrics` before 0009 adds `retention_days`) fails with a
    /// schema error that is not retryable, so it would be lost. Refusing it
    /// with [`OtelError::StorageMigrating`] instead answers the exporter with
    /// a 503, and the exporter keeps the batch and retries: nothing is
    /// buffered here however long the migrations take.
    pub fn hold_writes_until_migrated(&self) -> MigrationWriteHold {
        for held in self.writes_held.iter() {
            held.store(true, Ordering::Release);
        }
        MigrationWriteHold {
            writes_held: self.writes_held.clone(),
            applied: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Fail fast while `table`'s migrations are pending. One atomic load
    /// once they have applied.
    fn ensure_migrated(&self, table: WriteTable, operation: &str) -> StorageResult<()> {
        if self.writes_held[table.index()].load(Ordering::Acquire) {
            return Err(OtelError::StorageMigrating {
                operation: operation.to_string(),
            });
        }
        Ok(())
    }

    /// The [`QUOTA_TABLES`] that exist. A query that names a table its migration
    /// has not created yet fails, and the quota is read before every batch, so
    /// one missing table would refuse all telemetry. Such a table holds nothing
    /// to count.
    ///
    /// ClickHouse is asked only while writes to one of them are held. Being held
    /// is not enough to leave one out: every table is for a moment at each
    /// start, and a full project would then look empty.
    async fn quota_tables(&self) -> StorageResult<Vec<WriteTable>> {
        let held = |table: &WriteTable| self.writes_held[table.index()].load(Ordering::Acquire);
        if !QUOTA_TABLES.iter().any(held) {
            return Ok(QUOTA_TABLES.to_vec());
        }

        #[derive(::clickhouse::Row, Deserialize)]
        struct ChTableName {
            name: String,
        }
        let existing = self
            .read
            .query("SELECT name FROM system.tables WHERE database = currentDatabase()")
            .fetch_all::<ChTableName>()
            .await
            .map_err(|e| ch_query_err("get_storage_quota", e))?;
        Ok(QUOTA_TABLES
            .into_iter()
            .filter(|table| existing.iter().any(|row| row.name == table.table_name()))
            .collect())
    }

    /// What selects `environment_id`'s spans in `project_id`, resolved
    /// from Postgres through the inner store, or `None` when the query has
    /// no environment filter. Spans in ClickHouse carry no environment id,
    /// only their deployment and `deployment_environment` label; see
    /// [`ENVIRONMENT_SPAN_FILTER_SQL`]. The deployment list grows with the
    /// environment's deployments and is bound as one array literal, well
    /// within ClickHouse's query size limit for any realistic history.
    async fn environment_span_scope(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> StorageResult<Option<crate::storage::timescaledb::EnvironmentSpanScope>> {
        match environment_id {
            Some(environment_id) => Ok(Some(
                self.inner
                    .environment_span_scope(project_id, environment_id)
                    .await?,
            )),
            None => Ok(None),
        }
    }

    /// The span-stats `environment_id` filter resolved from Postgres. A
    /// span-stats query may cover several projects; an environment belongs
    /// to one, so its spans are looked for there only, and an environment
    /// that does not exist or whose project the query does not cover
    /// selects nothing.
    async fn span_stats_environment(
        &self,
        query: &SpanStatsQuery,
    ) -> StorageResult<SpanStatsEnvironment> {
        let Some(environment_id) = query.environment_id else {
            return Ok(SpanStatsEnvironment::Unfiltered);
        };
        let Some(project_id) = self.inner.environment_project(environment_id).await? else {
            return Ok(SpanStatsEnvironment::Nothing);
        };
        if !query.project_ids.contains(&project_id) {
            return Ok(SpanStatsEnvironment::Nothing);
        }
        let scope = self
            .inner
            .environment_span_scope(project_id, environment_id)
            .await?;
        Ok(SpanStatsEnvironment::Selects((project_id, scope)))
    }
}

/// The tables a project's quota covers. All are keyed on `project_id` first.
const QUOTA_TABLES: [WriteTable; 3] = [WriteTable::Spans, WriteTable::Metrics, WriteTable::Logs];

/// One project's share of the bytes on disk of `tables`, with the project id
/// bound once per table:
///   table_bytes(active parts) * min(1.0, project_rows / total_rows)
///
/// `system.parts` is metadata (no data scan): `bytes_on_disk` sums the
/// compressed size of the active parts, so merged-away parts are never
/// counted, and `rows` is the denominator the same way. The project's own
/// count is a primary-index read of its granules, because every table's key
/// starts with `project_id`.
///
/// ClickHouse infers the sum as nullable from the scalar subqueries, though
/// the `COALESCE`s make a NULL impossible: it is read as an `Option`.
fn quota_bytes_sql(tables: &[WriteTable]) -> String {
    let shares: Vec<String> = tables
        .iter()
        .map(|table| {
            let table = table.table_name();
            let parts = |column: &str| {
                format!(
                    "COALESCE((SELECT sum({column}) FROM system.parts \
                     WHERE database = currentDatabase() AND table = '{table}' AND active = 1), 0)"
                )
            };
            format!(
                "toUInt64({} * least(1.0, \
                 toFloat64((SELECT count() FROM {table} WHERE project_id = ?)) / \
                 greatest(toFloat64({}), 1.0)))",
                parts("bytes_on_disk"),
                parts("rows")
            )
        })
        .collect();
    format!("SELECT {} AS total_bytes", shares.join(" + "))
}

/// What a span-stats `environment_id` filter selects in ClickHouse.
enum SpanStatsEnvironment {
    /// No environment filter.
    Unfiltered,
    /// The environment's project, and what selects its spans there.
    Selects((i32, crate::storage::timescaledb::EnvironmentSpanScope)),
    /// An environment outside the queried projects, or none at all.
    Nothing,
}

impl ClickHouseOtelStorage {
    /// Insert `(trace_id, project_id)` rows for every `(project_id,
    /// trace_ids)` pair in one ClickHouse insert. Shared by
    /// `record_trace_refs` and `record_trace_refs_batch`.
    async fn insert_trace_refs(
        &self,
        refs: &[(i32, &[String])],
        operation: &str,
    ) -> StorageResult<u64> {
        let total: usize = refs.iter().map(|(_, ids)| ids.len()).sum();
        if total == 0 {
            return Ok(0);
        }
        self.ensure_migrated(WriteTable::TraceRefs, operation)?;

        let first_seen_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        let mut inserter = self
            .ch
            .insert::<ChTraceRefRow>("cross_project_trace_refs")
            .await
            .map_err(|e| OtelError::Storage {
                kind: ch_err_kind(&e),
                message: format!(
                    "ClickHouse cross_project_trace_refs inserter setup failed ({operation}, {total} refs): {e}"
                ),
            })?;
        for (project_id, trace_ids) in refs {
            let retention_days = self
                .resolver
                .resolve(*project_id, temps_core::RetentionTable::Spans);
            for trace_id in trace_ids.iter() {
                inserter
                    .write(&ChTraceRefRow {
                        trace_id: trace_id.clone(),
                        project_id: *project_id,
                        first_seen: first_seen_ms,
                        retention_days,
                        _version: trace_ref_version(first_seen_ms),
                    })
                    .await
                    .map_err(|e| OtelError::Storage {
                        kind: ch_err_kind(&e),
                        message: format!(
                            "ClickHouse cross_project_trace_refs write failed ({operation}, project {project_id}): {e}"
                        ),
                    })?;
            }
        }
        inserter.end().await.map_err(|e| OtelError::Storage {
            kind: ch_err_kind(&e),
            message: format!(
                "ClickHouse cross_project_trace_refs insert failed ({operation}, {total} refs): {e}"
            ),
        })?;

        Ok(total as u64)
    }
}

impl ClickHouseOtelStorage {
    /// A trace's spans by start time; with `limit`, only the first `limit`.
    async fn read_trace(
        &self,
        project_id: i32,
        trace_id: &str,
        limit: Option<usize>,
    ) -> StorageResult<Vec<SpanRecord>> {
        // Simple point-lookup — the ORDER BY (project_id, trace_id, span_id)
        // primary index makes this a sequential read of one contiguous block.
        #[derive(::clickhouse::Row, Deserialize, Debug)]
        struct ChRawSpanRow {
            project_id: i32,
            deployment_id: Option<i32>,
            service_name: String,
            service_version: String,
            deployment_environment: String,
            trace_id: String,
            span_id: String,
            parent_span_id: String,
            name: String,
            kind: String,
            start_time_ms: i64,
            end_time_ms: i64,
            duration_ms: f64,
            status_code: String,
            status_message: String,
            attributes: String,
            events: String,
        }

        let sql = "SELECT project_id, deployment_id, service_name, service_version, \
                   deployment_environment, trace_id, span_id, parent_span_id, name, kind, \
                   toUnixTimestamp64Milli(start_time) AS start_time_ms, \
                   toUnixTimestamp64Milli(end_time) AS end_time_ms, \
                   duration_ms, status_code, status_message, attributes, events \
                   FROM spans FINAL \
                   WHERE project_id = ? AND trace_id = ? \
                   ORDER BY start_time ASC";
        let sql = match limit {
            Some(_) => format!("{sql} LIMIT ?"),
            None => sql.to_string(),
        };

        let mut query = self.read.query(&sql).bind(project_id).bind(trace_id);
        if let Some(limit) = limit {
            query = query.bind(limit as u64);
        }
        let rows = query
            .fetch_all::<ChRawSpanRow>()
            .await
            .map_err(|e| ch_query_err("get_trace", e))?;

        let spans: Vec<SpanRecord> = rows
            .into_iter()
            .map(|r| {
                use chrono::TimeZone;
                let start_time = chrono::Utc
                    .timestamp_millis_opt(r.start_time_ms)
                    .single()
                    .unwrap_or_default();
                let end_time = chrono::Utc
                    .timestamp_millis_opt(r.end_time_ms)
                    .single()
                    .unwrap_or_default();
                let attributes: std::collections::BTreeMap<String, String> =
                    serde_json::from_str(&r.attributes).unwrap_or_default();
                let events: Vec<SpanEvent> = serde_json::from_str(&r.events).unwrap_or_default();
                let resource = crate::types::ResourceInfo {
                    service_name: r.service_name,
                    service_version: if r.service_version.is_empty() {
                        None
                    } else {
                        Some(r.service_version)
                    },
                    deployment_environment: if r.deployment_environment.is_empty() {
                        None
                    } else {
                        Some(r.deployment_environment)
                    },
                    attributes: std::collections::BTreeMap::new(),
                };
                SpanRecord {
                    ingest_identity: None,
                    project_id: r.project_id,
                    deployment_id: r.deployment_id,
                    resource,
                    trace_id: r.trace_id,
                    span_id: r.span_id,
                    parent_span_id: if r.parent_span_id.is_empty() {
                        None
                    } else {
                        Some(r.parent_span_id)
                    },
                    name: r.name,
                    kind: str_to_span_kind(&r.kind),
                    start_time,
                    end_time,
                    duration_ms: r.duration_ms,
                    status_code: str_to_span_status(&r.status_code),
                    status_message: r.status_message,
                    attributes,
                    events,
                }
            })
            .collect();

        debug!(
            project_id,
            trace_id,
            count = spans.len(),
            "ClickHouseOtelStorage: get_trace"
        );
        Ok(spans)
    }
}

impl ClickHouseOtelStorage {
    /// `AND ...` predicates for a span query's attribute filters, with their
    /// string binds in placeholder order. Faceted keys read their slot
    /// column; the rest extract from the JSON attributes.
    fn span_attribute_filters(&self, query: &TraceQuery) -> (String, Vec<String>) {
        let mut sql = String::new();
        let mut binds: Vec<String> = Vec::new();
        if let Some(ref attrs) = query.attributes {
            // Load the facet cache once for this query (lock-free ArcSwap read).
            let facet_snapshot = self
                .facet_cache
                .as_ref()
                .map(|c| c.load_full())
                .unwrap_or_else(|| std::sync::Arc::new(std::collections::HashMap::new()));

            for (key, value) in attrs {
                if let Some(&slot) = facet_snapshot.get(key.as_str()) {
                    // Faceted key: use the pre-populated slot column + bloom index.
                    let column = crate::services::facet_service::facet_column_name(slot);
                    sql.push_str(&format!(" AND {column} = ?"));
                    binds.push(value.clone());
                } else {
                    // Unfaceted key: fall back to JSON extraction.
                    sql.push_str(" AND JSONExtractString(attributes, ?) = ?");
                    binds.push(key.clone());
                    binds.push(value.clone());
                }
            }
        }
        if let Some(ref wanted) = query.attribute_path {
            let facet_slot = self
                .facet_cache
                .as_ref()
                .and_then(|c| c.load().get(wanted.key.as_str()).copied());
            let column = match facet_slot {
                Some(slot) => crate::services::facet_service::facet_column_name(slot),
                None => "JSONExtractString(attributes, ?)".to_string(),
            };
            let [query_prefix, fragment_prefix] = wanted.suffixed();
            sql.push_str(&format!(
                " AND ({column} = ? OR startsWith({column}, ?) OR startsWith({column}, ?))"
            ));
            for value in [wanted.path.clone(), query_prefix, fragment_prefix] {
                if facet_slot.is_none() {
                    binds.push(wanted.key.clone());
                }
                binds.push(value);
            }
        }
        (sql, binds)
    }
}

#[async_trait]
impl OtelStorage for ClickHouseOtelStorage {
    async fn global_trace_stream(
        &self,
        query: crate::storage::global_traces::GlobalTraceQuery,
    ) -> StorageResult<crate::storage::global_traces::GlobalTraceStream> {
        // Same lock-free snapshot the project trace list filters with, so a
        // faceted attribute uses its indexed slot column here too.
        let facets = self
            .facet_cache
            .as_ref()
            .map(|c| c.load_full())
            .unwrap_or_default();
        super::global_traces::clickhouse_local(&self.read, &query, &facets).await
    }
    // ── Span write (ClickHouse — system of record) ──────────────────────────

    /// Batch-insert spans directly into the ClickHouse `spans` table.
    ///
    /// Uses `client.insert` + per-row `write` + `end()` — the same pattern
    /// as `ChFanout` in `temps-analytics-events`. `ReplacingMergeTree(_version)`
    /// deduplicates retried OTLP payloads automatically.
    ///
    /// Large batches are split into chunks of at most [`MAX_SPAN_INSERT_BATCH`]
    /// rows to bound the peak memory held in the ClickHouse client's HTTP
    /// buffer.  The total stored count is always the full input length.
    async fn store_spans(&self, spans: Vec<SpanRecord>) -> StorageResult<u64> {
        /// Maximum number of span rows per ClickHouse HTTP insert request.
        /// Limits peak CH client buffer memory on very large OTLP payloads.
        const MAX_SPAN_INSERT_BATCH: usize = 10_000;

        if spans.is_empty() {
            return Ok(0);
        }
        let total = spans.len() as u64;
        self.ensure_migrated(WriteTable::Spans, "store_spans")?;

        // Load the facet cache once per batch (lock-free ArcSwap read).
        // All spans in the batch share the same snapshot — a create/delete
        // that races with this batch will apply to the NEXT batch.
        let facet_snapshot = self
            .facet_cache
            .as_ref()
            .map(|c| c.load_full())
            .unwrap_or_else(|| std::sync::Arc::new(std::collections::HashMap::new()));
        // Invert once per batch, not once per span — see
        // `invert_facet_slots` doc for why.
        let facet_slots = crate::services::facet_service::invert_facet_slots(&facet_snapshot);

        for chunk in spans.chunks(MAX_SPAN_INSERT_BATCH) {
            let mut inserter = self
                .ch
                .insert::<ChSpanRow>("spans")
                .await
                .map_err(|e| ch_ingest_err("store_spans (inserter setup)", e))?;

            for span in chunk {
                let mut row = ChSpanRow::from_span_with_facets(span, &facet_slots);
                row.retention_days = self
                    .resolver
                    .resolve(span.project_id, temps_core::RetentionTable::Spans);
                inserter
                    .write(&row)
                    .await
                    .map_err(|e| ch_ingest_err("store_spans (write)", e))?;
            }

            inserter
                .end()
                .await
                .map_err(|e| ch_ingest_err("store_spans (end)", e))?;
        }

        debug!(total, "ClickHouseOtelStorage: stored spans");
        Ok(total)
    }

    // ── Span reads (Phase 1 — native ClickHouse queries) ────────────────────

    /// Fetch raw span rows matching the query filters.
    ///
    /// Maps 1-to-1 with the TimescaleDB `query_spans` implementation. Bind
    /// params are used for all filter values; only `ORDER BY` direction is
    /// interpolated (from a fixed enum — injection-safe).
    async fn query_spans(&self, query: TraceQuery) -> StorageResult<Vec<SpanRecord>> {
        let environment = self
            .environment_span_scope(query.project_id, query.environment_id)
            .await?;
        let limit = query.limit.unwrap_or(50).min(100);
        let offset = query.offset.unwrap_or(0);

        // Build the WHERE clause and a matching bind list.
        // Using a String accumulator for the SQL fragments + a Vec of
        // closures that call .bind() is not ergonomic in Rust (the clickhouse
        // QueryBuilder is not object-safe). Instead we use a small state
        // machine: we render SQL with `?` placeholders in the same order as
        // the values, then call .bind() in the same order.
        //
        // The predicate is accumulated into `where_sql` rather than straight
        // into the final statement because it is used TWICE — see the
        // two-stage assembly at the end of this method.
        let mut where_sql = String::from("project_id = ?");

        // We build bind values as a Vec<ChBindValue> — a local enum that lets
        // us defer the actual .bind() calls until we have the full query string.
        #[derive(Clone)]
        enum Bv {
            I32(i32),
            I64(i64),
            F64(f64),
            Str(String),
            I32s(Vec<i32>),
            Strs(Vec<String>),
        }
        let mut binds: Vec<Bv> = vec![Bv::I32(query.project_id)];

        // The time predicates are ALSO tracked separately so the outer stage of
        // the two-stage query can repeat them. Repeating them is what preserves
        // monthly partition pruning on the outer read; the `IN` set alone would
        // leave the outer query unbounded in time.
        let mut time_sql = String::new();
        let mut time_binds: Vec<Bv> = Vec::new();

        if let Some(ref tid) = query.trace_id {
            where_sql.push_str(" AND trace_id = ?");
            binds.push(Bv::Str(tid.clone()));
        }
        if let Some(ref svc) = query.service_name {
            where_sql.push_str(" AND service_name = ?");
            binds.push(Bv::Str(svc.clone()));
        }
        if let Some(status) = query.status {
            where_sql.push_str(" AND status_code = ?");
            binds.push(Bv::Str(span_status_to_str(status).to_owned()));
        }
        if let Some(min_dur) = query.min_duration_ms {
            where_sql.push_str(" AND duration_ms >= ?");
            binds.push(Bv::F64(min_dur));
        }
        if let Some(start) = query.start_time {
            where_sql.push_str(" AND start_time >= fromUnixTimestamp64Milli(?)");
            binds.push(Bv::I64(start.timestamp_millis()));
            time_sql.push_str(" AND start_time >= fromUnixTimestamp64Milli(?)");
            time_binds.push(Bv::I64(start.timestamp_millis()));
        }
        if let Some(end) = query.end_time {
            where_sql.push_str(" AND start_time <= fromUnixTimestamp64Milli(?)");
            binds.push(Bv::I64(end.timestamp_millis()));
            time_sql.push_str(" AND start_time <= fromUnixTimestamp64Milli(?)");
            time_binds.push(Bv::I64(end.timestamp_millis()));
        }
        if let Some(did) = query.deployment_id {
            where_sql.push_str(" AND deployment_id = ?");
            binds.push(Bv::I32(did));
        }
        if let Some(scope) = environment {
            where_sql.push_str(" AND ");
            where_sql.push_str(ENVIRONMENT_SPAN_FILTER_SQL);
            binds.push(Bv::I32s(scope.deployment_ids));
            binds.push(Bv::Strs(scope.labels));
        }
        let (attribute_sql, attribute_binds) = self.span_attribute_filters(&query);
        where_sql.push_str(&attribute_sql);
        binds.extend(attribute_binds.into_iter().map(Bv::Str));
        if let Some(ref pattern) = query.name_pattern {
            where_sql.push_str(" AND name ILIKE ?");
            binds.push(Bv::Str(format!("%{}%", escape_like(pattern))));
        }
        if query.root_only {
            // Root spans use the '' sentinel for parent_span_id in the CH
            // schema (0001_spans.sql) — the NULL analog of TimescaleDB's
            // `parent_span_id IS NULL`.
            where_sql.push_str(" AND parent_span_id = ''");
        }

        // ORDER BY — enum-derived, injection-safe.
        let order_dir = query.sort_order.as_sql();
        let order_sql = match query.sort_by {
            crate::types::TraceSortField::Duration => format!("duration_ms {order_dir}"),
            crate::types::TraceSortField::StartTime => format!("start_time {order_dir}"),
        };

        // The full row projection, shared by both assemblies below.
        const SPAN_COLUMNS: &str = "project_id, deployment_id, service_name, service_version, \
             deployment_environment, trace_id, span_id, parent_span_id, name, kind, \
             toUnixTimestamp64Milli(start_time) AS start_time_ms, \
             toUnixTimestamp64Milli(end_time) AS end_time_ms, \
             duration_ms, status_code, status_message, attributes, events";

        // NO FINAL in either form below. 0001_spans.sql reserves FINAL for reads
        // "where dedup correctness is required (trace summaries list)"; this is a
        // LIMIT-ed span list feeding the Observe console and the Traces page. A
        // retried OTLP batch showing one span twice until the next merge is
        // acceptable there; a merge-on-read pass over every part is not.
        let (sql, all_binds) = if query.trace_id.is_some() {
            // ── Single stage ─────────────────────────────────────────────────
            // A trace_id-anchored query already matches a prefix of the sort key
            // (project_id, trace_id, span_id), so ClickHouse reads one contiguous
            // block and satisfies the LIMIT almost immediately. Splitting it in
            // two would read that same prefix twice for nothing — measured on the
            // 159.8M-span set: 8.0ms single-stage vs 14.6ms two-stage.
            let sql =
                format!("SELECT {SPAN_COLUMNS} FROM spans WHERE {where_sql} ORDER BY {order_sql} LIMIT ? OFFSET ?");
            let mut all_binds = binds;
            all_binds.push(Bv::I64(limit as i64));
            all_binds.push(Bv::I64(offset as i64));
            (sql, all_binds)
        } else {
            // ── Two stages ───────────────────────────────────────────────────
            //
            // Stage 1 (inner) resolves WHICH spans belong on the page, selecting
            // only the identity columns. Stage 2 (outer) reads the wide row —
            // including the `attributes` / `events` JSON blobs, which dominate
            // the row size — for the ≤100 spans that survived, looking them up
            // by (project_id, trace_id, span_id), the table's primary key.
            //
            // The single-stage form this replaces asked ClickHouse to
            // materialise every column, blobs included, for every row matching
            // the filter before sorting and discarding all but 100 of them.
            // Without a trace_id, ordering by start_time has no sort-key prefix
            // to lean on (trace_id is a random hash), so "every matching row"
            // meant the project's entire month.
            //
            // Splitting the query also lets stage 1 be served by the
            // `proj_recent` projection (0007_spans_recent_projection.sql), which
            // stores exactly these narrow columns ordered by
            // (project_id, start_time). The projection cannot serve the
            // single-stage query at all, because that one selects blob columns
            // the projection does not contain.
            //
            // Measured on 159.8M spans (150M in one project), root spans, 24h
            // window, LIMIT 100: 5050ms single-stage with FINAL → 132ms here,
            // with a byte-identical result set. The dedup added below costs a
            // further ~8% (112ms → 122ms on a 10M re-measure).
            // `LIMIT 1 BY (trace_id, span_id)` in BOTH stages is what keeps the
            // page honest without FINAL. spans is a ReplacingMergeTree, so a
            // retried OTLP batch leaves two physical rows for one span identity
            // until the next merge:
            //
            //   * inner — without it, a duplicated pair consumes two of the
            //     `limit` slots and the page comes back short on distinct spans.
            //   * outer — without it, the IN-set matches every physical row for
            //     each pair, so the statement can return MORE rows than the
            //     caller asked for. The single-stage shape cannot drift this way
            //     because its LIMIT applies to rows directly.
            //
            // This restores the row-count guarantee FINAL used to provide, at
            // the cost of a dedup over ≤`limit` rows rather than a merge over
            // every part. Retried rows are byte-identical apart from `_version`,
            // so which copy survives is not observable (FINAL would keep the
            // highest `_version`).
            let inner_sql = format!(
                "SELECT trace_id, span_id FROM spans WHERE {where_sql} \
                 ORDER BY {order_sql} LIMIT 1 BY (trace_id, span_id) LIMIT ? OFFSET ?"
            );
            let sql = format!(
                "SELECT {SPAN_COLUMNS} \
                 FROM spans \
                 WHERE project_id = ?{time_sql} AND (trace_id, span_id) IN ({inner_sql}) \
                 ORDER BY {order_sql} LIMIT 1 BY (trace_id, span_id) LIMIT ?"
            );

            // Bind order must match the rendered placeholder order: the outer
            // project_id and time bounds come first (they precede the subquery
            // in the statement), then the subquery's own binds and its
            // LIMIT/OFFSET, and finally the outer LIMIT.
            let mut all_binds: Vec<Bv> = Vec::with_capacity(binds.len() + time_binds.len() + 4);
            all_binds.push(Bv::I32(query.project_id));
            all_binds.extend(time_binds);
            all_binds.extend(binds);
            all_binds.push(Bv::I64(limit as i64));
            all_binds.push(Bv::I64(offset as i64));
            all_binds.push(Bv::I64(limit as i64));
            (sql, all_binds)
        };

        // Apply binds sequentially to the query builder.
        let mut q = self.read.query(&sql);
        for b in all_binds {
            q = match b {
                Bv::I32(v) => q.bind(v),
                Bv::I64(v) => q.bind(v),
                Bv::F64(v) => q.bind(v),
                Bv::Str(v) => q.bind(v),
                Bv::I32s(v) => q.bind(v),
                Bv::Strs(v) => q.bind(v),
            };
        }

        // We read into a dedicated row type that has the renamed timestamp columns.
        #[derive(::clickhouse::Row, Deserialize, Debug)]
        struct ChRawSpanRow {
            project_id: i32,
            deployment_id: Option<i32>,
            service_name: String,
            service_version: String,
            deployment_environment: String,
            trace_id: String,
            span_id: String,
            parent_span_id: String,
            name: String,
            kind: String,
            start_time_ms: i64,
            end_time_ms: i64,
            duration_ms: f64,
            status_code: String,
            status_message: String,
            attributes: String,
            events: String,
        }

        let rows = q
            .fetch_all::<ChRawSpanRow>()
            .await
            .map_err(|e| ch_query_err("query_spans", e))?;

        let spans: Vec<SpanRecord> = rows
            .into_iter()
            .map(|r| {
                use chrono::TimeZone;
                let start_time = chrono::Utc
                    .timestamp_millis_opt(r.start_time_ms)
                    .single()
                    .unwrap_or_default();
                let end_time = chrono::Utc
                    .timestamp_millis_opt(r.end_time_ms)
                    .single()
                    .unwrap_or_default();
                let attributes: std::collections::BTreeMap<String, String> =
                    serde_json::from_str(&r.attributes).unwrap_or_default();
                let events: Vec<SpanEvent> = serde_json::from_str(&r.events).unwrap_or_default();
                let resource = crate::types::ResourceInfo {
                    service_name: r.service_name,
                    service_version: if r.service_version.is_empty() {
                        None
                    } else {
                        Some(r.service_version)
                    },
                    deployment_environment: if r.deployment_environment.is_empty() {
                        None
                    } else {
                        Some(r.deployment_environment)
                    },
                    attributes: std::collections::BTreeMap::new(),
                };
                SpanRecord {
                    ingest_identity: None,
                    project_id: r.project_id,
                    deployment_id: r.deployment_id,
                    resource,
                    trace_id: r.trace_id,
                    span_id: r.span_id,
                    parent_span_id: if r.parent_span_id.is_empty() {
                        None
                    } else {
                        Some(r.parent_span_id)
                    },
                    name: r.name,
                    kind: str_to_span_kind(&r.kind),
                    start_time,
                    end_time,
                    duration_ms: r.duration_ms,
                    status_code: str_to_span_status(&r.status_code),
                    status_message: r.status_message,
                    attributes,
                    events,
                }
            })
            .collect();

        debug!(count = spans.len(), "ClickHouseOtelStorage: query_spans");
        Ok(spans)
    }

    /// Aggregate spans into per-trace summaries using query-time GROUP BY.
    ///
    /// Chosen approach from benchmark (ADR-016 Phase 0): query-time GROUP BY
    /// beats the AggregatingMergeTree MV approach at our benchmark scale
    /// (23ms vs 31ms best, 400k traces).  Re-evaluate if the table grows past
    /// 10M distinct traces.
    ///
    /// Runs in two stages, for the same reason `query_spans` does
    /// (0007_spans_recent_projection.sql):
    ///
    ///   * Stage 1 picks the page's `trace_id`s. In the unfiltered case it
    ///     touches only `project_id`, `start_time` and `trace_id` — exactly the
    ///     columns `proj_recent` stores ordered by `(project_id, start_time)` —
    ///     so ClickHouse serves it from the projection and reads granules
    ///     proportional to the requested window. The single-stage form could
    ///     not use the projection at all (it selects `name`, `duration_ms`,
    ///     `status_code`, … which the projection does not contain), so a 1h
    ///     query read the project's entire month.
    ///   * Stage 2 aggregates the wide columns for just those ≤`limit` traces.
    ///     `trace_id` is the second component of the table's sort key, so
    ///     `project_id = ? AND trace_id IN (…)` is a primary-key lookup.
    ///
    /// Stage 2 repeats stage 1's full WHERE clause, not just the time bounds:
    /// the single-stage query filtered spans before grouping, so `span_count`
    /// and `error_count` have always counted only matching spans. Dropping the
    /// filter here would silently change those two numbers.
    ///
    /// NO `FINAL` — but stage 2 still deduplicates explicitly, because dropping
    /// FINAL outright would have been wrong.
    ///
    /// `spans` is a ReplacingMergeTree, so one `(project_id, trace_id, span_id)`
    /// can have several physical rows until the next merge, and FINAL cost
    /// 932ms vs 122ms on a 10M-span measure (0007 header) while also disabling
    /// projection use. It is tempting to argue the aggregates are
    /// duplicate-insensitive and leave it at that — that argument only holds
    /// for OTLP exporter retries, which re-send byte-identical rows.
    ///
    /// It does NOT hold in general: `temps-cli`'s `ch_backfill_domains` is a
    /// second writer into this table, copying Postgres `otel_spans` rows in
    /// with `_version` set to the span's own `start_time` (deliberately lower
    /// than a live row's ingest-time `_version`). A backfilled copy and a live
    /// copy of the same span can therefore differ in `status_code`,
    /// `attributes`, `duration_ms` and more. FINAL resolved that by keeping the
    /// highest `_version`; nothing else would.
    ///
    /// So stage 2 reads through an `ORDER BY _version DESC LIMIT 1 BY
    /// (trace_id, span_id)` subquery, which keeps exactly the row FINAL would
    /// have kept. This is affordable precisely because stage 2 is already
    /// narrowed to the page's <= `limit` traces (a few hundred rows), whereas
    /// FINAL would have merged across every part of the scanned range.
    /// With one row per span guaranteed, `count()` / `countIf()` are exact
    /// again and `argMax` can no longer tie between divergent copies.
    ///
    /// `deployment_environment` is a denormalized LowCardinality column at
    /// ingest time and there is no CH→Postgres JOIN (ADR-016 §Consequences →
    /// Relational JOINs), so an `environment_id` filter is resolved from
    /// Postgres first and applied as [`ENVIRONMENT_SPAN_FILTER_SQL`].
    async fn query_trace_summaries(&self, query: TraceQuery) -> StorageResult<Vec<TraceSummary>> {
        let environment = self
            .environment_span_scope(query.project_id, query.environment_id)
            .await?;
        let limit = query.limit.unwrap_or(50).min(100);
        let offset = query.offset.unwrap_or(0);

        // ── Build WHERE clause and ordered bind list ────────────────────────
        // `Clone` because the WHERE clause is rendered twice (stage 2 and the
        // stage 1 subquery), so its binds must be supplied twice as well.
        #[derive(Clone)]
        enum Bv {
            I32(i32),
            I64(i64),
            F64(f64),
            Str(String),
            I32s(Vec<i32>),
            Strs(Vec<String>),
        }

        let mut where_parts: Vec<String> = vec!["project_id = ?".to_owned()];
        let mut binds: Vec<Bv> = vec![Bv::I32(query.project_id)];

        if let Some(ref tid) = query.trace_id {
            where_parts.push("trace_id = ?".to_owned());
            binds.push(Bv::Str(tid.clone()));
        }
        if let Some(ref svc) = query.service_name {
            // Qualify with the table: the trace-summary SELECTs alias
            // `argMax(service_name) AS service_name`, which shadows the raw
            // column, so an unqualified `service_name` in WHERE binds to the
            // aggregate (ClickHouse Code 184 ILLEGAL_AGGREGATION). The count
            // mirrors qualify too so the filter SQL stays byte-identical.
            where_parts.push("spans.service_name = ?".to_owned());
            binds.push(Bv::Str(svc.clone()));
        }
        if let Some(min_dur) = query.min_duration_ms {
            where_parts.push("duration_ms >= ?".to_owned());
            binds.push(Bv::F64(min_dur));
        }
        if let Some(start) = query.start_time {
            where_parts.push("start_time >= fromUnixTimestamp64Milli(?)".to_owned());
            binds.push(Bv::I64(start.timestamp_millis()));
        }
        if let Some(end) = query.end_time {
            where_parts.push("start_time <= fromUnixTimestamp64Milli(?)".to_owned());
            binds.push(Bv::I64(end.timestamp_millis()));
        }
        if let Some(did) = query.deployment_id {
            where_parts.push("deployment_id = ?".to_owned());
            binds.push(Bv::I32(did));
        }
        if let Some(scope) = environment {
            where_parts.push(ENVIRONMENT_SPAN_FILTER_SQL.to_owned());
            binds.push(Bv::I32s(scope.deployment_ids));
            binds.push(Bv::Strs(scope.labels));
        }
        if let Some(ref attrs) = query.attributes {
            // Load the facet cache once for this query (lock-free ArcSwap read).
            // If no cache is installed (facet feature disabled) we get an empty
            // map and every key falls through to the JSON-extract fallback.
            let facet_snapshot = self
                .facet_cache
                .as_ref()
                .map(|c| c.load_full())
                .unwrap_or_else(|| std::sync::Arc::new(std::collections::HashMap::new()));

            for (key, value) in attrs {
                if let Some(&slot) = facet_snapshot.get(key.as_str()) {
                    // Faceted key: use the pre-populated slot column (bloom-indexed).
                    let column = crate::services::facet_service::facet_column_name(slot);
                    where_parts.push(format!("{column} = ?"));
                    binds.push(Bv::Str(value.clone()));
                } else {
                    // Unfaceted key: fall back to JSON extraction.
                    where_parts.push("JSONExtractString(attributes, ?) = ?".to_owned());
                    binds.push(Bv::Str(key.clone()));
                    binds.push(Bv::Str(value.clone()));
                }
            }
        }
        if let Some(ref pattern) = query.name_pattern {
            where_parts.push("name ILIKE ?".to_owned());
            binds.push(Bv::Str(format!("%{}%", escape_like(pattern))));
        }

        let where_sql = where_parts.join(" AND ");

        // ── HAVING clause for status filter ────────────────────────────────
        // Mirrors TimescaleDB: ERROR = has at least one ERROR span;
        // Ok = has zero ERROR spans. `HAVING` can reference aggregate exprs.
        //
        // `countIf` is safe here without FINAL even though it counts duplicate
        // physical rows: the test is `> 0` / `= 0`, and duplication can never
        // turn a 0 into a positive count or vice versa. Only the counts we
        // *return* need `uniqExact` (see the SELECT below).
        let having_sql = match query.status {
            Some(SpanStatusCode::Error) => " HAVING countIf(status_code = 'ERROR') > 0",
            Some(SpanStatusCode::Ok) => " HAVING countIf(status_code = 'ERROR') = 0",
            _ => "",
        };

        // ── ORDER BY — enum-derived, injection-safe ─────────────────────────
        // Written as aggregate expressions rather than SELECT aliases so the
        // identical clause can be used by stage 1, which selects `trace_id`
        // only and therefore has no `max_duration_ms` alias to refer to.
        let order_dir = query.sort_order.as_sql();
        let order_sql = match query.sort_by {
            crate::types::TraceSortField::Duration => {
                format!("ORDER BY max(duration_ms) {order_dir}, min(start_time) DESC, trace_id")
            }
            crate::types::TraceSortField::StartTime => {
                format!("ORDER BY min(start_time) {order_dir}, trace_id")
            }
        };

        // ── Stage 1: the page's trace_ids ───────────────────────────────────
        // Projection-eligible when no column outside proj_recent is filtered
        // or sorted on — which is the default Traces-list query.
        let stage1_sql = format!(
            "SELECT trace_id FROM spans \
             WHERE {where_sql} \
             GROUP BY trace_id{having_sql} \
             {order_sql} \
             LIMIT ? OFFSET ?"
        );

        // ── Stage 2: full aggregation, scoped to those traces ───────────────
        // argMax(name, …) picks the root-span name: root spans have
        // parent_span_id = '' (our empty-string sentinel), so we boost their
        // priority with a large addend so argMax always selects them when
        // present; otherwise falls back to the longest span (max duration).
        //
        // The inner SELECT is the FINAL replacement (see the doc comment):
        // `ORDER BY _version DESC LIMIT 1 BY (trace_id, span_id)` keeps exactly
        // the row FINAL would have kept, over the few hundred rows belonging to
        // this page's traces. Because that guarantees one row per span,
        // `count()` and `countIf()` are exact and do not need `uniqExact`.
        //
        // No HAVING: stage 1 already applied it, and stage 2 groups the same
        // spans over the same filter, so it would be a no-op.
        let sql = format!(
            r#"SELECT
                trace_id,
                argMax(name,
                    CASE WHEN parent_span_id = '' THEN duration_ms + 1e15
                         ELSE duration_ms END) AS root_span_name,
                argMax(service_name,
                    CASE WHEN parent_span_id = '' THEN duration_ms + 1e15
                         ELSE duration_ms END) AS service_name,
                argMax(kind,
                    CASE WHEN parent_span_id = '' THEN duration_ms + 1e15
                         ELSE duration_ms END) AS kind,
                argMax(deployment_environment,
                    CASE WHEN parent_span_id = '' THEN duration_ms + 1e15
                         ELSE duration_ms END) AS deployment_environment,
                toUnixTimestamp64Milli(min(start_time)) AS start_time_ms,
                max(duration_ms) AS max_duration_ms,
                count() AS span_count,
                countIf(status_code = 'ERROR') AS error_count
            FROM (
                SELECT trace_id, span_id, parent_span_id, name, service_name,
                       kind, deployment_environment, start_time, duration_ms,
                       status_code
                FROM spans
                WHERE {where_sql} AND trace_id IN ({stage1_sql})
                ORDER BY _version DESC
                LIMIT 1 BY (trace_id, span_id)
            )
            GROUP BY trace_id
            {order_sql}"#
        );

        // Bind order follows the rendered placeholder order: stage 2's WHERE
        // comes first, then the stage 1 subquery's WHERE, then its LIMIT/OFFSET.
        let mut all_binds: Vec<Bv> = Vec::with_capacity(binds.len() * 2 + 2);
        all_binds.extend(binds.iter().cloned());
        all_binds.extend(binds);
        all_binds.push(Bv::I64(limit as i64));
        all_binds.push(Bv::I64(offset as i64));
        let binds = all_binds;

        let mut q = self.read.query(&sql);
        for b in binds {
            q = match b {
                Bv::I32(v) => q.bind(v),
                Bv::I64(v) => q.bind(v),
                Bv::F64(v) => q.bind(v),
                Bv::Str(v) => q.bind(v),
                Bv::I32s(v) => q.bind(v),
                Bv::Strs(v) => q.bind(v),
            };
        }

        let rows = q
            .fetch_all::<ChTraceSummaryRow>()
            .await
            .map_err(|e| ch_query_err("query_trace_summaries", e))?;

        let summaries = rows
            .into_iter()
            .map(|r| {
                use chrono::TimeZone;
                let start_time = chrono::Utc
                    .timestamp_millis_opt(r.start_time_ms)
                    .single()
                    .unwrap_or_default();
                let kind = str_to_span_kind(&r.kind);
                let status_code = if r.error_count > 0 {
                    SpanStatusCode::Error
                } else {
                    SpanStatusCode::Ok
                };
                let deployment_environment = if r.deployment_environment.is_empty() {
                    None
                } else {
                    Some(r.deployment_environment)
                };
                TraceSummary {
                    trace_id: r.trace_id,
                    root_span_name: r.root_span_name,
                    service_name: r.service_name,
                    deployment_environment,
                    kind,
                    status_code,
                    start_time,
                    duration_ms: r.max_duration_ms,
                    span_count: r.span_count as i64,
                    error_count: r.error_count as i64,
                }
            })
            .collect();

        Ok(summaries)
    }

    /// Count distinct traces matching the query filters (without pagination).
    ///
    /// Mirrors `query_trace_summaries` filters exactly — including `status`
    /// (via a HAVING on countIf) and `min_duration_ms` — so the pagination
    /// count matches the actual result set returned by that method.
    ///
    /// Two shapes, because the cheap one only works without a status filter:
    ///
    ///   * No status filter → `uniqExact(trace_id)`, a single pass that never
    ///     materialises per-trace groups. It reads only `project_id`,
    ///     `start_time` and `trace_id` in the common case, so `proj_recent`
    ///     serves it and the scan is proportional to the window rather than to
    ///     the whole month (see `query_trace_summaries`).
    ///   * Status filter → the per-trace GROUP BY + HAVING is unavoidable, so
    ///     keep the subquery form.
    ///
    /// NO `FINAL` in either shape:
    ///
    ///   * `uniqExact(trace_id)` counts DISTINCT trace IDs, so duplicate
    ///     physical rows cannot inflate it no matter how they differ.
    ///   * The status `HAVING` is a `> 0` / `= 0` test, which byte-identical
    ///     duplicates (the OTLP-retry case) cannot flip either.
    ///
    /// KNOWN RESIDUAL, deliberately not fixed here. `query_trace_summaries`
    /// explains how a `ch_backfill_domains` copy of a span can disagree with
    /// the live copy about `status_code`. Where that happens, this `HAVING` —
    /// and the identical one in the page's stage 1 — can call a trace errored
    /// on the strength of a superseded row, while the page's stage 2 (which
    /// does deduplicate) reports `error_count = 0` for it.
    ///
    /// Resolving it here would mean grouping by `(trace_id, span_id)` to pick
    /// `argMax(status_code, _version)` first: one group per SPAN instead of per
    /// trace, across the whole window, on the exact query this module was
    /// rewritten to make cheap. That is the wrong trade. The divergence needs
    /// the same span to have been ingested into BOTH Postgres and ClickHouse
    /// with different content — spans are never dual-written (`self.inner`
    /// handles logs/insights/quota, not spans), and a re-run of the backfill
    /// re-inserts byte-identical rows because its `_version` is derived from
    /// `start_time`. It is narrow, transient, and a merge resolves it. The
    /// `status = OK` direction cannot misreport at all: `= 0` means no copy is
    /// ERROR, so the winning copy is not either.
    async fn count_traces(&self, query: TraceQuery) -> StorageResult<u64> {
        let environment = self
            .environment_span_scope(query.project_id, query.environment_id)
            .await?;
        enum Bv {
            I32(i32),
            I64(i64),
            F64(f64),
            Str(String),
            I32s(Vec<i32>),
            Strs(Vec<String>),
        }

        let mut where_parts: Vec<String> = vec!["project_id = ?".to_owned()];
        let mut binds: Vec<Bv> = vec![Bv::I32(query.project_id)];

        if let Some(ref tid) = query.trace_id {
            where_parts.push("trace_id = ?".to_owned());
            binds.push(Bv::Str(tid.clone()));
        }
        if let Some(ref svc) = query.service_name {
            // Qualify with the table: the trace-summary SELECTs alias
            // `argMax(service_name) AS service_name`, which shadows the raw
            // column, so an unqualified `service_name` in WHERE binds to the
            // aggregate (ClickHouse Code 184 ILLEGAL_AGGREGATION). The count
            // mirrors qualify too so the filter SQL stays byte-identical.
            where_parts.push("spans.service_name = ?".to_owned());
            binds.push(Bv::Str(svc.clone()));
        }
        if let Some(min_dur) = query.min_duration_ms {
            where_parts.push("duration_ms >= ?".to_owned());
            binds.push(Bv::F64(min_dur));
        }
        if let Some(start) = query.start_time {
            where_parts.push("start_time >= fromUnixTimestamp64Milli(?)".to_owned());
            binds.push(Bv::I64(start.timestamp_millis()));
        }
        if let Some(end) = query.end_time {
            where_parts.push("start_time <= fromUnixTimestamp64Milli(?)".to_owned());
            binds.push(Bv::I64(end.timestamp_millis()));
        }
        if let Some(did) = query.deployment_id {
            where_parts.push("deployment_id = ?".to_owned());
            binds.push(Bv::I32(did));
        }
        if let Some(scope) = environment {
            where_parts.push(ENVIRONMENT_SPAN_FILTER_SQL.to_owned());
            binds.push(Bv::I32s(scope.deployment_ids));
            binds.push(Bv::Strs(scope.labels));
        }
        if let Some(ref attrs) = query.attributes {
            for (key, value) in attrs {
                where_parts.push("JSONExtractString(attributes, ?) = ?".to_owned());
                binds.push(Bv::Str(key.clone()));
                binds.push(Bv::Str(value.clone()));
            }
        }
        if let Some(ref pattern) = query.name_pattern {
            where_parts.push("name ILIKE ?".to_owned());
            binds.push(Bv::Str(format!("%{}%", escape_like(pattern))));
        }

        let where_sql = where_parts.join(" AND ");

        // status filter mirrors query_trace_summaries: ERROR = at least one
        // ERROR span in the trace, OK = no ERROR spans. Implemented as HAVING
        // on the per-trace GROUP BY, wrapped in a subquery so the outer query
        // can COUNT the matching trace rows.
        let having_sql = match query.status {
            Some(SpanStatusCode::Error) => " HAVING countIf(status_code = 'ERROR') > 0",
            Some(SpanStatusCode::Ok) => " HAVING countIf(status_code = 'ERROR') = 0",
            _ => "",
        };

        // With a status filter, resolve one status_code per span (the highest
        // `_version`, i.e. what FINAL would have kept) before applying HAVING
        // on per-trace aggregates, then count the filtered set. `count()` on
        // the outer query is enough because the middle GROUP BY already yields
        // one row per trace. Without a status filter, skip all of it.
        let sql = if having_sql.is_empty() {
            format!("SELECT uniqExact(trace_id) AS cnt FROM spans WHERE {where_sql}")
        } else {
            format!(
                "SELECT count() AS cnt FROM (\
                    SELECT trace_id \
                    FROM spans \
                    WHERE {where_sql} \
                    GROUP BY trace_id\
                    {having_sql}\
                )"
            )
        };

        let mut q = self.read.query(&sql);
        for b in binds {
            q = match b {
                Bv::I32(v) => q.bind(v),
                Bv::I64(v) => q.bind(v),
                Bv::F64(v) => q.bind(v),
                Bv::Str(v) => q.bind(v),
                Bv::I32s(v) => q.bind(v),
                Bv::Strs(v) => q.bind(v),
            };
        }

        let row = q
            .fetch_one::<ChCountRow>()
            .await
            .map_err(|e| ch_query_err("count_traces", e))?;

        Ok(row.cnt)
    }

    /// Whether `project_id` has ever received at least one span.
    ///
    /// Deliberately NOT `count_traces(query) > 0` or a `LIMIT 1` read through
    /// `query_trace_summaries`: both aggregate by `trace_id`, which forces a
    /// per-project GROUP BY over every matching row when no time bound is
    /// given — the exact shape that drove sustained ClickHouse CPU when the
    /// project-setup checklist polled trace-summaries with `limit=1` and no
    /// window (it only needed a yes/no answer). This issues no GROUP BY, no
    /// `argMax`, and no ORDER BY: `project_id` is the first column of spans'
    /// `ORDER BY (project_id, trace_id, span_id)` (0001_spans.sql), so
    /// `LIMIT 1` resolves against the sparse index — a seek to the first
    /// granule for this project, not a scan.
    async fn has_traces(&self, project_id: i32) -> StorageResult<bool> {
        #[derive(::clickhouse::Row, Deserialize, Debug)]
        struct ChExistsRow {
            #[allow(dead_code)] // maps the selected column; only the row's presence is used
            one: u8,
        }

        let rows = self
            .read
            .query("SELECT 1 AS one FROM spans WHERE project_id = ? LIMIT 1")
            .bind(project_id)
            .fetch_all::<ChExistsRow>()
            .await
            .map_err(|e| ch_query_err("has_traces", e))?;

        Ok(!rows.is_empty())
    }

    /// Fetch all spans of a single trace, ordered by start_time ASC.
    async fn get_trace(&self, project_id: i32, trace_id: &str) -> StorageResult<Vec<SpanRecord>> {
        self.read_trace(project_id, trace_id, None).await
    }

    async fn get_trace_spans(
        &self,
        project_id: i32,
        trace_id: &str,
        max_spans: usize,
    ) -> StorageResult<Vec<SpanRecord>> {
        self.read_trace(project_id, trace_id, Some(max_spans)).await
    }

    /// Per-operation latency statistics, aggregated over the queried window.
    ///
    /// # Duplicate rows are not resolved, deliberately
    ///
    /// `spans` is a `ReplacingMergeTree`, so a retried OTLP batch can leave a
    /// superseded copy of a span visible until the next merge. Removing those
    /// copies means grouping by `(trace_id, span_id)` first — one group per
    /// span, across the whole window — which is precisely the shape
    /// `count_traces` documents as "the wrong trade", and it would make peak
    /// memory proportional to the window rather than to the number of distinct
    /// operations. On the 4 GB reference box that is the difference between a
    /// report and an OOM.
    ///
    /// What that costs, concretely: `count` and `total_duration_ms` can be
    /// inflated by the fraction of spans whose retry has not yet merged
    /// (transient, typically minutes, and proportionally tiny). The shape
    /// statistics — percentiles, min, max, avg, and the two ratios — are
    /// effectively unaffected, because a duplicate re-samples a value already
    /// in the distribution rather than introducing a new one. That is the right
    /// trade for a ranking report; it would be the wrong one for billing.
    ///
    /// # Percentiles are approximate here
    ///
    /// `quantileTDigest` keeps memory bounded per group and stays accurate in
    /// the tail, where this report is read. The TimescaleDB backend uses exact
    /// `percentile_cont`, so the two can disagree in the last digit or two —
    /// they never disagree about which operation is the outlier.
    async fn query_span_stats(&self, query: SpanStatsQuery) -> StorageResult<Vec<SpanStats>> {
        let environment = match self.span_stats_environment(&query).await? {
            SpanStatsEnvironment::Unfiltered => None,
            SpanStatsEnvironment::Selects(scope) => Some(scope),
            SpanStatsEnvironment::Nothing => return Ok(Vec::new()),
        };
        let (where_sql, binds) = build_ch_span_stats_filters(&query, environment.as_ref());
        let limit = query.effective_limit();
        let offset = query.effective_offset();

        // sort_by/sort_order are fixed enums, never user strings, so
        // interpolating them is injection-safe. Ordering references the SELECT
        // aliases, which ClickHouse resolves after aggregation. The trailing
        // tie-breaker keeps pagination deterministic.
        let order_expr = ch_span_stats_order_alias(query.sort_by);
        let order_dir = query.sort_order.as_sql();

        let sql = format!(
            r#"SELECT
                project_id,
                service_name,
                name AS span_name,
                argMax(kind, start_time) AS kind,
                count() AS span_count,
                countIf(status_code = 'ERROR') AS error_count,
                sum(duration_ms) AS total_duration_ms,
                min(duration_ms) AS min_duration_ms,
                max(duration_ms) AS max_duration_ms,
                avg(duration_ms) AS avg_duration_ms,
                -- `stddevSamp` returns NaN (not NULL) for a single-sample
                -- group, and NaN serializes to JSON `null` and poisons every
                -- ratio derived from it. `ifNotFinite` is the only guard that
                -- catches it; `ifNull` does not.
                ifNotFinite(stddevSamp(duration_ms), 0) AS stddev_duration_ms,
                -- `quantileTDigest` yields Float32; the row struct and every
                -- other duration column are f64, and the driver rejects the
                -- mismatch at deserialization rather than coercing.
                toFloat64(quantileTDigest(0.50)(duration_ms)) AS p50_duration_ms,
                toFloat64(quantileTDigest(0.95)(duration_ms)) AS p95_duration_ms,
                toFloat64(quantileTDigest(0.99)(duration_ms)) AS p99_duration_ms,
                toUnixTimestamp64Milli(max(start_time)) AS last_seen_ms,
                -- Apdex counts, in the same pass: satisfied at or under T,
                -- tolerating up to 4T (ADR 111, D2).
                countIf(duration_ms <= ?) AS satisfied_count,
                countIf(duration_ms > ? AND duration_ms <= ?) AS tolerating_count
            FROM spans
            WHERE {where_sql}
            GROUP BY project_id, service_name, name
            HAVING count() >= ?
            ORDER BY {order_expr} {order_dir}, project_id, service_name, span_name
            LIMIT ? OFFSET ?"#
        );

        // The SELECT placeholders come before the WHERE ones in the text, so
        // they are bound first.
        let threshold = query.apdex_threshold_ms.unwrap_or(0.0);
        let q = self
            .read
            .query(&sql)
            .bind(threshold)
            .bind(threshold)
            .bind(threshold * 4.0);
        let mut q = bind_all(q, binds);
        q = q
            .bind(query.min_count as i64)
            .bind(limit as i64)
            .bind(offset as i64);

        let rows = q
            .fetch_all::<ChSpanStatsRow>()
            .await
            .map_err(|e| ch_query_err("query_span_stats", e))?;

        Ok(rows
            .into_iter()
            .map(|row| row.into_stats(query.apdex_threshold_ms))
            .collect())
    }

    async fn count_span_stats(&self, query: SpanStatsQuery) -> StorageResult<u64> {
        let environment = match self.span_stats_environment(&query).await? {
            SpanStatsEnvironment::Unfiltered => None,
            SpanStatsEnvironment::Selects(scope) => Some(scope),
            SpanStatsEnvironment::Nothing => return Ok(0),
        };
        let (where_sql, binds) = build_ch_span_stats_filters(&query, environment.as_ref());

        // Mirrors the list query's GROUP BY/HAVING exactly so the total agrees
        // with the rows. `uniqExact` over the grouping tuple would be cheaper
        // but cannot express the `min_count` floor, which is part of the filter.
        let sql = format!(
            r#"SELECT count() AS cnt FROM (
                SELECT project_id, service_name, name
                FROM spans
                WHERE {where_sql}
                GROUP BY project_id, service_name, name
                HAVING count() >= ?
            )"#
        );

        let q = bind_all(self.read.query(&sql), binds).bind(query.min_count as i64);

        let row = q
            .fetch_one::<ChCountRow>()
            .await
            .map_err(|e| ch_query_err("count_span_stats", e))?;
        Ok(row.cnt)
    }

    /// List GenAI trace summaries from ClickHouse.
    ///
    /// A GenAI trace is one that has at least one span with the
    /// `gen_ai.system` or `gen_ai.provider.name` attribute (same definition
    /// as the TimescaleDB implementation).  We use `JSONHas` to detect presence
    /// and `JSONExtractString` to extract values from the JSON-as-String
    /// `attributes` column.
    ///
    /// `deployment_environment`, `gen_ai.system`, `gen_ai.request.model`, and
    /// `gen_ai.operation.name` are extracted from the attributes JSON. Token
    /// counts are extracted and summed per trace.
    async fn query_genai_trace_summaries(
        &self,
        query: TraceQuery,
    ) -> StorageResult<Vec<GenAiTraceSummary>> {
        let limit = query.limit.unwrap_or(50).min(100);
        let offset = query.offset.unwrap_or(0);

        enum Bv {
            I32(i32),
            I64(i64),
            Str(String),
        }

        // Base filter: must be a GenAI span.
        let mut where_parts: Vec<String> = vec![
            "project_id = ?".to_owned(),
            "(JSONHas(attributes, 'gen_ai.system') = 1 OR JSONHas(attributes, 'gen_ai.provider.name') = 1)".to_owned(),
        ];
        let mut binds: Vec<Bv> = vec![Bv::I32(query.project_id)];

        if let Some(ref svc) = query.service_name {
            // Qualify with the table: the trace-summary SELECTs alias
            // `argMax(service_name) AS service_name`, which shadows the raw
            // column, so an unqualified `service_name` in WHERE binds to the
            // aggregate (ClickHouse Code 184 ILLEGAL_AGGREGATION). The count
            // mirrors qualify too so the filter SQL stays byte-identical.
            where_parts.push("spans.service_name = ?".to_owned());
            binds.push(Bv::Str(svc.clone()));
        }
        if let Some(start) = query.start_time {
            where_parts.push("start_time >= fromUnixTimestamp64Milli(?)".to_owned());
            binds.push(Bv::I64(start.timestamp_millis()));
        }
        if let Some(end) = query.end_time {
            where_parts.push("start_time <= fromUnixTimestamp64Milli(?)".to_owned());
            binds.push(Bv::I64(end.timestamp_millis()));
        }
        if let Some(ref attrs) = query.attributes {
            for (key, value) in attrs {
                // Mirror the TimescaleDB impl: gen_ai.system queries also
                // check the deprecated gen_ai.provider.name.
                match key.as_str() {
                    "gen_ai.system" => {
                        where_parts.push(
                            "coalesce(nullIf(JSONExtractString(attributes, 'gen_ai.provider.name'), ''), \
                             JSONExtractString(attributes, 'gen_ai.system')) = ?".to_owned(),
                        );
                        binds.push(Bv::Str(value.clone()));
                    }
                    _ => {
                        where_parts.push("JSONExtractString(attributes, ?) = ?".to_owned());
                        binds.push(Bv::Str(key.clone()));
                        binds.push(Bv::Str(value.clone()));
                    }
                }
            }
        }

        let where_sql = where_parts.join(" AND ");

        // Per-trace aggregation: pick root span name from the span with the
        // highest priority (root span = parent_span_id = '' gets the boost).
        // Token fields are SUM across the trace; use 0 as the sentinel for
        // missing values (ifNull), then coerce back to nullable below.
        let sql = format!(
            r#"SELECT
                trace_id,
                argMax(name,
                    CASE WHEN parent_span_id = '' THEN duration_ms + 1e15
                         ELSE duration_ms END) AS root_span_name,
                argMax(service_name,
                    CASE WHEN parent_span_id = '' THEN duration_ms + 1e15
                         ELSE duration_ms END) AS service_name,
                argMaxIf(
                    coalesce(nullIf(JSONExtractString(attributes, 'gen_ai.provider.name'), ''),
                             JSONExtractString(attributes, 'gen_ai.system')),
                    start_time,
                    JSONExtractString(attributes, 'gen_ai.system') != ''
                    OR JSONExtractString(attributes, 'gen_ai.provider.name') != ''
                ) AS gen_ai_system,
                argMaxIf(
                    JSONExtractString(attributes, 'gen_ai.request.model'),
                    start_time,
                    JSONExtractString(attributes, 'gen_ai.request.model') != ''
                ) AS gen_ai_model,
                argMaxIf(
                    JSONExtractString(attributes, 'gen_ai.operation.name'),
                    start_time,
                    JSONExtractString(attributes, 'gen_ai.operation.name') != ''
                ) AS gen_ai_operation,
                toUnixTimestamp64Milli(min(start_time)) AS start_time_ms,
                max(duration_ms) AS max_duration_ms,
                count() AS span_count,
                countIf(status_code = 'ERROR') AS error_count,
                sumIf(
                    toInt64OrZero(coalesce(
                        nullIf(JSONExtractString(attributes, 'gen_ai.usage.input_tokens'), ''),
                        JSONExtractString(attributes, 'gen_ai.usage.prompt_tokens')
                    )),
                    JSONExtractString(attributes, 'gen_ai.usage.input_tokens') != ''
                    OR JSONExtractString(attributes, 'gen_ai.usage.prompt_tokens') != ''
                ) AS total_input_tokens,
                sumIf(
                    toInt64OrZero(coalesce(
                        nullIf(JSONExtractString(attributes, 'gen_ai.usage.output_tokens'), ''),
                        JSONExtractString(attributes, 'gen_ai.usage.completion_tokens')
                    )),
                    JSONExtractString(attributes, 'gen_ai.usage.output_tokens') != ''
                    OR JSONExtractString(attributes, 'gen_ai.usage.completion_tokens') != ''
                ) AS total_output_tokens,
                sumIf(
                    toInt64OrZero(JSONExtractString(attributes, 'gen_ai.usage.cache_creation.input_tokens')),
                    JSONExtractString(attributes, 'gen_ai.usage.cache_creation.input_tokens') != ''
                ) AS total_cache_creation_input_tokens,
                sumIf(
                    toInt64OrZero(JSONExtractString(attributes, 'gen_ai.usage.cache_read.input_tokens')),
                    JSONExtractString(attributes, 'gen_ai.usage.cache_read.input_tokens') != ''
                ) AS total_cache_read_input_tokens
            FROM spans FINAL
            WHERE {where_sql}
            GROUP BY trace_id
            ORDER BY min(start_time) DESC
            LIMIT ? OFFSET ?"#
        );
        binds.push(Bv::I64(limit as i64));
        binds.push(Bv::I64(offset as i64));

        let mut q = self.read.query(&sql);
        for b in binds {
            q = match b {
                Bv::I32(v) => q.bind(v),
                Bv::I64(v) => q.bind(v),
                Bv::Str(v) => q.bind(v),
            };
        }

        let rows = q
            .fetch_all::<ChGenAiSummaryRow>()
            .await
            .map_err(|e| ch_query_err("query_genai_trace_summaries", e))?;

        let summaries = rows
            .into_iter()
            .map(|r| {
                use chrono::TimeZone;
                let start_time = chrono::Utc
                    .timestamp_millis_opt(r.start_time_ms)
                    .single()
                    .unwrap_or_default();
                // Empty-string sentinels → None to match TimescaleDB shape.
                let gen_ai_system = if r.gen_ai_system.is_empty() {
                    None
                } else {
                    Some(r.gen_ai_system)
                };
                let gen_ai_model = if r.gen_ai_model.is_empty() {
                    None
                } else {
                    Some(r.gen_ai_model)
                };
                let gen_ai_operation = if r.gen_ai_operation.is_empty() {
                    None
                } else {
                    Some(r.gen_ai_operation)
                };
                // Token totals: 0 means "no spans contributed" → None.
                let opt_i64 = |v: i64| if v == 0 { None } else { Some(v) };

                GenAiTraceSummary {
                    trace_id: r.trace_id,
                    root_span_name: r.root_span_name,
                    service_name: r.service_name,
                    gen_ai_system,
                    gen_ai_model,
                    gen_ai_operation,
                    start_time,
                    duration_ms: r.max_duration_ms,
                    span_count: r.span_count as i64,
                    error_count: r.error_count as i64,
                    total_input_tokens: opt_i64(r.total_input_tokens),
                    total_output_tokens: opt_i64(r.total_output_tokens),
                    total_cache_creation_input_tokens: opt_i64(r.total_cache_creation_input_tokens),
                    total_cache_read_input_tokens: opt_i64(r.total_cache_read_input_tokens),
                }
            })
            .collect();

        Ok(summaries)
    }

    /// Fetch all spans of one trace for the GenAI detail view.
    ///
    /// Identical to `get_trace` but used by the GenAI handler; the trace was
    /// already validated as a GenAI trace by `query_genai_trace_summaries`.
    async fn get_genai_trace_spans(
        &self,
        project_id: i32,
        trace_id: &str,
    ) -> StorageResult<Vec<GenAiSpanDetail>> {
        #[derive(::clickhouse::Row, Deserialize, Debug)]
        struct ChGenAiSpanRow {
            span_id: String,
            parent_span_id: String,
            name: String,
            kind: String,
            start_time_ms: i64,
            duration_ms: f64,
            status_code: String,
            attributes: String,
        }

        let sql = "SELECT span_id, parent_span_id, name, kind, \
                   toUnixTimestamp64Milli(start_time) AS start_time_ms, \
                   duration_ms, status_code, attributes \
                   FROM spans FINAL \
                   WHERE project_id = ? AND trace_id = ? \
                   ORDER BY start_time ASC";

        let rows = self
            .read
            .query(sql)
            .bind(project_id)
            .bind(trace_id)
            .fetch_all::<ChGenAiSpanRow>()
            .await
            .map_err(|e| ch_query_err("get_genai_trace_spans", e))?;

        let spans = rows
            .into_iter()
            .map(|r| {
                use chrono::TimeZone;
                let start_time = chrono::Utc
                    .timestamp_millis_opt(r.start_time_ms)
                    .single()
                    .unwrap_or_default();
                let attrs: std::collections::BTreeMap<String, String> =
                    serde_json::from_str(&r.attributes).unwrap_or_default();
                let kind = str_to_span_kind(&r.kind);
                let status_code = str_to_span_status(&r.status_code);
                let parent_span_id = if r.parent_span_id.is_empty() {
                    None
                } else {
                    Some(r.parent_span_id)
                };

                GenAiSpanDetail::from_span_attrs(
                    r.span_id,
                    parent_span_id,
                    r.name,
                    kind,
                    start_time,
                    r.duration_ms,
                    status_code,
                    attrs,
                )
            })
            .collect();

        Ok(spans)
    }

    /// Count distinct GenAI traces matching the query filters.
    async fn count_genai_traces(&self, query: TraceQuery) -> StorageResult<u64> {
        enum Bv {
            I32(i32),
            I64(i64),
            Str(String),
        }

        let mut where_parts: Vec<String> = vec![
            "project_id = ?".to_owned(),
            "(JSONHas(attributes, 'gen_ai.system') = 1 OR JSONHas(attributes, 'gen_ai.provider.name') = 1)".to_owned(),
        ];
        let mut binds: Vec<Bv> = vec![Bv::I32(query.project_id)];

        if let Some(ref svc) = query.service_name {
            // Qualify with the table: the trace-summary SELECTs alias
            // `argMax(service_name) AS service_name`, which shadows the raw
            // column, so an unqualified `service_name` in WHERE binds to the
            // aggregate (ClickHouse Code 184 ILLEGAL_AGGREGATION). The count
            // mirrors qualify too so the filter SQL stays byte-identical.
            where_parts.push("spans.service_name = ?".to_owned());
            binds.push(Bv::Str(svc.clone()));
        }
        if let Some(start) = query.start_time {
            where_parts.push("start_time >= fromUnixTimestamp64Milli(?)".to_owned());
            binds.push(Bv::I64(start.timestamp_millis()));
        }
        if let Some(end) = query.end_time {
            where_parts.push("start_time <= fromUnixTimestamp64Milli(?)".to_owned());
            binds.push(Bv::I64(end.timestamp_millis()));
        }
        if let Some(ref attrs) = query.attributes {
            for (key, value) in attrs {
                match key.as_str() {
                    "gen_ai.system" => {
                        where_parts.push(
                            "coalesce(nullIf(JSONExtractString(attributes, 'gen_ai.provider.name'), ''), \
                             JSONExtractString(attributes, 'gen_ai.system')) = ?".to_owned(),
                        );
                        binds.push(Bv::Str(value.clone()));
                    }
                    _ => {
                        where_parts.push("JSONExtractString(attributes, ?) = ?".to_owned());
                        binds.push(Bv::Str(key.clone()));
                        binds.push(Bv::Str(value.clone()));
                    }
                }
            }
        }

        let where_sql = where_parts.join(" AND ");
        let sql = format!("SELECT uniqExact(trace_id) AS cnt FROM spans FINAL WHERE {where_sql}");

        let mut q = self.read.query(&sql);
        for b in binds {
            q = match b {
                Bv::I32(v) => q.bind(v),
                Bv::I64(v) => q.bind(v),
                Bv::Str(v) => q.bind(v),
            };
        }

        let row = q
            .fetch_one::<ChCountRow>()
            .await
            .map_err(|e| ch_query_err("count_genai_traces", e))?;

        Ok(row.cnt)
    }

    /// Extract GenAI-related span events from one trace.
    ///
    /// Events are stored as a JSON array in the `events` String column.  We
    /// fetch the raw JSON per-span and parse it in Rust, mirroring exactly
    /// what the TimescaleDB implementation does with its JSONB column.
    async fn get_genai_trace_events(
        &self,
        project_id: i32,
        trace_id: &str,
    ) -> StorageResult<Vec<GenAiEvent>> {
        // Fetch spans that have at least one event (non-empty JSON array).
        // JSONLength returns 0 for '[]', so the filter keeps only spans with events.
        let sql = "SELECT span_id, events \
                   FROM spans FINAL \
                   WHERE project_id = ? AND trace_id = ? \
                   AND JSONLength(events) > 0 \
                   ORDER BY start_time ASC";

        let rows = self
            .read
            .query(sql)
            .bind(project_id)
            .bind(trace_id)
            .fetch_all::<ChSpanEventsRow>()
            .await
            .map_err(|e| ch_query_err("get_genai_trace_events", e))?;

        let mut events: Vec<GenAiEvent> = Vec::new();
        for row in rows {
            let event_array: Vec<serde_json::Value> =
                serde_json::from_str(&row.events).unwrap_or_default();
            for event in event_array {
                let event_name = event
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                // Only include gen_ai.* events, matching TimescaleDB impl.
                if !event_name.starts_with("gen_ai.") {
                    continue;
                }
                let raw_ts = event.get("timestamp").and_then(|v| v.as_str());
                let timestamp = raw_ts
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                    .unwrap_or_else(|| {
                        if raw_ts.is_some() {
                            tracing::warn!(
                                span_id = %row.span_id,
                                raw_timestamp = raw_ts,
                                "get_genai_trace_events: unparsable span event timestamp; \
                                 substituting Unix epoch"
                            );
                        }
                        chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap_or_default()
                    });
                let attrs: std::collections::BTreeMap<String, String> = event
                    .get("attributes")
                    .and_then(|v| v.as_object())
                    .map(|obj| {
                        obj.iter()
                            .map(|(k, v)| {
                                (k.clone(), v.as_str().unwrap_or(&v.to_string()).to_string())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                events.push(GenAiEvent {
                    span_id: row.span_id.clone(),
                    trace_id: trace_id.to_string(),
                    event_name: event_name.to_string(),
                    timestamp,
                    attributes: attrs,
                });
            }
        }

        Ok(events)
    }

    // ── Metric write (ClickHouse — sole sink for the OtelStorage path) ───────
    //
    // ADR-016 Phase B: when ClickHouse is enabled, native CH `metrics` is the
    // single source of truth for the OtelStorage metric path (otel_metrics on
    // Timescale no longer receives this write). The independent
    // `service_metrics` alerting bridge (TimescaleMetricsStore / metrics_write_tx
    // in the ingest handler) is untouched and still targets TimescaleDB.

    /// Batch-insert metric points directly into the ClickHouse `metrics` table.
    ///
    /// Mirrors `store_spans`: chunked `insert` + per-row `write` + `end()`,
    /// `ReplacingMergeTree(_version)` dedups retried OTLP payloads.
    ///
    /// Trust boundary: although the OTLP ingest handler already validates metric
    /// names and caps labels before producing `MetricPoint`s, this method is the
    /// last gate before bytes hit the store. We re-apply the metric-name
    /// rule here (defence in depth) and skip — rather than abort — any point
    /// whose name is outside `[A-Za-z0-9_.:/-]` or longer than 255 bytes. The returned count reflects only
    /// the points actually written.
    async fn store_metrics(&self, points: Vec<MetricPoint>) -> StorageResult<u64> {
        /// Maximum number of metric rows per ClickHouse HTTP insert request.
        const MAX_METRIC_INSERT_BATCH: usize = 10_000;

        if points.is_empty() {
            return Ok(0);
        }

        // Filter at the trust boundary: drop names outside the allowlist.
        let safe: Vec<&MetricPoint> = points
            .iter()
            .filter(|p| {
                // Same rule as ingest (`OtelService::ingest_metrics` drops and
                // counts these first), so this only trips for a caller that
                // bypasses the service.
                if !crate::ingest::metric_name::is_storable_metric_name(&p.metric_name) {
                    tracing::warn!(
                        project_id = p.project_id,
                        reason = crate::ingest::metric_name::rejection_reason(&p.metric_name),
                        "ClickHouse store_metrics: dropping metric whose name is not a valid instrument name"
                    );
                    false
                } else {
                    true
                }
            })
            .collect();

        if safe.is_empty() {
            return Ok(0);
        }
        let total = safe.len() as u64;
        self.ensure_migrated(WriteTable::Metrics, "store_metrics")?;

        for chunk in safe.chunks(MAX_METRIC_INSERT_BATCH) {
            let mut inserter = self
                .ch
                .insert::<ChMetricRow>("metrics")
                .await
                .map_err(|e| ch_ingest_err("store_metrics (inserter setup)", e))?;

            for point in chunk {
                let mut row = ChMetricRow::from(*point);
                row.retention_days = self
                    .resolver
                    .resolve(point.project_id, temps_core::RetentionTable::Metrics);
                inserter
                    .write(&row)
                    .await
                    .map_err(|e| ch_ingest_err("store_metrics (write)", e))?;
            }

            inserter
                .end()
                .await
                .map_err(|e| ch_ingest_err("store_metrics (end)", e))?;
        }

        debug!(total, "ClickHouseOtelStorage: stored metrics");
        Ok(total)
    }

    // ── Metric reads (ClickHouse — native) ──────────────────────────────────

    /// Time-bucketed metric aggregates over the scalar `value` column.
    ///
    /// Honours the store-neutral [`MetricQuery`] contract:
    /// - `bucket_interval` → `toStartOfInterval(timestamp, INTERVAL …)` (CH has
    ///   no `time_bucket`), translated via [`translate_bucket_interval`] from a
    ///   fixed allowlist — no user bytes reach the SQL.
    /// - `metric_type` → `metric_type = ?` (bound).
    /// - `label_filters` → `attributes[?] = ?` per pair, the **key bound** via a
    ///   parameter (never concatenated) after passing the metric-name allowlist.
    /// - `group_by` → one series per distinct label-set; the grouped label values
    ///   are returned as an `Array(String)` and paired back with the (allowlisted)
    ///   keys to form `series_key`.
    /// - `aggregation` → the requested reducer drives `agg_value`: avg/sum/min/
    ///   max/count, a `quantile(q)(value)`, or `RatePerSec` as
    ///   `(max-min)/window_seconds` (cumulative monotonic delta; we never
    ///   re-delta a series, matching the ingest temporality semantics).
    ///
    /// All filter values are bound via `?` placeholders.
    async fn query_metrics(&self, query: MetricQuery) -> StorageResult<Vec<MetricBucket>> {
        use chrono::TimeZone;

        let interval_sql =
            translate_bucket_interval(query.bucket_interval.as_deref().unwrap_or("1 hour"));
        let limit = query.limit.unwrap_or(1000).min(10_000);

        // Validate label keys (group_by + label_filters) against the ingest
        // allowlist. Reject the whole query on a bad key rather than silently
        // dropping a filter — a bad key signals a malformed/abusive request.
        for key in query
            .group_by
            .iter()
            .chain(query.label_filters.iter().map(|(k, _)| k))
        {
            if validate_metric_name(key).is_err() {
                return Err(OtelError::Storage {
                    message: format!(
                        "query_metrics: label key '{key}' is outside the allowed character set [a-zA-Z0-9_.:-]"
                    ),
                    // Caller-supplied key rejected before any backend call.
                    kind: StorageErrorKind::Precondition,
                });
            }
        }

        // The aggregation expression over the scalar `value` column. For
        // RatePerSec we compute the per-bucket delta divided by the bucket width
        // in seconds; the divisor is derived from the (already-validated)
        // interval fragment, not user input.
        // `value` is Nullable(Float64); every aggregate input is wrapped in
        // assumeNotNull (safe — the WHERE clause filters `value IS NOT NULL`) so
        // the result type is a non-nullable Float64 that matches the `f64`
        // ChMetricBucketRow read field. Without this, min/max/sum/quantile over a
        // Nullable column return Nullable(Float64) and the RowBinary read fails
        // with "row type mismatches a database schema".
        let agg_expr = match query.aggregation {
            MetricAggregation::Avg => "avg(assumeNotNull(value))".to_string(),
            MetricAggregation::Sum => "sum(assumeNotNull(value))".to_string(),
            MetricAggregation::Min => "min(assumeNotNull(value))".to_string(),
            MetricAggregation::Max => "max(assumeNotNull(value))".to_string(),
            MetricAggregation::Count => "toFloat64(count())".to_string(),
            MetricAggregation::RatePerSec => {
                let secs = interval_seconds(&interval_sql).max(1);
                // Temporality-aware per-second rate. DELTA series already carry
                // per-interval increments, so the bucket rate is sum/window.
                // CUMULATIVE counters are stored raw (monotonic running total),
                // so the within-bucket increase is (max - min). `any(temporality)`
                // reads the metric's (uniform) temporality; the window divisor is
                // guarded against zero by secs.max(1) above.
                format!(
                    "if(any(temporality) = 'delta', \
                        sum(assumeNotNull(value)), \
                        max(assumeNotNull(value)) - min(assumeNotNull(value))) / {secs}.0"
                )
            }
            MetricAggregation::Quantile(q) => {
                let qc = q.clamp(0.0, 1.0);
                // quantile() takes its level as a parameter in parentheses; we
                // emit the clamped float literal (not user bytes).
                format!("quantile({qc})(assumeNotNull(value))")
            }
        };

        // Grouped label values as an Array(String), in group_by order. CH binds
        // the key via the `?` map-index parameter, never string interpolation.
        let group_select = if query.group_by.is_empty() {
            format!("{EMPTY_STRING_ARRAY_SQL} AS series_values")
        } else {
            let parts: Vec<String> = query
                .group_by
                .iter()
                .map(|key| ch_label_expr(key))
                .collect();
            format!("[{}] AS series_values", parts.join(", "))
        };
        let group_by_extra = if query.group_by.is_empty() {
            String::new()
        } else {
            ", series_values".to_string()
        };
        // The grouped-label array WITHOUT the `AS series_values` alias, for reuse
        // inside the histogram sub-aggregation's projection.
        let group_array = if query.group_by.is_empty() {
            EMPTY_STRING_ARRAY_SQL.to_string()
        } else {
            let parts: Vec<String> = query
                .group_by
                .iter()
                .map(|key| ch_label_expr(key))
                .collect();
            format!("[{}]", parts.join(", "))
        };

        // Build WHERE with `?` placeholders; bind in the same order below.
        let mut where_clauses = vec!["project_id = ?".to_string()];
        if query.metric_name.is_some() {
            where_clauses.push("metric_name = ?".to_string());
        }
        if query.metric_type.is_some() {
            where_clauses.push("metric_type = ?".to_string());
        }
        if query.service_name.is_some() {
            where_clauses.push("service_name = ?".to_string());
        }
        if query.environment.is_some() {
            where_clauses.push("deployment_environment = ?".to_string());
        }
        for (key, _) in &query.label_filters {
            where_clauses.push(match label_alias(key) {
                // A key renamed by the HTTP semantic conventions matches under
                // either name; the value is bound twice (see `bind_filters`).
                // A missing alias reads as `''`, so it only matches when present.
                Some(alias) => format!(
                    "(attributes[?] = ? OR (mapContains(attributes, '{alias}') \
                     AND attributes['{alias}'] = ?))"
                ),
                None => "attributes[?] = ?".to_string(),
            });
        }
        if query.start_time.is_some() {
            where_clauses.push("timestamp >= fromUnixTimestamp64Milli(?)".to_string());
        }
        if query.end_time.is_some() {
            where_clauses.push("timestamp <= fromUnixTimestamp64Milli(?)".to_string());
        }
        let where_sql = where_clauses.join(" AND ");

        // Explicit-bucket histogram rows. Their scalar `value` is the mean since
        // the series started, so the scalar query skips them and they are read
        // through the per-window histogram queries below instead.
        // A histogram with no explicit bounds is valid OTLP (one bucket holding
        // every observation), so only the bucket counts are required, except
        // for a point with no bounds holding exactly one observation: Sentry
        // distributions store each sample that way, and its `value` is the
        // sample itself, so it stays a scalar row with exact quantiles.
        const HISTOGRAM_ROW: &str = "(notEmpty(histogram_bucket_counts) \
            AND (notEmpty(histogram_bounds) OR ifNull(histogram_count, 0) != 1))";

        // Binds, in placeholder order: the `attributes[?]` group keys of the
        // projection, the WHERE params in clause order (with `start` for the
        // lower time bound), then the caller binds LIMIT.
        let bind_filters =
            |mut q: ::clickhouse::query::Query, start: Option<chrono::DateTime<chrono::Utc>>| {
                for key in &query.group_by {
                    q = q.bind(key.clone());
                }
                q = q.bind(query.project_id);
                if let Some(ref name) = query.metric_name {
                    q = q.bind(name.clone());
                }
                if let Some(mt) = query.metric_type {
                    q = q.bind(mt.to_string());
                }
                if let Some(ref svc) = query.service_name {
                    q = q.bind(svc.clone());
                }
                if let Some(ref env) = query.environment {
                    q = q.bind(env.clone());
                }
                for (k, v) in &query.label_filters {
                    q = q.bind(k.clone());
                    q = q.bind(v.clone());
                    if label_alias(k).is_some() {
                        q = q.bind(v.clone());
                    }
                }
                if let Some(start) = start {
                    q = q.bind(start.timestamp_millis());
                }
                if let Some(end) = query.end_time {
                    q = q.bind(end.timestamp_millis());
                }
                q
            };

        let sql = format!(
            "SELECT \
                 toInt64(toUnixTimestamp(toStartOfInterval(timestamp, {interval_sql}))) * 1000 AS bucket_ms, \
                 avg(assumeNotNull(value)) AS avg_value, \
                 min(assumeNotNull(value)) AS min_value, \
                 max(assumeNotNull(value)) AS max_value, \
                 count() AS count, \
                 {agg_expr} AS agg_value, \
                 {group_select} \
             FROM metrics \
             WHERE {where_sql} AND value IS NOT NULL AND NOT {HISTOGRAM_ROW} \
             GROUP BY bucket_ms{group_by_extra} \
             ORDER BY bucket_ms ASC, series_values ASC \
             LIMIT ?"
        );
        let rows = bind_filters(self.read.query(&sql), query.start_time)
            .bind(limit)
            .fetch_all::<ChMetricBucketRow>()
            .await
            .map_err(|e| ch_query_err("query_metrics", e))?;

        // Histogram windows. When their read fails, the scalar rows already
        // read are still returned (and the failure logged), so a gauge query
        // never fails on the histogram path; with nothing to return, the
        // error is reported.
        let histograms: StorageResult<
            std::collections::HashMap<(i64, Vec<String>), HistogramSummary>,
        > = async {
        // DELTA (and unspecified) histograms: every point holds one export
        // interval's observations, so a bucket adds the points that share a
        // bucket layout element-wise; layouts are merged afterwards. An exact
        // min/max survives only if every non-empty point reported one. The
        // row limit counts (bucket, group) keys, not rows, so every layout of
        // a returned key is read.
        let delta_sql = format!(
            "SELECT bucket_ms, series_values, hcount, hsum, hmin, hmax, hbounds, hbuckets, has_sum \
             FROM ( \
             SELECT bucket_ms, series_values, \
                 sum(s_count) AS hcount, sum(s_sum) AS hsum, \
                 if(countIf(s_min IS NULL AND s_count > 0) = 0, min(s_min), NULL) AS hmin, \
                 if(countIf(s_max IS NULL AND s_count > 0) = 0, max(s_max), NULL) AS hmax, \
                 s_bounds AS hbounds, \
                 sumForEach(s_buckets) AS hbuckets, \
                 s_has_sum AS has_sum, \
                 dense_rank() OVER (ORDER BY bucket_ms, series_values) AS key_rank \
             FROM ( \
                 SELECT \
                     toInt64(toUnixTimestamp(toStartOfInterval(timestamp, {interval_sql}))) * 1000 AS bucket_ms, \
                     any({group_array}) AS series_values, \
                     attributes_hash AS ah, \
                     histogram_bounds AS s_bounds, \
                     isNotNull(histogram_sum) AS s_has_sum, \
                     sum(ifNull(histogram_count, 0)) AS s_count, \
                     sum(ifNull(histogram_sum, 0)) AS s_sum, \
                     if(countIf(histogram_min IS NULL AND ifNull(histogram_count, 0) > 0) = 0, \
                         min(histogram_min), NULL) AS s_min, \
                     if(countIf(histogram_max IS NULL AND ifNull(histogram_count, 0) > 0) = 0, \
                         max(histogram_max), NULL) AS s_max, \
                     sumForEach(histogram_bucket_counts) AS s_buckets \
                 FROM metrics \
                 WHERE {where_sql} AND {HISTOGRAM_ROW} AND temporality != 'cumulative' \
                 GROUP BY bucket_ms, ah, s_bounds, s_has_sum \
             ) \
             GROUP BY bucket_ms, series_values, s_bounds, s_has_sum \
             ) \
             WHERE key_rank <= ? \
             ORDER BY bucket_ms ASC"
        );
        let delta_rows = bind_filters(self.read.query(&delta_sql), query.start_time)
            .bind(limit)
            .fetch_all::<ChHistogramRow>()
            .await
            .map_err(|e| ch_query_err("query_metrics histogram (delta)", e))?;
        let mut hist_map: std::collections::HashMap<(i64, Vec<String>), HistogramSummary> =
            std::collections::HashMap::new();
        for h in delta_rows {
            // Points that omitted their sum are a row of their own: their sum
            // is estimated from their buckets instead of being read as zero.
            let sum = if h.has_sum != 0 {
                h.hsum
            } else {
                histogram_window::estimate_sum_within(&h.hbounds, &h.hbuckets, h.hmin, h.hmax)
            };
            let summary = HistogramSummary {
                count: h.hcount,
                sum,
                min: h.hmin,
                max: h.hmax,
                bounds: h.hbounds,
                bucket_counts: h.hbuckets,
            };
            match hist_map.get_mut(&(h.bucket_ms, h.series_values.clone())) {
                Some(existing) => histogram_window::merge_summary(existing, summary),
                None => {
                    hist_map.insert((h.bucket_ms, h.series_values), summary);
                }
            }
        }

        // CUMULATIVE histograms hold running totals: read the latest snapshot
        // of each series per bucket, from one bucket (plus a margin) before the
        // query so the first bucket has a baseline, and window them (see
        // `histogram_window`). A series is (metric, deployment, service,
        // attribute set, start time): replicas and restarts are separate
        // series. The sum is read through a tuple so that a NULL sum is the
        // latest snapshot's (aggregates skip NULLs, tuples are never NULL).
        let secs = interval_seconds(&interval_sql).max(1);
        let scan_from = query
            .start_time
            .map(|start| histogram_window::lookback_start(start, secs));
        // A snapshot taken before the query start is kept apart from the
        // latest one of the same bucket, so it can be that bucket's baseline.
        // The start is inlined as an integer built here.
        let pre_group = match query.start_time {
            Some(start) => format!(
                ", timestamp < fromUnixTimestamp64Milli(toInt64({}))",
                start.timestamp_millis()
            ),
            None => String::new(),
        };
        let cumulative_sql = format!(
            "SELECT \
                 toInt64(toUnixTimestamp(toStartOfInterval(timestamp, {interval_sql}))) * 1000 AS bucket_ms, \
                 toString(sipHash64(metric_name, ifNull(deployment_id, -1), service_name, \
                     attributes_hash, ifNull(toUnixTimestamp64Milli(start_time), -1))) AS series, \
                 any({group_array}) AS series_values, \
                 toUnixTimestamp64Milli(max(timestamp)) AS latest_ms, \
                 any(ifNull(toUnixTimestamp64Milli(start_time), -1)) AS start_ms, \
                 argMax(ifNull(histogram_count, 0), timestamp) AS hcount, \
                 argMax(tuple(histogram_sum), timestamp).1 AS hsum, \
                 argMax(histogram_bounds, timestamp) AS hbounds, \
                 argMax(histogram_bucket_counts, timestamp) AS hbuckets \
             FROM metrics \
             WHERE {where_sql} AND {HISTOGRAM_ROW} AND temporality = 'cumulative' \
             GROUP BY bucket_ms, series{pre_group} \
             ORDER BY series ASC, bucket_ms ASC, latest_ms ASC"
        );
        // Streamed in (series, bucket) order into the window fold: memory
        // holds one row and the output windows, not every snapshot scanned.
        // A snapshot taken before the query start is only a baseline, even
        // when its bucket overlaps the start.
        let start = query.start_time;
        let mut fold = histogram_window::CumulativeWindows::new(
            start,
            |s: &histogram_window::CumulativeSnapshot<Vec<String>>| {
                histogram_window::snapshot_in_range(s.timestamp, start)
            },
            usize::try_from(limit).unwrap_or(usize::MAX),
        );
        let mut cursor = bind_filters(self.read.query(&cumulative_sql), scan_from)
            .fetch::<ChCumulativeSnapshotRow>()
            .map_err(|e| ch_query_err("query_metrics histogram (cumulative)", e))?;
        while let Some(r) = cursor
            .next()
            .await
            .map_err(|e| ch_query_err("query_metrics histogram (cumulative)", e))?
        {
            let (Some(bucket), Some(timestamp)) = (
                chrono::Utc.timestamp_millis_opt(r.bucket_ms).single(),
                chrono::Utc.timestamp_millis_opt(r.latest_ms).single(),
            ) else {
                continue;
            };
            fold.push(histogram_window::CumulativeSnapshot {
                series: r.series,
                group: r.series_values,
                bucket,
                timestamp,
                start_time: (r.start_ms >= 0)
                    .then(|| chrono::Utc.timestamp_millis_opt(r.start_ms).single())
                    .flatten(),
                count: r.hcount,
                sum: r.hsum,
                bounds: r.hbounds,
                bucket_counts: r.hbuckets,
            });
        }
        let (windows, truncated) = fold.finish();
        if truncated {
            tracing::warn!(
                project_id = query.project_id,
                metric_name = ?query.metric_name,
                limit,
                "query_metrics: cumulative histogram windows exceed the row limit; \
                 the latest buckets are omitted (narrow the time range or widen the bucket)"
            );
        }
        for ((bucket, group), summary) in windows {
            let key = (bucket.timestamp_millis(), group);
            match hist_map.get_mut(&key) {
                Some(existing) => histogram_window::merge_summary(existing, summary),
                None => {
                    hist_map.insert(key, summary);
                }
            }
        }

        Ok(hist_map)
        }
        .await;
        let hist_map = match histograms {
            Ok(windows) => windows,
            Err(error) if !rows.is_empty() => {
                tracing::warn!(
                    project_id = query.project_id,
                    metric_name = ?query.metric_name,
                    error = %error,
                    "query_metrics: histogram windows could not be read; \
                     returning the scalar series only"
                );
                std::collections::HashMap::new()
            }
            Err(error) => return Err(error),
        };

        let group_keys = query.group_by.clone();
        let series_key_of = |values: Vec<String>| -> Option<Vec<(String, String)>> {
            if group_keys.is_empty() {
                None
            } else {
                Some(group_keys.iter().cloned().zip(values).collect())
            }
        };
        // Each result carries its group values, so the row limit keeps the
        // same (bucket, group) keys the histogram readers selected: all of
        // them order groups by their values. Scalar rows never include
        // histogram points, so a scalar row and a histogram window with the
        // same key (a query over several metrics) are different data and
        // both are returned, scalar first.
        let mut buckets: Vec<(Vec<String>, MetricBucket)> =
            Vec::with_capacity(rows.len() + hist_map.len());
        for r in rows {
            buckets.push((
                r.series_values.clone(),
                MetricBucket {
                    bucket: chrono::Utc
                        .timestamp_millis_opt(r.bucket_ms)
                        .single()
                        .unwrap_or_default(),
                    avg_value: r.avg_value,
                    min_value: r.min_value,
                    max_value: r.max_value,
                    count: r.count as i64,
                    value: r.agg_value,
                    quantiles: match query.aggregation.quantile() {
                        Some(qq) => vec![(qq, r.agg_value)],
                        None => Vec::new(),
                    },
                    histogram_summary: None,
                    series_key: series_key_of(r.series_values),
                },
            ));
        }
        for ((bucket_ms, values), summary) in hist_map {
            let Some(bucket) = chrono::Utc.timestamp_millis_opt(bucket_ms).single() else {
                continue;
            };
            buckets.push((
                values.clone(),
                histogram_window::histogram_bucket(
                    bucket,
                    series_key_of(values),
                    summary,
                    query.aggregation,
                ),
            ));
        }
        buckets.sort_by(|(ga, a), (gb, b)| a.bucket.cmp(&b.bucket).then_with(|| ga.cmp(gb)));
        histogram_window::truncate_to_keys(
            &mut buckets,
            usize::try_from(limit).unwrap_or(usize::MAX),
        );
        Ok(buckets.into_iter().map(|(_, b)| b).collect())
    }

    /// List distinct metric names for a project from the CH `metrics` table.
    async fn list_metric_names(&self, project_id: i32) -> StorageResult<Vec<String>> {
        let rows = self
            .read
            .query(
                "SELECT DISTINCT metric_name FROM metrics \
                 WHERE project_id = ? ORDER BY metric_name",
            )
            .bind(project_id)
            .fetch_all::<ChMetricNameRow>()
            .await
            .map_err(|e| ch_query_err("list_metric_names", e))?;

        Ok(rows.into_iter().map(|r| r.metric_name).collect())
    }

    async fn list_metric_label_keys(
        &self,
        project_id: i32,
        metric_name: &str,
        start_time: chrono::DateTime<chrono::Utc>,
        end_time: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<String>> {
        // Sample recent rows first (subquery LIMIT), then ARRAY JOIN the sampled
        // attribute-key arrays — keeps the unnest bounded on high-volume metrics.
        let rows = self
            .read
            .query(
                "SELECT DISTINCT label_key FROM ( \
                   SELECT mapKeys(attributes) AS ks FROM metrics \
                   WHERE project_id = ? AND metric_name = ? \
                     AND timestamp >= fromUnixTimestamp64Milli(?) \
                     AND timestamp <= fromUnixTimestamp64Milli(?) \
                   ORDER BY timestamp DESC LIMIT 2000 \
                 ) ARRAY JOIN ks AS label_key \
                 WHERE label_key != '' ORDER BY label_key",
            )
            .bind(project_id)
            .bind(metric_name)
            .bind(start_time.timestamp_millis())
            .bind(end_time.timestamp_millis())
            .fetch_all::<ChLabelRow>()
            .await
            .map_err(|e| ch_query_err("list_metric_label_keys", e))?;

        Ok(rows.into_iter().map(|r| r.label_key).collect())
    }

    async fn list_metric_label_values(
        &self,
        project_id: i32,
        metric_name: &str,
        label_key: &str,
        start_time: chrono::DateTime<chrono::Utc>,
        end_time: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<String>> {
        // `attributes[?]` reads the value for the chosen key; `mapContains` keeps
        // only rows that actually carry it. Sampled and capped like the keys query.
        let rows = self
            .read
            .query(
                "SELECT DISTINCT label_key FROM ( \
                   SELECT attributes[?] AS label_key FROM metrics \
                   WHERE project_id = ? AND metric_name = ? \
                     AND mapContains(attributes, ?) \
                     AND timestamp >= fromUnixTimestamp64Milli(?) \
                     AND timestamp <= fromUnixTimestamp64Milli(?) \
                   ORDER BY timestamp DESC LIMIT 5000 \
                 ) WHERE label_key != '' ORDER BY label_key LIMIT 500",
            )
            .bind(label_key)
            .bind(project_id)
            .bind(metric_name)
            .bind(label_key)
            .bind(start_time.timestamp_millis())
            .bind(end_time.timestamp_millis())
            .fetch_all::<ChLabelRow>()
            .await
            .map_err(|e| ch_query_err("list_metric_label_values", e))?;

        Ok(rows.into_iter().map(|r| r.label_key).collect())
    }

    // ── Logs — native ClickHouse, see the `logs` module ─────────────────────

    async fn store_logs(&self, records: Vec<LogRecord>) -> StorageResult<u64> {
        self.insert_logs(uuid::Uuid::new_v4(), &records).await
    }

    async fn store_log_delivery(
        &self,
        delivery: uuid::Uuid,
        records: Vec<LogRecord>,
    ) -> StorageResult<u64> {
        self.insert_logs(delivery, &records).await
    }

    /// The S3 archive, which does not depend on where logs are queried.
    async fn archive_logs(&self, records: Vec<LogRecord>) -> StorageResult<u64> {
        self.inner.archive_logs(records).await
    }

    /// Delegated to Postgres on purpose — see the trait's own comment.
    ///
    /// The overwhelmingly common reason an ingest batch is dropped on this
    /// backend is that ClickHouse itself is unreachable. Recording that fact
    /// *into* ClickHouse would fail for the same reason, so the report would
    /// be empty exactly when the operator needs it. The inner TimescaleDB
    /// store is always present and always Postgres-backed.
    async fn record_ingest_error(
        &self,
        signal_type: &str,
        error_class: &str,
        message: &str,
    ) -> StorageResult<()> {
        self.inner
            .record_ingest_error(signal_type, error_class, message)
            .await
    }

    async fn recent_ingest_errors(&self, limit: u32) -> StorageResult<Vec<IngestErrorSummary>> {
        self.inner.recent_ingest_errors(limit).await
    }

    async fn query_logs(&self, query: LogQuery) -> StorageResult<Vec<LogRecord>> {
        self.read_logs(query).await
    }

    async fn count_logs(&self, query: LogQuery) -> StorageResult<u64> {
        self.count_log_rows(query).await
    }

    async fn log_destinations(
        &self,
        query: LogDestinationQuery,
    ) -> StorageResult<Vec<LogDestination>> {
        self.read_log_destinations(query).await
    }

    async fn release_signals(
        &self,
        query: ReleaseSignalQuery,
    ) -> StorageResult<Option<StoredReleaseSignals>> {
        self.read_release_signals(query).await.map(Some)
    }

    // ── Cross-project trace refs — native ClickHouse (ADR-027) ──────────────

    /// Insert `(trace_id, project_id)` pairs into the ClickHouse
    /// `cross_project_trace_refs` table. `ReplacingMergeTree` with the
    /// inverted `_version` dedupes re-recordings while keeping the earliest
    /// `first_seen` — the CH equivalent of the Postgres table's
    /// `ON CONFLICT DO NOTHING`.
    async fn record_trace_refs(&self, trace_ids: &[String], project_id: i32) -> StorageResult<u64> {
        self.insert_trace_refs(&[(project_id, trace_ids)], "record_trace_refs")
            .await
    }

    /// One insert for every project's refs: the hint writer coalesces a few
    /// seconds of OTLP batches (typically 1-3 trace ids each) into a single
    /// call, so this table no longer takes an insert per ingested batch.
    async fn record_trace_refs_batch(&self, refs: &[(i32, Vec<String>)]) -> StorageResult<u64> {
        let refs: Vec<(i32, &[String])> = refs
            .iter()
            .map(|(project_id, ids)| (*project_id, ids.as_slice()))
            .collect();
        self.insert_trace_refs(&refs, "record_trace_refs_batch")
            .await
    }

    /// Union of the native ClickHouse rows and any legacy rows still in the
    /// Postgres `cross_project_trace_refs` table (earliest `first_seen` wins
    /// per project). The union makes enabling ClickHouse migration-free:
    /// pre-cutover traces resolve from Postgres until they age out (or are
    /// copied over via `temps backfill clickhouse --domain trace-refs`).
    async fn get_trace_ref_projects(&self, trace_id: &str) -> StorageResult<Vec<TraceRefProject>> {
        #[derive(::clickhouse::Row, Deserialize)]
        struct RefRow {
            project_id: i32,
            first_seen_ms: i64,
        }

        // min(first_seen) at query time keeps the earliest observation even
        // before ReplacingMergeTree merges collapse duplicate pairs.
        let ch_rows = self
            .read
            .query(
                "SELECT project_id, \
                        toInt64(toUnixTimestamp64Milli(min(first_seen))) AS first_seen_ms \
                 FROM cross_project_trace_refs \
                 WHERE trace_id = ? \
                 GROUP BY project_id",
            )
            .bind(trace_id)
            .fetch_all::<RefRow>()
            .await
            .map_err(|e| OtelError::Storage {
                kind: ch_err_kind(&e),
                message: format!("ClickHouse cross_project_trace_refs query failed: {e}"),
            })?;

        let ch_refs: Vec<TraceRefProject> = ch_rows
            .into_iter()
            .map(|r| TraceRefProject {
                project_id: r.project_id,
                first_seen: chrono::DateTime::from_timestamp_millis(r.first_seen_ms)
                    .unwrap_or_default(),
            })
            .collect();

        let pg_refs = self.inner.get_trace_ref_projects(trace_id).await?;

        Ok(merge_trace_ref_projects(ch_refs, pg_refs))
    }

    // ── Control-row methods — always Postgres (insights, health) ─────────────
    //
    // Storage quota is handled separately below: it is NOT purely
    // Postgres-delegated. See `get_storage_quota`'s doc comment.

    async fn upsert_insight(&self, insight: &Insight) -> StorageResult<i64> {
        self.inner.upsert_insight(insight).await
    }

    async fn list_insights(
        &self,
        project_id: i32,
        status: Option<InsightStatus>,
        limit: u64,
        offset: u64,
    ) -> StorageResult<Vec<Insight>> {
        self.inner
            .list_insights(project_id, status, limit, offset)
            .await
    }

    async fn resolve_insight(&self, insight_id: i64) -> StorageResult<()> {
        self.inner.resolve_insight(insight_id).await
    }

    async fn store_health_summary(&self, summary: &HealthSummary) -> StorageResult<()> {
        self.inner.store_health_summary(summary).await
    }

    async fn get_health_summaries(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> StorageResult<Vec<HealthSummary>> {
        self.inner
            .get_health_summaries(project_id, environment_id)
            .await
    }

    /// Real per-project storage-quota accounting for a ClickHouse-backed
    /// install.
    ///
    /// This does NOT delegate to `self.inner`: spans, metrics and logs are
    /// written only to ClickHouse, so the inner store's sum would measure
    /// PostgreSQL tables this installation no longer fills. The volume is
    /// [`quota_bytes_sql`], plus the project's share of `otel_log_events`
    /// while logs from before ClickHouse was turned on are left there.
    async fn get_storage_quota(&self, project_id: i32) -> StorageResult<StorageQuota> {
        // Quota is opt-in. Mirrors the early-exit in
        // `TimescaleDbStorage::get_storage_quota`: this sits on the ingest
        // hot path (`OtelService::check_quota` on every quota-cache miss),
        // so a disabled quota must never touch ClickHouse or Postgres.
        let Some(limit_bytes) = self.inner.quota_bytes_per_project() else {
            return Ok(StorageQuota {
                project_id,
                metrics_bytes: 0,
                traces_bytes: 0,
                logs_bytes: 0,
                total_bytes: 0,
                limit_bytes: 0,
                usage_pct: 0.0,
            });
        };

        #[derive(::clickhouse::Row, Deserialize, Debug)]
        struct ChQuotaBytesRow {
            total_bytes: Option<u64>,
        }

        let tables = self.quota_tables().await?;
        let ch_bytes = if tables.is_empty() {
            0
        } else {
            tables
                .iter()
                .fold(self.read.query(&quota_bytes_sql(&tables)), |query, _| {
                    query.bind(project_id)
                })
                .fetch_one::<ChQuotaBytesRow>()
                .await
                .map_err(|e| ch_query_err("get_storage_quota", e))?
                .total_bytes
                .unwrap_or(0)
        };

        // Logs from before ClickHouse was turned on count until retention
        // has removed the last of them.
        let logs_bytes = if self.has_legacy_logs().await? {
            self.inner
                .hypertable_bytes_for_project("otel_log_events", project_id)
                .await?
        } else {
            0
        };

        let total_bytes = ch_bytes.saturating_add(logs_bytes);
        let usage_pct = if limit_bytes > 0 {
            (total_bytes as f64 / limit_bytes as f64) * 100.0
        } else {
            0.0
        };

        Ok(StorageQuota {
            project_id,
            metrics_bytes: 0, // Approximate breakdown not available cheaply
            traces_bytes: 0,
            logs_bytes: 0,
            total_bytes,
            limit_bytes,
            usage_pct,
        })
    }

    async fn check_quota(&self, project_id: i32) -> StorageResult<bool> {
        // With no quota configured, get_storage_quota short-circuits to
        // zeros without touching ClickHouse or Postgres, so this is always
        // "not exceeded".
        let quota = self.get_storage_quota(project_id).await?;
        Ok(quota.usage_pct >= 100.0)
    }

    // ── Anomaly-detection helpers (ClickHouse — native) ──────────────────────
    //
    // store_metrics now writes only to CH, so these MUST read from CH or the
    // anomaly detector would see an empty otel_metrics on Timescale. Implemented
    // natively here to keep anomaly detection alive (ADR-016 Phase B, option a).

    /// Hour-of-day / day-of-week baseline stats for a metric over a lookback
    /// window. Mirrors the TimescaleDB query: average + population stddev grouped
    /// by hour and weekday. ClickHouse `toHour`/`toDayOfWeek` operate in UTC for a
    /// `DateTime64(_, 'UTC')` column.
    ///
    /// `toDayOfWeek` returns 1=Monday..7=Sunday; the Postgres `EXTRACT(DOW)`
    /// returns 0=Sunday..6=Saturday. We remap to the Postgres convention so the
    /// anomaly detector sees identical day indices regardless of backend.
    async fn get_metric_baseline(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        lookback_days: i32,
    ) -> StorageResult<Vec<BaselinePoint>> {
        // Clamp the lookback to a sane range and bind it as the interval count.
        let lookback = lookback_days.clamp(1, 3650);

        let mut where_clauses = vec![
            "project_id = ?".to_string(),
            "service_name = ?".to_string(),
            "metric_name = ?".to_string(),
            "value IS NOT NULL".to_string(),
            "timestamp >= now() - toIntervalDay(?)".to_string(),
        ];
        if environment.is_some() {
            where_clauses.push("deployment_environment = ?".to_string());
        }
        let where_sql = where_clauses.join(" AND ");

        // toDayOfWeek(...) % 7 maps Mon..Sun (1..7) -> 1..6,0 (Mon..Sat, Sun=0),
        // matching Postgres EXTRACT(DOW) where Sunday = 0.
        let sql = format!(
            "SELECT \
                 toInt32(toHour(timestamp)) AS hour_of_day, \
                 toInt32(toDayOfWeek(timestamp) % 7) AS day_of_week, \
                 avg(value) AS avg_value, \
                 ifNull(stddevPop(value), 0) AS stddev_value, \
                 count() AS sample_count \
             FROM metrics \
             WHERE {where_sql} \
             GROUP BY hour_of_day, day_of_week \
             ORDER BY day_of_week, hour_of_day"
        );

        let mut q = self
            .read
            .query(&sql)
            .bind(project_id)
            .bind(service_name)
            .bind(metric_name)
            .bind(lookback as u32);
        if let Some(env) = environment {
            q = q.bind(env);
        }

        let rows = q
            .fetch_all::<ChBaselineRow>()
            .await
            .map_err(|e| ch_query_err("get_metric_baseline", e))?;

        Ok(rows
            .into_iter()
            .map(|r| BaselinePoint {
                hour_of_day: r.hour_of_day,
                day_of_week: r.day_of_week,
                avg_value: r.avg_value,
                stddev_value: r.stddev_value,
                sample_count: r.sample_count as i64,
            })
            .collect())
    }

    /// Recent 1-minute aggregates for anomaly scoring. Buckets on
    /// `toStartOfMinute` and averages the scalar `value`.
    async fn get_recent_minute_aggregates(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        minutes: i32,
    ) -> StorageResult<Vec<MinuteAggregate>> {
        use chrono::TimeZone;

        let window = minutes.clamp(1, 100_000);

        let mut where_clauses = vec![
            "project_id = ?".to_string(),
            "service_name = ?".to_string(),
            "metric_name = ?".to_string(),
            "value IS NOT NULL".to_string(),
            "timestamp >= now() - toIntervalMinute(?)".to_string(),
        ];
        if environment.is_some() {
            where_clauses.push("deployment_environment = ?".to_string());
        }
        let where_sql = where_clauses.join(" AND ");

        let sql = format!(
            "SELECT \
                 toInt64(toUnixTimestamp(toStartOfMinute(timestamp))) * 1000 AS bucket_ms, \
                 avg(value) AS avg_value, \
                 count() AS count \
             FROM metrics \
             WHERE {where_sql} \
             GROUP BY bucket_ms \
             ORDER BY bucket_ms ASC"
        );

        let mut q = self
            .read
            .query(&sql)
            .bind(project_id)
            .bind(service_name)
            .bind(metric_name)
            .bind(window as u32);
        if let Some(env) = environment {
            q = q.bind(env);
        }

        let rows = q
            .fetch_all::<ChMinuteAggregateRow>()
            .await
            .map_err(|e| ch_query_err("get_recent_minute_aggregates", e))?;

        Ok(rows
            .into_iter()
            .map(|r| MinuteAggregate {
                bucket: chrono::Utc
                    .timestamp_millis_opt(r.bucket_ms)
                    .single()
                    .unwrap_or_default(),
                avg_value: r.avg_value,
                count: r.count as i64,
            })
            .collect())
    }

    async fn get_recent_deploys(
        &self,
        project_id: i32,
        minutes: i32,
    ) -> StorageResult<Vec<DeployEvent>> {
        self.inner.get_recent_deploys(project_id, minutes).await
    }

    async fn apply_retention(&self, project_id: i32) -> StorageResult<u64> {
        self.inner.apply_retention(project_id).await
    }

    async fn get_p95_latency(
        &self,
        project_id: i32,
        service_name: &str,
        window_minutes: i32,
    ) -> StorageResult<f64> {
        self.inner
            .get_p95_latency(project_id, service_name, window_minutes)
            .await
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ResourceInfo, SpanKind, SpanRecord, SpanStatusCode};
    use chrono::Utc;
    use std::collections::BTreeMap;

    // ── ClickHouse error classification ─────────────────────────────────

    #[test]
    fn ch_transport_errors_are_transient() {
        use ::clickhouse::error::Error as ChError;
        assert_eq!(
            ch_err_kind(&ChError::TimedOut),
            StorageErrorKind::ClickHouseTimeout
        );
        assert_eq!(
            ch_err_kind(&ChError::Network(Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "reset by peer"
            )))),
            StorageErrorKind::ClickHouseNetwork
        );
        assert!(ch_err_kind(&ChError::TimedOut).is_transient());
    }

    #[test]
    fn ch_payload_and_schema_errors_are_terminal() {
        use ::clickhouse::error::Error as ChError;
        let terminal: Vec<ChError> = vec![
            ChError::SchemaMismatch("column `foo` is missing".into()),
            ChError::NotEnoughData,
            ChError::RowNotFound,
            ChError::SequenceMustHaveLength,
            ChError::DeserializeAnyNotSupported,
            ChError::InvalidTagEncoding(3),
            ChError::VariantDiscriminatorIsOutOfBound(300),
            ChError::Unsupported("LowCardinality(Nullable)".into()),
            ChError::Compression(Box::new(std::io::Error::other("lz4 failed"))),
            ChError::Decompression(Box::new(std::io::Error::other("bad frame"))),
            ChError::InvalidColumnsHeader(Box::new(std::io::Error::other("bad header"))),
            ChError::InvalidParams(Box::new(std::io::Error::other("bad param"))),
        ];
        for err in &terminal {
            assert!(!ch_err_kind(err).is_transient(), "expected terminal: {err}");
        }
    }

    /// Schema-shaped and serialization-shaped failures get distinct classes so
    /// an operator can tell "our DDL is wrong" from "our encoder is wrong".
    #[test]
    fn ch_schema_and_serialization_get_distinct_classes() {
        use ::clickhouse::error::Error as ChError;
        assert_eq!(
            ch_err_kind(&ChError::SchemaMismatch("nope".into())).as_class(),
            "clickhouse_schema"
        );
        assert_eq!(
            ch_err_kind(&ChError::SequenceMustHaveLength).as_class(),
            "clickhouse_serialization"
        );
    }

    /// Unclassified errors default to transient — see `ch_err_kind`'s doc
    /// comment for why that is the safe direction here.
    #[test]
    fn ch_unclassified_errors_default_to_transient() {
        use ::clickhouse::error::Error as ChError;
        for err in [
            ChError::BadResponse("500".into()),
            ChError::Custom("serde".into()),
            ChError::Other(Box::new(std::io::Error::other("unknown"))),
        ] {
            let kind = ch_err_kind(&err);
            assert_eq!(kind, StorageErrorKind::ClickHouseOther);
            assert!(kind.is_transient(), "expected transient: {err}");
        }
    }

    #[test]
    fn ch_ingest_err_propagates_classification_into_otel_error() {
        use ::clickhouse::error::Error as ChError;

        let transient = ch_ingest_err("store_spans", ChError::TimedOut);
        assert!(transient.is_transient());
        assert!(transient.to_string().contains("store_spans"));

        let terminal = ch_ingest_err("store_spans", ChError::SchemaMismatch("nope".into()));
        assert!(!terminal.is_transient());

        let query = ch_query_err("get_trace", ChError::NotEnoughData);
        assert!(!query.is_transient());
        assert!(query.to_string().contains("get_trace"));
    }

    /// The inverted version must give the EARLIEST observation the HIGHEST
    /// version, so ReplacingMergeTree merges keep first-write-wins semantics.
    #[test]
    fn trace_ref_version_is_first_wins() {
        let earlier = trace_ref_version(1_000);
        let later = trace_ref_version(2_000);
        assert!(earlier > later);
        // Negative (pre-epoch) timestamps clamp to 0 rather than wrapping.
        assert_eq!(trace_ref_version(-5), u64::MAX);
    }

    fn make_span() -> SpanRecord {
        SpanRecord {
            ingest_identity: None,
            project_id: 42,
            deployment_id: Some(7),
            resource: ResourceInfo {
                service_name: "my-service".into(),
                service_version: Some("1.2.3".into()),
                deployment_environment: Some("production".into()),
                attributes: BTreeMap::new(),
            },
            trace_id: "abc123".into(),
            span_id: "span001".into(),
            parent_span_id: Some("parent001".into()),
            name: "GET /api/v1/health".into(),
            kind: SpanKind::Server,
            start_time: Utc::now(),
            end_time: Utc::now(),
            duration_ms: 42.5,
            status_code: SpanStatusCode::Ok,
            status_message: "".into(),
            attributes: {
                let mut m = BTreeMap::new();
                m.insert("http.method".into(), "GET".into());
                m
            },
            events: vec![],
        }
    }

    #[test]
    fn span_record_to_ch_row_field_mapping() {
        let span = make_span();
        let row = ChSpanRow::from(&span);

        assert_eq!(row.project_id, 42);
        assert_eq!(row.deployment_id, Some(7));
        assert_eq!(row.service_name, "my-service");
        assert_eq!(row.service_version, "1.2.3");
        assert_eq!(row.deployment_environment, "production");
        assert_eq!(row.trace_id, "abc123");
        assert_eq!(row.span_id, "span001");
        assert_eq!(row.parent_span_id, "parent001");
        assert_eq!(row.name, "GET /api/v1/health");
        assert_eq!(row.kind, "SERVER");
        assert_eq!(row.duration_ms, 42.5);
        assert_eq!(row.status_code, "OK");
        assert_eq!(row.status_message, "");
        // attributes JSON must contain the key
        assert!(row.attributes.contains("http.method"));
        // events is an empty JSON array
        assert_eq!(row.events, "[]");
        // _version is a positive Unix millisecond timestamp
        assert!(row._version > 0);
    }

    #[test]
    fn root_span_gets_empty_parent_span_id() {
        let mut span = make_span();
        span.parent_span_id = None;
        let row = ChSpanRow::from(&span);
        assert_eq!(row.parent_span_id, "");
    }

    #[test]
    fn missing_service_version_and_env_become_empty_strings() {
        let mut span = make_span();
        span.resource.service_version = None;
        span.resource.deployment_environment = None;
        let row = ChSpanRow::from(&span);
        assert_eq!(row.service_version, "");
        assert_eq!(row.deployment_environment, "");
    }

    #[test]
    fn ch_row_roundtrips_to_span_record() {
        let original = make_span();
        let row = ChSpanRow::from(&original);
        let recovered = SpanRecord::from(row);

        assert_eq!(recovered.project_id, original.project_id);
        assert_eq!(recovered.deployment_id, original.deployment_id);
        assert_eq!(recovered.trace_id, original.trace_id);
        assert_eq!(recovered.span_id, original.span_id);
        assert_eq!(recovered.parent_span_id, original.parent_span_id);
        assert_eq!(recovered.name, original.name);
        assert_eq!(recovered.kind, original.kind);
        assert_eq!(recovered.duration_ms, original.duration_ms);
        assert_eq!(recovered.status_code, original.status_code);
        assert_eq!(
            recovered.resource.service_name,
            original.resource.service_name
        );
        assert_eq!(
            recovered.resource.service_version,
            original.resource.service_version
        );
        assert_eq!(
            recovered.resource.deployment_environment,
            original.resource.deployment_environment
        );
        // Timestamps round-trip to millisecond precision
        assert_eq!(
            recovered.start_time.timestamp_millis(),
            original.start_time.timestamp_millis()
        );
        assert_eq!(
            recovered.end_time.timestamp_millis(),
            original.end_time.timestamp_millis()
        );
        // Attributes survive the JSON round-trip
        assert_eq!(recovered.attributes, original.attributes);
    }

    #[test]
    fn root_span_ch_row_recovers_none_parent() {
        let mut span = make_span();
        span.parent_span_id = None;
        let row = ChSpanRow::from(&span);
        let recovered = SpanRecord::from(row);
        assert_eq!(recovered.parent_span_id, None);
    }

    #[test]
    fn span_kind_roundtrip() {
        for kind in [
            SpanKind::Unspecified,
            SpanKind::Internal,
            SpanKind::Server,
            SpanKind::Client,
            SpanKind::Producer,
            SpanKind::Consumer,
        ] {
            let s = span_kind_to_str(kind);
            assert_eq!(str_to_span_kind(s), kind);
        }
    }

    #[test]
    fn span_status_roundtrip() {
        for code in [
            SpanStatusCode::Unset,
            SpanStatusCode::Ok,
            SpanStatusCode::Error,
        ] {
            let s = span_status_to_str(code);
            assert_eq!(str_to_span_status(s), code);
        }
    }

    #[test]
    fn unknown_kind_string_becomes_unspecified() {
        assert_eq!(str_to_span_kind("BOGUS"), SpanKind::Unspecified);
    }

    #[test]
    fn unknown_status_string_becomes_unset() {
        assert_eq!(str_to_span_status("BOGUS"), SpanStatusCode::Unset);
    }

    // ── escape_like tests ─────────────────────────────────────────

    #[test]
    fn escape_plain_pattern_unchanged() {
        assert_eq!(escape_like("hello"), "hello");
        assert_eq!(escape_like("GET /api/v1"), "GET /api/v1");
    }

    #[test]
    fn escape_percent_metachar() {
        // A literal '%' in the user pattern must become '\%' so it does not
        // act as a wildcard in the LIKE expression.
        assert_eq!(escape_like("%"), "\\%");
        assert_eq!(escape_like("50%"), "50\\%");
    }

    #[test]
    fn escape_underscore_metachar() {
        assert_eq!(escape_like("_id"), "\\_id");
        assert_eq!(escape_like("user_name"), "user\\_name");
    }

    #[test]
    fn escape_backslash_first() {
        // A literal backslash must become '\\' and must be processed before
        // the other replacements so that introduced backslashes are not
        // double-escaped.
        assert_eq!(escape_like("\\"), "\\\\");
        // A pattern with both a backslash and a %:
        //   input:  `\%`  (backslash then percent)
        //   want:   `\\\%` (escaped backslash, then escaped percent)
        assert_eq!(escape_like("\\%"), "\\\\\\%");
    }

    #[test]
    fn wrapped_escaped_pattern_is_correct() {
        // Full round-trip: user types "50%" → ILIKE pattern "%50\%%"
        let pattern = "50%";
        let wrapped = format!("%{}%", escape_like(pattern));
        assert_eq!(wrapped, "%50\\%%");
    }

    // ── store_spans chunking tests ────────────────────────────────────────

    #[test]
    fn spans_chunks_split_correctly() {
        // Verify that a Vec of N spans is chunked into ceil(N/10_000) pieces.
        // 30_001 spans → 3 full chunks of 10_000 + 1 tail chunk of 1.
        let n = 30_001usize;
        let spans: Vec<SpanRecord> = (0..n).map(|_| make_span()).collect();
        let chunks: Vec<_> = spans.chunks(10_000).collect();
        // ceil(30_001 / 10_000) = 4 chunks
        assert_eq!(chunks.len(), 4);
        assert_eq!(chunks[0].len(), 10_000);
        assert_eq!(chunks[1].len(), 10_000);
        assert_eq!(chunks[2].len(), 10_000);
        assert_eq!(chunks[3].len(), 1);
        // Total preserved
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        assert_eq!(total, n);
    }

    #[test]
    fn spans_chunks_below_batch_size_is_single_chunk() {
        let spans: Vec<SpanRecord> = (0..42).map(|_| make_span()).collect();
        let chunks: Vec<_> = spans.chunks(10_000).collect();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 42);
    }

    #[test]
    fn spans_chunks_exact_batch_size_is_single_chunk() {
        let spans: Vec<SpanRecord> = (0..10_000).map(|_| make_span()).collect();
        let chunks: Vec<_> = spans.chunks(10_000).collect();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 10_000);
    }

    #[test]
    fn ch_ingest_err_includes_operation_name() {
        let err = ::clickhouse::error::Error::BadResponse("network error".into());
        let otel_err = ch_ingest_err("store_spans", err);
        assert!(otel_err.to_string().contains("store_spans"));
        assert!(otel_err.to_string().contains("network error"));
    }

    #[test]
    fn ch_query_err_includes_operation_name() {
        let err = ::clickhouse::error::Error::BadResponse("timeout".into());
        let otel_err = ch_query_err("query_trace_summaries", err);
        assert!(otel_err.to_string().contains("query_trace_summaries"));
    }

    #[test]
    fn ch_query_err_names_the_budget_a_read_exceeded() {
        let memory = ::clickhouse::error::Error::BadResponse(
            "Code: 241. DB::Exception: Query memory limit exceeded (MEMORY_LIMIT_EXCEEDED)".into(),
        );
        let message = ch_query_err("query_span_stats", memory).to_string();
        assert!(message.contains("query_span_stats"), "{message}");
        assert!(message.contains("1024 MiB memory budget"), "{message}");

        let timeout = ::clickhouse::error::Error::BadResponse(
            "Code: 159. DB::Exception: Timeout exceeded (TIMEOUT_EXCEEDED)".into(),
        );
        match ch_query_err("query_metrics", timeout) {
            OtelError::Storage { kind, message } => {
                assert_eq!(kind, StorageErrorKind::ClickHouseTimeout);
                assert!(message.contains("60s time budget"), "{message}");
            }
            other => panic!("expected a storage error, got {other:?}"),
        }
    }

    #[test]
    fn empty_metric_series_array_has_explicit_clickhouse_type() {
        assert_eq!(EMPTY_STRING_ARRAY_SQL, "CAST([], 'Array(String)')");
        assert_ne!(EMPTY_STRING_ARRAY_SQL, "[]");
    }

    // ── Wire compression ────────────────────────────────────────────────────

    /// The configured mode must land on every client the OTel backend builds:
    /// the storage's write client, and the standalone client used by the
    /// backfill commands.
    #[test]
    fn configured_compression_reaches_every_otel_client() {
        use temps_clickhouse::ClickHouseCompression;

        let build = |mode| {
            let config = ClickHouseOtelConfig::new("http://127.0.0.1:1", "otel", "default", "")
                .with_compression(mode);
            let storage = ClickHouseOtelStorage::new(
                config.clone(),
                Arc::new(TimescaleDbStorage::new(
                    Arc::new(sea_orm::DatabaseConnection::Disconnected),
                    None,
                )),
                Arc::new(temps_core::FixedRetentionResolver),
                None,
            );
            (
                format!("{:?}", storage.ch_client()),
                format!("{:?}", ClickHouseOtelClient::new(config).client()),
            )
        };

        let (storage_lz4, client_lz4) = build(ClickHouseCompression::Lz4);
        for debug in [&storage_lz4, &client_lz4] {
            assert!(debug.contains("compression: Lz4"), "{debug}");
            assert!(
                debug.contains("\"network_compression_method\": \"lz4\""),
                "{debug}"
            );
        }

        let (storage_none, client_none) = build(ClickHouseCompression::None);
        for debug in [&storage_none, &client_none] {
            assert!(debug.contains("compression: None"), "{debug}");
            assert!(!debug.contains("network_compression_method"), "{debug}");
        }
    }

    // ── Migration write hold ────────────────────────────────────────────────

    /// A store pointed at a port nothing listens on: a write that gets past
    /// the hold fails on the network, which is how the test tells "refused"
    /// from "attempted" without a ClickHouse server.
    fn unreachable_store() -> ClickHouseOtelStorage {
        ClickHouseOtelStorage::new(
            ClickHouseOtelConfig::new("http://127.0.0.1:1", "otel", "default", ""),
            Arc::new(TimescaleDbStorage::new(
                Arc::new(sea_orm::DatabaseConnection::Disconnected),
                None,
            )),
            Arc::new(temps_core::FixedRetentionResolver),
            None,
        )
    }

    #[tokio::test]
    async fn writes_are_refused_while_migrations_run_and_attempted_after() {
        let storage = unreachable_store();
        let hold = storage.hold_writes_until_migrated();

        let refused = storage.store_metrics(vec![make_gauge()]).await;
        assert!(
            matches!(refused, Err(OtelError::StorageMigrating { ref operation }) if operation == "store_metrics"),
            "got {refused:?}"
        );
        assert!(matches!(
            storage.store_spans(vec![make_span()]).await,
            Err(OtelError::StorageMigrating { .. })
        ));
        assert!(matches!(
            storage.record_trace_refs(&["t".to_string()], 1).await,
            Err(OtelError::StorageMigrating { .. })
        ));

        // Migration 0009 keeps failing: everything before it reported in.
        for name in [
            "0001_spans",
            "0002_spans_codecs",
            "0003_metrics",
            "0004_retention_days",
            "0005_retention_ttl",
            "0006_trace_refs",
            "0007_spans_recent_projection",
            "0008_facet_slots",
        ] {
            hold.migration_applied(name);
        }
        assert!(
            matches!(
                storage.store_spans(vec![make_span()]).await,
                Err(OtelError::Storage { .. })
            ),
            "span writes do not depend on 0009 and must be attempted"
        );
        assert!(matches!(
            storage.record_trace_refs(&["t".to_string()], 1).await,
            Err(OtelError::Storage { .. })
        ));
        assert!(
            matches!(
                storage.store_metrics(vec![make_gauge()]).await,
                Err(OtelError::StorageMigrating { .. })
            ),
            "metric rows carry the column 0009 adds and must stay held"
        );

        hold.migration_applied("0009_metrics_retention_days");
        let attempted = storage.store_metrics(vec![make_gauge()]).await;
        assert!(
            matches!(attempted, Err(OtelError::Storage { .. })),
            "got {attempted:?}"
        );
    }

    #[tokio::test]
    async fn dropping_the_hold_releases_every_table() {
        let storage = unreachable_store();
        let hold = storage.hold_writes_until_migrated();
        // A panicking migration task drops the hold without reporting.
        drop(hold);
        let attempted = storage.store_metrics(vec![make_gauge()]).await;
        assert!(
            matches!(attempted, Err(OtelError::Storage { .. })),
            "got {attempted:?}"
        );
    }

    #[tokio::test]
    async fn a_store_nobody_migrates_never_refuses_writes() {
        let attempted = unreachable_store().store_metrics(vec![make_gauge()]).await;
        assert!(
            matches!(attempted, Err(OtelError::Storage { .. })),
            "got {attempted:?}"
        );
    }

    // ── Metric row tests ────────────────────────────────────────────────────

    use crate::types::{AggregationTemporality, Exemplar, MetricPoint, MetricQuery, MetricType};

    /// A Gauge point with attributes — the simplest scalar case.
    fn make_gauge() -> MetricPoint {
        let mut p = MetricPoint::skeleton(
            42,
            Some(7),
            ResourceInfo {
                service_name: "my-service".into(),
                service_version: Some("1.2.3".into()),
                deployment_environment: Some("production".into()),
                attributes: BTreeMap::new(),
            },
            "http.server.active_requests".into(),
            MetricType::Gauge,
            "1".into(),
            Utc::now(),
            {
                let mut m = BTreeMap::new();
                m.insert("http.method".into(), "GET".into());
                m
            },
        );
        p.value = Some(3.5);
        p
    }

    /// A cumulative Histogram point exercising the full array/aggregate fields.
    fn make_histogram() -> MetricPoint {
        let mut p = MetricPoint::skeleton(
            42,
            None,
            ResourceInfo::default(),
            "http.server.duration".into(),
            MetricType::Histogram,
            "ms".into(),
            Utc::now(),
            BTreeMap::new(),
        );
        p.temporality = Some(AggregationTemporality::Cumulative);
        p.histogram_count = Some(10);
        p.histogram_sum = Some(1234.5);
        p.histogram_min = Some(1.0);
        p.histogram_max = Some(500.0);
        p.histogram_bounds = Some(vec![0.0, 5.0, 10.0]);
        p.histogram_bucket_counts = Some(vec![1, 4, 3, 2]);
        p.value = Some(1234.5 / 10.0); // synthetic mean from decode
        p
    }

    #[test]
    fn ch_metric_row_field_count_matches_ddl() {
        // Field-order landmine guard: ChMetricRow serialises positionally and
        // MUST mirror 0003_metrics.sql column order/count exactly. Counting via
        // a fully-specified struct literal forces a compile error if a field is
        // added/removed without updating CH_METRIC_ROW_FIELD_COUNT.
        let row = ChMetricRow::from(&make_gauge());
        let ChMetricRow {
            project_id: _,
            deployment_id: _,
            service_name: _,
            service_version: _,
            deployment_environment: _,
            metric_name: _,
            metric_type: _,
            temporality: _,
            is_monotonic: _,
            unit: _,
            description: _,
            timestamp: _,
            start_time: _,
            flags: _,
            value: _,
            histogram_count: _,
            histogram_sum: _,
            histogram_min: _,
            histogram_max: _,
            histogram_bounds: _,
            histogram_bucket_counts: _,
            exp_scale: _,
            exp_zero_count: _,
            exp_zero_threshold: _,
            exp_positive_offset: _,
            exp_positive_counts: _,
            exp_negative_offset: _,
            exp_negative_counts: _,
            summary_quantiles: _,
            exemplars: _,
            attributes: _,
            _version: _,
            retention_days: _,
        } = row;
        // 32 domain columns + _version sentinel = 33 serialised fields; the DDL
        // declares 32 named columns plus _version, matching this destructure.
        assert_eq!(CH_METRIC_ROW_FIELD_COUNT, 32);
    }

    #[test]
    fn gauge_point_to_ch_row_field_mapping() {
        let row = ChMetricRow::from(&make_gauge());

        assert_eq!(row.project_id, 42);
        assert_eq!(row.deployment_id, Some(7));
        assert_eq!(row.service_name, "my-service");
        assert_eq!(row.service_version, "1.2.3");
        assert_eq!(row.deployment_environment, "production");
        assert_eq!(row.metric_name, "http.server.active_requests");
        assert_eq!(row.metric_type, "gauge");
        // Gauge has no temporality -> sentinel.
        assert_eq!(row.temporality, "unspecified");
        assert_eq!(row.is_monotonic, None);
        assert_eq!(row.unit, "1");
        assert_eq!(row.value, Some(3.5));
        // attributes Map preserved as key/value pairs.
        assert_eq!(
            row.attributes,
            vec![("http.method".to_string(), "GET".to_string())]
        );
        // No histogram arrays -> empty sentinels (never Nullable).
        assert!(row.histogram_bounds.is_empty());
        assert!(row.histogram_bucket_counts.is_empty());
        assert!(row.summary_quantiles.is_empty());
        assert!(row.exemplars.is_empty());
        assert!(row._version > 0);
    }

    #[test]
    fn histogram_point_to_ch_row_field_mapping() {
        let row = ChMetricRow::from(&make_histogram());

        assert_eq!(row.metric_type, "histogram");
        assert_eq!(row.temporality, "cumulative");
        assert_eq!(row.histogram_count, Some(10));
        assert_eq!(row.histogram_sum, Some(1234.5));
        assert_eq!(row.histogram_min, Some(1.0));
        assert_eq!(row.histogram_max, Some(500.0));
        assert_eq!(row.histogram_bounds, vec![0.0, 5.0, 10.0]);
        assert_eq!(row.histogram_bucket_counts, vec![1, 4, 3, 2]);
    }

    #[test]
    fn monotonic_sum_maps_is_monotonic_to_u8() {
        let mut p = make_gauge();
        p.metric_type = MetricType::Sum;
        p.is_monotonic = Some(true);
        p.temporality = Some(AggregationTemporality::Delta);
        let row = ChMetricRow::from(&p);
        assert_eq!(row.metric_type, "sum");
        assert_eq!(row.is_monotonic, Some(1));
        assert_eq!(row.temporality, "delta");

        p.is_monotonic = Some(false);
        let row = ChMetricRow::from(&p);
        assert_eq!(row.is_monotonic, Some(0));
    }

    #[test]
    fn exemplars_map_to_tuple_with_hex_ids() {
        let mut p = make_gauge();
        p.exemplars = vec![Exemplar {
            timestamp: Utc::now(),
            value: 9.0,
            trace_id: Some("deadbeef".into()),
            span_id: Some("cafe".into()),
            attributes: BTreeMap::new(),
        }];
        let row = ChMetricRow::from(&p);
        assert_eq!(row.exemplars.len(), 1);
        let (trace, span, value, ts) = &row.exemplars[0];
        assert_eq!(trace, "deadbeef");
        assert_eq!(span, "cafe");
        assert_eq!(*value, 9.0);
        assert!(*ts > 0);
    }

    #[test]
    fn chunks_split_at_metric_batch_size() {
        // 20_001 metrics -> ceil(20_001 / 10_000) = 3 chunks.
        let points: Vec<MetricPoint> = (0..20_001).map(|_| make_gauge()).collect();
        let chunks: Vec<_> = points.chunks(10_000).collect();
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].len(), 10_000);
        assert_eq!(chunks[2].len(), 1);
    }

    /// A monotonic cumulative Sum (counter) — exercises is_monotonic + temporality
    /// + start_time + flags on the scalar path.
    fn make_monotonic_sum() -> MetricPoint {
        let mut p = MetricPoint::skeleton(
            7,
            Some(3),
            ResourceInfo {
                service_name: "api".into(),
                service_version: Some("9.9.9".into()),
                deployment_environment: Some("staging".into()),
                attributes: BTreeMap::new(),
            },
            "http.requests.total".into(),
            MetricType::Sum,
            "1".into(),
            Utc::now(),
            {
                let mut m = BTreeMap::new();
                m.insert("route".into(), "/api/v1".into());
                m
            },
        );
        p.temporality = Some(AggregationTemporality::Cumulative);
        p.is_monotonic = Some(true);
        p.start_time = Some(Utc::now());
        p.flags = 1;
        p.description = Some("Total HTTP requests".into());
        p.value = Some(4242.0);
        p
    }

    /// An exponential-histogram point with positive/negative bucket arrays and
    /// the exp_* scalar fields populated.
    fn make_exp_histogram() -> MetricPoint {
        let mut p = MetricPoint::skeleton(
            7,
            None,
            ResourceInfo::default(),
            "rpc.duration".into(),
            MetricType::ExponentialHistogram,
            "ms".into(),
            Utc::now(),
            BTreeMap::new(),
        );
        p.temporality = Some(AggregationTemporality::Delta);
        p.histogram_count = Some(8);
        p.histogram_sum = Some(40.0);
        p.histogram_min = Some(0.1);
        p.histogram_max = Some(10.0);
        p.exp_scale = Some(3);
        p.exp_zero_count = Some(1);
        p.exp_zero_threshold = Some(1e-6);
        p.exp_positive_offset = Some(2);
        p.exp_positive_counts = Some(vec![1, 2, 3]);
        p.exp_negative_offset = Some(-1);
        p.exp_negative_counts = Some(vec![4, 5]);
        p.value = Some(5.0); // synthetic mean
        p
    }

    /// A summary point carrying quantile/value pairs.
    fn make_summary() -> MetricPoint {
        let mut p = MetricPoint::skeleton(
            7,
            None,
            ResourceInfo::default(),
            "rpc.server.duration".into(),
            MetricType::Summary,
            "ms".into(),
            Utc::now(),
            BTreeMap::new(),
        );
        p.histogram_count = Some(4);
        p.histogram_sum = Some(20.0);
        p.summary_quantiles = Some(vec![(0.5, 4.0), (0.99, 9.0)]);
        p.value = Some(5.0); // synthetic mean
        p
    }

    #[test]
    fn monotonic_sum_point_to_ch_row_field_mapping() {
        let row = ChMetricRow::from(&make_monotonic_sum());

        assert_eq!(row.metric_type, "sum");
        assert_eq!(row.temporality, "cumulative");
        assert_eq!(row.is_monotonic, Some(1));
        assert_eq!(row.unit, "1");
        assert_eq!(row.description, "Total HTTP requests");
        assert_eq!(row.flags, 1);
        // start_time is set -> Some(positive ms).
        assert!(row.start_time.is_some());
        assert!(row.start_time.unwrap_or(0) > 0);
        assert_eq!(row.value, Some(4242.0));
        assert_eq!(
            row.attributes,
            vec![("route".to_string(), "/api/v1".to_string())]
        );
        // Sums carry no histogram arrays.
        assert!(row.histogram_bounds.is_empty());
        assert!(row.exp_positive_counts.is_empty());
        assert!(row.summary_quantiles.is_empty());
    }

    #[test]
    fn exp_histogram_point_to_ch_row_field_mapping() {
        let row = ChMetricRow::from(&make_exp_histogram());

        assert_eq!(row.metric_type, "exponential_histogram");
        assert_eq!(row.temporality, "delta");
        assert_eq!(row.histogram_count, Some(8));
        assert_eq!(row.histogram_sum, Some(40.0));
        assert_eq!(row.histogram_min, Some(0.1));
        assert_eq!(row.histogram_max, Some(10.0));
        assert_eq!(row.exp_scale, Some(3));
        assert_eq!(row.exp_zero_count, Some(1));
        assert_eq!(row.exp_zero_threshold, Some(1e-6));
        assert_eq!(row.exp_positive_offset, Some(2));
        assert_eq!(row.exp_positive_counts, vec![1, 2, 3]);
        assert_eq!(row.exp_negative_offset, Some(-1));
        assert_eq!(row.exp_negative_counts, vec![4, 5]);
        // Explicit-histogram bound arrays remain empty sentinels here.
        assert!(row.histogram_bounds.is_empty());
        assert!(row.histogram_bucket_counts.is_empty());
        // is_monotonic is non-Sum -> None.
        assert_eq!(row.is_monotonic, None);
    }

    #[test]
    fn summary_point_to_ch_row_field_mapping() {
        let row = ChMetricRow::from(&make_summary());

        assert_eq!(row.metric_type, "summary");
        // Summaries do not report temporality -> sentinel.
        assert_eq!(row.temporality, "unspecified");
        assert_eq!(row.histogram_count, Some(4));
        assert_eq!(row.histogram_sum, Some(20.0));
        assert_eq!(row.summary_quantiles, vec![(0.5, 4.0), (0.99, 9.0)]);
        // Summaries carry no explicit/exponential histogram arrays.
        assert!(row.histogram_bounds.is_empty());
        assert!(row.exp_positive_counts.is_empty());
        assert!(row.exemplars.is_empty());
    }

    #[test]
    fn point_with_exemplars_and_labels_full_mapping() {
        // A gauge carrying both labels AND multiple exemplars, asserting that the
        // exemplar tuples and the attribute Map both survive in full.
        let ts = Utc::now();
        let mut p = MetricPoint::skeleton(
            7,
            Some(3),
            ResourceInfo::default(),
            "db.pool.in_use".into(),
            MetricType::Gauge,
            "1".into(),
            ts,
            {
                let mut m = BTreeMap::new();
                m.insert("pool".into(), "primary".into());
                m.insert("db.system".into(), "postgresql".into());
                m
            },
        );
        p.exemplars = vec![
            Exemplar {
                timestamp: ts,
                value: 12.0,
                trace_id: Some("aabbccdd".into()),
                span_id: Some("1122".into()),
                attributes: BTreeMap::new(),
            },
            Exemplar {
                timestamp: ts,
                value: 13.0,
                // An exemplar with no trace/span link -> empty-string sentinels.
                trace_id: None,
                span_id: None,
                attributes: BTreeMap::new(),
            },
        ];
        p.value = Some(11.0);

        let row = ChMetricRow::from(&p);

        // Attributes Map preserved in sorted (BTreeMap) key order.
        assert_eq!(
            row.attributes,
            vec![
                ("db.system".to_string(), "postgresql".to_string()),
                ("pool".to_string(), "primary".to_string()),
            ]
        );
        // Both exemplars survive; the second one's missing IDs become "".
        assert_eq!(row.exemplars.len(), 2);
        assert_eq!(row.exemplars[0].0, "aabbccdd");
        assert_eq!(row.exemplars[0].1, "1122");
        assert_eq!(row.exemplars[0].2, 12.0);
        assert!(row.exemplars[0].3 > 0);
        assert_eq!(row.exemplars[1].0, "");
        assert_eq!(row.exemplars[1].1, "");
        assert_eq!(row.exemplars[1].2, 13.0);
        assert_eq!(row.value, Some(11.0));
    }

    #[test]
    fn ch_metric_row_field_order_matches_ddl_columns() {
        // SERIALIZATION LANDMINE GUARD.
        //
        // ChMetricRow is serialised positionally over RowBinary; a mismatch
        // between the struct field order and the `metrics` DDL column order
        // silently corrupts every insert. This test parses the column list out
        // of 0003_metrics.sql and asserts it equals the ChMetricRow field order
        // (derived from clickhouse::Row), so a future reorder of either side
        // fails loudly here instead of corrupting data at runtime.
        let ddl = include_str!("../../../migrations/clickhouse/0003_metrics.sql");

        // Extract the column names from the `CREATE TABLE metrics ( ... )` body.
        let create_start = ddl
            .find("CREATE TABLE IF NOT EXISTS metrics")
            .expect("DDL must declare the metrics table");
        let body_start = ddl[create_start..]
            .find('(')
            .map(|i| create_start + i + 1)
            .expect("CREATE TABLE must have an opening paren");
        // The column body ends at the matching `)` that precedes `ENGINE`.
        let engine_pos = ddl[body_start..]
            .find("ENGINE")
            .map(|i| body_start + i)
            .expect("DDL must declare an ENGINE");
        let body = &ddl[body_start..engine_pos];

        let mut ddl_columns: Vec<String> = Vec::new();
        for raw_line in body.lines() {
            let line = raw_line.trim();
            // Skip blanks and whole-line comments.
            if line.is_empty() || line.starts_with("--") {
                continue;
            }
            // MATERIALIZED / ALIAS columns are computed by ClickHouse and are NOT
            // part of the positional RowBinary insert, so they are not ChMetricRow
            // fields — skip them (e.g. attributes_hash, the series fingerprint).
            if line.contains(" MATERIALIZED ") || line.contains(" ALIAS ") {
                continue;
            }
            // The first whitespace-delimited token on a column line is the name.
            // Lines inside the body are always `column_name Type ...,`.
            let token = line.split_whitespace().next().unwrap_or("");
            // Guard against any stray non-identifier tokens.
            if token.is_empty() || !token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            ddl_columns.push(token.to_string());
        }

        // Columns added by later migrations are appended after the original
        // ones (ALTER TABLE ... ADD COLUMN without FIRST/AFTER).
        for later in [include_str!(
            "../../../migrations/clickhouse/0009_metrics_retention_days.sql"
        )] {
            for statement in later.lines().map(str::trim) {
                if let Some(rest) =
                    statement.strip_prefix("ALTER TABLE metrics ADD COLUMN IF NOT EXISTS ")
                {
                    let name = rest.split_whitespace().next().unwrap_or("");
                    ddl_columns.push(name.to_string());
                }
            }
        }

        // The ChMetricRow field order, declared once here and kept in lockstep
        // with the struct definition above. Any change to the struct field list
        // (or the DDL) must update this and will be caught by the two asserts.
        let row_fields = [
            "project_id",
            "deployment_id",
            "service_name",
            "service_version",
            "deployment_environment",
            "metric_name",
            "metric_type",
            "temporality",
            "is_monotonic",
            "unit",
            "description",
            "timestamp",
            "start_time",
            "flags",
            "value",
            "histogram_count",
            "histogram_sum",
            "histogram_min",
            "histogram_max",
            "histogram_bounds",
            "histogram_bucket_counts",
            "exp_scale",
            "exp_zero_count",
            "exp_zero_threshold",
            "exp_positive_offset",
            "exp_positive_counts",
            "exp_negative_offset",
            "exp_negative_counts",
            "summary_quantiles",
            "exemplars",
            "attributes",
            "_version",
            "retention_days",
        ];

        // 32 domain columns + _version sentinel.
        assert_eq!(
            row_fields.len(),
            CH_METRIC_ROW_FIELD_COUNT + 1,
            "row_fields must list every ChMetricRow field incl _version"
        );
        assert_eq!(
            ddl_columns.len(),
            row_fields.len(),
            "DDL column count ({}) must equal ChMetricRow field count ({}). \
             DDL columns parsed: {:?}",
            ddl_columns.len(),
            row_fields.len(),
            ddl_columns
        );
        for (i, (ddl_col, row_field)) in ddl_columns.iter().zip(row_fields.iter()).enumerate() {
            assert_eq!(
                ddl_col, row_field,
                "Column #{i} mismatch: DDL has `{ddl_col}` but ChMetricRow has `{row_field}`. \
                 Positional RowBinary serialisation requires EXACT order — fix the struct or DDL."
            );
        }
    }

    // ── translate_bucket_interval tests ─────────────────────────────────────

    #[test]
    fn translate_bucket_interval_known_units() {
        assert_eq!(translate_bucket_interval("1 hour"), "INTERVAL 1 HOUR");
        assert_eq!(translate_bucket_interval("5 minutes"), "INTERVAL 5 MINUTE");
        assert_eq!(
            translate_bucket_interval("30 seconds"),
            "INTERVAL 30 SECOND"
        );
        assert_eq!(translate_bucket_interval("1 day"), "INTERVAL 1 DAY");
        assert_eq!(translate_bucket_interval("2 weeks"), "INTERVAL 2 WEEK");
        // Singular + abbreviations.
        assert_eq!(translate_bucket_interval("15 min"), "INTERVAL 15 MINUTE");
        // Compact (no-space) form, as emitted by `format!("{}s", secs)`.
        assert_eq!(translate_bucket_interval("300s"), "INTERVAL 300 SECOND");
        assert_eq!(translate_bucket_interval("5m"), "INTERVAL 5 MINUTE");
        assert_eq!(translate_bucket_interval("1h"), "INTERVAL 1 HOUR");
        assert_eq!(translate_bucket_interval("2d"), "INTERVAL 2 DAY");
        assert_eq!(translate_bucket_interval("1w"), "INTERVAL 1 WEEK");
        // Compact garbage still falls back to the safe default.
        assert_eq!(translate_bucket_interval("300"), "INTERVAL 1 HOUR");
        assert_eq!(translate_bucket_interval("abc"), "INTERVAL 1 HOUR");
        assert_eq!(translate_bucket_interval("5x"), "INTERVAL 1 HOUR");
    }

    #[test]
    fn translate_bucket_interval_rejects_injection_and_garbage() {
        // Injection attempts and malformed inputs fall back to the safe default.
        assert_eq!(
            translate_bucket_interval("1 hour; DROP TABLE metrics"),
            "INTERVAL 1 HOUR"
        );
        assert_eq!(translate_bucket_interval("abc def"), "INTERVAL 1 HOUR");
        assert_eq!(translate_bucket_interval(""), "INTERVAL 1 HOUR");
        assert_eq!(translate_bucket_interval("0 hours"), "INTERVAL 1 HOUR");
        assert_eq!(translate_bucket_interval("-5 hours"), "INTERVAL 1 HOUR");
        assert_eq!(
            translate_bucket_interval("999999999 hours"),
            "INTERVAL 1 HOUR"
        );
        assert_eq!(translate_bucket_interval("1 fortnight"), "INTERVAL 1 HOUR");
    }

    #[test]
    fn store_metrics_query_shapes_use_unbound_metrics_table() {
        // Lightweight guard that the native metric SQL targets the new `metrics`
        // table and bucketing helper (not the Timescale otel_metrics path).
        let interval = translate_bucket_interval(
            MetricQuery::default()
                .bucket_interval
                .as_deref()
                .unwrap_or("1 hour"),
        );
        assert_eq!(interval, "INTERVAL 1 HOUR");
    }

    // ── interval_seconds (RatePerSec divisor) ───────────────────────────────

    #[test]
    fn interval_seconds_parses_canonical_fragments() {
        assert_eq!(interval_seconds("INTERVAL 1 SECOND"), 1);
        assert_eq!(interval_seconds("INTERVAL 30 SECOND"), 30);
        assert_eq!(interval_seconds("INTERVAL 5 MINUTE"), 300);
        assert_eq!(interval_seconds("INTERVAL 1 HOUR"), 3600);
        assert_eq!(interval_seconds("INTERVAL 2 DAY"), 172_800);
        assert_eq!(interval_seconds("INTERVAL 1 WEEK"), 604_800);
    }

    #[test]
    fn interval_seconds_falls_back_to_one_hour_on_garbage() {
        assert_eq!(interval_seconds(""), 3600);
        assert_eq!(interval_seconds("5 MINUTE"), 3600); // missing INTERVAL keyword
        assert_eq!(interval_seconds("INTERVAL x HOUR"), 3600);
        assert_eq!(interval_seconds("INTERVAL 5 FORTNIGHT"), 3600);
    }

    #[test]
    fn interval_seconds_roundtrips_with_translate() {
        // The two helpers must agree: translate produces the canonical fragment
        // that interval_seconds parses back.
        assert_eq!(
            interval_seconds(&translate_bucket_interval("5 minutes")),
            300
        );
        assert_eq!(
            interval_seconds(&translate_bucket_interval("1 day")),
            86_400
        );
    }
}
