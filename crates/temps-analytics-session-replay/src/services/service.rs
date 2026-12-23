// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::user_agent::BrowserInfo;
use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::{DateTime, Utc};
use flate2::read::ZlibDecoder;
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    DatabaseTransaction, EntityTrait, FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, RelationTrait, Set, Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Read;
use std::sync::Arc;
use temps_core::UtcDateTime;
use thiserror::Error;
use tracing::{debug, error, info};

use temps_entities::{
    ip_geolocations, session_replay_events, session_replay_ingest_batches, session_replay_sessions,
    visitor,
};

/// How many `session_replay_events` rows to write per `INSERT`.
///
/// Bounded by PostgreSQL's 65535 bind-parameter ceiling: each row binds 5
/// columns (`id` is generated), so the hard maximum is 13107 rows per
/// statement. 1000 stays far below that while keeping a single statement's
/// payload modest — rrweb full-snapshot events can each be tens of kilobytes.
const EVENT_INSERT_CHUNK_SIZE: usize = 1000;

/// Longest accepted client-supplied `batch_id`.
///
/// The SDK emits a UUID (36 chars) or a `batch_<ts>_<9 chars>` fallback, so
/// this is generous. A bound is required rather than optional: the value is
/// unauthenticated, lands in a unique btree index — whose ~2704-byte tuple
/// limit would otherwise turn a long id into a guaranteed 500 — and is echoed
/// into logs.
const MAX_BATCH_ID_LEN: usize = 128;

/// Longest accepted client-supplied `visitorId` on `session-replay/init`.
///
/// Same rationale as `MAX_BATCH_ID_LEN`: the SDK emits a UUID (36 chars), the
/// value is unauthenticated, and since `initialize_session`'s lookup-miss
/// path (issue #980) now inserts it into `visitor`, it lands in the unique
/// `(visitor_id, project_id)` btree index -- whose ~2704-byte tuple limit
/// would otherwise turn a long id into a guaranteed 500 on the very request
/// that also burns the caller's rate-limit budget for nothing.
const MAX_VISITOR_ID_LEN: usize = 128;

/// Largest payload a single ingest request may decompress to.
///
/// zlib expands roughly 1000:1 on repetitive input, so the request body limit
/// alone does not bound the work: this is what stops an attacker choosing how
/// much this endpoint allocates and inserts. Generous next to a real flush,
/// where a full-snapshot batch runs to a few megabytes at most.
const MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

/// Most rrweb events one ingest request may carry.
///
/// Checked before the transaction opens so the pooled connection is never held
/// for an attacker-chosen number of inserts.
const MAX_EVENTS_PER_BATCH: usize = 20_000;

/// Whether a client-supplied batch id is one the SDK could have produced.
///
/// Deliberately strict: UUIDs and the SDK's fallback id use only these
/// characters, so anything else is either a bug or an attempt to smuggle
/// newlines or control characters into the logs.
fn batch_id_rejection_reason(batch_id: &str) -> Option<String> {
    if batch_id.is_empty() {
        return Some("must not be empty".to_string());
    }
    if batch_id.len() > MAX_BATCH_ID_LEN {
        return Some(format!(
            "must be at most {MAX_BATCH_ID_LEN} characters, got {}",
            batch_id.len()
        ));
    }
    if let Some(bad) = batch_id
        .chars()
        .find(|c| !matches!(c, 'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | ':' | '-'))
    {
        return Some(format!(
            "may only contain letters, digits and '.', '_', ':', '-' (found {bad:?})"
        ));
    }
    None
}

#[derive(Error, Debug)]
pub enum SessionReplayError {
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error("Visitor not found: {0}")]
    VisitorNotFound(String),

    #[error("Session not found: {0}")]
    SessionNotFound(String),

    /// The client-supplied `visitorId` is longer than a real SDK could have
    /// produced. Rejected rather than truncated or trusted: on the
    /// lookup-miss path it would otherwise reach a unique btree index and
    /// risk a 500 (see `MAX_VISITOR_ID_LEN`).
    #[error("Invalid visitor id: {reason}")]
    InvalidVisitorId { reason: String },

    /// The project's per-minute visitor-creation budget
    /// (`MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE`) is exhausted. Distinct
    /// from `VisitorNotFound`: the visitor may well exist a moment from now
    /// once the window clears, so a caller (or the SDK) has a reason to
    /// retry rather than treat this as a permanent absence.
    #[error("Visitor-creation rate limit exceeded for project {project_id}")]
    VisitorCreationRateLimited { project_id: i32 },

    /// Returned when a caller supplies a session_replay_id that does not
    /// belong to the project resolved from the request host.  We surface
    /// this as SessionNotFound at the HTTP layer so that cross-project
    /// probing receives a 404 rather than a disclosure-leaking 403.
    #[error(
        "Session {session_replay_id} does not belong to project {project_id} (cross-project access attempt)"
    )]
    CrossProjectAccess {
        session_replay_id: String,
        project_id: i32,
    },

    #[error("Invalid packed data: {0}")]
    InvalidPackedData(String),

    #[error("Decompression error: {0}")]
    DecompressionError(String),

    #[error("JSON parsing error: {0}")]
    JsonError(#[from] serde_json::Error),

    #[error("Base64 decode error: {0}")]
    Base64Error(#[from] base64::DecodeError),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    /// The client-supplied batch id is not something the SDK could have
    /// produced. It reaches an unauthenticated route and lands in a unique
    /// index and the logs, so it is validated rather than trusted.
    #[error("Invalid batch id for session {session_replay_id}: {reason}")]
    InvalidBatchId {
        session_replay_id: String,
        reason: String,
    },

    /// The batch decompressed to more data, or more events, than a single
    /// ingest request is allowed to write.
    #[error(
        "Session replay batch for {session_replay_id} exceeds the ingest limit: {actual} {unit} (max {limit})"
    )]
    BatchTooLarge {
        session_replay_id: String,
        unit: &'static str,
        actual: usize,
        limit: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackedEvents {
    pub session_id: String,
    pub events: String,
    pub is_packed: bool,
    pub metadata: SessionMetadata,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetadata {
    pub visitor_id: String,
    pub user_agent: String,
    pub language: String,
    pub timezone: String,
    pub screen: Screen,
    pub viewport: Viewport,
    pub timestamp: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    #[serde(rename = "colorDepth")]
    pub color_depth: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnpackedEvents {
    pub session_id: String,
    pub events: Value,
    pub is_packed: bool,
    pub metadata: SessionMetadata,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VisitorInfo {
    pub id: i32,
    pub visitor_id: String,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub first_seen: UtcDateTime,
    pub last_seen: UtcDateTime,
    pub user_agent: Option<String>,
    pub is_crawler: bool,
    pub crawler_name: Option<String>,
    pub custom_data: Option<serde_json::Value>,
}

// Typed query result struct for efficient row parsing
#[derive(Debug, FromQueryResult)]
pub struct SessionReplayQueryResult {
    // Session fields
    pub id: i32,
    pub session_replay_id: String,
    pub visitor_id: i32,
    pub created_at: Option<UtcDateTime>,
    pub user_agent: Option<String>,
    pub viewport_width: Option<i32>,
    pub viewport_height: Option<i32>,
    pub screen_width: Option<i32>,
    pub screen_height: Option<i32>,
    pub language: Option<String>,
    pub timezone: Option<String>,
    pub url: Option<String>,
    pub duration: Option<i32>,
    // Visitor fields (with aliases to avoid conflicts)
    pub visitor_internal_id: i32,
    pub visitor_uuid: String,
    pub visitor_project_id: i32,
    pub visitor_environment_id: Option<i32>,
    pub visitor_first_seen: UtcDateTime,
    pub visitor_last_seen: UtcDateTime,
    pub visitor_user_agent: Option<String>,
    pub visitor_is_crawler: bool,
    pub visitor_crawler_name: Option<String>,
    pub visitor_custom_data: Option<serde_json::Value>,
    // Geolocation fields
    pub visitor_city: Option<String>,
    pub visitor_country: Option<String>,
    pub visitor_country_code: Option<String>,
    pub visitor_region: Option<String>,
}

// Projection for list query
#[derive(Debug, FromQueryResult)]
struct SessionWithVisitorAndCountRow {
    // Session fields
    pub id: i32,
    pub session_replay_id: String,
    pub visitor_id: i32,
    pub created_at: Option<UtcDateTime>,
    pub user_agent: Option<String>,
    pub browser: Option<String>,
    pub browser_version: Option<String>,
    pub operating_system: Option<String>,
    pub operating_system_version: Option<String>,
    pub device_type: Option<String>,
    pub viewport_width: Option<i32>,
    pub viewport_height: Option<i32>,
    pub screen_width: Option<i32>,
    pub screen_height: Option<i32>,
    pub language: Option<String>,
    pub timezone: Option<String>,
    pub url: Option<String>,
    pub duration: Option<i32>,
    // Visitor fields
    pub visitor_internal_id: i32,
    pub visitor_uuid: String,
    pub visitor_project_id: i32,
    pub visitor_environment_id: Option<i32>,
    pub visitor_first_seen: UtcDateTime,
    pub visitor_last_seen: UtcDateTime,
    pub visitor_user_agent: Option<String>,
    pub visitor_is_crawler: bool,
    pub visitor_crawler_name: Option<String>,
    pub visitor_custom_data: Option<serde_json::Value>,
    // Geolocation fields (from ip_geolocations via visitor)
    pub visitor_city: Option<String>,
    pub visitor_country: Option<String>,
    pub visitor_country_code: Option<String>,
    pub visitor_region: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionReplayInfo {
    pub id: i32,
    pub session_replay_id: String,
    pub visitor_id: i32,
    pub created_at: Option<DateTime<Utc>>,
    pub user_agent: Option<String>,
    pub viewport_width: Option<i32>,
    pub viewport_height: Option<i32>,
    pub screen_width: Option<i32>,
    pub screen_height: Option<i32>,
    pub language: Option<String>,
    pub timezone: Option<String>,
    pub url: Option<String>,
    pub duration: Option<i32>,
    pub visitor: VisitorInfo,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionReplayWithVisitor {
    pub id: i32,
    pub session_replay_id: String,
    pub visitor_id: i32,
    pub created_at: Option<DateTime<Utc>>,
    pub user_agent: Option<String>,
    pub viewport_width: Option<i32>,
    pub viewport_height: Option<i32>,
    pub screen_width: Option<i32>,
    pub screen_height: Option<i32>,
    pub language: Option<String>,
    pub timezone: Option<String>,
    pub url: Option<String>,
    pub duration: Option<i32>,
    // Parsed user agent fields
    pub browser: Option<String>,
    pub browser_version: Option<String>,
    pub operating_system: Option<String>,
    pub operating_system_version: Option<String>,
    pub device_type: Option<String>,
    // Visitor info merged
    pub visitor_internal_id: i32,
    pub visitor_user_agent: Option<String>,
    pub visitor_uuid: String,
    pub visitor_project_id: i32,
    pub visitor_environment_id: Option<i32>,
    pub visitor_first_seen: UtcDateTime,
    pub visitor_last_seen: UtcDateTime,
    pub visitor_is_crawler: bool,
    pub visitor_crawler_name: Option<String>,
    pub visitor_custom_data: Option<serde_json::Value>,
    // Geolocation fields
    pub visitor_city: Option<String>,
    pub visitor_country: Option<String>,
    pub visitor_country_code: Option<String>,
    pub visitor_region: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionEvent {
    pub id: i32,
    pub session_id: i32,
    pub data: Value,
    pub timestamp: i64,
    pub event_type: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionReplayWithEvents {
    pub session: SessionReplayInfo,
    pub events: Vec<SessionEvent>,
}

/// Cap on visitor rows `initialize_session` may create per project per
/// minute on a lookup miss. `session-replay/init` is an unauthenticated
/// public ingest endpoint (ADR-040): without this, a client that keeps
/// sending fresh `visitorId`s could grow the `visitor` table without bound.
/// Matches `EventsService::MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE`, the
/// equivalent cap on `/event`'s own upsert-on-miss path; kept as an
/// independent budget (and an independent in-memory bucket) rather than
/// shared state because the two services aren't wired together. Known
/// limitation, recorded rather than hidden: because the two budgets are
/// independent, the effective ceiling for a project is up to double this
/// value per minute per node (up to 120 via `/event` plus up to 120 via
/// `/init`), and each node in a multi-node deployment enforces its own
/// in-memory budget on top of that. Still bounded, just not as tightly as
/// the constant alone suggests -- a shared limiter is the natural follow-up
/// if that combined ceiling turns out to matter in practice.
const MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE: i32 = 120;

/// Cap on visitor rows a single client IP may cause `initialize_session` to
/// create for one project per minute. `MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE`
/// alone is a *shared* budget with no per-caller limit: one unauthenticated
/// caller sending fresh `visitorId`s could exhaust the whole project's
/// budget and deny legitimate first-time visitors 429s until the window
/// clears. This sub-limit bounds how much of that shared budget any single
/// IP can burn alone -- generous enough for real shared-IP traffic (an
/// office, a mobile carrier NAT) sending multiple genuine first visits, but
/// tight enough that one attacker IP needs several distinct source
/// addresses to exhaust the project cap outright.
const MAX_NEW_VISITORS_PER_PROJECT_PER_IP_PER_MINUTE: i32 = 20;

/// Bound on the number of distinct `(project_id, client_ip)` pairs
/// `VisitorCreationIpLimiter` tracks at once. Unlike `project_id` (bounded
/// by how many projects exist) or an ingest-key id, client IPs are
/// unbounded -- a plain `HashMap` that only ever inserts and never evicts
/// would grow forever under sustained traffic from many distinct IPs,
/// which is an OOM vector on a 4GB box. Mirrors
/// `temps_auth::rate_limit::AuthRateLimiter`'s `max_tracked_ips` +
/// eviction-at-capacity pattern, the codebase's existing precedent for
/// bounding a per-IP map.
const MAX_TRACKED_VISITOR_CREATION_IPS: usize = 10_000;

/// In-memory sliding-window limiter for `(project_id, client_ip)` pairs.
///
/// Same sliding-window algorithm as `temps_analytics::AnalyticsIngestRateLimiter`,
/// but keyed by a `(i32, String)` pair with bounded cardinality (see
/// `MAX_TRACKED_VISITOR_CREATION_IPS`) instead of a single `i32` -- there is
/// no existing IP-keyed limiter in the codebase to reuse, and building a
/// general-purpose one is out of scope for what this one call site needs.
///
/// Backed by `DashMap` rather than a `Mutex<HashMap<..>>`: this is on the
/// analytics ingest hot path, and a single shared `Mutex` would serialize
/// every concurrent `session-replay/init` request that misses the visitor
/// lookup, regardless of project or IP. `DashMap` shards its internal
/// locking per-bucket, so unrelated keys don't contend -- mirrors
/// `temps_proxy::connection_limiter::ConnectionLimiter`, the codebase's
/// existing precedent for a lock-free/sharded bounded map on a hot path.
struct VisitorCreationIpLimiter {
    entries: dashmap::DashMap<(i32, String), Vec<std::time::Instant>>,
}

impl VisitorCreationIpLimiter {
    fn new() -> Self {
        Self {
            entries: dashmap::DashMap::new(),
        }
    }

    fn check(&self, project_id: i32, client_ip: &str, limit_per_minute: i32) -> bool {
        let now = std::time::Instant::now();
        let window_start = now - std::time::Duration::from_secs(60);
        let key = (project_id, client_ip.to_string());

        // Evict entries with no timestamps left in the window once
        // approaching the cap, so long-lived traffic doesn't accumulate
        // stale keys forever. Runs at 50% capacity, not every request, to
        // avoid paying the full-map scan on every call once near the limit.
        if self.entries.len() >= MAX_TRACKED_VISITOR_CREATION_IPS / 2 {
            self.entries
                .retain(|_, timestamps| timestamps.iter().any(|t| *t > window_start));
        }

        // If still at the cap after eviction, only allow IPs already being
        // tracked -- a flood of brand-new IPs must not grow the map further,
        // even at the cost of refusing legitimate new traffic during the
        // flood (fails closed on memory, not open on the rate limit).
        if self.entries.len() >= MAX_TRACKED_VISITOR_CREATION_IPS
            && !self.entries.contains_key(&key)
        {
            tracing::warn!(
                tracked_ips = self.entries.len(),
                "Visitor-creation IP limiter at capacity, rejecting new identity"
            );
            return false;
        }

        let mut timestamps = self.entries.entry(key).or_default();
        timestamps.retain(|t| *t > window_start);

        if timestamps.len() >= limit_per_minute as usize {
            return false;
        }
        timestamps.push(now);
        true
    }
}

// rrweb permits fractional milliseconds; the native index stores integer
// milliseconds while event JSON retains the producer's fractional precision.
fn recording_timestamp(event: &Value) -> Option<i64> {
    let timestamp = event.get("timestamp")?.as_f64()?;
    (timestamp.is_finite() && (0.0..=253402300799000.0).contains(&timestamp))
        .then_some(timestamp as i64)
}

pub struct SessionReplayService {
    db: Arc<DatabaseConnection>,
    visitor_creation_limiter: temps_analytics::AnalyticsIngestRateLimiter,
    visitor_creation_ip_limiter: VisitorCreationIpLimiter,
}

impl SessionReplayService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            visitor_creation_limiter: temps_analytics::AnalyticsIngestRateLimiter::new(),
            visitor_creation_ip_limiter: VisitorCreationIpLimiter::new(),
        }
    }

    /// Initialize a new session replay with metadata only
    /// This creates the session record without any events
    pub async fn initialize_session(
        &self,
        session_id: &str,
        metadata: SessionMetadata,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        client_ip: &str,
    ) -> Result<String, SessionReplayError> {
        info!("Initializing session: {} with metadata", session_id);

        // Validate at entry, before any database work: `visitor_id` is
        // unauthenticated client input and this check is cheap and
        // independent of whether a row for it already exists, so there is
        // no reason to defer it past the point where it's actually needed
        // (unlike the rate-limit check below, this doesn't depend on the
        // lookup outcome).
        if metadata.visitor_id.len() > MAX_VISITOR_ID_LEN {
            return Err(SessionReplayError::InvalidVisitorId {
                reason: format!(
                    "must be at most {MAX_VISITOR_ID_LEN} characters, got {}",
                    metadata.visitor_id.len()
                ),
            });
        }

        // The visitor upsert (on a lookup miss) and the session insert below
        // must land together: without a shared transaction, a failure after
        // the upsert but before the session insert would leave a new
        // `visitor` row committed with nothing to show for it, and a retried
        // request would then see that row as "existing" and skip re-creating
        // the session it was actually trying to open.
        let txn = self.db.begin().await?;

        // Serialize initialization for one session, including concurrent source
        // segment arrivals. This is a bounded database lock, not a process lock.
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 7391))",
            [session_id.into()],
        ))
        .await?;

        // Look up visitor by visitor_id GUID, scoped to this project.
        // `visitor` is uniquely keyed on (visitor_id, project_id) — the same
        // visitor_id string can legitimately belong to different projects —
        // so an unscoped lookup would bind (and let a caller mutate) another
        // project's visitor row for any client-supplied visitor_id on the
        // keyed ingest path (ADR-040 §3).
        let visitor = visitor::Entity::find()
            .filter(visitor::Column::VisitorId.eq(&metadata.visitor_id))
            .filter(visitor::Column::ProjectId.eq(project_id))
            .one(&txn)
            .await?;

        // A returning visitor's row is refreshed, not just read: retention
        // purges visitors by `last_seen`, so a visitor who keeps replaying
        // sessions but whose row is never bumped would be deleted out from
        // under a session that references it. The row may also be purged
        // between the lookup above and this write; it is then treated as a
        // miss and created again below, under the same limits as any new
        // visitor.
        let existing_visitor_id = match visitor {
            Some(v) => self.touch_visitor(&txn, v.id, project_id).await?,
            None => None,
        };

        let visitor_id_int = match existing_visitor_id {
            Some(id) => id,
            None => {
                // The browser SDK fires `/event` and `session-replay/init` in
                // the same page load with no ordering between them (issue
                // #980): `/event` creates the visitor row on a lookup miss
                // (`EventsService::upsert_visitor_on_miss`), but `init` used
                // to 404 instead of doing the same, so whichever request lost
                // the race silently dropped the replay for the majority of
                // first-time visitors. Upsert here too, so there is no race
                // left to lose -- see `upsert_visitor_on_miss` below.
                //
                // Two caps, both checked before creating the row: a
                // tighter per-(project, ip) budget, and a shared
                // project-wide budget (matches `/event`'s equivalent cap).
                // The narrow, per-caller check runs FIRST and the shared
                // one second, deliberately: each `check()` call both tests
                // and consumes a slot, so checking the shared budget first
                // would let a caller already over their own IP limit keep
                // draining the project's shared budget with requests that
                // are doomed to be rejected anyway -- the exact cross-caller
                // amplification this sub-limit exists to prevent. Checking
                // IP first means a blocked IP is turned away before it ever
                // touches the shared resource; the only budget it can waste
                // by retrying is its own.
                //
                // Either cap tripping refuses the request -- as a
                // distinguishable 429 rather than the pre-fix 404, since
                // this is a transient, retryable condition (the window
                // clears every 60s) and not "this visitor does not exist."
                if !self.visitor_creation_ip_limiter.check(
                    project_id,
                    client_ip,
                    MAX_NEW_VISITORS_PER_PROJECT_PER_IP_PER_MINUTE,
                ) {
                    tracing::warn!(
                        visitor_id = %metadata.visitor_id,
                        project_id,
                        client_ip,
                        "Refusing to create a new visitor row from session-replay init: \
                         this IP is over its per-project per-minute visitor-creation cap"
                    );
                    return Err(SessionReplayError::VisitorCreationRateLimited { project_id });
                }
                if !self
                    .visitor_creation_limiter
                    .check(project_id, Some(MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE))
                    .await
                {
                    tracing::warn!(
                        visitor_id = %metadata.visitor_id,
                        project_id,
                        "Refusing to create a new visitor row from session-replay init: \
                         project is over its per-minute visitor-creation cap"
                    );
                    return Err(SessionReplayError::VisitorCreationRateLimited { project_id });
                }

                self.upsert_visitor_on_miss(
                    &txn,
                    &metadata.visitor_id,
                    project_id,
                    environment_id,
                    &metadata.user_agent,
                )
                .await?
            }
        };
        // Parse timestamp
        let created_at = DateTime::parse_from_rfc3339(&metadata.timestamp)
            .map(|dt| dt.with_timezone(&Utc))
            .ok();

        // Check if session already exists by session_replay_id
        let existing = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::SessionReplayId.eq(session_id))
            .one(&txn)
            .await?;

        if let Some(existing) = existing {
            if existing.project_id != project_id {
                return Err(SessionReplayError::CrossProjectAccess {
                    session_replay_id: session_id.into(),
                    project_id,
                });
            }
            // Out-of-order source segments can initialize a replay before its
            // snapshot arrives. Reconcile earlier metadata rather than keeping
            // unknown viewport/URL fields for the lifetime of the recording.
            let earlier =
                created_at.is_some_and(|time| existing.created_at.is_none_or(|old| time < old));
            let missing_viewport = (metadata.viewport.width > 0
                && existing.viewport_width.unwrap_or(0) == 0)
                || (metadata.viewport.height > 0 && existing.viewport_height.unwrap_or(0) == 0);
            if earlier || missing_viewport {
                let mut model: session_replay_sessions::ActiveModel = existing.into();
                model.created_at = Set(created_at);
                if metadata.viewport.width > 0 {
                    model.viewport_width = Set(Some(metadata.viewport.width as i32));
                }
                if metadata.viewport.height > 0 {
                    model.viewport_height = Set(Some(metadata.viewport.height as i32));
                }
                if !metadata.url.is_empty() {
                    model.url = Set(Some(metadata.url.clone()));
                }
                model.update(&txn).await?;
            }
            // Still commit: a lookup-miss above may have upserted the
            // visitor row (or bumped its `last_seen`), and that write is
            // real and wanted even though this call turns out to be a no-op
            // retry of an already-initialized session.
            txn.commit().await?;
            info!(
                "Session {} already exists, skipping initialization",
                session_id
            );
            return Ok(session_id.to_string());
        }

        // Parse user agent
        let browser_info = BrowserInfo::from_user_agent(Some(&metadata.user_agent));

        // Create session
        let session_model = session_replay_sessions::ActiveModel {
            id: sea_orm::NotSet,
            session_replay_id: Set(session_id.to_string()),
            visitor_id: Set(visitor_id_int),
            project_id: Set(project_id),
            // NULL, never a `0` sentinel: there is no `environments.id = 0`
            // or `deployments.id = 0`, so `unwrap_or(0)` FK-violated on every
            // host that resolved to a project without a live deployment.
            environment_id: Set(environment_id),
            deployment_id: Set(deployment_id),
            created_at: Set(created_at),
            user_agent: Set(Some(metadata.user_agent)),
            browser: Set(browser_info.browser),
            browser_version: Set(browser_info.browser_version),
            operating_system: Set(browser_info.operating_system),
            operating_system_version: Set(browser_info.operating_system_version),
            device_type: Set(browser_info.device_type),
            viewport_width: Set(Some(metadata.viewport.width as i32)),
            viewport_height: Set(Some(metadata.viewport.height as i32)),
            screen_width: Set(Some(metadata.screen.width as i32)),
            screen_height: Set(Some(metadata.screen.height as i32)),
            language: Set(Some(metadata.language)),
            timezone: Set(Some(metadata.timezone)),
            url: Set(Some(metadata.url)),
            duration: Set(None), // Will be calculated as events are added
            is_active: Set(true),
        };

        session_model.insert(&txn).await?;
        txn.commit().await?;
        info!("Session {} initialized successfully", session_id);

        Ok(session_id.to_string())
    }

    /// Advance `last_seen` on a visitor row found by `initialize_session`.
    /// `None` means the row no longer exists (retention removed it after the
    /// lookup), so the caller resolves the visitor again through the upsert a
    /// lookup miss uses instead of attaching a session to a stale id.
    async fn touch_visitor(
        &self,
        txn: &DatabaseTransaction,
        visitor_row_id: i32,
        project_id: i32,
    ) -> Result<Option<i32>, SessionReplayError> {
        let result = visitor::Entity::update_many()
            .col_expr(visitor::Column::LastSeen, Expr::value(Utc::now()))
            .filter(visitor::Column::Id.eq(visitor_row_id))
            .filter(visitor::Column::ProjectId.eq(project_id))
            .exec(txn)
            .await?;
        if result.rows_affected == 0 {
            tracing::warn!(
                visitor_row_id,
                project_id,
                "Visitor row was removed (retention) before session-replay init could refresh                  it; creating it again"
            );
            return Ok(None);
        }
        Ok(Some(visitor_row_id))
    }

    /// Upsert a visitor row when this session's `visitor_id` has no matching
    /// row yet. Mirrors `ProxyLogBatchWriter::upsert_visitor` and
    /// `EventsService::upsert_visitor_on_miss` (same columns, same
    /// `ON CONFLICT (visitor_id, project_id)` key) so whichever writer lands
    /// first creates the canonical row. The writers stamp different clocks, so
    /// on conflict `first_seen` only moves earlier and `last_seen` only later
    /// (#2459); this writer knows no location or attribution, and the others
    /// fill those in when they touch the row.
    ///
    /// Only the fields available at `init` time (visitor id, project,
    /// environment, user agent) are populated; the rest default to their
    /// "unknown" values the same way the proxy's own speculative upsert
    /// does. `has_activity` is left `false` rather than `true`: unlike
    /// `EventsService`'s version (called because a real event just landed),
    /// this call site has not observed a page-view, only a replay session
    /// starting -- `record_event` flips it to `true` when the real event
    /// arrives, whichever writer created the row.
    async fn upsert_visitor_on_miss(
        &self,
        txn: &DatabaseTransaction,
        visitor_id: &str,
        project_id: i32,
        environment_id: Option<i32>,
        user_agent: &str,
    ) -> Result<i32, SessionReplayError> {
        let now = chrono::Utc::now();
        let stmt = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"INSERT INTO visitor (
                visitor_id, project_id, environment_id,
                first_seen, last_seen,
                user_agent, ip_address_id, is_crawler, crawler_name, has_activity,
                first_referrer, first_referrer_hostname, first_channel,
                first_utm_source, first_utm_medium, first_utm_campaign
            ) VALUES (
                $1, $2, $3, $4, $5, $6, NULL, false, NULL, false,
                NULL, NULL, NULL, NULL, NULL, NULL
            )
            ON CONFLICT (visitor_id, project_id) DO UPDATE SET
                first_seen = LEAST(visitor.first_seen, EXCLUDED.first_seen),
                last_seen = GREATEST(visitor.last_seen, EXCLUDED.last_seen)
            RETURNING id"#,
            [
                visitor_id.to_string().into(),
                project_id.into(),
                environment_id.into(),
                now.into(),
                now.into(),
                user_agent.to_string().into(),
            ],
        );

        let row = txn.query_one(stmt).await?.ok_or_else(|| {
            SessionReplayError::Database(sea_orm::DbErr::RecordNotFound(format!(
                "visitor upsert for visitor_id={visitor_id} project_id={project_id} returned no row"
            )))
        })?;
        row.try_get::<i32>("", "id")
            .map_err(SessionReplayError::Database)
    }

    /// Add events to an existing session (events are already base64 encoded and compressed).
    ///
    /// `project_id` must match the project that owns the session.  If the
    /// session exists but belongs to a different project, `CrossProjectAccess`
    /// is returned so that the handler can surface a 404 — preventing
    /// cross-tenant event injection and avoiding existence disclosure.
    ///
    /// `batch_id`, when supplied, makes the call idempotent: a batch already
    /// recorded for this session is discarded and `Ok(0)` returned. The browser
    /// SDK resends a failed batch verbatim under a stable id, so without this a
    /// single timed-out request appends its events again on every retry. It is
    /// optional because older SDKs do not send one; those clients keep the old
    /// at-least-once behaviour.
    pub async fn add_session_events(
        &self,
        project_id: i32,
        session_id: &str,
        events_base64: &str,
        batch_id: Option<&str>,
    ) -> Result<usize, SessionReplayError> {
        info!("Adding events to session: {}", session_id);

        // Validate before touching the database: this route is unauthenticated,
        // so the cheapest rejection has to come first.
        if let Some(batch_id) = batch_id {
            if let Some(reason) = batch_id_rejection_reason(batch_id) {
                return Err(SessionReplayError::InvalidBatchId {
                    session_replay_id: session_id.to_string(),
                    reason,
                });
            }
        }

        // Verify session exists by session_replay_id AND project_id to prevent
        // cross-tenant injection: an attacker who guesses another tenant's
        // session_replay_id must not be able to append events to it.
        let session = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::SessionReplayId.eq(session_id))
            .filter(session_replay_sessions::Column::IsActive.eq(true))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SessionReplayError::SessionNotFound(session_id.to_string()))?;

        // Enforce project ownership after the session is found so we return
        // the same 404 path for both "not found" and "wrong project".
        if session.project_id != project_id {
            tracing::warn!(
                session_replay_id = %session_id,
                session_project_id = %session.project_id,
                request_project_id = %project_id,
                "Cross-project event injection attempt rejected"
            );
            return Err(SessionReplayError::CrossProjectAccess {
                session_replay_id: session_id.to_string(),
                project_id,
            });
        }

        // Decode and decompress events.
        //
        // Read one byte past the limit rather than trusting the stream: zlib
        // expands roughly 1000:1 on repetitive input, so the request body cap
        // does not bound what this allocates. Overshooting by a byte is what
        // makes "hit the limit" distinguishable from "exactly at the limit".
        let compressed = STANDARD.decode(events_base64)?;
        let decoder = ZlibDecoder::new(&compressed[..]);
        let mut decompressed = String::new();
        decoder
            .take(MAX_DECOMPRESSED_BYTES as u64 + 1)
            .read_to_string(&mut decompressed)
            .map_err(|e| {
                SessionReplayError::DecompressionError(format!(
                    "Failed to decompress events: {}",
                    e
                ))
            })?;

        if decompressed.len() > MAX_DECOMPRESSED_BYTES {
            return Err(SessionReplayError::BatchTooLarge {
                session_replay_id: session_id.to_string(),
                unit: "decompressed bytes",
                actual: decompressed.len(),
                limit: MAX_DECOMPRESSED_BYTES,
            });
        }

        let events: Value = serde_json::from_str(&decompressed)?;

        // Extract events handling both formats
        let events_to_store = self.extract_events_from_json(&events)?;
        let event_count = events_to_store.len();

        if event_count > MAX_EVENTS_PER_BATCH {
            return Err(SessionReplayError::BatchTooLarge {
                session_replay_id: session_id.to_string(),
                unit: "events",
                actual: event_count,
                limit: MAX_EVENTS_PER_BATCH,
            });
        }

        // A batch with nothing in it must not reach the transaction. Claiming a
        // marker for it would write a row per request while storing no events —
        // an unauthenticated client could grow the dedup table using empty
        // payloads. There is also nothing to deduplicate.
        if event_count == 0 {
            debug!(
                session_replay_id = %session_id,
                "Ignoring session replay batch that carried no events"
            );
            return Ok(0);
        }

        self.append_decoded_events(session, events_to_store, batch_id, None)
            .await
    }

    /// Wire-independent ingestion for recording adapters. Uses the same native
    /// batch markers, writes and retention as the Temps browser SDK. Source
    /// sequence breaks timestamp ties when segments arrive out of order; this
    /// internal ordering field is removed from the playback response.
    pub async fn add_decoded_session_events(
        &self,
        project_id: i32,
        session_id: &str,
        events: Vec<Value>,
        batch_id: &str,
        source_sequence: u32,
    ) -> Result<usize, SessionReplayError> {
        if let Some(reason) = batch_id_rejection_reason(batch_id) {
            return Err(SessionReplayError::InvalidBatchId {
                session_replay_id: session_id.into(),
                reason,
            });
        }
        if events.len() > MAX_EVENTS_PER_BATCH
            || serde_json::to_vec(&events)?.len() > MAX_DECOMPRESSED_BYTES
        {
            return Err(SessionReplayError::BatchTooLarge {
                session_replay_id: session_id.into(),
                unit: "events",
                actual: events.len(),
                limit: MAX_EVENTS_PER_BATCH,
            });
        }
        for event in &events {
            if !event.is_object()
                || recording_timestamp(event).is_none()
                || event
                    .get("type")
                    .and_then(Value::as_i64)
                    .is_none_or(|t| !(0..=6).contains(&t))
                || event.get("_temps_source_order").is_some()
            {
                return Err(SessionReplayError::InvalidPackedData(
                    "invalid decoded replay event".into(),
                ));
            }
        }
        let session = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::SessionReplayId.eq(session_id))
            .filter(session_replay_sessions::Column::IsActive.eq(true))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SessionReplayError::SessionNotFound(session_id.into()))?;
        if session.project_id != project_id {
            return Err(SessionReplayError::CrossProjectAccess {
                session_replay_id: session_id.into(),
                project_id,
            });
        }
        self.append_decoded_events(session, events, Some(batch_id), Some(source_sequence))
            .await
    }

    async fn append_decoded_events(
        &self,
        session: session_replay_sessions::Model,
        mut events_to_store: Vec<Value>,
        batch_id: Option<&str>,
        source_sequence: Option<u32>,
    ) -> Result<usize, SessionReplayError> {
        let session_id = session.session_replay_id.as_str();
        let event_count = events_to_store.len();
        if event_count == 0 {
            return Ok(0);
        }
        if let Some(sequence) = source_sequence {
            for (index, event) in events_to_store.iter_mut().enumerate() {
                event["_temps_source_order"] = serde_json::json!([sequence, index]);
            }
        }
        // The marker and the events go in together. Claiming the batch outside
        // a transaction would let a failed event insert leave the marker
        // behind, and the client's retry would then be discarded as a
        // duplicate — turning a retryable error into permanent data loss.
        let txn = self.db.begin().await?;

        if source_sequence.is_some() {
            // Bound each replay to the native reader's 50k event window. Lock
            // the session so concurrent segments cannot race this admission.
            txn.query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id FROM session_replay_sessions WHERE id = $1 FOR UPDATE",
                [session.id.into()],
            ))
            .await?;
        }

        if let Some(batch_id) = batch_id {
            let marker = session_replay_ingest_batches::ActiveModel {
                id: sea_orm::NotSet,
                session_id: Set(session.id),
                batch_id: Set(batch_id.to_string()),
                event_count: Set(event_count as i32),
                received_at: Set(Utc::now().into()),
            };

            // Claiming the batch *is* the duplicate check: the unique index on
            // (session_id, batch_id) decides it, so two concurrent retries of
            // the same batch cannot both win the way a read-then-write check
            // would allow.
            let claimed = session_replay_ingest_batches::Entity::insert(marker)
                .on_conflict(
                    OnConflict::columns([
                        session_replay_ingest_batches::Column::SessionId,
                        session_replay_ingest_batches::Column::BatchId,
                    ])
                    .do_nothing()
                    .to_owned(),
                )
                .exec_without_returning(&txn)
                .await?;

            if claimed == 0 {
                txn.rollback().await?;
                // `?batch_id` (Debug) rather than `%` — the value is
                // client-supplied, and Debug escapes control characters so a
                // crafted id cannot forge lines in an operator's log.
                debug!(
                    session_replay_id = %session_id,
                    ?batch_id,
                    "Discarded duplicate session replay batch"
                );
                return Ok(0);
            }
        }

        if source_sequence.is_some() {
            let total = session_replay_events::Entity::find()
                .filter(session_replay_events::Column::SessionId.eq(session.id))
                .count(&txn)
                .await?;
            if total + event_count as u64 > 50_000 {
                return Err(SessionReplayError::BatchTooLarge {
                    session_replay_id: session_id.into(),
                    unit: "session events",
                    actual: total as usize + event_count,
                    limit: 50_000,
                });
            }
        }

        // Insert in batches rather than one round-trip per event. rrweb emits
        // hundreds to thousands of events per flush (mousemove/scroll sampling
        // dominates), so a row-at-a-time loop costs one network round-trip per
        // event: a few thousand events at even 10-20ms each exceeds the
        // proxy's upstream read timeout, the browser's retry then re-sends the
        // same batch, and the retries stack until the endpoint collapses under
        // its own queue. Batching turns that into a handful of statements.
        for chunk in events_to_store.chunks(EVENT_INSERT_CHUNK_SIZE) {
            let models = chunk.iter().map(|event| {
                let timestamp = recording_timestamp(event).unwrap_or(0);
                let event_type = event.get("type").and_then(|t| t.as_i64()).map(|t| t as i32);

                session_replay_events::ActiveModel {
                    id: sea_orm::NotSet,
                    session_id: Set(session.id),
                    data: Set(event.to_string()),
                    timestamp: Set(timestamp),
                    r#type: Set(event_type),
                    is_active: Set(true),
                }
            });

            // `exec_without_returning` skips the RETURNING clause — the
            // generated ids are not used, and not shipping them back keeps
            // the response for a 1000-row batch small.
            session_replay_events::Entity::insert_many(models)
                .exec_without_returning(&txn)
                .await?;
        }

        if source_sequence.is_some() {
            // The native list hides recordings without duration. Commit it
            // with the source marker/events, so a failed summary update cannot
            // leave a deduplicated but invisible recording after retry.
            txn.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
                "UPDATE session_replay_sessions SET duration = LEAST(2147483647, GREATEST(0, (SELECT MAX(timestamp)-MIN(timestamp) FROM session_replay_events WHERE session_id=$1 AND is_active=true))) WHERE id=$1",[session.id.into()])).await?;
        }

        txn.commit().await?;

        // Recompute duration from ALL stored events (not just this batch)
        if event_count > 0 && source_sequence.is_none() {
            self.compute_and_update_session_duration(session_id, session.id)
                .await?;
        }

        info!("Added {} events to session {}", event_count, session_id);
        Ok(event_count)
    }

    /// Store a packed session replay from rrweb
    pub async fn store_packed_session_replay(
        &self,
        packed_data: PackedEvents,
        deployment_id: Option<i32>,
    ) -> Result<String, SessionReplayError> {
        info!(
            "Storing packed session replay for session: {}",
            packed_data.session_id
        );

        // Look up visitor by visitor_id GUID
        let visitor = visitor::Entity::find()
            .filter(visitor::Column::VisitorId.eq(&packed_data.metadata.visitor_id))
            .one(self.db.as_ref())
            .await?;

        let visitor = match visitor {
            Some(v) => v,
            None => {
                return Err(SessionReplayError::VisitorNotFound(
                    packed_data.metadata.visitor_id.clone(),
                ));
            }
        };

        let visitor_id_int = visitor.id;
        let project_id = visitor.project_id;
        let environment_id = visitor.environment_id;

        // Unpack the events
        let unpacked = self.unpack_events(&packed_data)?;

        // Parse timestamp
        let created_at = DateTime::parse_from_rfc3339(&packed_data.metadata.timestamp)
            .map(|dt| dt.with_timezone(&Utc))
            .ok();

        // Parse user agent
        let browser_info = BrowserInfo::from_user_agent(Some(&packed_data.metadata.user_agent));

        // Create session
        let session_model = session_replay_sessions::ActiveModel {
            id: sea_orm::NotSet,
            session_replay_id: Set(packed_data.session_id.clone()),
            visitor_id: Set(visitor_id_int),
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            deployment_id: Set(deployment_id),
            created_at: Set(created_at),
            user_agent: Set(Some(packed_data.metadata.user_agent)),
            browser: Set(browser_info.browser),
            browser_version: Set(browser_info.browser_version),
            operating_system: Set(browser_info.operating_system),
            operating_system_version: Set(browser_info.operating_system_version),
            device_type: Set(browser_info.device_type),
            viewport_width: Set(Some(packed_data.metadata.viewport.width as i32)),
            viewport_height: Set(Some(packed_data.metadata.viewport.height as i32)),
            screen_width: Set(Some(packed_data.metadata.screen.width as i32)),
            screen_height: Set(Some(packed_data.metadata.screen.height as i32)),
            language: Set(Some(packed_data.metadata.language)),
            timezone: Set(Some(packed_data.metadata.timezone)),
            url: Set(Some(packed_data.metadata.url)),
            duration: Set(None), // Will be calculated later
            is_active: Set(true),
        };

        session_model.insert(self.db.as_ref()).await?;

        // Store events - handle both array and object formats
        let events_to_store = self.extract_events_from_json(&unpacked.events)?;
        let event_count = events_to_store.len();

        // Look up session integer ID once (not per-event)
        let session_int_id = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::SessionReplayId.eq(&packed_data.session_id))
            .one(self.db.as_ref())
            .await?
            .map(|s| s.id)
            .unwrap_or(0); // This should exist since we just created it

        for event in events_to_store {
            let timestamp = event.get("timestamp").and_then(|t| t.as_i64()).unwrap_or(0);
            let event_type = event.get("type").and_then(|t| t.as_i64()).map(|t| t as i32);

            let event_model = session_replay_events::ActiveModel {
                id: sea_orm::NotSet,
                session_id: Set(session_int_id),
                data: Set(event.to_string()),
                timestamp: Set(timestamp),
                r#type: Set(event_type),
                is_active: Set(true),
            };

            event_model.insert(self.db.as_ref()).await?;
        }

        // Compute duration from all stored events
        if event_count > 0 {
            self.compute_and_update_session_duration(&packed_data.session_id, session_int_id)
                .await?;
        }

        info!(
            "Stored {} events for session {}",
            event_count, packed_data.session_id
        );

        Ok(packed_data.session_id)
    }

    /// Store or update a session replay with automatic visitor handling
    pub async fn store_or_update_session_replay(
        &self,
        session_id: &str,
        visitor_id: i32,
        packed_data: String,
        metadata: Option<SessionMetadata>,
        deployment_id: Option<i32>,
    ) -> Result<String, SessionReplayError> {
        info!(
            "Store or update session replay for session: {}, visitor: {}",
            session_id, visitor_id
        );

        // Check if session exists by session_replay_id
        let existing_session = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::SessionReplayId.eq(session_id))
            .filter(session_replay_sessions::Column::IsActive.eq(true))
            .one(self.db.as_ref())
            .await?;

        if existing_session.is_none() {
            // Get visitor to extract project_id and environment_id
            let visitor = visitor::Entity::find_by_id(visitor_id)
                .one(self.db.as_ref())
                .await?
                .ok_or_else(|| SessionReplayError::VisitorNotFound(visitor_id.to_string()))?;

            let project_id = visitor.project_id;
            let environment_id = visitor.environment_id;

            // Parse user agent if available
            let browser_info = if let Some(meta) = metadata.as_ref() {
                BrowserInfo::from_user_agent(Some(&meta.user_agent))
            } else {
                BrowserInfo::default()
            };

            // Create new session
            let now = Utc::now();
            let session_model = session_replay_sessions::ActiveModel {
                id: sea_orm::NotSet,
                session_replay_id: Set(session_id.to_string()),
                visitor_id: Set(visitor_id),
                project_id: Set(project_id),
                environment_id: Set(environment_id),
                deployment_id: Set(deployment_id),
                created_at: Set(Some(now)),
                user_agent: Set(metadata.as_ref().map(|m| m.user_agent.clone())),
                browser: Set(browser_info.browser),
                browser_version: Set(browser_info.browser_version),
                operating_system: Set(browser_info.operating_system),
                operating_system_version: Set(browser_info.operating_system_version),
                device_type: Set(browser_info.device_type),
                viewport_width: Set(metadata.as_ref().map(|m| m.viewport.width as i32)),
                viewport_height: Set(metadata.as_ref().map(|m| m.viewport.height as i32)),
                screen_width: Set(metadata.as_ref().map(|m| m.screen.width as i32)),
                screen_height: Set(metadata.as_ref().map(|m| m.screen.height as i32)),
                language: Set(metadata.as_ref().map(|m| m.language.clone())),
                timezone: Set(metadata.as_ref().map(|m| m.timezone.clone())),
                url: Set(metadata.as_ref().map(|m| m.url.clone())),
                duration: Set(None),
                is_active: Set(true),
            };
            session_model.insert(self.db.as_ref()).await?;
            info!("Created new session replay session: {}", session_id);
        }

        // Store events if provided - create a PackedEvents struct for unpacking
        let packed_events = PackedEvents {
            session_id: session_id.to_string(),
            events: packed_data,
            is_packed: true,
            metadata: metadata.clone().unwrap_or_else(|| {
                // Provide default metadata if not available
                SessionMetadata {
                    visitor_id: visitor_id.to_string(),
                    user_agent: String::from("Unknown"),
                    language: String::from("en"),
                    timezone: String::from("UTC"),
                    screen: Screen {
                        width: 1920,
                        height: 1080,
                        color_depth: 24,
                    },
                    viewport: Viewport {
                        width: 1920,
                        height: 1080,
                    },
                    timestamp: Utc::now().to_rfc3339(),
                    url: String::from(""),
                }
            }),
        };

        let unpacked = self.unpack_events(&packed_events)?;

        // Extract events handling both formats
        let events_to_store = self.extract_events_from_json(&unpacked.events)?;

        if !events_to_store.is_empty() {
            // Look up session integer ID once (not per-event)
            let session_int_id = session_replay_sessions::Entity::find()
                .filter(session_replay_sessions::Column::SessionReplayId.eq(session_id))
                .one(self.db.as_ref())
                .await?
                .map(|s| s.id)
                .unwrap_or(0); // This should exist

            for event in &events_to_store {
                let timestamp = event.get("timestamp").and_then(|t| t.as_i64()).unwrap_or(0);
                let event_type = event.get("type").and_then(|t| t.as_i64()).map(|t| t as i32);

                let event_model = session_replay_events::ActiveModel {
                    id: sea_orm::NotSet,
                    session_id: Set(session_int_id),
                    data: Set(event.to_string()),
                    timestamp: Set(timestamp),
                    r#type: Set(event_type),
                    is_active: Set(true),
                };

                event_model.insert(self.db.as_ref()).await?;
            }

            // Recompute duration from ALL stored events (not just this batch)
            self.compute_and_update_session_duration(session_id, session_int_id)
                .await?;

            info!(
                "Stored {} events for session {}",
                events_to_store.len(),
                session_id
            );
        }
        Ok(session_id.to_string())
    }

    /// Extract events from JSON value (handles both array and object with numeric keys)
    fn extract_events_from_json(&self, events: &Value) -> Result<Vec<Value>, SessionReplayError> {
        if let Some(events_array) = events.as_array() {
            // Already an array, return as-is
            return Ok(events_array.clone());
        } else if let Some(events_obj) = events.as_object() {
            // Object with numeric keys - convert to sorted array
            let mut events_vec = Vec::new();

            // Collect numeric keys and sort them
            let mut numeric_keys: Vec<usize> = events_obj
                .keys()
                .filter_map(|k| k.parse::<usize>().ok())
                .collect();
            numeric_keys.sort();

            // Extract events in order
            for key in numeric_keys {
                if let Some(event) = events_obj.get(&key.to_string()) {
                    events_vec.push(event.clone());
                }
            }

            // Also check for special keys like "v" for metadata
            debug!("Extracted {} events from object format", events_vec.len());

            return Ok(events_vec);
        }

        // Not an array or object with events
        Ok(Vec::new())
    }

    /// Unpack compressed rrweb events
    fn unpack_events(
        &self,
        packed_data: &PackedEvents,
    ) -> Result<UnpackedEvents, SessionReplayError> {
        debug!("Decoding base64 for session: {}", packed_data.session_id);

        // Decode base64
        let compressed = STANDARD.decode(&packed_data.events)?;

        debug!("Decompressing with zlib...");

        // Decompress with zlib
        let mut decoder = ZlibDecoder::new(&compressed[..]);
        let mut decompressed = String::new();
        decoder.read_to_string(&mut decompressed).map_err(|e| {
            SessionReplayError::DecompressionError(format!("Failed to decompress events: {}", e))
        })?;

        // Parse the decompressed JSON
        let events: Value = serde_json::from_str(&decompressed)?;

        // Log what format we received
        if events.is_array() {
            if let Some(arr) = events.as_array() {
                debug!("Successfully unpacked {} events (array format)", arr.len());
            }
        } else if events.is_object() {
            let event_count = self.extract_events_from_json(&events)?.len();
            debug!(
                "Successfully unpacked {} events (object format)",
                event_count
            );
        }

        Ok(UnpackedEvents {
            session_id: packed_data.session_id.clone(),
            events,
            is_packed: false,
            metadata: packed_data.metadata.clone(),
        })
    }

    /// Get session replays for a project
    pub async fn get_sessions_for_project(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        page: u64,
        per_page: u64,
    ) -> Result<(Vec<SessionReplayWithVisitor>, u64), SessionReplayError> {
        info!(
            "Getting session replays for project: {}, environment: {:?}",
            project_id, environment_id
        );

        // Build filtered base for total count. Exclude replays with no
        // measurable duration: both 0ms and NULL (never-finalized sessions,
        // typically single-burst bot traffic) have nothing to play back.
        // Also exclude soft-deleted sessions (is_active=false) — otherwise a
        // deleted replay keeps showing up here forever, since delete_session_replay
        // only flips the flag and no read path ever checked it.
        let mut count_select = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::ProjectId.eq(project_id))
            .filter(session_replay_sessions::Column::Duration.gt(0))
            .filter(session_replay_sessions::Column::IsActive.eq(true));
        if let Some(env_id) = environment_id {
            count_select =
                count_select.filter(session_replay_sessions::Column::EnvironmentId.eq(env_id));
        }
        let total_count: u64 = count_select.count(self.db.as_ref()).await?;

        // Same duration/is_active filters as the count query above — must stay in sync.
        let mut query = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::ProjectId.eq(project_id))
            .filter(session_replay_sessions::Column::Duration.gt(0))
            .filter(session_replay_sessions::Column::IsActive.eq(true))
            .inner_join(visitor::Entity)
            .join(
                sea_orm::JoinType::LeftJoin,
                visitor::Relation::IpGeolocations.def(),
            )
            .select_only()
            .columns([
                session_replay_sessions::Column::Id,
                session_replay_sessions::Column::SessionReplayId,
                session_replay_sessions::Column::VisitorId,
                session_replay_sessions::Column::CreatedAt,
                session_replay_sessions::Column::UserAgent,
                session_replay_sessions::Column::Browser,
                session_replay_sessions::Column::BrowserVersion,
                session_replay_sessions::Column::OperatingSystem,
                session_replay_sessions::Column::OperatingSystemVersion,
                session_replay_sessions::Column::DeviceType,
                session_replay_sessions::Column::ViewportWidth,
                session_replay_sessions::Column::ViewportHeight,
                session_replay_sessions::Column::ScreenWidth,
                session_replay_sessions::Column::ScreenHeight,
                session_replay_sessions::Column::Language,
                session_replay_sessions::Column::Timezone,
                session_replay_sessions::Column::Url,
                session_replay_sessions::Column::Duration,
            ])
            .expr_as(
                Expr::col((visitor::Entity, visitor::Column::Id)),
                "visitor_internal_id",
            )
            .expr_as(
                Expr::col((visitor::Entity, visitor::Column::VisitorId)),
                "visitor_uuid",
            )
            .expr_as(
                Expr::col((visitor::Entity, visitor::Column::ProjectId)),
                "visitor_project_id",
            )
            .expr_as(
                Expr::col((visitor::Entity, visitor::Column::EnvironmentId)),
                "visitor_environment_id",
            )
            .expr_as(
                Expr::col((visitor::Entity, visitor::Column::FirstSeen)),
                "visitor_first_seen",
            )
            .expr_as(
                Expr::col((visitor::Entity, visitor::Column::LastSeen)),
                "visitor_last_seen",
            )
            .expr_as(
                Expr::col((visitor::Entity, visitor::Column::UserAgent)),
                "visitor_user_agent",
            )
            .expr_as(
                Expr::col((visitor::Entity, visitor::Column::IsCrawler)),
                "visitor_is_crawler",
            )
            .expr_as(
                Expr::col((visitor::Entity, visitor::Column::CrawlerName)),
                "visitor_crawler_name",
            )
            .expr_as(
                Expr::col((visitor::Entity, visitor::Column::CustomData)),
                "visitor_custom_data",
            )
            // Geolocation fields from ip_geolocations (LEFT JOIN)
            .expr_as(
                Expr::col((ip_geolocations::Entity, ip_geolocations::Column::City)),
                "visitor_city",
            )
            .expr_as(
                Expr::col((ip_geolocations::Entity, ip_geolocations::Column::Country)),
                "visitor_country",
            )
            .expr_as(
                Expr::col((
                    ip_geolocations::Entity,
                    ip_geolocations::Column::CountryCode,
                )),
                "visitor_country_code",
            )
            .expr_as(
                Expr::col((ip_geolocations::Entity, ip_geolocations::Column::Region)),
                "visitor_region",
            )
            .order_by_desc(session_replay_sessions::Column::CreatedAt);

        if let Some(env_id) = environment_id {
            query = query.filter(session_replay_sessions::Column::EnvironmentId.eq(env_id));
        }

        let offset = (page.saturating_sub(1)) * per_page;
        let rows: Vec<SessionWithVisitorAndCountRow> = query
            .limit(per_page)
            .offset(offset)
            .into_model::<SessionWithVisitorAndCountRow>()
            .all(self.db.as_ref())
            .await?;

        let results = rows
            .into_iter()
            .map(|row| {
                SessionReplayWithVisitor {
                    id: row.id,
                    session_replay_id: row.session_replay_id,
                    visitor_id: row.visitor_id,
                    created_at: row.created_at,
                    user_agent: row.user_agent,
                    viewport_width: row.viewport_width,
                    viewport_height: row.viewport_height,
                    screen_width: row.screen_width,
                    screen_height: row.screen_height,
                    language: row.language,
                    timezone: row.timezone,
                    url: row.url,
                    duration: row.duration,
                    // Parsed user agent fields
                    browser: row.browser,
                    browser_version: row.browser_version,
                    operating_system: row.operating_system,
                    operating_system_version: row.operating_system_version,
                    device_type: row.device_type,
                    // Visitor info merged
                    visitor_internal_id: row.visitor_internal_id,
                    visitor_user_agent: row.visitor_user_agent,
                    visitor_uuid: row.visitor_uuid,
                    visitor_project_id: row.visitor_project_id,
                    visitor_environment_id: row.visitor_environment_id,
                    visitor_first_seen: row.visitor_first_seen,
                    visitor_last_seen: row.visitor_last_seen,
                    visitor_is_crawler: row.visitor_is_crawler,
                    visitor_crawler_name: row.visitor_crawler_name,
                    visitor_custom_data: row.visitor_custom_data,
                    // Geolocation fields
                    visitor_city: row.visitor_city,
                    visitor_country: row.visitor_country,
                    visitor_country_code: row.visitor_country_code,
                    visitor_region: row.visitor_region,
                }
            })
            .collect();

        Ok((results, total_count))
    }

    pub async fn get_sessions_for_visitor(
        &self,
        visitor_id: i32,
        page: u64,
        per_page: u64,
    ) -> Result<Vec<SessionReplayWithVisitor>, SessionReplayError> {
        info!("Getting session replays for visitor: {}", visitor_id);

        let offset = (page.saturating_sub(1)) * per_page;
        let query = format!(
            r#"
            SELECT
                s.id,
                s.session_replay_id,
                s.visitor_id,
                s.created_at,
                s.user_agent,
                s.browser,
                s.browser_version,
                s.operating_system,
                s.operating_system_version,
                s.device_type,
                s.viewport_width,
                s.viewport_height,
                s.screen_width,
                s.screen_height,
                s.language,
                s.timezone,
                s.url,
                s.duration,
                v.id as visitor_internal_id,
                v.visitor_id as visitor_uuid,
                v.project_id as visitor_project_id,
                v.environment_id as visitor_environment_id,
                v.first_seen as visitor_first_seen,
                v.last_seen as visitor_last_seen,
                v.user_agent as visitor_user_agent,
                v.is_crawler as visitor_is_crawler,
                v.crawler_name as visitor_crawler_name,
                v.custom_data as visitor_custom_data,
                g.city as visitor_city,
                g.country as visitor_country,
                g.country_code as visitor_country_code,
                g.region as visitor_region
            FROM session_replay_sessions s
            INNER JOIN visitor v ON s.visitor_id = v.id
            LEFT JOIN ip_geolocations g ON v.ip_address_id = g.id
            WHERE s.visitor_id = $1 AND s.duration > 0 AND s.is_active = true
            ORDER BY s.created_at DESC
            LIMIT {} OFFSET {}
            "#,
            per_page, offset
        );

        let statement = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            &query,
            vec![visitor_id.into()],
        );

        #[derive(Debug, FromQueryResult)]
        struct SessionReplayWithVisitorQueryRow {
            pub id: i32,
            pub session_replay_id: String,
            pub visitor_id: i32,
            pub created_at: Option<UtcDateTime>,
            pub user_agent: Option<String>,
            pub browser: Option<String>,
            pub browser_version: Option<String>,
            pub operating_system: Option<String>,
            pub operating_system_version: Option<String>,
            pub device_type: Option<String>,
            pub viewport_width: Option<i32>,
            pub viewport_height: Option<i32>,
            pub screen_width: Option<i32>,
            pub screen_height: Option<i32>,
            pub language: Option<String>,
            pub timezone: Option<String>,
            pub url: Option<String>,
            pub duration: Option<i32>,
            pub visitor_internal_id: i32,
            pub visitor_uuid: String,
            pub visitor_project_id: i32,
            pub visitor_environment_id: Option<i32>,
            pub visitor_first_seen: UtcDateTime,
            pub visitor_last_seen: UtcDateTime,
            pub visitor_user_agent: Option<String>,
            pub visitor_is_crawler: bool,
            pub visitor_crawler_name: Option<String>,
            pub visitor_custom_data: Option<serde_json::Value>,
            pub visitor_city: Option<String>,
            pub visitor_country: Option<String>,
            pub visitor_country_code: Option<String>,
            pub visitor_region: Option<String>,
        }

        let query_results = SessionReplayWithVisitorQueryRow::find_by_statement(statement)
            .all(self.db.as_ref())
            .await?;

        let results = query_results
            .into_iter()
            .map(|row| {
                SessionReplayWithVisitor {
                    id: row.id,
                    session_replay_id: row.session_replay_id,
                    visitor_id: row.visitor_id,
                    created_at: row.created_at,
                    user_agent: row.user_agent,
                    viewport_width: row.viewport_width,
                    viewport_height: row.viewport_height,
                    screen_width: row.screen_width,
                    screen_height: row.screen_height,
                    language: row.language,
                    timezone: row.timezone,
                    url: row.url,
                    duration: row.duration,
                    // Parsed user agent fields
                    browser: row.browser,
                    browser_version: row.browser_version,
                    operating_system: row.operating_system,
                    operating_system_version: row.operating_system_version,
                    device_type: row.device_type,
                    // Visitor info merged
                    visitor_internal_id: row.visitor_internal_id,
                    visitor_user_agent: row.visitor_user_agent,
                    visitor_uuid: row.visitor_uuid,
                    visitor_project_id: row.visitor_project_id,
                    visitor_environment_id: row.visitor_environment_id,
                    visitor_first_seen: row.visitor_first_seen,
                    visitor_last_seen: row.visitor_last_seen,
                    visitor_is_crawler: row.visitor_is_crawler,
                    visitor_crawler_name: row.visitor_crawler_name,
                    visitor_custom_data: row.visitor_custom_data,
                    // Geolocation fields
                    visitor_city: row.visitor_city,
                    visitor_country: row.visitor_country,
                    visitor_country_code: row.visitor_country_code,
                    visitor_region: row.visitor_region,
                }
            })
            .collect();

        Ok(results)
    }

    /// Get a complete session replay with all events
    pub async fn get_session_replay(
        &self,
        session_id: i32,
    ) -> Result<SessionReplayWithEvents, SessionReplayError> {
        info!("Getting session replay: {}", session_id);

        // Get session with visitor data using join
        let query = r#"
            SELECT
                s.id,
                s.session_replay_id,
                s.visitor_id,
                s.created_at,
                s.user_agent,
                s.browser,
                s.browser_version,
                s.operating_system,
                s.operating_system_version,
                s.device_type,
                s.viewport_width,
                s.viewport_height,
                s.screen_width,
                s.screen_height,
                s.language,
                s.timezone,
                s.url,
                s.duration,
                v.id as visitor_internal_id,
                v.visitor_id as visitor_uuid,
                v.project_id as visitor_project_id,
                v.environment_id as visitor_environment_id,
                v.first_seen as visitor_first_seen,
                v.last_seen as visitor_last_seen,
                v.user_agent as visitor_user_agent,
                v.is_crawler as visitor_is_crawler,
                v.crawler_name as visitor_crawler_name,
                v.custom_data as visitor_custom_data,
                g.city as visitor_city,
                g.country as visitor_country,
                g.country_code as visitor_country_code,
                g.region as visitor_region
            FROM session_replay_sessions s
            INNER JOIN visitor v ON s.visitor_id = v.id
            LEFT JOIN ip_geolocations g ON v.ip_address_id = g.id
            WHERE s.id = $1 AND s.is_active = true
        "#;

        let statement = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            query,
            vec![session_id.into()],
        );

        let row = SessionReplayQueryResult::find_by_statement(statement)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SessionReplayError::SessionNotFound(session_id.to_string()))?;

        // Get events using the integer session ID.
        // Limit to 50 000 events to avoid loading hundreds of MB for very long sessions.
        const MAX_REPLAY_EVENTS: u64 = 50_000;

        let events = session_replay_events::Entity::find()
            .filter(session_replay_events::Column::SessionId.eq(row.id))
            .filter(session_replay_events::Column::IsActive.eq(true))
            .order_by_asc(session_replay_events::Column::Timestamp)
            .limit(MAX_REPLAY_EVENTS)
            .all(self.db.as_ref())
            .await?;

        let session_events: Result<Vec<SessionEvent>, SessionReplayError> = events
            .into_iter()
            .map(|event| {
                let data: Value = serde_json::from_str(&event.data)?;
                Ok(SessionEvent {
                    id: event.id,
                    session_id: event.session_id,
                    data,
                    timestamp: event.timestamp,
                    event_type: event.r#type,
                })
            })
            .collect();

        let mut session_events = session_events?;
        session_events.sort_by_key(|e| {
            let sequence = e.data.get("_temps_source_order").and_then(Value::as_array);
            (
                e.timestamp,
                sequence
                    .and_then(|s| s.first())
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                sequence
                    .and_then(|s| s.get(1))
                    .and_then(Value::as_u64)
                    .unwrap_or(e.id as u64),
            )
        });
        for event in &mut session_events {
            if let Some(data) = event.data.as_object_mut() {
                data.remove("_temps_source_order");
            }
        }

        let visitor = VisitorInfo {
            id: row.visitor_internal_id,
            visitor_id: row.visitor_uuid,
            project_id: row.visitor_project_id,
            environment_id: row.visitor_environment_id,
            first_seen: row.visitor_first_seen,
            last_seen: row.visitor_last_seen,
            user_agent: row.visitor_user_agent,
            is_crawler: row.visitor_is_crawler,
            crawler_name: row.visitor_crawler_name,
            custom_data: row.visitor_custom_data,
        };

        let session_info = SessionReplayInfo {
            id: row.id,
            session_replay_id: row.session_replay_id,
            visitor_id: row.visitor_id,
            created_at: row.created_at,
            user_agent: row.user_agent,
            viewport_width: row.viewport_width,
            viewport_height: row.viewport_height,
            screen_width: row.screen_width,
            screen_height: row.screen_height,
            language: row.language,
            timezone: row.timezone,
            url: row.url,
            duration: row.duration,
            visitor,
        };

        Ok(SessionReplayWithEvents {
            session: session_info,
            events: session_events,
        })
    }

    /// Get session replay data without events (merged with visitor data)
    pub async fn get_session_replay_without_events(
        &self,
        session_id: i32,
    ) -> Result<SessionReplayWithVisitor, SessionReplayError> {
        info!("Getting session replay without events: {}", session_id);

        // Get session with visitor data using join and count events
        let query = r#"
            SELECT
                s.id,
                s.session_replay_id,
                s.visitor_id,
                s.created_at,
                s.user_agent,
                s.browser,
                s.browser_version,
                s.operating_system,
                s.operating_system_version,
                s.device_type,
                s.viewport_width,
                s.viewport_height,
                s.screen_width,
                s.screen_height,
                s.language,
                s.timezone,
                s.url,
                s.duration,
                v.id as visitor_internal_id,
                v.visitor_id as visitor_uuid,
                v.project_id as visitor_project_id,
                v.environment_id as visitor_environment_id,
                v.first_seen as visitor_first_seen,
                v.last_seen as visitor_last_seen,
                v.user_agent as visitor_user_agent,
                v.is_crawler as visitor_is_crawler,
                v.crawler_name as visitor_crawler_name,
                v.custom_data as visitor_custom_data,
                g.city as visitor_city,
                g.country as visitor_country,
                g.country_code as visitor_country_code,
                g.region as visitor_region
            FROM session_replay_sessions s
            INNER JOIN visitor v ON s.visitor_id = v.id
            LEFT JOIN ip_geolocations g ON v.ip_address_id = g.id
            WHERE s.id = $1 AND s.is_active = true
        "#;

        let statement = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            query,
            vec![session_id.into()],
        );

        #[derive(Debug, FromQueryResult)]
        struct SessionReplayWithVisitorRow {
            pub id: i32,
            pub session_replay_id: String,
            pub visitor_id: i32,
            pub created_at: Option<UtcDateTime>,
            pub user_agent: Option<String>,
            pub browser: Option<String>,
            pub browser_version: Option<String>,
            pub operating_system: Option<String>,
            pub operating_system_version: Option<String>,
            pub device_type: Option<String>,
            pub viewport_width: Option<i32>,
            pub viewport_height: Option<i32>,
            pub screen_width: Option<i32>,
            pub screen_height: Option<i32>,
            pub language: Option<String>,
            pub timezone: Option<String>,
            pub url: Option<String>,
            pub duration: Option<i32>,
            pub visitor_internal_id: i32,
            pub visitor_uuid: String,
            pub visitor_project_id: i32,
            pub visitor_environment_id: Option<i32>,
            pub visitor_first_seen: UtcDateTime,
            pub visitor_last_seen: UtcDateTime,
            pub visitor_user_agent: Option<String>,
            pub visitor_is_crawler: bool,
            pub visitor_crawler_name: Option<String>,
            pub visitor_custom_data: Option<serde_json::Value>,
            pub visitor_city: Option<String>,
            pub visitor_country: Option<String>,
            pub visitor_country_code: Option<String>,
            pub visitor_region: Option<String>,
        }

        let row = SessionReplayWithVisitorRow::find_by_statement(statement)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SessionReplayError::SessionNotFound(session_id.to_string()))?;

        Ok(SessionReplayWithVisitor {
            id: row.id,
            session_replay_id: row.session_replay_id,
            visitor_id: row.visitor_id,
            created_at: row.created_at,
            user_agent: row.user_agent,
            viewport_width: row.viewport_width,
            viewport_height: row.viewport_height,
            screen_width: row.screen_width,
            screen_height: row.screen_height,
            language: row.language,
            timezone: row.timezone,
            url: row.url,
            duration: row.duration,
            // Use parsed user agent fields from database
            browser: row.browser,
            browser_version: row.browser_version,
            operating_system: row.operating_system,
            operating_system_version: row.operating_system_version,
            device_type: row.device_type,
            // Visitor info merged
            visitor_internal_id: row.visitor_internal_id,
            visitor_user_agent: row.visitor_user_agent,
            visitor_uuid: row.visitor_uuid,
            visitor_project_id: row.visitor_project_id,
            visitor_environment_id: row.visitor_environment_id,
            visitor_first_seen: row.visitor_first_seen,
            visitor_last_seen: row.visitor_last_seen,
            visitor_is_crawler: row.visitor_is_crawler,
            visitor_crawler_name: row.visitor_crawler_name,
            visitor_custom_data: row.visitor_custom_data,
            // Geolocation fields
            visitor_city: row.visitor_city,
            visitor_country: row.visitor_country,
            visitor_country_code: row.visitor_country_code,
            visitor_region: row.visitor_region,
        })
    }

    /// Unpack events without storing them (useful for debugging or inspection)
    pub fn unpack_events_only(
        &self,
        packed_data: &PackedEvents,
    ) -> Result<UnpackedEvents, SessionReplayError> {
        self.unpack_events(packed_data)
    }

    /// Compute session duration from all stored events (global min/max timestamps).
    /// This queries the actual events table to get the true session span,
    /// not just the span of a single batch.
    async fn compute_and_update_session_duration(
        &self,
        session_replay_id: &str,
        session_int_id: i32,
    ) -> Result<(), SessionReplayError> {
        #[derive(Debug, FromQueryResult)]
        struct TimestampRange {
            min_ts: Option<i64>,
            max_ts: Option<i64>,
        }

        let statement = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            r#"SELECT MIN(timestamp) as min_ts, MAX(timestamp) as max_ts
               FROM session_replay_events
               WHERE session_id = $1 AND is_active = true"#,
            vec![session_int_id.into()],
        );

        let result = TimestampRange::find_by_statement(statement)
            .one(self.db.as_ref())
            .await?;

        if let Some(TimestampRange {
            min_ts: Some(min),
            max_ts: Some(max),
        }) = result
        {
            let duration_ms = max.saturating_sub(min).clamp(0, i32::MAX as i64) as i32;
            self.update_session_duration(session_replay_id, duration_ms)
                .await?;
        }

        Ok(())
    }

    /// Update session duration
    pub async fn update_session_duration(
        &self,
        session_id: &str,
        duration: i32,
    ) -> Result<(), SessionReplayError> {
        info!(
            "Updating duration for session: {} to {} ms",
            session_id, duration
        );

        let session = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::SessionReplayId.eq(session_id))
            .filter(session_replay_sessions::Column::IsActive.eq(true))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SessionReplayError::SessionNotFound(session_id.to_string()))?;

        let mut session: session_replay_sessions::ActiveModel = session.into();
        session.duration = Set(Some(duration));
        session.update(self.db.as_ref()).await?;

        Ok(())
    }

    /// Hard-delete session replay events older than `retention_days` using
    /// the event `timestamp` column (unix milliseconds), then remove any
    /// sessions that no longer have events.
    pub async fn cleanup_old_session_events(&self, retention_days: i64) {
        let cutoff_ms = (Utc::now() - chrono::Duration::days(retention_days)).timestamp_millis();
        info!(
            "Session replay cleanup: deleting events older than {} ms (retention: {} days)",
            cutoff_ms, retention_days
        );

        // 1. Delete events older than cutoff directly by timestamp
        match session_replay_events::Entity::delete_many()
            .filter(session_replay_events::Column::Timestamp.lt(cutoff_ms))
            .exec(self.db.as_ref())
            .await
        {
            Ok(res) => {
                info!(
                    "Session replay cleanup: deleted {} event rows older than {} days",
                    res.rows_affected, retention_days
                );
            }
            Err(e) => {
                error!("Session replay cleanup: failed to delete old events: {}", e);
                return;
            }
        }

        // 2. Delete sessions that have no remaining events
        let cutoff_dt = Utc::now() - chrono::Duration::days(retention_days);
        match session_replay_sessions::Entity::delete_many()
            .filter(session_replay_sessions::Column::CreatedAt.lt(cutoff_dt))
            .exec(self.db.as_ref())
            .await
        {
            Ok(res) => {
                if res.rows_affected > 0 {
                    info!(
                        "Session replay cleanup: deleted {} old sessions",
                        res.rows_affected
                    );
                }
            }
            Err(e) => {
                error!(
                    "Session replay cleanup: failed to delete old sessions: {}",
                    e
                );
            }
        }
    }

    /// Delete a session replay (soft delete)
    pub async fn delete_session_replay(&self, session_id: &str) -> Result<(), SessionReplayError> {
        info!("Deleting session replay: {}", session_id);

        let session = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::SessionReplayId.eq(session_id))
            .filter(session_replay_sessions::Column::IsActive.eq(true))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SessionReplayError::SessionNotFound(session_id.to_string()))?;

        // Store the session ID before converting to ActiveModel
        let session_int_id = session.id;

        // Soft delete session
        let mut session: session_replay_sessions::ActiveModel = session.into();
        session.is_active = Set(false);
        session.update(self.db.as_ref()).await?;

        // Soft delete all events for this session in a single UPDATE instead of
        // loading every event into memory and updating one by one (N+1).
        session_replay_events::Entity::update_many()
            .col_expr(session_replay_events::Column::IsActive, Expr::value(false))
            .filter(session_replay_events::Column::SessionId.eq(session_int_id))
            .filter(session_replay_events::Column::IsActive.eq(true))
            .exec(self.db.as_ref())
            .await?;

        Ok(())
    }

    /// Return the project_id that owns the given session_replay_id string.
    ///
    /// Used by admin handlers that receive a string session_replay_id from
    /// URL path parameters and need a project_id to call `add_session_events`
    /// without doing an open cross-project lookup.
    pub async fn get_project_id_for_session(
        &self,
        session_replay_id: &str,
    ) -> Result<i32, SessionReplayError> {
        let session = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::SessionReplayId.eq(session_replay_id))
            .filter(session_replay_sessions::Column::IsActive.eq(true))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SessionReplayError::SessionNotFound(session_replay_id.to_string()))?;

        Ok(session.project_id)
    }

    // -----------------------------------------------------------------
    // Authorization lookups
    //
    // Most read/write handlers on this crate are keyed by session or
    // visitor id rather than project id, so there is no project_id in the
    // path for `project_access_guard!` to check. These resolve one so the
    // guard can run. They deliberately do NOT filter on `is_active`: an
    // authorization decision must be made for the row that exists, not
    // only for currently-live sessions, or ended sessions would fall out
    // of scoping entirely.
    // -----------------------------------------------------------------

    /// Project owning the session with this numeric primary key.
    pub async fn project_id_for_session_pk(
        &self,
        session_pk: i32,
    ) -> Result<i32, SessionReplayError> {
        let session = session_replay_sessions::Entity::find_by_id(session_pk)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SessionReplayError::SessionNotFound(session_pk.to_string()))?;
        Ok(session.project_id)
    }

    /// Project owning the session with this `session_replay_id` string,
    /// regardless of whether it is still active.
    pub async fn project_id_for_session_replay_id(
        &self,
        session_replay_id: &str,
    ) -> Result<i32, SessionReplayError> {
        let session = session_replay_sessions::Entity::find()
            .filter(session_replay_sessions::Column::SessionReplayId.eq(session_replay_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SessionReplayError::SessionNotFound(session_replay_id.to_string()))?;
        Ok(session.project_id)
    }

    /// Project the visitor belongs to.
    pub async fn project_id_for_visitor(&self, visitor_id: i32) -> Result<i32, SessionReplayError> {
        let visitor = temps_entities::visitor::Entity::find_by_id(visitor_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SessionReplayError::SessionNotFound(format!("visitor {visitor_id}")))?;
        Ok(visitor.project_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    fn make_session_model(
        id: i32,
        session_replay_id: &str,
        project_id: i32,
    ) -> session_replay_sessions::Model {
        session_replay_sessions::Model {
            id,
            session_replay_id: session_replay_id.to_string(),
            visitor_id: 1,
            project_id,
            environment_id: Some(1),
            deployment_id: Some(1),
            created_at: None,
            user_agent: None,
            browser: None,
            browser_version: None,
            operating_system: None,
            operating_system_version: None,
            device_type: None,
            viewport_width: None,
            viewport_height: None,
            screen_width: None,
            screen_height: None,
            language: None,
            timezone: None,
            url: None,
            duration: None,
            is_active: true,
        }
    }

    /// Cross-project injection attempt: session belongs to project 1 but
    /// caller presents project 2's host.  Must return CrossProjectAccess
    /// which the HTTP layer maps to 404 (no existence disclosure).
    #[tokio::test]
    async fn add_events_with_wrong_project_returns_not_found() {
        // Session is owned by project 1
        let session = make_session_model(42, "session-abc", 1);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session]])
            .into_connection();

        let service = SessionReplayService::new(Arc::new(db));

        // Caller claims to be project 2
        let result = service
            .add_session_events(2, "session-abc", "dGVzdA==", None) // "test" in base64
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(
                err,
                SessionReplayError::CrossProjectAccess {
                    session_replay_id: ref sid,
                    project_id: 2
                } if sid == "session-abc"
            ),
            "Expected CrossProjectAccess, got: {:?}",
            err
        );
    }

    /// Session not found (wrong session_replay_id string).  Must return
    /// SessionNotFound so the HTTP layer emits 404.
    #[tokio::test]
    async fn add_events_session_not_found_returns_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![] as Vec<session_replay_sessions::Model>])
            .into_connection();

        let service = SessionReplayService::new(Arc::new(db));

        let result = service
            .add_session_events(1, "does-not-exist", "dGVzdA==", None)
            .await;

        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), SessionReplayError::SessionNotFound(ref s) if s == "does-not-exist"),
            "Expected SessionNotFound"
        );
    }

    fn make_visitor_model(environment_id: Option<i32>) -> visitor::Model {
        let now = chrono::Utc::now();
        visitor::Model {
            id: 5,
            visitor_id: "visitor-abc".to_string(),
            project_id: 7,
            environment_id,
            first_seen: now,
            last_seen: now,
            user_agent: None,
            ip_address_id: None,
            is_crawler: false,
            crawler_name: None,
            custom_data: None,
            has_activity: true,
            first_referrer: None,
            first_referrer_hostname: None,
            first_channel: None,
            first_utm_source: None,
            first_utm_medium: None,
            first_utm_campaign: None,
            user_id: None,
            identity_source: None,
            identified_at: None,
            trait_sources: None,
        }
    }

    fn make_session_metadata() -> SessionMetadata {
        SessionMetadata {
            visitor_id: "visitor-abc".to_string(),
            user_agent: "Mozilla/5.0".to_string(),
            language: "en-US".to_string(),
            timezone: "UTC".to_string(),
            screen: Screen {
                width: 1920,
                height: 1080,
                color_depth: 24,
            },
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            timestamp: "2026-08-31T00:00:00Z".to_string(),
            url: "https://app.example.com/".to_string(),
        }
    }

    /// Regression test for the live FK-violation fixed alongside ADR-040:
    /// `initialize_session` used to write `environment_id.unwrap_or(0)` /
    /// `deployment_id.unwrap_or(0)`. There is no `environments.id = 0` or
    /// `deployments.id = 0`, so `/api/_temps/session-replay/init` 500'd for
    /// every host that resolved to a project without a live deployment. The
    /// insert must bind NULL.
    #[tokio::test]
    async fn initialize_session_writes_null_scope_not_zero_sentinel() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                // 1. visitor lookup
                .append_query_results(vec![vec![make_visitor_model(Some(3))]])
                // 1b. the visitor's `last_seen` is refreshed
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                // 2. existing-session lookup (none)
                .append_query_results(vec![vec![] as Vec<session_replay_sessions::Model>])
                // 3. the insert
                .append_query_results(vec![vec![make_session_model(1, "session-abc", 7)]])
                .into_connection(),
        );
        let service = SessionReplayService::new(db.clone());

        let result = service
            .initialize_session(
                "session-abc",
                make_session_metadata(),
                7,
                None,
                None,
                "203.0.113.1",
            )
            .await;

        assert!(
            result.is_ok(),
            "a project without a deployment must still open a replay session: {:?}",
            result.err()
        );

        drop(service);
        let log = match Arc::try_unwrap(db) {
            Ok(conn) => conn.into_transaction_log(),
            Err(_) => panic!("service still holds a connection handle"),
        };
        // The visitor lookup, existing-session check, and session insert all
        // run inside one transaction (see `initialize_session`), so the mock
        // groups them into a single logged `Transaction` -- pick out the
        // INSERT statement specifically rather than indexing by position.
        let insert = log
            .iter()
            .flat_map(|t| t.statements())
            .find(|stmt| {
                stmt.sql.starts_with("INSERT INTO") && stmt.sql.contains("session_replay_sessions")
            })
            .map(|stmt| format!("{stmt:?}"))
            .expect("an INSERT into session_replay_sessions must have been issued");
        assert!(
            !insert.contains("Int(Some(0))"),
            "the `0` sentinel must never reach an FK column: {insert}"
        );
        assert!(
            insert.contains("Int(None)"),
            "environment_id/deployment_id must be bound as NULL: {insert}"
        );
    }

    fn statements_of(log: Vec<sea_orm::Transaction>) -> Vec<String> {
        log.iter()
            .flat_map(|t| t.statements())
            .map(|stmt| stmt.sql.clone())
            .collect()
    }

    /// A returning visitor must stay alive: retention deletes visitors by
    /// `last_seen`, so opening a replay session has to advance it.
    #[tokio::test]
    async fn initialize_session_refreshes_an_existing_visitors_last_seen() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Session initialization claims its advisory lock before
                // looking up or refreshing the visitor.
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results(vec![vec![make_visitor_model(Some(3))]])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results(vec![vec![] as Vec<session_replay_sessions::Model>])
                .append_query_results(vec![vec![make_session_model(1, "session-abc", 7)]])
                .into_connection(),
        );
        let service = SessionReplayService::new(db.clone());

        service
            .initialize_session(
                "session-abc",
                make_session_metadata(),
                7,
                None,
                None,
                "203.0.113.1",
            )
            .await
            .expect("the session opens");

        drop(service);
        let log = match Arc::try_unwrap(db) {
            Ok(conn) => conn.into_transaction_log(),
            Err(_) => panic!("service still holds a connection handle"),
        };
        let sql = statements_of(log);
        assert!(
            sql.iter()
                .any(|s| s.starts_with("UPDATE \"visitor\"") && s.contains("\"last_seen\"")),
            "the visitor row must be refreshed: {sql:?}"
        );
    }

    /// The row found by the lookup can be purged before the refresh lands. The
    /// session must not be attached to that stale id (its foreign key would
    /// reject the insert): the visitor is created again like any miss.
    #[tokio::test]
    async fn initialize_session_recreates_a_visitor_purged_after_the_lookup() {
        let mut upserted = std::collections::BTreeMap::<String, sea_orm::Value>::new();
        upserted.insert("id".to_string(), sea_orm::Value::Int(Some(9)));
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Session initialization claims its advisory lock before
                // looking up or refreshing the visitor.
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results(vec![vec![make_visitor_model(Some(3))]])
                // The refresh matches no row: retention removed it.
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                // The upsert's RETURNING id.
                .append_query_results(vec![vec![upserted]])
                .append_query_results(vec![vec![] as Vec<session_replay_sessions::Model>])
                .append_query_results(vec![vec![make_session_model(1, "session-abc", 7)]])
                .into_connection(),
        );
        let service = SessionReplayService::new(db.clone());

        service
            .initialize_session(
                "session-abc",
                make_session_metadata(),
                7,
                None,
                None,
                "203.0.113.1",
            )
            .await
            .expect("the session opens against a re-created visitor");

        drop(service);
        let log = match Arc::try_unwrap(db) {
            Ok(conn) => conn.into_transaction_log(),
            Err(_) => panic!("service still holds a connection handle"),
        };
        let statements: Vec<_> = log.iter().flat_map(|t| t.statements()).collect();
        assert!(
            statements
                .iter()
                .any(|s| s.sql.contains("INSERT INTO visitor")),
            "the visitor must be created again"
        );
        let insert = statements
            .iter()
            .find(|s| s.sql.starts_with("INSERT INTO") && s.sql.contains("session_replay_sessions"))
            .map(|s| format!("{s:?}"))
            .expect("a session insert");
        assert!(
            insert.contains("Int(Some(9))") && !insert.contains("Int(Some(3))"),
            "the session is attached to the re-created visitor, not the purged id: {insert}"
        );
    }

    #[tokio::test]
    async fn initialize_session_preserves_concrete_scope() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results(vec![vec![make_visitor_model(Some(3))]])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results(vec![vec![] as Vec<session_replay_sessions::Model>])
                .append_query_results(vec![vec![make_session_model(1, "session-abc", 7)]])
                .into_connection(),
        );
        let service = SessionReplayService::new(db.clone());

        let result = service
            .initialize_session(
                "session-abc",
                make_session_metadata(),
                7,
                Some(3),
                Some(11),
                "203.0.113.1",
            )
            .await;

        assert!(result.is_ok());

        drop(service);
        let log = match Arc::try_unwrap(db) {
            Ok(conn) => conn.into_transaction_log(),
            Err(_) => panic!("service still holds a connection handle"),
        };
        let insert = log
            .iter()
            .flat_map(|t| t.statements())
            .find(|stmt| {
                stmt.sql.starts_with("INSERT INTO") && stmt.sql.contains("session_replay_sessions")
            })
            .map(|stmt| format!("{stmt:?}"))
            .expect("an INSERT into session_replay_sessions must have been issued");
        assert!(
            insert.contains("Int(Some(3))") && insert.contains("Int(Some(11))"),
            "a fully resolved route must keep its attribution: {insert}"
        );
    }

    /// Build the wire payload the browser SDK sends: zlib-compressed JSON,
    /// base64 encoded.
    fn encode_events(events: &[Value]) -> String {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;

        let json = serde_json::to_string(events).expect("serialize events");
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(json.as_bytes()).expect("compress events");
        STANDARD.encode(encoder.finish().expect("finish compression"))
    }

    fn make_events(count: usize) -> Vec<Value> {
        (0..count)
            .map(|i| {
                serde_json::json!({
                    "type": 3,
                    "timestamp": 1_700_000_000_000i64 + i as i64,
                    "data": { "source": 1, "positions": [{ "x": i, "y": i }] }
                })
            })
            .collect()
    }

    /// Count the INSERT statements issued against `session_replay_events`.
    fn count_event_inserts(log: &[sea_orm::Transaction]) -> usize {
        log.iter()
            .flat_map(|t| t.statements())
            .filter(|stmt| {
                let sql = &stmt.sql;
                sql.starts_with("INSERT INTO") && sql.contains("session_replay_events")
            })
            .count()
    }

    /// Drive `add_session_events` against a mock DB and return the statement log.
    async fn insert_log_for(event_count: usize) -> Vec<sea_orm::Transaction> {
        let session = make_session_model(42, "session-batch", 1);

        let mut mock = MockDatabase::new(DatabaseBackend::Postgres)
            // 1. session lookup
            .append_query_results(vec![vec![session]]);

        // 2. one exec result per expected INSERT chunk (extra results are
        //    harmless; too few would surface as a DB error).
        let chunks = event_count.div_ceil(EVENT_INSERT_CHUNK_SIZE);
        mock = mock.append_exec_results(
            (0..chunks)
                .map(|i| sea_orm::MockExecResult {
                    last_insert_id: (i + 1) as u64,
                    rows_affected: EVENT_INSERT_CHUNK_SIZE as u64,
                })
                .collect::<Vec<_>>(),
        );

        // 3. duration recompute aggregate — empty result means MIN/MAX are
        //    NULL, so the follow-up session UPDATE is skipped.
        mock = mock.append_query_results(vec![Vec::<
            std::collections::BTreeMap<String, sea_orm::Value>,
        >::new()]);

        let db = Arc::new(mock.into_connection());
        let service = SessionReplayService::new(db.clone());

        let payload = encode_events(&make_events(event_count));
        let result = service
            .add_session_events(1, "session-batch", &payload, None)
            .await;
        assert_eq!(
            result.expect("add_session_events should succeed"),
            event_count,
            "should report every event as stored"
        );

        drop(service);
        Arc::try_unwrap(db)
            .expect("service should be the only other Arc holder")
            .into_transaction_log()
    }

    /// Regression: rrweb flushes hundreds of events per request. Storing them
    /// one INSERT at a time cost one DB round-trip per event, which pushed a
    /// single ingest request past the proxy's upstream read timeout and made
    /// the endpoint 503 while the browser retried into the backlog.
    ///
    /// 250 events must cost exactly ONE INSERT, not 250.
    ///
    /// Note on the pre-fix failure mode: the old per-event loop used
    /// `ActiveModel::insert`, which on Postgres issues `INSERT ... RETURNING`
    /// — a *query*, not an exec. Against this mock it therefore fails on the
    /// first event with `RecordNotFound`, rather than reaching the count
    /// assertion below. Either way the test goes red on a reintroduced loop,
    /// which is what matters.
    #[tokio::test]
    async fn add_events_batches_inserts_into_single_statement() {
        let log = insert_log_for(250).await;
        let inserts = count_event_inserts(&log);

        assert_eq!(
            inserts, 1,
            "250 rrweb events must be written in 1 batched INSERT, got {inserts} \
             (a per-event insert loop regressed)"
        );
    }

    /// Batches larger than the chunk size are split, so a single statement
    /// never approaches PostgreSQL's 65535 bind-parameter ceiling.
    #[tokio::test]
    async fn add_events_chunks_batches_above_the_limit() {
        let event_count = EVENT_INSERT_CHUNK_SIZE * 2 + 1;
        let log = insert_log_for(event_count).await;
        let inserts = count_event_inserts(&log);

        assert_eq!(
            inserts, 3,
            "{event_count} events must be split into 3 chunked INSERT statements, got {inserts}"
        );
    }

    /// Count `INSERT` statements against the batch-marker table.
    fn count_marker_inserts(log: &[sea_orm::Transaction]) -> usize {
        log.iter()
            .flat_map(|t| t.statements())
            .filter(|stmt| {
                stmt.sql.starts_with("INSERT INTO")
                    && stmt.sql.contains("session_replay_ingest_batches")
            })
            .count()
    }

    /// Regression: the browser SDK resends a failed batch verbatim under the
    /// same `batch_id`. When the marker insert conflicts, the batch has
    /// already been stored and its events must NOT be appended again — that
    /// duplication is what made an idle visitor accumulate the same events
    /// over and over whenever ingest was slow enough to trigger retries.
    #[tokio::test]
    async fn add_events_discards_a_batch_that_was_already_ingested() {
        let session = make_session_model(42, "session-dupe", 1);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session]])
            // Marker insert conflicts: ON CONFLICT DO NOTHING affects 0 rows.
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .into_connection();

        let db = Arc::new(db);
        let service = SessionReplayService::new(db.clone());
        let payload = encode_events(&make_events(10));

        let stored = service
            .add_session_events(1, "session-dupe", &payload, Some("batch-1"))
            .await
            .expect("a duplicate batch is not an error");

        assert_eq!(stored, 0, "a replayed batch must store no events");

        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service should be the only other Arc holder")
            .into_transaction_log();

        assert_eq!(
            count_event_inserts(&log),
            0,
            "no event rows may be written for a batch that already landed"
        );
    }

    /// The first delivery of a batch claims the marker and stores its events.
    #[tokio::test]
    async fn add_events_stores_a_batch_seen_for_the_first_time() {
        let session = make_session_model(42, "session-fresh", 1);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session]])
            .append_exec_results(vec![
                // Marker claimed.
                sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                },
                // Event batch insert.
                sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 10,
                },
            ])
            .append_query_results(vec![Vec::<
                std::collections::BTreeMap<String, sea_orm::Value>,
            >::new()])
            .into_connection();

        let db = Arc::new(db);
        let service = SessionReplayService::new(db.clone());
        let payload = encode_events(&make_events(10));

        let stored = service
            .add_session_events(1, "session-fresh", &payload, Some("batch-2"))
            .await
            .expect("a fresh batch should store");

        assert_eq!(stored, 10);

        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service should be the only other Arc holder")
            .into_transaction_log();

        assert_eq!(
            count_marker_inserts(&log),
            1,
            "the batch must be claimed once"
        );
        assert_eq!(count_event_inserts(&log), 1, "events must still be batched");
    }

    /// Clients that predate batch ids keep working: no marker is written and
    /// the events are stored exactly as before.
    #[tokio::test]
    async fn add_events_without_a_batch_id_skips_the_marker_entirely() {
        let log = insert_log_for(10).await;

        assert_eq!(
            count_marker_inserts(&log),
            0,
            "omitting batchId must not touch the dedup table"
        );
        assert_eq!(count_event_inserts(&log), 1);
    }

    /// A batch id the SDK could never have produced is rejected before the
    /// service touches the database. The value is unauthenticated, lands in a
    /// unique btree index and is echoed into logs, so it is validated rather
    /// than trusted.
    #[tokio::test]
    async fn add_events_rejects_malformed_batch_ids() {
        // Over the 128-char bound; a long enough id would otherwise blow the
        // btree tuple limit and 500 inside the transaction.
        let too_long = "a".repeat(MAX_BATCH_ID_LEN + 1);
        // Newline: the log-forgery vector.
        let cases = [
            ("", "empty"),
            (too_long.as_str(), "over length"),
            ("batch\nINFO forged log line", "newline"),
            ("batch\u{1b}[31m", "ansi escape"),
            ("batch'; DROP TABLE--", "quote"),
        ];

        for (bad_id, label) in cases {
            // No query results queued: reaching the DB at all would error
            // differently, which is itself the assertion.
            let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
            let service = SessionReplayService::new(Arc::new(db));
            let payload = encode_events(&make_events(1));

            let err = service
                .add_session_events(1, "session-x", &payload, Some(bad_id))
                .await
                .expect_err(&format!("{label} batch id must be rejected"));

            assert!(
                matches!(err, SessionReplayError::InvalidBatchId { .. }),
                "{label} batch id should be InvalidBatchId, got {err:?}"
            );
        }
    }

    /// Ids the SDK actually emits must survive validation.
    #[test]
    fn batch_id_validation_accepts_what_the_sdk_emits() {
        // crypto.randomUUID()
        assert_eq!(
            batch_id_rejection_reason("3f8a1c2e-9b4d-4a7f-8e11-2c5d6a7b8c90"),
            None
        );
        // the SDK's non-secure-context fallback
        assert_eq!(
            batch_id_rejection_reason("batch_1787127505294_k3j2h1g0f"),
            None
        );
        assert_eq!(
            batch_id_rejection_reason(&"a".repeat(MAX_BATCH_ID_LEN)),
            None
        );
    }

    /// Regression: an empty batch used to claim a marker row while storing no
    /// events, giving an unauthenticated client a way to grow the dedup table
    /// with empty payloads. It must not reach the transaction at all.
    #[tokio::test]
    async fn add_events_ignores_an_empty_batch_without_claiming_a_marker() {
        let session = make_session_model(42, "session-empty", 1);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session]])
            .into_connection();

        let db = Arc::new(db);
        let service = SessionReplayService::new(db.clone());
        let payload = encode_events(&[]);

        let stored = service
            .add_session_events(1, "session-empty", &payload, Some("batch-empty"))
            .await
            .expect("an empty batch is not an error");
        assert_eq!(stored, 0);

        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service should be the only other Arc holder")
            .into_transaction_log();

        assert_eq!(
            count_marker_inserts(&log),
            0,
            "an empty batch must not write a dedup marker"
        );
        assert_eq!(count_event_inserts(&log), 0);
    }

    /// The event-count cap is applied before the transaction opens, so the
    /// pooled connection is never held for an attacker-chosen number of
    /// inserts.
    #[tokio::test]
    async fn add_events_rejects_a_batch_over_the_event_cap() {
        let session = make_session_model(42, "session-huge", 1);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session]])
            .into_connection();

        let db = Arc::new(db);
        let service = SessionReplayService::new(db.clone());
        let payload = encode_events(&make_events(MAX_EVENTS_PER_BATCH + 1));

        let err = service
            .add_session_events(1, "session-huge", &payload, Some("batch-huge"))
            .await
            .expect_err("an oversized batch must be rejected");

        assert!(
            matches!(
                err,
                SessionReplayError::BatchTooLarge { unit: "events", .. }
            ),
            "expected BatchTooLarge, got {err:?}"
        );

        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service should be the only other Arc holder")
            .into_transaction_log();
        assert_eq!(
            count_event_inserts(&log),
            0,
            "nothing may be written for a rejected batch"
        );
    }

    /// get_project_id_for_session returns the correct project_id when the
    /// session exists.
    #[tokio::test]
    async fn get_project_id_for_session_returns_correct_id() {
        let session = make_session_model(7, "session-xyz", 5);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![session]])
            .into_connection();

        let service = SessionReplayService::new(Arc::new(db));
        let project_id = service
            .get_project_id_for_session("session-xyz")
            .await
            .expect("should find session");

        assert_eq!(project_id, 5);
    }

    /// get_project_id_for_session returns SessionNotFound for an unknown ID.
    #[tokio::test]
    async fn get_project_id_for_session_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![] as Vec<session_replay_sessions::Model>])
            .into_connection();

        let service = SessionReplayService::new(Arc::new(db));
        let result = service.get_project_id_for_session("no-such-session").await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            SessionReplayError::SessionNotFound(_)
        ));
    }

    /// CrossProjectAccess error message includes both the session_replay_id
    /// and project_id so that abuse can be detected from logs.
    #[test]
    fn cross_project_access_error_message_includes_identifiers() {
        let err = SessionReplayError::CrossProjectAccess {
            session_replay_id: "session-abc".to_string(),
            project_id: 42,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("session-abc"),
            "error message must include session_replay_id, got: {msg}"
        );
        assert!(
            msg.contains("42"),
            "error message must include project_id, got: {msg}"
        );
    }

    // -----------------------------------------------------------------
    // Authorization lookups (added with the project-scoping fix)
    //
    // These resolve the project that owns a session/visitor so the
    // handlers can run `project_access_guard!`. If they ever stop
    // returning the owning project, the guard silently checks the wrong
    // project — so pin the behaviour.
    // -----------------------------------------------------------------

    #[tokio::test]
    async fn project_id_for_session_pk_returns_owning_project() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_session_model(7, "sess-x", 42)]])
            .into_connection();
        let svc = SessionReplayService::new(Arc::new(db));
        assert_eq!(svc.project_id_for_session_pk(7).await.unwrap(), 42);
    }

    #[tokio::test]
    async fn project_id_for_session_pk_errors_when_missing() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<session_replay_sessions::Model>::new()])
            .into_connection();
        let svc = SessionReplayService::new(Arc::new(db));
        assert!(svc.project_id_for_session_pk(999).await.is_err());
    }

    /// Deliberately does NOT filter on `is_active`: an authorization
    /// decision has to be made for the row that exists, or an ended
    /// session falls out of scoping entirely and becomes readable by
    /// anyone.
    #[tokio::test]
    async fn project_id_for_session_replay_id_resolves_inactive_sessions() {
        let mut inactive = make_session_model(7, "sess-x", 42);
        inactive.is_active = false;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![inactive]])
            .into_connection();
        let svc = SessionReplayService::new(Arc::new(db));
        assert_eq!(
            svc.project_id_for_session_replay_id("sess-x")
                .await
                .unwrap(),
            42
        );
    }

    /// #2459: init's upsert lands on a row another writer stamped with a
    /// later clock. It must not move `last_seen` back, and it keeps the
    /// earlier of the two `first_seen` values.
    #[tokio::test]
    async fn the_on_miss_upsert_never_moves_last_seen_back() {
        use chrono::SubsecRound;
        use sea_orm::{ActiveModelTrait, EntityTrait, Set, TransactionTrait};
        use temps_entities::projects;
        use temps_test_utils::TestDatabase;

        let test_db: TestDatabase = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping test: {}", e);
                return;
            }
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("replay-visitor-clock".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set("replay-visitor-clock".to_string()),
            // Session replay needs a stored visitor id; a new project would
            // otherwise start cookieless.
            analytics_identity_mode: Set(
                temps_entities::analytics_identity_mode::AnalyticsIdentityMode::Persistent,
            ),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        let ahead = (Utc::now() + chrono::Duration::seconds(30)).trunc_subsecs(6);
        let row = visitor::ActiveModel {
            visitor_id: Set("replay-visitor-uuid".to_string()),
            project_id: Set(project.id),
            first_seen: Set(ahead),
            last_seen: Set(ahead),
            is_crawler: Set(false),
            has_activity: Set(true),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("visitor");

        let service = SessionReplayService::new(db.clone());
        let txn = db.begin().await.expect("begin");
        let id = service
            .upsert_visitor_on_miss(&txn, "replay-visitor-uuid", project.id, None, "test-agent")
            .await
            .expect("upsert");
        txn.commit().await.expect("commit");
        assert_eq!(id, row.id);

        let stored = visitor::Entity::find_by_id(row.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("visitor row");
        assert_eq!(stored.last_seen, ahead, "last_seen must not move backwards");
        assert!(
            stored.first_seen < ahead,
            "first_seen takes the earlier value"
        );
    }
}
