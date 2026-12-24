// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deleting a person as a unit (ADR-126 D3).
//!
//! A request queues a row in `analytics_person_deletions`; a background
//! worker leases one job at a time and deletes the person's visitors in
//! committed batches. Each batch, in one PostgreSQL transaction:
//!
//! 1. locks the visitor rows (`FOR UPDATE`), so an event ingested mid-delete
//!    either commits before the lock and is deleted, or waits on the
//!    `events.visitor_id` foreign key and fails once the visitor is gone;
//! 2. fences ClickHouse delivery while it deletes, so the replica never
//!    receives a row this batch removed;
//! 3. deletes, redacts or anonymises everything recorded about them (see
//!    [`delete_person_rows`] and ADR-126 D3 for the full list): events,
//!    replays, error events, request logs and sessions, web vitals and
//!    emails go; revenue keeps its amounts without customer identifiers; AI
//!    usage loses its `user:` tag; then the visitor rows go;
//! 4. records its progress and, when the ClickHouse replica is enabled, the
//!    visitors and request sessions whose replica copies still have to be
//!    purged (a request log may be linked only through its session).
//!
//! The ClickHouse purge runs after the commit, outside the delivery fence,
//! so a slow replica never blocks event delivery for every project. A purge
//! that fails stays recorded on the job and runs first on the next pass.
//! The proxy resolves a visitor's id from its cookie through a cache, so for
//! up to [`temps_core::PROXY_ID_CACHE_TTL`] it can still write request logs
//! under a deleted id: the job keeps every id it purged and, once that cache
//! can no longer hold them, purges them once more ([`REPLICA_SWEEP_DELAY`]).
//!
//! A batch that hits TimescaleDB's decompression limit on compressed chunks
//! is halved and retried; a single visitor over the limit is retried with the
//! limit lifted, since a data-subject deletion cannot skip anyone. A failed
//! pass returns the job to `pending` with an exponential `retry_after` (30
//! seconds doubling up to one hour); after five attempts it is `failed` with
//! its last error.
//!
//! The job never stores the user id, only its SHA-256, which the worker also
//! uses to catch visitors identified after the request. A queued visitor id
//! is only a candidate: one re-linked to another user id, or unlinked, since
//! the request is left alone ([`subject_condition`]). A crashed worker's
//! lease expires and another pass resumes.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, FromQueryResult,
    TransactionTrait,
};
use sha2::{Digest, Sha256};
use tracing::{debug, error, info, warn};

use super::service::PersonKey;
use super::types::*;
use crate::ai_cost::types::PERSON_TAG_PREFIX;
use crate::common::{normalize_page, statement, Binds};
use crate::error::InsightsError;

/// Visitors resolved and stored with a request.
const MAX_REQUEST_VISITORS: i64 = 10_000;
/// Visitors deleted per transaction, before any halving.
const BATCH_VISITORS: usize = 50;
/// Visitors, or request sessions, per ClickHouse purge statement.
const PURGE_VISITORS: usize = 500;
/// Attempts before a job is marked failed.
const MAX_ATTEMPTS: i32 = 5;
/// How long a worker owns a job before another may resume it.
const LEASE_SECS: i64 = 600;
/// First wait after a failed pass; doubles with each further failure.
const BACKOFF_BASE_SECS: i64 = 30;
const BACKOFF_MAX_SECS: i64 = 3_600;
/// Same bound the visitor retention job uses for compressed chunks.
const DECOMPRESSION_LIMIT: i64 = 500_000;
const POLL_INTERVAL: StdDuration = StdDuration::from_secs(10);
/// How long after a job completes its final ClickHouse sweep runs: the
/// proxy's id cache lifetime plus room for its last buffered batch and
/// write retries to land.
pub const REPLICA_SWEEP_DELAY: StdDuration =
    StdDuration::from_secs(temps_core::PROXY_ID_CACHE_TTL.as_secs() + 300);
/// A sweep that failed is tried again after this long.
const SWEEP_RETRY_SECS: i64 = 600;
const CLICKHOUSE_TIMEOUT: StdDuration = StdDuration::from_secs(120);

pub fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// Seconds to wait before attempt `attempts + 1`, after `attempts` failures.
fn backoff_secs(attempts: i32) -> i64 {
    let doublings = attempts.saturating_sub(1).clamp(0, 30) as u32;
    BACKOFF_BASE_SECS
        .saturating_mul(1i64 << doublings)
        .min(BACKOFF_MAX_SECS)
}

fn is_decompression_limit(error: &InsightsError) -> bool {
    matches!(error, InsightsError::Database { source, .. }
        if source.to_string().contains("tuple decompression limit exceeded"))
}

/// Removes deleted visitors from a replica of the analytics data.
#[async_trait]
pub trait ReplicaPurge: Send + Sync {
    async fn purge_visitors(
        &self,
        project_id: i32,
        visitor_ids: &[i32],
    ) -> Result<(), InsightsError>;

    /// Remove the request logs linked to deleted visitors only through
    /// their sessions (`session_ids` are `request_sessions` ids).
    async fn purge_sessions(
        &self,
        project_id: i32,
        session_ids: &[i32],
    ) -> Result<(), InsightsError>;
}

/// The ClickHouse copies of a person's data: their `events`, and their
/// request logs (`proxy_logs`), which live in the same database when
/// ClickHouse is enabled. (The ClickHouse `sessions` table was dropped
/// unused; sessions live in PostgreSQL.)
pub struct ClickHouseReplica {
    client: clickhouse::Client,
}

impl ClickHouseReplica {
    pub fn new(client: clickhouse::Client) -> Self {
        Self { client }
    }
}

/// Deletes one project's request logs for `visitors` visitor ids, waiting
/// for the mutation like the events purge does.
pub fn request_log_purge_sql(visitors: usize) -> String {
    format!(
        "ALTER TABLE proxy_logs DELETE WHERE project_id = ? AND visitor_id IN ({})",
        vec!["?"; visitors.max(1)].join(", ")
    )
}

/// Deletes one project's request logs for `sessions` request session ids.
pub fn session_log_purge_sql(sessions: usize) -> String {
    format!(
        "ALTER TABLE proxy_logs DELETE WHERE project_id = ? AND session_id IN ({})",
        vec!["?"; sessions.max(1)].join(", ")
    )
}

#[async_trait]
impl ReplicaPurge for ClickHouseReplica {
    async fn purge_visitors(
        &self,
        project_id: i32,
        visitor_ids: &[i32],
    ) -> Result<(), InsightsError> {
        if visitor_ids.is_empty() {
            return Ok(());
        }
        let failed = |what: &str, reason: String| InsightsError::ClickHouse {
            project_id,
            operation: format!(
                "delete ClickHouse {what} for {} visitors",
                visitor_ids.len()
            ),
            reason,
        };
        let timed_out = "timed out after 120s; the purge is retried on the next pass";
        let pairs: Vec<(i32, i32)> = visitor_ids.iter().map(|id| (project_id, *id)).collect();
        tokio::time::timeout(
            CLICKHOUSE_TIMEOUT,
            temps_analytics_backend::retention::delete_visitor_events(&self.client, &pairs),
        )
        .await
        .map_err(|_| failed("events", timed_out.into()))?
        .map_err(|e| failed("events", e.to_string()))?;
        let mut query = self
            .client
            .query(&request_log_purge_sql(visitor_ids.len()))
            .with_setting("mutations_sync", "2")
            .bind(project_id);
        for id in visitor_ids {
            query = query.bind(*id);
        }
        tokio::time::timeout(CLICKHOUSE_TIMEOUT, query.execute())
            .await
            .map_err(|_| failed("request logs", timed_out.into()))?
            .map_err(|e| failed("request logs", e.to_string()))
    }

    async fn purge_sessions(
        &self,
        project_id: i32,
        session_ids: &[i32],
    ) -> Result<(), InsightsError> {
        if session_ids.is_empty() {
            return Ok(());
        }
        let mut query = self
            .client
            .query(&session_log_purge_sql(session_ids.len()))
            .with_setting("mutations_sync", "2")
            .bind(project_id);
        for id in session_ids {
            query = query.bind(*id);
        }
        let failed = |reason: String| InsightsError::ClickHouse {
            project_id,
            operation: format!(
                "delete ClickHouse request logs for {} request sessions",
                session_ids.len()
            ),
            reason,
        };
        tokio::time::timeout(CLICKHOUSE_TIMEOUT, query.execute())
            .await
            .map_err(|_| {
                failed("timed out after 120s; the purge is retried on the next pass".into())
            })?
            .map_err(|e| failed(e.to_string()))
    }
}

#[derive(Debug, Clone, FromQueryResult)]
struct JobRow {
    id: i32,
    project_id: i32,
    subject_kind: String,
    user_id_sha256: Option<String>,
    visitor_ids: Vec<i32>,
    status: String,
    visitors_deleted: i32,
    events_deleted: i64,
    replays_deleted: i32,
    error_events_deleted: i64,
    request_logs_deleted: i64,
    sessions_deleted: i64,
    performance_metrics_deleted: i64,
    emails_deleted: i64,
    emails_redacted: i64,
    revenue_events_anonymized: i64,
    ai_usage_untagged: i64,
    error_groups_redacted: i64,
    notifications_deleted: i64,
    alarms_deleted: i64,
    emails_kept: i64,
    customer_refs_kept: i64,
    attempts: i32,
    last_error: Option<String>,
    retry_after: Option<DateTime<Utc>>,
    replica_pending: Vec<i32>,
    replica_sweep_after: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
}

const JOB_COLUMNS: &str = "id, project_id, subject_kind, user_id_sha256, visitor_ids, status, \
     visitors_deleted, events_deleted, replays_deleted, error_events_deleted, \
     request_logs_deleted, sessions_deleted, performance_metrics_deleted, emails_deleted, \
     emails_redacted, revenue_events_anonymized, ai_usage_untagged, error_groups_redacted, \
     notifications_deleted, alarms_deleted, emails_kept, customer_refs_kept, attempts, \
     last_error, retry_after, \
     replica_pending, replica_sweep_after, created_at, started_at, completed_at";

impl JobRow {
    fn into_response(self) -> PersonDeletionResponse {
        PersonDeletionResponse {
            id: self.id,
            project_id: self.project_id,
            subject_kind: self.subject_kind,
            status: PersonDeletionStatus::parse(&self.status)
                .unwrap_or(PersonDeletionStatus::Failed),
            visitors_requested: self.visitor_ids.len() as i32,
            visitors_deleted: self.visitors_deleted,
            events_deleted: self.events_deleted,
            replays_deleted: self.replays_deleted,
            error_events_deleted: self.error_events_deleted,
            request_logs_deleted: self.request_logs_deleted,
            sessions_deleted: self.sessions_deleted,
            performance_metrics_deleted: self.performance_metrics_deleted,
            emails_deleted: self.emails_deleted,
            emails_redacted: self.emails_redacted,
            revenue_events_anonymized: self.revenue_events_anonymized,
            ai_usage_untagged: self.ai_usage_untagged,
            error_groups_redacted: self.error_groups_redacted,
            notifications_deleted: self.notifications_deleted,
            alarms_deleted: self.alarms_deleted,
            emails_kept: self.emails_kept,
            customer_refs_kept: self.customer_refs_kept,
            attempts: self.attempts,
            last_error: self.last_error,
            retry_after: self.retry_after,
            replica_visitors_pending: self.replica_pending.len() as i32,
            replica_sweep_after: self.replica_sweep_after,
            created_at: self.created_at,
            started_at: self.started_at,
            completed_at: self.completed_at,
        }
    }
}

#[derive(Debug, FromQueryResult)]
struct SweepRow {
    id: i32,
    project_id: i32,
    replica_sweep_visitors: Vec<i32>,
    replica_sweep_sessions: Vec<i32>,
    replica_sweep_after: Option<DateTime<Utc>>,
}

#[derive(Debug, FromQueryResult)]
struct IdRow {
    id: i32,
}

#[derive(Debug, FromQueryResult)]
struct CountRow {
    count: i64,
}

#[derive(Debug, FromQueryResult)]
struct TotalRow {
    total: i64,
}

#[derive(Debug, FromQueryResult)]
struct PendingRow {
    replica_pending: Vec<i32>,
    replica_sessions_pending: Vec<i32>,
}

/// A queued deletion and the hash of the user id it deletes, if the person
/// is identified.
#[derive(Debug, Clone)]
pub struct QueuedDeletion {
    pub deletion: PersonDeletionResponse,
    pub user_id_sha256: Option<String>,
}

/// What one batch deleted or anonymised.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeletionProgress {
    pub visitors: i32,
    pub events: i64,
    pub replays: i32,
    pub error_events: i64,
    pub request_logs: i64,
    pub sessions: i64,
    pub performance_metrics: i64,
    pub emails_deleted: i64,
    pub emails_redacted: i64,
    pub revenue_events_anonymized: i64,
    pub ai_usage_untagged: i64,
    pub error_groups_redacted: i64,
    pub notifications_deleted: i64,
    pub alarms_deleted: i64,
    pub emails_kept: i64,
    pub customer_refs_kept: i64,
}

#[derive(Debug, FromQueryResult)]
struct ErrorGroupTitle {
    id: i32,
    title: String,
}

#[derive(Debug, FromQueryResult)]
struct LockedVisitor {
    id: i32,
    user_id: Option<String>,
    first_seen: DateTime<Utc>,
    email: Option<String>,
    customer_ref: Option<String>,
    /// The browser set the email trait (`trait_sources`), so it is the
    /// visitor's claim, not something the backend vouched for.
    email_from_browser: bool,
    customer_ref_from_browser: bool,
}

/// What links a person's rows outside the visitor id: their `user:` AI
/// tags, lower-cased email traits and `customer_ref` traits (ADR-126 D3).
/// `emails` and `customer_refs` are only those the deletion may erase mail
/// and billing records by (see [`TraitErasure`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PersonTraits {
    pub ai_tags: Vec<String>,
    pub emails: Vec<String>,
    pub customer_refs: Vec<String>,
}

fn distinct(values: impl Iterator<Item = String>) -> Vec<String> {
    let mut values: Vec<String> = values.filter(|v| !v.trim().is_empty()).collect();
    values.sort_unstable();
    values.dedup();
    values
}

/// Which of a batch's email or `customer_ref` values the deletion erases
/// mail or billing records by, and how many it keeps.
///
/// A trait is the person's word about themselves, and the records it
/// matches (mail, a billing customer) exist independently of any visitor.
/// So a value is used only when the backend vouched for it on one of the
/// person's devices (it is not marked as set by the browser), and no
/// visitor of another person in the project carries it: two people of one
/// company can share a billing customer, and a browser can claim anyone's
/// address. A value also carried by one of the person's devices in a later
/// batch is decided there, once; when this batch is where the backend
/// vouched for it, the vouch is handed to those devices first (see
/// [`hand_over_vouch`]), so it is not lost with the device that held it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct TraitErasure {
    erase: Vec<String>,
    /// Values whose records were kept: set by the browser, or shared with
    /// another person.
    kept: i64,
    /// Values the backend vouched for in this batch that a later device of
    /// the person carries: decided in that later batch, with this vouch.
    hand_over: Vec<String>,
}

impl TraitErasure {
    /// `values`: each value in the batch with whether the backend vouched
    /// for it on one of the batch's visitors. `later`: values a device of
    /// the person in a later batch carries. `shared`: values a visitor of
    /// another person carries.
    fn decide(
        values: &[(String, bool)],
        later: &HashSet<String>,
        shared: &HashSet<String>,
    ) -> Self {
        let mut vouched: HashMap<&str, bool> = HashMap::new();
        for (value, by_backend) in values {
            if value.trim().is_empty() {
                continue;
            }
            *vouched.entry(value.as_str()).or_default() |= *by_backend;
        }
        let mut out = Self::default();
        for (value, by_backend) in vouched {
            if later.contains(value) {
                if by_backend {
                    out.hand_over.push(value.to_string());
                }
                continue;
            }
            if by_backend && !shared.contains(value) {
                out.erase.push(value.to_string());
            } else {
                out.kept += 1;
            }
        }
        out.erase.sort_unstable();
        out.hand_over.sort_unstable();
        out
    }
}

/// SQL over a `visitor` row that holds while it still belongs to the job's
/// person; for an anonymous visitor's job, while it is still anonymous.
fn subject_condition(job: &JobRow, b: &mut Binds) -> String {
    match &job.user_id_sha256 {
        Some(hash) => format!(
            "(user_id IS NOT NULL AND encode(sha256(convert_to(user_id, 'UTF8')), 'hex') = {})",
            b.push(hash.clone())
        ),
        None => "(user_id IS NULL OR user_id = '')".to_string(),
    }
}

/// Mark `values` (of `expression` over `visitor v`, the trait `key`) as
/// vouched for by the backend on the person's devices left for later
/// batches, in the transaction that deletes the device that carried the
/// vouch. A later batch then decides the value with that evidence, and a
/// retry after this commit sees it too. Those devices belong to the
/// deletion and are deleted with it; only their browser mark changes.
async fn hand_over_vouch(
    txn: &DatabaseTransaction,
    project_id: i32,
    key: &str,
    expression: &str,
    values: &[String],
    batch: &[i32],
    person: &[i32],
) -> Result<(), DbErr> {
    if values.is_empty() {
        return Ok(());
    }
    let mut b = Binds::default();
    let sql = format!(
        "UPDATE visitor v SET trait_sources = v.trait_sources - {key}::text \
         WHERE v.project_id = {p} AND v.id = ANY({person}::int4[]) AND v.id <> ALL({batch}::int4[]) \
           AND {expression} = ANY({values}::text[]) \
           AND (v.trait_sources ->> {key}::text) = 'browser'",
        key = b.push(key.to_string()),
        p = b.push(project_id),
        person = b.push(person.to_vec()),
        batch = b.push(batch.to_vec()),
        values = b.push(values.to_vec()),
    );
    txn.execute(statement(sql, b)).await?;
    Ok(())
}

#[derive(Debug, FromQueryResult)]
struct CarriedValue {
    value: String,
    by_person: bool,
    by_others: bool,
}

/// Of `values` (of `expression` over `visitor v`), those still carried
/// outside the batch: by a device of the person (in `person`) to delete in
/// a later batch, and by a visitor of anyone else.
async fn carried_elsewhere(
    txn: &DatabaseTransaction,
    project_id: i32,
    expression: &str,
    values: &[String],
    batch: &[i32],
    person: &[i32],
) -> Result<(HashSet<String>, HashSet<String>), DbErr> {
    if values.is_empty() {
        return Ok(Default::default());
    }
    let mut b = Binds::default();
    let sql = format!(
        "SELECT {expression} AS value, bool_or(v.id = ANY({person}::int4[])) AS by_person, \
                bool_or(v.id <> ALL({person}::int4[])) AS by_others \
         FROM visitor v WHERE v.project_id = {p} AND v.id <> ALL({batch}::int4[]) \
           AND {expression} = ANY({values}::text[]) \
         GROUP BY 1",
        p = b.push(project_id),
        person = b.push(person.to_vec()),
        batch = b.push(batch.to_vec()),
        values = b.push(values.to_vec()),
    );
    let rows = CarriedValue::find_by_statement(statement(sql, b))
        .all(txn)
        .await?;
    let mut later = HashSet::new();
    let mut shared = HashSet::new();
    for row in rows {
        if row.by_person {
            later.insert(row.value.clone());
        }
        if row.by_others {
            shared.insert(row.value);
        }
    }
    Ok((later, shared))
}

/// An email address as recorded, lower-cased, from `a@b.c` or
/// `Name <a@b.c>`.
pub(super) const NORMALIZED_ADDRESS: &str = "lower(btrim(CASE WHEN a.addr LIKE '%<%' \
     THEN rtrim(split_part(a.addr, '<', 2), '> ') ELSE a.addr END))";

/// A JSON column of addresses as a JSON array, empty when unset.
fn address_array(column: &str) -> String {
    format!("(CASE WHEN jsonb_typeof({column}) = 'array' THEN {column} ELSE '[]'::jsonb END)")
}

/// Every recipient of `emails m` (to, cc and bcc), normalised, as `a.addr`.
pub(super) fn all_recipients() -> String {
    format!(
        "(SELECT {NORMALIZED_ADDRESS} AS r FROM jsonb_array_elements_text({} || {} || {}) AS a(addr))",
        address_array("m.to_addresses"),
        address_array("m.cc_addresses"),
        address_array("m.bcc_addresses")
    )
}

/// `column` without the addresses in `list`.
fn without_addresses(column: &str, list: &str) -> String {
    format!(
        "COALESCE((SELECT jsonb_agg(a.addr) FROM jsonb_array_elements_text({}) AS a(addr) \
                   WHERE {NORMALIZED_ADDRESS} <> ALL({list}::text[])), '[]'::jsonb)",
        address_array(column)
    )
}

/// Remove the person's text from the error groups their events opened, after
/// their error events are deleted, in the caller's transaction.
///
/// A group takes its title and message from the event that opened it
/// (`error_groups.visitor_id`), and an app's error message can name the
/// person ("... for user 42"). Such a group is kept, with its status,
/// assignee and issue links, and re-titled from its earliest remaining
/// event, as if that one had opened it; with none left it keeps only the
/// error type. Its similarity embedding, computed from the message, is
/// cleared. The group then points at the visitor whose text it now shows,
/// so a later batch of the same person redacts it again.
///
/// An error alert repeats the group's old title in an in-app notification
/// and an alarm; both are deleted. Copies already delivered by email, Slack
/// or webhook cannot be recalled.
async fn redact_error_text<C: ConnectionTrait>(
    txn: &C,
    project_id: i32,
    ids: &[i32],
) -> Result<ErrorTextRedacted, (&'static str, sea_orm::DbErr)> {
    let mut b = Binds::default();
    let p = b.push(project_id);
    let visitors = b.push(ids.to_vec());
    // The old titles, read and replaced in one statement: `old` is the row
    // as it was before this UPDATE.
    let sql = format!(
        "UPDATE error_groups g SET \
             title = COALESCE(CASE WHEN btrim(f.exception_value) <> '' \
                                   THEN f.exception_type || ': ' || left(f.exception_value, 100) \
                                   ELSE f.exception_type END, g.error_type), \
             message_template = COALESCE(f.exception_value, f.exception_type), \
             embedding = NULL, \
             visitor_id = f.visitor_id, \
             updated_at = now() \
         FROM error_groups old \
         LEFT JOIN LATERAL ( \
             SELECT e.exception_type, e.exception_value, e.visitor_id FROM error_events e \
             WHERE e.error_group_id = old.id AND e.project_id = old.project_id \
             ORDER BY e.timestamp, e.id LIMIT 1 \
         ) f ON true \
         WHERE g.id = old.id AND old.project_id = {p} AND old.visitor_id = ANY({visitors}::int4[]) \
         RETURNING old.id, old.title"
    );
    let groups = ErrorGroupTitle::find_by_statement(statement(sql, b))
        .all(txn)
        .await
        .map_err(|e| ("remove the person's text from error groups", e))?;
    if groups.is_empty() {
        return Ok(ErrorTextRedacted::default());
    }
    let (group_ids, titles): (Vec<i32>, Vec<String>) =
        groups.into_iter().map(|g| (g.id, g.title)).unzip();

    // An error alert notification has the group's title and, in its JSON
    // metadata, the group's ID (`"group_id":"<id>"`). One written before it
    // recorded the ID is found by the group in its deep link
    // (`.../errors/<id>"`), or, with no group reference at all, by the
    // project's current slug (`"project":"<slug>"`); with neither, after a
    // slug change, it is left. Two groups can share a title, so one that
    // names another group is never matched by the slug.
    let mut b = Binds::default();
    let p = b.push(project_id);
    let ids_bind = b.push(group_ids.clone());
    let titles = b.push(titles);
    let sql = format!(
        "DELETE FROM notifications n \
         USING unnest({ids_bind}::int4[], {titles}::text[]) AS r(id, title) \
         WHERE n.title = r.title \
           AND (strpos(n.metadata, '\"group_id\":\"' || r.id || '\"') > 0 \
                OR strpos(n.metadata, '/errors/' || r.id || '\"') > 0 \
                OR (strpos(n.metadata, '\"group_id\":') = 0 \
                    AND strpos(n.metadata, '/errors/') = 0 \
                    AND strpos(n.metadata, '\"project\":' || \
                               to_json((SELECT slug FROM projects WHERE id = {p}))::text) > 0))"
    );
    let notifications = txn
        .execute(statement(sql, b))
        .await
        .map_err(|e| ("delete the in-app notifications of the person's errors", e))?
        .rows_affected() as i64;

    // The alarm of an error alert carries the group's title and its ID.
    let mut b = Binds::default();
    let sql = format!(
        "DELETE FROM alarms a WHERE a.project_id = {} AND a.alarm_type = 'error_tracking_threshold' \
           AND a.metadata->>'group_id' = ANY(SELECT id::text FROM unnest({}::int4[]) AS id)",
        b.push(project_id),
        b.push(group_ids.clone())
    );
    let alarms = txn
        .execute(statement(sql, b))
        .await
        .map_err(|e| ("delete the error alarms of the person's errors", e))?
        .rows_affected() as i64;

    Ok(ErrorTextRedacted {
        groups: group_ids.len() as i64,
        notifications,
        alarms,
    })
}

/// What [`redact_error_text`] changed.
#[derive(Debug, Default)]
struct ErrorTextRedacted {
    groups: i64,
    notifications: i64,
    alarms: i64,
}

/// Delete or anonymise every row of a batch of a person's visitors, in the
/// caller's transaction. Errors carry what was being deleted.
async fn delete_person_rows<C: ConnectionTrait>(
    txn: &C,
    project_id: i32,
    ids: &[i32],
    since: DateTime<Utc>,
    traits: &PersonTraits,
) -> Result<DeletionProgress, (&'static str, sea_orm::DbErr)> {
    async fn run<C: ConnectionTrait>(
        txn: &C,
        what: &'static str,
        sql: String,
        b: Binds,
    ) -> Result<u64, (&'static str, sea_orm::DbErr)> {
        txn.execute(statement(sql, b))
            .await
            .map(|r| r.rows_affected())
            .map_err(|e| (what, e))
    }
    let mut progress = DeletionProgress::default();

    let mut b = Binds::default();
    let sql = format!(
        "SELECT COUNT(*)::bigint AS count FROM session_replay_sessions WHERE project_id = {} AND visitor_id = ANY({}::int4[])",
        b.push(project_id),
        b.push(ids.to_vec())
    );
    progress.replays = CountRow::find_by_statement(statement(sql, b))
        .one(txn)
        .await
        .map_err(|e| ("count replays", e))?
        .map_or(0, |r| r.count as i32);

    let mut b = Binds::default();
    let sql = format!(
        "DELETE FROM events WHERE project_id = {} AND visitor_id = ANY({}::int4[])",
        b.push(project_id),
        b.push(ids.to_vec())
    );
    progress.events = run(txn, "delete events", sql, b).await? as i64;

    // The whole payload goes, not only the visitor link: user context,
    // request headers and breadcrumbs identify the person.
    let mut b = Binds::default();
    let sql = format!(
        "DELETE FROM error_events WHERE project_id = {} AND visitor_id = ANY({}::int4[])",
        b.push(project_id),
        b.push(ids.to_vec())
    );
    progress.error_events = run(txn, "delete error events", sql, b).await? as i64;

    let text = redact_error_text(txn, project_id, ids).await?;
    progress.error_groups_redacted = text.groups;
    progress.notifications_deleted = text.notifications;
    progress.alarms_deleted = text.alarms;

    // Request logs carry the IP address, user agent and paths. Each one is
    // linked to the visitor or to one of its sessions, and written by the
    // proxy at request time, after the visitor was first seen (a day of
    // margin bounds the scan of a high-volume table).
    let mut b = Binds::default();
    let ids_bind = b.push(ids.to_vec());
    let sessions =
        format!("(SELECT id FROM request_sessions WHERE visitor_id = ANY({ids_bind}::int4[]))");
    let sql = format!(
        "DELETE FROM proxy_logs WHERE project_id = {} AND timestamp >= {} \
           AND (visitor_id = ANY({ids_bind}::int4[]) OR session_id IN {sessions})",
        b.push(project_id),
        b.push(since - chrono::Duration::days(1)),
    );
    progress.request_logs = run(txn, "delete request logs", sql, b).await? as i64;
    let mut b = Binds::default();
    let ids_bind = b.push(ids.to_vec());
    let sql = format!(
        "DELETE FROM request_logs WHERE visitor_id = ANY({ids_bind}::int4[]) \
            OR session_id IN (SELECT id FROM request_sessions WHERE visitor_id = ANY({ids_bind}::int4[]))"
    );
    progress.request_logs += run(txn, "delete legacy request logs", sql, b).await? as i64;
    // Scoped to the project the deletion was authorized for: a Speed sample
    // of another project is never the person's, even if it names one of
    // their visitor rows or sessions (sessions carry no project). Deleting
    // the session below only unlinks such a sample (`ON DELETE SET NULL`).
    let mut b = Binds::default();
    let ids_bind = b.push(ids.to_vec());
    let sql = format!(
        "DELETE FROM performance_metrics WHERE project_id = {} \
            AND (visitor_id = ANY({ids_bind}::int4[]) \
              OR session_id IN (SELECT id FROM request_sessions WHERE visitor_id = ANY({ids_bind}::int4[])))",
        b.push(project_id),
    );
    progress.performance_metrics = run(txn, "delete web vitals", sql, b).await? as i64;
    let mut b = Binds::default();
    let sql = format!(
        "DELETE FROM request_sessions WHERE visitor_id = ANY({}::int4[])",
        b.push(ids.to_vec())
    );
    progress.sessions = run(txn, "delete request sessions", sql, b).await? as i64;

    if !traits.emails.is_empty() {
        // Sent only to the person: the record goes, with its opens and
        // clicks (cascade).
        let mut b = Binds::default();
        let p = b.push(project_id);
        let list = b.push(traits.emails.clone());
        let recipients = all_recipients();
        let sql = format!(
            "DELETE FROM emails m WHERE m.project_id = {p} \
               AND EXISTS (SELECT 1 FROM {recipients} x WHERE x.r = ANY({list}::text[])) \
               AND NOT EXISTS (SELECT 1 FROM {recipients} x WHERE x.r <> ALL({list}::text[]))"
        );
        progress.emails_deleted =
            run(txn, "delete emails sent to the person", sql, b).await? as i64;
        // Also sent to others: their record stays without the person's
        // address, opens or clicks.
        let mut b = Binds::default();
        let p = b.push(project_id);
        let list = b.push(traits.emails.clone());
        let normalized_recipient = NORMALIZED_ADDRESS.replace("a.addr", "e.recipient");
        let sql = format!(
            "DELETE FROM email_events e USING emails m \
             WHERE e.email_id = m.id AND m.project_id = {p} AND {normalized_recipient} = ANY({list}::text[])"
        );
        run(txn, "delete the person's email opens and clicks", sql, b).await?;
        let mut b = Binds::default();
        let p = b.push(project_id);
        let list = b.push(traits.emails.clone());
        let sql = format!(
            "UPDATE emails m SET to_addresses = {}, \
                 cc_addresses = CASE WHEN m.cc_addresses IS NULL THEN NULL ELSE {} END, \
                 bcc_addresses = CASE WHEN m.bcc_addresses IS NULL THEN NULL ELSE {} END \
             WHERE m.project_id = {p} \
               AND EXISTS (SELECT 1 FROM {} x WHERE x.r = ANY({list}::text[]))",
            without_addresses("m.to_addresses", &list),
            without_addresses("m.cc_addresses", &list),
            without_addresses("m.bcc_addresses", &list),
            all_recipients(),
        );
        progress.emails_redacted =
            run(txn, "remove the person from shared emails", sql, b).await? as i64;
    }

    if !traits.customer_refs.is_empty() {
        // Kept for accounting: amount, currency, time, product and event
        // type. Gone: the customer and subscription references, the trace
        // id that links a request, and the provider's raw payload (names,
        // addresses, cards).
        //
        // The provider's current-state rows (subscriptions and customer) are
        // deleted first, while the events still name the person's
        // subscriptions. They are derived state, not records: revenue over
        // time is rebuilt from the events kept above. A row kept under a
        // placeholder would go on counting in live totals and be duplicated
        // by the provider's next event for that subscription, which instead
        // starts a fresh row.
        //
        // A subscription id is unique only within its integration (another
        // provider can use the same one for someone else), so it is always
        // matched together with the integration.
        let mut b = Binds::default();
        let p = b.push(project_id);
        let refs = b.push(traits.customer_refs.clone());
        let sql = format!(
            "DELETE FROM revenue_subscriptions_state \
             WHERE project_id = {p} AND (customer_ref = ANY({refs}::text[]) \
               OR (integration_id, provider_subscription_id) IN \
                    (SELECT integration_id, subscription_ref FROM revenue_events \
                     WHERE project_id = {p} AND customer_ref = ANY({refs}::text[]) \
                       AND subscription_ref IS NOT NULL))"
        );
        run(txn, "delete the person's subscription state", sql, b).await?;
        let mut b = Binds::default();
        let sql = format!(
            "DELETE FROM revenue_customers_state \
             WHERE project_id = {} AND provider_customer_ref = ANY({}::text[])",
            b.push(project_id),
            b.push(traits.customer_refs.clone())
        );
        run(txn, "delete the person's customer state", sql, b).await?;
        let mut b = Binds::default();
        let p = b.push(project_id);
        let refs = b.push(traits.customer_refs.clone());
        let sql = format!(
            "UPDATE revenue_events SET customer_ref = NULL, subscription_ref = NULL, trace_id = NULL, \
                 payload = '{{}}'::jsonb \
             WHERE project_id = {p} AND (customer_ref = ANY({refs}::text[]) \
               OR (integration_id, subscription_ref) IN \
                    (SELECT integration_id, subscription_ref FROM revenue_events \
                     WHERE project_id = {p} AND customer_ref = ANY({refs}::text[]) \
                       AND subscription_ref IS NOT NULL))"
        );
        progress.revenue_events_anonymized =
            run(txn, "anonymise the person's revenue", sql, b).await? as i64;
    }

    if !traits.ai_tags.is_empty() {
        let mut b = Binds::default();
        let tags = b.push(traits.ai_tags.clone());
        let sql = format!(
            "UPDATE ai_usage_logs SET tags = ARRAY(SELECT t FROM unnest(tags) AS t WHERE t <> ALL({tags}::text[])) \
             WHERE project_id = {} AND tags && {tags}::text[]",
            b.push(project_id)
        );
        progress.ai_usage_untagged = run(txn, "untag the person's AI usage", sql, b).await? as i64;
    }

    let mut b = Binds::default();
    let sql = format!(
        "DELETE FROM visitor WHERE project_id = {} AND id = ANY({}::int4[])",
        b.push(project_id),
        b.push(ids.to_vec())
    );
    progress.visitors = run(txn, "delete visitors", sql, b).await? as i32;
    Ok(progress)
}

/// How one worker pass went, for logs and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassReport {
    pub deletion_id: i32,
    pub completed: bool,
    /// Times a batch was halved after hitting the decompression limit.
    pub batch_halvings: u32,
    /// Single visitors retried with the decompression limit lifted.
    pub limit_lifts: u32,
}

#[derive(Debug, Default)]
struct PassStats {
    batch_halvings: u32,
    limit_lifts: u32,
}

pub struct PersonDeletionService {
    db: Arc<DatabaseConnection>,
    replica: Option<Arc<dyn ReplicaPurge>>,
    decompression_limit: i64,
    /// Visitors deleted per transaction, at most.
    batch_visitors: usize,
}

impl PersonDeletionService {
    pub fn new(db: Arc<DatabaseConnection>, clickhouse: Option<clickhouse::Client>) -> Self {
        let replica = clickhouse
            .map(|client| Arc::new(ClickHouseReplica::new(client)) as Arc<dyn ReplicaPurge>);
        Self::with_replica(db, replica)
    }

    pub fn with_replica(
        db: Arc<DatabaseConnection>,
        replica: Option<Arc<dyn ReplicaPurge>>,
    ) -> Self {
        Self {
            db,
            replica,
            decompression_limit: DECOMPRESSION_LIMIT,
            batch_visitors: BATCH_VISITORS,
        }
    }

    /// Delete at most `size` visitors per transaction (tests split one
    /// person across batches with it).
    #[cfg(test)]
    pub(crate) fn with_batch_visitors(mut self, size: usize) -> Self {
        self.batch_visitors = size.max(1);
        self
    }

    /// Override the per-transaction decompression limit (tests use a tiny
    /// one to exercise halving on a small compressed chunk).
    pub fn with_decompression_limit(mut self, limit: i64) -> Self {
        self.decompression_limit = limit.max(1);
        self
    }

    /// Queue the deletion of a person. Fails with not found when the person
    /// has no visitor, so a typo never records a "completed" deletion.
    pub async fn request(
        &self,
        project_id: i32,
        key: &PersonKey,
        requested_by: Option<i32>,
    ) -> Result<PersonDeletionResponse, InsightsError> {
        Ok(self.queue(project_id, key, requested_by).await?.deletion)
    }

    /// [`Self::request`], also returning the SHA-256 of the user id the
    /// request resolved to. A request by `visitor_id` for an identified
    /// visitor deletes the whole person, so the hash comes from the job, not
    /// from the request: the audit entry names the person actually deleted.
    pub async fn queue(
        &self,
        project_id: i32,
        key: &PersonKey,
        requested_by: Option<i32>,
    ) -> Result<QueuedDeletion, InsightsError> {
        // A visitor that belongs to an identified person stands for the whole
        // person: deleting one device and keeping the others would leave the
        // data subject in the data.
        let subject = match key {
            PersonKey::User(user_id) => PersonKey::User(user_id.clone()),
            PersonKey::Visitor(visitor_id) => match self.user_id_of(project_id, *visitor_id).await?
            {
                Some(user_id) => PersonKey::User(user_id),
                None => PersonKey::Visitor(*visitor_id),
            },
        };
        let mut b = Binds::default();
        let p = b.push(project_id);
        let (kind, hash, condition) = match &subject {
            PersonKey::User(user_id) => (
                "user_id",
                Some(sha256_hex(user_id)),
                format!("user_id = {}", b.push(user_id.clone())),
            ),
            PersonKey::Visitor(id) => ("visitor", None, format!("id = {}", b.push(*id))),
        };
        let sql = format!(
            "SELECT id FROM visitor WHERE project_id = {p} AND {condition} ORDER BY id LIMIT {MAX_REQUEST_VISITORS}"
        );
        let ids: Vec<i32> = IdRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "resolve the person to delete",
            ))?
            .into_iter()
            .map(|r| r.id)
            .collect();
        if ids.is_empty() {
            return Err(match key {
                PersonKey::User(user_id) => InsightsError::PersonNotFound {
                    project_id,
                    subject: format!("user_id '{user_id}'"),
                },
                PersonKey::Visitor(visitor_id) => InsightsError::VisitorNotFound {
                    project_id,
                    visitor_id: *visitor_id,
                },
            });
        }
        let mut b = Binds::default();
        let sql = format!(
            "INSERT INTO analytics_person_deletions (project_id, subject_kind, user_id_sha256, visitor_ids, requested_by) \
             VALUES ({}, {}, {}, {}::int4[], {}) RETURNING {JOB_COLUMNS}",
            b.push(project_id),
            b.push(kind),
            b.push(hash),
            b.push(ids),
            b.push(requested_by),
        );
        let row = JobRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "queue the person deletion"))?
            .ok_or_else(|| InsightsError::Conflict {
                project_id,
                message: "the deletion request was not stored; try again".into(),
            })?;
        info!(
            project_id,
            deletion_id = row.id,
            visitors = row.visitor_ids.len(),
            "Person deletion queued"
        );
        let user_id_sha256 = row.user_id_sha256.clone();
        Ok(QueuedDeletion {
            deletion: row.into_response(),
            user_id_sha256,
        })
    }

    /// The user id of one visitor, if it is identified.
    async fn user_id_of(
        &self,
        project_id: i32,
        visitor_id: i32,
    ) -> Result<Option<String>, InsightsError> {
        #[derive(Debug, FromQueryResult)]
        struct UserRow {
            user_id: Option<String>,
        }
        let mut b = Binds::default();
        let sql = format!(
            "SELECT user_id FROM visitor WHERE project_id = {} AND id = {}",
            b.push(project_id),
            b.push(visitor_id)
        );
        Ok(UserRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("resolve the person of visitor {visitor_id}"),
            ))?
            .and_then(|r| r.user_id)
            .filter(|id| !id.is_empty()))
    }

    pub async fn get(
        &self,
        project_id: i32,
        deletion_id: i32,
    ) -> Result<PersonDeletionResponse, InsightsError> {
        let mut b = Binds::default();
        let sql = format!(
            "SELECT {JOB_COLUMNS} FROM analytics_person_deletions WHERE project_id = {} AND id = {}",
            b.push(project_id),
            b.push(deletion_id)
        );
        JobRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("load person deletion {deletion_id}"),
            ))?
            .map(JobRow::into_response)
            .ok_or(InsightsError::DeletionNotFound {
                project_id,
                deletion_id,
            })
    }

    pub async fn list(
        &self,
        project_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<PersonDeletionListResponse, InsightsError> {
        let (page, page_size) = normalize_page(page, page_size);
        let mut b = Binds::default();
        let p = b.push(project_id);
        let sql = format!(
            "SELECT {JOB_COLUMNS} FROM analytics_person_deletions WHERE project_id = {p} \
             ORDER BY created_at DESC, id DESC LIMIT {} OFFSET {}",
            b.push(page_size as i64),
            b.push(((page - 1) * page_size) as i64)
        );
        let rows = JobRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "list person deletions"))?;
        if rows.is_empty() {
            crate::common::ensure_project(self.db.as_ref(), project_id).await?;
        }
        let mut b = Binds::default();
        let sql = format!(
            "SELECT COUNT(*)::bigint AS total FROM analytics_person_deletions WHERE project_id = {}",
            b.push(project_id)
        );
        let total = TotalRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "count person deletions"))?
            .map_or(0, |r| r.total.max(0) as u64);
        Ok(PersonDeletionListResponse {
            deletions: rows.into_iter().map(JobRow::into_response).collect(),
            total,
            page,
            page_size,
            total_pages: total.div_ceil(page_size),
        })
    }

    /// Lease the oldest job that is due: pending and past its backoff, or
    /// running with an expired lease.
    async fn claim(&self) -> Result<Option<JobRow>, sea_orm::DbErr> {
        let sql = format!(
            "UPDATE analytics_person_deletions SET status = 'running', attempts = attempts + 1, \
                 lease_until = now() + interval '{LEASE_SECS} seconds', retry_after = NULL, \
                 started_at = COALESCE(started_at, now()), updated_at = now() \
             WHERE id = ( \
                 SELECT id FROM analytics_person_deletions \
                 WHERE (status = 'pending' AND (retry_after IS NULL OR retry_after <= now())) \
                    OR (status = 'running' AND lease_until < now()) \
                 ORDER BY created_at LIMIT 1 FOR UPDATE SKIP LOCKED \
             ) RETURNING {JOB_COLUMNS}"
        );
        JobRow::find_by_statement(statement(sql, Binds::default()))
            .one(self.db.as_ref())
            .await
    }

    /// Run at most one job. Returns whether one was found.
    pub async fn run_once(&self) -> Result<bool, InsightsError> {
        Ok(self.run_pass().await?.is_some())
    }

    /// Run at most one job and report how the pass went.
    pub async fn run_pass(&self) -> Result<Option<PassReport>, InsightsError> {
        let Some(job) = self
            .claim()
            .await
            .map_err(InsightsError::db(0, "claim a person deletion job"))?
        else {
            return Ok(None);
        };
        let mut stats = PassStats::default();
        let outcome = self.execute(&job, &mut stats).await;
        let mut b = Binds::default();
        let id = b.push(job.id);
        let sql = match &outcome {
            Ok(()) => format!(
                "UPDATE analytics_person_deletions SET status = 'completed', lease_until = NULL, \
                     retry_after = NULL, last_error = NULL, completed_at = now(), updated_at = now(), \
                     replica_sweep_after = CASE \
                         WHEN cardinality(replica_sweep_visitors) + cardinality(replica_sweep_sessions) > 0 \
                         THEN now() + make_interval(secs => {}) END \
                 WHERE id = {id} AND {}",
                b.push(REPLICA_SWEEP_DELAY.as_secs() as f64),
                held_by(&mut b, &job)
            ),
            Err(e) => {
                let status = if job.attempts >= MAX_ATTEMPTS {
                    "failed"
                } else {
                    "pending"
                };
                let message: String = e.to_string().chars().take(2_000).collect();
                format!(
                    "UPDATE analytics_person_deletions SET status = {}, lease_until = NULL, \
                         retry_after = now() + make_interval(secs => {}), \
                         last_error = {}, updated_at = now() WHERE id = {id} AND {}",
                    b.push(status),
                    b.push(backoff_secs(job.attempts) as f64),
                    b.push(message),
                    held_by(&mut b, &job)
                )
            }
        };
        let recorded = self
            .db
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(
                job.project_id,
                format!("record the outcome of person deletion {}", job.id),
            ))?
            .rows_affected()
            > 0;
        if !recorded {
            // Another worker resumed the job after this one's lease ran out;
            // its status is that worker's to write.
            warn!(
                project_id = job.project_id,
                deletion_id = job.id,
                claim = job.attempts,
                "Person deletion lease lost; this worker's outcome was not recorded"
            );
            return Ok(Some(PassReport {
                deletion_id: job.id,
                completed: false,
                batch_halvings: stats.batch_halvings,
                limit_lifts: stats.limit_lifts,
            }));
        }
        match &outcome {
            Ok(()) => info!(
                project_id = job.project_id,
                deletion_id = job.id,
                batch_halvings = stats.batch_halvings,
                limit_lifts = stats.limit_lifts,
                "Person deletion completed"
            ),
            Err(e) => warn!(
                project_id = job.project_id,
                deletion_id = job.id,
                attempt = job.attempts,
                retry_in_secs = backoff_secs(job.attempts),
                error = %e,
                "Person deletion pass failed; it will be retried unless attempts are exhausted"
            ),
        }
        Ok(Some(PassReport {
            deletion_id: job.id,
            completed: outcome.is_ok(),
            batch_halvings: stats.batch_halvings,
            limit_lifts: stats.limit_lifts,
        }))
    }

    /// Run at most one due ClickHouse sweep. Returns whether one was found.
    ///
    /// Claimed by pushing `replica_sweep_after` past a lease, so two workers
    /// never sweep the same job; cleared only by the claim that ran it. A
    /// failed sweep keeps its ids and is tried again after
    /// [`SWEEP_RETRY_SECS`].
    pub async fn run_sweep_once(&self) -> Result<bool, InsightsError> {
        let sql = format!(
            "UPDATE analytics_person_deletions \
             SET replica_sweep_after = now() + interval '{LEASE_SECS} seconds', updated_at = now() \
             WHERE id = ( \
                 SELECT id FROM analytics_person_deletions \
                 WHERE status = 'completed' AND replica_sweep_after <= now() \
                 ORDER BY replica_sweep_after LIMIT 1 FOR UPDATE SKIP LOCKED \
             ) RETURNING id, project_id, replica_sweep_visitors, replica_sweep_sessions, \
                 replica_sweep_after"
        );
        let Some(sweep) = SweepRow::find_by_statement(statement(sql, Binds::default()))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(0, "claim a person deletion sweep"))?
        else {
            return Ok(false);
        };
        let swept = match &self.replica {
            Some(replica) => self.sweep(replica.as_ref(), &sweep).await,
            // The replica was turned off since: nothing left to sweep.
            None => Ok(()),
        };
        let mut b = Binds::default();
        let sql = match &swept {
            Ok(()) => format!(
                "UPDATE analytics_person_deletions SET replica_sweep_visitors = '{{}}', \
                     replica_sweep_sessions = '{{}}', replica_sweep_after = NULL, updated_at = now() \
                 WHERE id = {} AND replica_sweep_after = {}",
                b.push(sweep.id),
                b.push(sweep.replica_sweep_after),
            ),
            Err(_) => format!(
                "UPDATE analytics_person_deletions \
                 SET replica_sweep_after = now() + make_interval(secs => {}), updated_at = now() \
                 WHERE id = {} AND replica_sweep_after = {}",
                b.push(SWEEP_RETRY_SECS as f64),
                b.push(sweep.id),
                b.push(sweep.replica_sweep_after),
            ),
        };
        self.db
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(
                sweep.project_id,
                format!("record the final sweep of person deletion {}", sweep.id),
            ))?;
        match swept {
            Ok(()) => info!(
                project_id = sweep.project_id,
                deletion_id = sweep.id,
                visitors = sweep.replica_sweep_visitors.len(),
                sessions = sweep.replica_sweep_sessions.len(),
                "Person deletion's final ClickHouse sweep ran"
            ),
            Err(e) => warn!(
                project_id = sweep.project_id,
                deletion_id = sweep.id,
                retry_in_secs = SWEEP_RETRY_SECS,
                error = %e,
                "Person deletion's final ClickHouse sweep failed; it will be retried"
            ),
        }
        Ok(true)
    }

    async fn sweep(
        &self,
        replica: &dyn ReplicaPurge,
        sweep: &SweepRow,
    ) -> Result<(), InsightsError> {
        for chunk in sweep.replica_sweep_sessions.chunks(PURGE_VISITORS) {
            replica.purge_sessions(sweep.project_id, chunk).await?;
        }
        for chunk in sweep.replica_sweep_visitors.chunks(PURGE_VISITORS) {
            replica.purge_visitors(sweep.project_id, chunk).await?;
        }
        Ok(())
    }

    /// Every visitor the job covers now: those with the person's user id,
    /// including ones identified since the request, or the requested visitor
    /// while it is still anonymous.
    async fn targets(&self, job: &JobRow) -> Result<Vec<i32>, InsightsError> {
        let mut b = Binds::default();
        let p = b.push(job.project_id);
        let mut condition = subject_condition(job, &mut b);
        if job.user_id_sha256.is_none() {
            let ids = b.push(job.visitor_ids.clone());
            condition = format!("{condition} AND id = ANY({ids}::int4[])");
        }
        let sql =
            format!("SELECT id FROM visitor WHERE project_id = {p} AND {condition} ORDER BY id");
        Ok(IdRow::find_by_statement(statement(sql, b))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                job.project_id,
                format!("resolve visitors of person deletion {}", job.id),
            ))?
            .into_iter()
            .map(|r| r.id)
            .collect())
    }

    async fn execute(&self, job: &JobRow, stats: &mut PassStats) -> Result<(), InsightsError> {
        // A purge a previous pass could not finish goes first.
        self.purge_replica(job).await?;
        let targets = self.targets(job).await?;
        debug!(
            deletion_id = job.id,
            visitors = targets.len(),
            "Deleting person visitors"
        );
        let mut rest: &[i32] = &targets;
        let mut size = self.batch_visitors;
        let mut lifted = false;
        while !rest.is_empty() {
            let take = size.min(rest.len());
            let batch = &rest[..take];
            // 0 disables TimescaleDB's limit.
            let limit = if lifted { 0 } else { self.decompression_limit };
            match self.delete_batch(job, batch, &targets, limit).await {
                Ok(_) => {
                    rest = &rest[take..];
                    lifted = false;
                    self.purge_replica(job).await?;
                }
                Err(e) if is_decompression_limit(&e) && take > 1 => {
                    size = (take / 2).max(1);
                    stats.batch_halvings += 1;
                    debug!(
                        deletion_id = job.id,
                        batch = size,
                        "Decompression limit hit; halving the batch"
                    );
                }
                Err(e) if is_decompression_limit(&e) && !lifted => {
                    lifted = true;
                    stats.limit_lifts += 1;
                    warn!(
                        project_id = job.project_id,
                        deletion_id = job.id,
                        visitor_id = batch[0],
                        "One visitor exceeds the decompression limit; deleting it with the limit lifted"
                    );
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The traits a batch erases mail, billing and AI usage tags by, and how
    /// many email and `customer_ref` values it keeps (see [`TraitErasure`]).
    async fn erasable_traits(
        &self,
        txn: &DatabaseTransaction,
        job: &JobRow,
        rows: &[LockedVisitor],
        locked: &[i32],
        person: &[i32],
    ) -> Result<(PersonTraits, (i64, i64)), DbErr> {
        let project_id = job.project_id;
        let emails: Vec<(String, bool)> = rows
            .iter()
            .filter_map(|r| r.email.clone().map(|e| (e, !r.email_from_browser)))
            .collect();
        let refs: Vec<(String, bool)> = rows
            .iter()
            .filter_map(|r| {
                r.customer_ref
                    .clone()
                    .map(|c| (c, !r.customer_ref_from_browser))
            })
            .collect();
        let values = |v: &[(String, bool)]| distinct(v.iter().map(|(value, _)| value.clone()));
        let (later, shared) = carried_elsewhere(
            txn,
            project_id,
            "lower(v.custom_data ->> 'email')",
            &values(&emails),
            locked,
            person,
        )
        .await?;
        let email = TraitErasure::decide(&emails, &later, &shared);
        hand_over_vouch(
            txn,
            project_id,
            "email",
            "lower(v.custom_data ->> 'email')",
            &email.hand_over,
            locked,
            person,
        )
        .await?;
        let (later, shared) = carried_elsewhere(
            txn,
            project_id,
            "(v.custom_data ->> 'customer_ref')",
            &values(&refs),
            locked,
            person,
        )
        .await?;
        let billing = TraitErasure::decide(&refs, &later, &shared);
        hand_over_vouch(
            txn,
            project_id,
            "customer_ref",
            "(v.custom_data ->> 'customer_ref')",
            &billing.hand_over,
            locked,
            person,
        )
        .await?;
        let traits = PersonTraits {
            ai_tags: distinct(
                rows.iter()
                    .filter_map(|r| r.user_id.as_ref())
                    .map(|id| format!("{PERSON_TAG_PREFIX}{id}")),
            ),
            emails: email.erase,
            customer_refs: billing.erase,
        };
        Ok((traits, (email.kept, billing.kept)))
    }

    /// Delete one batch of visitors in one transaction, recording progress
    /// and the replica purge still owed in the same commit.
    async fn delete_batch(
        &self,
        job: &JobRow,
        visitor_ids: &[i32],
        person: &[i32],
        decompression_limit: i64,
    ) -> Result<DeletionProgress, InsightsError> {
        let project_id = job.project_id;
        let op = |what: &str| {
            format!(
                "{what} for {} visitors of person deletion {}",
                visitor_ids.len(),
                job.id
            )
        };
        let txn = self
            .db
            .begin()
            .await
            .map_err(InsightsError::db(project_id, op("begin deleting")))?;
        let mut b = Binds::default();
        let sql = format!(
            "SELECT set_config('timescaledb.max_tuples_decompressed_per_dml_transaction', {}, true) \
             WHERE EXISTS (SELECT 1 FROM pg_settings \
                           WHERE name = 'timescaledb.max_tuples_decompressed_per_dml_transaction')",
            b.push(decompression_limit.to_string())
        );
        txn.execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(
                project_id,
                op("set the decompression limit"),
            ))?;
        // Lock the visitors first: an event insert referencing one waits on
        // the foreign key until this transaction ends, then fails. The owner
        // is checked by the locking read itself: a device re-linked or
        // unlinked since it was queued is not returned, and not erased.
        let mut b = Binds::default();
        let still_subject = subject_condition(job, &mut b);
        let sql = format!(
            "SELECT id, user_id, first_seen, lower(custom_data ->> 'email') AS email, \
                    (custom_data ->> 'customer_ref') AS customer_ref, \
                    (trait_sources ->> 'email') IS NOT DISTINCT FROM 'browser' AS email_from_browser, \
                    (trait_sources ->> 'customer_ref') IS NOT DISTINCT FROM 'browser' \
                        AS customer_ref_from_browser \
             FROM visitor WHERE project_id = {} AND id = ANY({}::int4[]) AND {still_subject} \
             ORDER BY id FOR UPDATE",
            b.push(project_id),
            b.push(visitor_ids.to_vec())
        );
        let rows = LockedVisitor::find_by_statement(statement(sql, b))
            .all(&txn)
            .await
            .map_err(InsightsError::db(project_id, op("lock visitors")))?;
        let Some(since) = rows.iter().map(|r| r.first_seen).min() else {
            return Ok(DeletionProgress::default());
        };
        let locked: Vec<i32> = rows.iter().map(|r| r.id).collect();
        let (traits, kept) = self
            .erasable_traits(&txn, job, &rows, &locked, person)
            .await
            .map_err(InsightsError::db(
                project_id,
                op("check who else carries the traits"),
            ))?;
        if self.replica.is_some() {
            temps_analytics_backend::retention::lock_event_delivery(&txn, true)
                .await
                .map_err(InsightsError::db(
                    project_id,
                    op("fence ClickHouse delivery"),
                ))?;
        }
        // The sessions go with the visitors, and with them the only link to
        // a request log that carries a session but no visitor: keep their
        // ids for the replica purge.
        let owed_sessions: Vec<i32> = if self.replica.is_some() {
            let mut b = Binds::default();
            let sql = format!(
                "SELECT id FROM request_sessions WHERE visitor_id = ANY({}::int4[]) ORDER BY id",
                b.push(locked.clone())
            );
            IdRow::find_by_statement(statement(sql, b))
                .all(&txn)
                .await
                .map_err(InsightsError::db(project_id, op("list request sessions")))?
                .into_iter()
                .map(|r| r.id)
                .collect()
        } else {
            Vec::new()
        };
        let mut progress = delete_person_rows(&txn, project_id, &locked, since, &traits)
            .await
            .map_err(|(what, e)| InsightsError::db(project_id, op(what))(e))?;
        progress.emails_kept = kept.0;
        progress.customer_refs_kept = kept.1;
        let owed: Vec<i32> = if self.replica.is_some() {
            locked
        } else {
            Vec::new()
        };
        let mut b = Binds::default();
        let sql = format!(
            "UPDATE analytics_person_deletions SET visitors_deleted = visitors_deleted + {}, \
                 events_deleted = events_deleted + {}, replays_deleted = replays_deleted + {}, \
                 error_events_deleted = error_events_deleted + {}, \
                 request_logs_deleted = request_logs_deleted + {}, \
                 sessions_deleted = sessions_deleted + {}, \
                 performance_metrics_deleted = performance_metrics_deleted + {}, \
                 emails_deleted = emails_deleted + {}, emails_redacted = emails_redacted + {}, \
                 revenue_events_anonymized = revenue_events_anonymized + {}, \
                 ai_usage_untagged = ai_usage_untagged + {}, \
                 error_groups_redacted = error_groups_redacted + {}, \
                 notifications_deleted = notifications_deleted + {}, \
                 alarms_deleted = alarms_deleted + {}, \
                 emails_kept = emails_kept + {}, customer_refs_kept = customer_refs_kept + {}, \
                 replica_pending = ARRAY(SELECT DISTINCT v FROM unnest(replica_pending || {}::int4[]) AS v), \
                 replica_sessions_pending = \
                     ARRAY(SELECT DISTINCT v FROM unnest(replica_sessions_pending || {}::int4[]) AS v), \
                 lease_until = now() + interval '{LEASE_SECS} seconds', updated_at = now() \
             WHERE id = {} AND {}",
            b.push(progress.visitors),
            b.push(progress.events),
            b.push(progress.replays),
            b.push(progress.error_events),
            b.push(progress.request_logs),
            b.push(progress.sessions),
            b.push(progress.performance_metrics),
            b.push(progress.emails_deleted),
            b.push(progress.emails_redacted),
            b.push(progress.revenue_events_anonymized),
            b.push(progress.ai_usage_untagged),
            b.push(progress.error_groups_redacted),
            b.push(progress.notifications_deleted),
            b.push(progress.alarms_deleted),
            b.push(progress.emails_kept),
            b.push(progress.customer_refs_kept),
            b.push(owed),
            b.push(owed_sessions),
            b.push(job.id),
            held_by(&mut b, job)
        );
        let recorded = txn
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(project_id, op("record progress")))?
            .rows_affected();
        if recorded == 0 {
            // Dropping the transaction rolls the batch back: the worker that
            // now holds the job deletes these visitors itself.
            return Err(lease_lost(job));
        }
        txn.commit()
            .await
            .map_err(InsightsError::db(project_id, op("commit the deletion")))?;
        Ok(progress)
    }

    /// Purge from the replica the visitors this job already deleted from
    /// PostgreSQL, clearing each chunk from the job once it succeeds.
    async fn purge_replica(&self, job: &JobRow) -> Result<(), InsightsError> {
        let Some(replica) = &self.replica else {
            return Ok(());
        };
        let mut b = Binds::default();
        let sql = format!(
            "SELECT replica_pending, replica_sessions_pending FROM analytics_person_deletions \
             WHERE id = {}",
            b.push(job.id)
        );
        let pending = PendingRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                job.project_id,
                format!("load the replica purge owed by person deletion {}", job.id),
            ))?
            .unwrap_or(PendingRow {
                replica_pending: Vec::new(),
                replica_sessions_pending: Vec::new(),
            });
        for chunk in pending.replica_sessions_pending.chunks(PURGE_VISITORS) {
            replica.purge_sessions(job.project_id, chunk).await?;
            let mut b = Binds::default();
            let sql = format!(
                "UPDATE analytics_person_deletions \
                 SET replica_sessions_pending = \
                         ARRAY(SELECT v FROM unnest(replica_sessions_pending) AS v WHERE v <> ALL({chunk}::int4[])), \
                     replica_sweep_sessions = \
                         ARRAY(SELECT DISTINCT v FROM unnest(replica_sweep_sessions || {chunk}::int4[]) AS v), \
                     lease_until = now() + interval '{LEASE_SECS} seconds', updated_at = now() \
                 WHERE id = {} AND {}",
                b.push(job.id),
                held_by(&mut b, job),
                chunk = b.push(chunk.to_vec()),
            );
            let recorded = self
                .db
                .execute(statement(sql, b))
                .await
                .map_err(InsightsError::db(
                    job.project_id,
                    format!(
                        "record the replica session purge of person deletion {}",
                        job.id
                    ),
                ))?
                .rows_affected();
            if recorded == 0 {
                return Err(lease_lost(job));
            }
        }
        for chunk in pending.replica_pending.chunks(PURGE_VISITORS) {
            replica.purge_visitors(job.project_id, chunk).await?;
            let mut b = Binds::default();
            let sql = format!(
                "UPDATE analytics_person_deletions \
                 SET replica_pending = ARRAY(SELECT v FROM unnest(replica_pending) AS v WHERE v <> ALL({chunk}::int4[])), \
                     replica_sweep_visitors = \
                         ARRAY(SELECT DISTINCT v FROM unnest(replica_sweep_visitors || {chunk}::int4[]) AS v), \
                     lease_until = now() + interval '{LEASE_SECS} seconds', updated_at = now() \
                 WHERE id = {} AND {}",
                b.push(job.id),
                held_by(&mut b, job),
                chunk = b.push(chunk.to_vec()),
            );
            let recorded = self
                .db
                .execute(statement(sql, b))
                .await
                .map_err(InsightsError::db(
                    job.project_id,
                    format!("record the replica purge of person deletion {}", job.id),
                ))?
                .rows_affected();
            if recorded == 0 {
                return Err(lease_lost(job));
            }
        }
        Ok(())
    }
}

/// The condition that this worker's claim still holds the job. Every claim
/// increments `attempts`, so the value a claim returned identifies it: once
/// another worker resumes the job after the lease ran out, writes fenced
/// on the old value match nothing.
///
/// Every fenced write also renews the lease, and one precedes each
/// ClickHouse call (the batch's progress, or the previous chunk's record),
/// so a purge of many chunks keeps the job for as long as each call stays
/// under [`CLICKHOUSE_TIMEOUT`], well inside [`LEASE_SECS`].
fn held_by(b: &mut Binds, job: &JobRow) -> String {
    format!("status = 'running' AND attempts = {}", b.push(job.attempts))
}

fn lease_lost(job: &JobRow) -> InsightsError {
    InsightsError::Conflict {
        project_id: job.project_id,
        message: format!(
            "person deletion {} was resumed by another worker after claim {} lost its lease; \
             this worker stopped without recording its outcome",
            job.id, job.attempts
        ),
    }
}

/// Run the deletion worker until the process exits.
pub fn spawn_deletion_worker(service: Arc<PersonDeletionService>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            // Drain what is queued, one job at a time, then wait again.
            loop {
                match service.run_once().await {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(e) => {
                        error!(error = %e, "Person deletion worker could not run a job");
                        break;
                    }
                }
            }
            // Then the final ClickHouse sweeps that are due.
            loop {
                match service.run_sweep_once().await {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(e) => {
                        error!(error = %e, "Person deletion worker could not run a sweep");
                        break;
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::collections::BTreeMap;

    #[test]
    fn only_backend_vouched_values_nobody_else_carries_are_erased() {
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<HashSet<_>>();
        let values = [
            ("vouched".to_string(), true),
            ("claimed".to_string(), false),
            // Claimed on one device, vouched on another: vouched.
            ("mixed".to_string(), false),
            ("mixed".to_string(), true),
            ("shared".to_string(), true),
            ("later".to_string(), true),
            ("  ".to_string(), true),
        ];
        let decided = TraitErasure::decide(&values, &set(&["later"]), &set(&["shared"]));
        assert_eq!(decided.erase, vec!["mixed", "vouched"]);
        assert_eq!(
            decided.kept, 2,
            "claimed and shared; later is decided later"
        );
        assert_eq!(
            decided.hand_over,
            vec!["later"],
            "the vouch for a value decided later goes with it"
        );
        let claimed_later = TraitErasure::decide(
            &[("later".to_string(), false)],
            &set(&["later"]),
            &HashSet::new(),
        );
        assert!(
            claimed_later.hand_over.is_empty(),
            "only a vouch is handed over, never a browser claim"
        );
    }

    fn job_row(id: i32, status: &str) -> BTreeMap<String, sea_orm::Value> {
        let now = Utc::now();
        BTreeMap::from([
            ("id".to_string(), id.into()),
            ("project_id".to_string(), 3.into()),
            ("subject_kind".to_string(), "user_id".into()),
            ("user_id_sha256".to_string(), Some(sha256_hex("u-1")).into()),
            ("visitor_ids".to_string(), vec![10, 11].into()),
            ("status".to_string(), status.into()),
            ("visitors_deleted".to_string(), 0.into()),
            ("events_deleted".to_string(), 0i64.into()),
            ("replays_deleted".to_string(), 0.into()),
            ("error_events_deleted".to_string(), 0i64.into()),
            ("request_logs_deleted".to_string(), 0i64.into()),
            ("sessions_deleted".to_string(), 0i64.into()),
            ("performance_metrics_deleted".to_string(), 0i64.into()),
            ("emails_deleted".to_string(), 0i64.into()),
            ("emails_redacted".to_string(), 0i64.into()),
            ("revenue_events_anonymized".to_string(), 0i64.into()),
            ("ai_usage_untagged".to_string(), 0i64.into()),
            ("error_groups_redacted".to_string(), 0i64.into()),
            ("notifications_deleted".to_string(), 0i64.into()),
            ("alarms_deleted".to_string(), 0i64.into()),
            ("emails_kept".to_string(), 0i64.into()),
            ("customer_refs_kept".to_string(), 0i64.into()),
            ("attempts".to_string(), 1.into()),
            ("last_error".to_string(), Option::<String>::None.into()),
            (
                "retry_after".to_string(),
                Option::<DateTime<Utc>>::None.into(),
            ),
            ("replica_pending".to_string(), Vec::<i32>::new().into()),
            (
                "replica_sweep_after".to_string(),
                Option::<DateTime<Utc>>::None.into(),
            ),
            ("created_at".to_string(), now.into()),
            (
                "started_at".to_string(),
                Option::<DateTime<Utc>>::None.into(),
            ),
            (
                "completed_at".to_string(),
                Option::<DateTime<Utc>>::None.into(),
            ),
        ])
    }

    /// A locked visitor with no user id or traits, so the batch skips the
    /// email, revenue and AI usage statements.
    fn locked(id: i32) -> BTreeMap<String, sea_orm::Value> {
        BTreeMap::from([
            ("id".to_string(), id.into()),
            ("user_id".to_string(), Option::<String>::None.into()),
            ("first_seen".to_string(), Utc::now().into()),
            ("email".to_string(), Option::<String>::None.into()),
            ("customer_ref".to_string(), Option::<String>::None.into()),
            ("email_from_browser".to_string(), false.into()),
            ("customer_ref_from_browser".to_string(), false.into()),
        ])
    }

    #[test]
    fn the_request_log_purge_binds_one_project_and_every_visitor() {
        assert_eq!(
            request_log_purge_sql(3),
            "ALTER TABLE proxy_logs DELETE WHERE project_id = ? AND visitor_id IN (?, ?, ?)"
        );
    }

    fn service(db: MockDatabase) -> PersonDeletionService {
        PersonDeletionService::new(Arc::new(db.into_connection()), None)
    }

    #[test]
    fn the_user_id_is_stored_as_a_hash() {
        let hash = sha256_hex("user-42");
        assert_eq!(hash.len(), 64);
        assert!(!hash.contains("user-42"));
        assert_eq!(hash, sha256_hex("user-42"));
    }

    #[tokio::test]
    async fn deleting_a_person_with_no_visitor_records_nothing() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()]);
        let error = service(db)
            .request(3, &PersonKey::User("ghost".into()), Some(1))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            InsightsError::PersonNotFound { project_id: 3, .. }
        ));
    }

    #[tokio::test]
    async fn a_request_stores_the_resolved_visitors_and_returns_pending() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                BTreeMap::from([("id".to_string(), sea_orm::Value::from(10))]),
                BTreeMap::from([("id".to_string(), sea_orm::Value::from(11))]),
            ]])
            .append_query_results([vec![job_row(5, "pending")]]);
        let response = service(db)
            .request(3, &PersonKey::User("u-1".into()), Some(1))
            .await
            .unwrap();
        assert_eq!(response.id, 5);
        assert_eq!(response.status, PersonDeletionStatus::Pending);
        assert_eq!(response.visitors_requested, 2);
    }

    #[tokio::test]
    async fn an_unknown_deletion_is_not_found_with_its_id() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()]);
        let error = service(db).get(3, 99).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Person deletion 99 not found in project 3"
        );
    }

    #[tokio::test]
    async fn an_idle_worker_finds_nothing_to_do() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()]);
        assert!(!service(db).run_once().await.unwrap());
    }

    #[tokio::test]
    async fn a_job_deletes_its_visitors_in_a_batch_and_completes() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // claim
            .append_query_results([vec![job_row(5, "running")]])
            // targets
            .append_query_results([vec![
                BTreeMap::from([("id".to_string(), sea_orm::Value::from(10))]),
                BTreeMap::from([("id".to_string(), sea_orm::Value::from(11))]),
            ]])
            // the same visitors, locked
            .append_query_results([vec![locked(10), locked(11)]])
            // replay count
            .append_query_results([vec![BTreeMap::from([(
                "count".to_string(),
                sea_orm::Value::from(2i64),
            )])]])
            // no error group was opened by these visitors
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()])
            .append_exec_results(
                [
                    1,  // set_config
                    40, // events
                    3,  // error events
                    7,  // request logs
                    0,  // legacy request logs
                    2,  // web vitals
                    2,  // request sessions
                    2,  // visitors
                    1,  // progress
                    1,  // completed
                ]
                .map(|rows_affected| MockExecResult {
                    last_insert_id: 0,
                    rows_affected,
                }),
            );
        let report = service(db).run_pass().await.unwrap().unwrap();
        assert!(report.completed);
        assert_eq!(report.batch_halvings, 0);
    }

    #[test]
    fn backoff_doubles_from_thirty_seconds_up_to_an_hour() {
        assert_eq!(backoff_secs(1), 30);
        assert_eq!(backoff_secs(2), 60);
        assert_eq!(backoff_secs(4), 240);
        assert_eq!(backoff_secs(8), 3_600);
        assert_eq!(backoff_secs(i32::MAX), 3_600);
        assert_eq!(backoff_secs(0), 30);
    }

    #[test]
    fn only_the_decompression_limit_error_shrinks_a_batch() {
        let limit = InsightsError::db(3, "delete events")(sea_orm::DbErr::Custom(
            "ERROR: tuple decompression limit exceeded by operation".into(),
        ));
        assert!(is_decompression_limit(&limit));
        let other =
            InsightsError::db(3, "delete events")(sea_orm::DbErr::Custom("disk full".into()));
        assert!(!is_decompression_limit(&other));
    }

    #[tokio::test]
    async fn a_failing_pass_is_recorded_for_retry() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![job_row(5, "running")]])
            .append_query_errors([sea_orm::DbErr::Custom("disk full".into())])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }]);
        // The pass fails inside, but the worker still records the outcome.
        assert!(service(db).run_once().await.unwrap());
    }
}
