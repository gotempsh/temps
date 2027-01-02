// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `log_chunks` manifest queries (ADR-046 §2, §3 step 1).
//!
//! [`ManifestRepo`] is the planner's SQL layer: it turns a [`LogQuery`] (or a
//! narrower scope, for `around`/`by_seq`) into candidate chunk manifests, and
//! it is the only place that reads or writes `log_chunks` rows for the v2
//! object-storage chunk store. Every predicate is built with bound
//! parameters (`$n`) — caller values are never interpolated into SQL text —
//! following the pattern in the retired `TimescaleLogLineStore`.
//!
//! # Authorization and selection, fail-closed
//!
//! [`LogAccessScope::Allowed`] with both lists empty, and
//! [`LogSelection`] with both lists empty, each compile to a literal `FALSE`
//! predicate rather than an `= ANY('{}')` array comparison. Both forms are
//! equivalent in Postgres, but the literal makes the fail-closed intent
//! visible in the generated SQL and in the tests below, instead of relying on
//! an incidental property of empty-array comparison.
//!
//! # Live vs. tombstoned
//!
//! Every read that answers a query (`candidates`, `around`, `by_seq`,
//! `facets`, `sources`) filters `deleted_at IS NULL`. Tombstoned rows exist
//! only for the GC grace period (ADR-046 §8a.3) and must never be visible to
//! a reader; `mark_deleted`/`tombstoned_before`/`hard_delete`/`expired` are
//! the only methods that see them.
//!
//! # Pending merges
//!
//! A merged chunk is stored before its sources are retired, and both hold the
//! same lines. Until the swap its row is *pending*: `merged_from` names the
//! sources and `deleted_at` is [`MERGE_PENDING`], an instant no clock
//! reaches. Every release reads only rows whose `deleted_at` is null, and its
//! GC only rows tombstoned an hour ago, so to all of them, the ones from
//! before this state included, a pending merge is not live and not garbage:
//! a server of an older release, next to this one or after a rollback of the
//! binary, neither serves it, merges it nor deletes it. The transaction that
//! retires the sources makes it live ([`ManifestRepo::retire_if_all_live`]).
//!
//! An earlier release inserted the merged chunk live, with `merged_from` set.
//! Such a row is an unfinished merge too, and is settled the same way
//! ([`unfinished_merge`]).
//!
//! # Adopted merges
//!
//! Reconciliation finds merged chunks whose row a restored database lost, and
//! stores a new row for them, pending too while chunks they replace are live.
//! Those chunks are only the ones the restored database still knows, so the
//! object may hold the only copy of others' lines. Taking such a merge back
//! therefore removes its row and leaves its object in the store, never
//! tombstones it, which would have GC delete the object
//! ([`ADOPTED_MERGE`], [`ManifestRepo::withdraw_merge`]).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, QueryResult, Statement,
    TransactionTrait, Value,
};
use uuid::Uuid;

use super::{
    FacetField, FacetResult, FacetValue, LogAccessScope, LogQuery, LogSelection, LogSourceKind,
    MAX_FACET_VALUES,
};
use crate::chunk::{level_mask_for, ChunkLabels};
use crate::error::LogAggregatorError;
use crate::types::{ChunkMeta, LogSource};

/// Columns selected for a full manifest row, in the order [`row_to_manifest`]
/// reads them.
const MANIFEST_COLUMNS: &str = "id, seq, project_id, external_service_id, env, service, \
                                 container_id, deploy_id, node_id, node_name, started_at, \
                                 ended_at, storage_key, line_count, compressed_size_bytes, \
                                 format_version, level_mask, footer_offset, footer_len, bloom_len, \
                                 level_counts";

/// `deleted_at` of a pending merge, as a SQL expression. A real instant, not
/// `infinity`, which releases that read the column as a timestamp cannot
/// represent.
pub(crate) const MERGE_PENDING: &str = "'9999-01-01T00:00:00Z'::timestamptz";

/// SQL for "this row (of table `alias`, with its dot, or the only table) is a
/// merged chunk whose sources are not retired yet": pending, or live as an
/// earlier release inserted it.
fn unfinished_merge(alias: &str) -> String {
    format!(
        "({alias}merged_from IS NOT NULL \
         AND ({alias}deleted_at IS NULL OR {alias}deleted_at = {MERGE_PENDING}))"
    )
}

/// SQL for "this merged chunk's row was made by reconciliation": a merge names
/// its object after the row it creates, and an adopted object keeps its name
/// under a row with a new id. A merge of a release that named objects by
/// their content counts as adopted, which only keeps its object longer.
const ADOPTED_MERGE: &str = "(strpos(storage_key, replace(id::text, '-', '')) = 0)";

/// Ends a statement whose CTE `gone` returns the `seq`s of chunks that are no
/// longer live: queues their line index forgets and returns them as
/// `chunk_seq`.
const QUEUE_FORGETS_OF_GONE: &str = "INSERT INTO log_line_forget_backlog (chunk_seq) \
     SELECT seq FROM gone \
     ON CONFLICT (chunk_seq) DO UPDATE SET requested_at = \
         GREATEST(log_line_forget_backlog.requested_at, EXCLUDED.requested_at) \
     RETURNING chunk_seq";

/// SQL for "the line index may hold rows of this chunk": it is live, or a
/// pending merge, which is indexed before its sources leave the index.
pub(crate) fn indexable_chunk() -> String {
    format!("(deleted_at IS NULL OR (deleted_at = {MERGE_PENDING} AND merged_from IS NOT NULL))")
}

/// One manifest row: everything the planner needs to decide whether a chunk
/// is a candidate and, if so, where to range-GET its footer.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub id: Uuid,
    pub seq: i64,
    pub labels: ChunkLabels,
    pub storage_key: String,
    pub format_version: u16,
    pub level_mask: u16,
    pub footer_offset: Option<u64>,
    pub footer_len: Option<u32>,
    pub bloom_len: u32,
    pub line_count: u32,
    pub compressed_size_bytes: u32,
}

/// Keyset position for [`ManifestRepo::candidates`]: strictly after this in
/// `(ended_at DESC, id DESC)` order.
#[derive(Clone, Debug)]
pub struct ManifestCursor {
    pub ended_at: DateTime<Utc>,
    pub id: Uuid,
}

/// One process's claim on compacting a container, from
/// [`ManifestRepo::try_lock_compaction`]: a session-level Postgres advisory
/// lock held on a connection of its own, outside the pool, so compaction's
/// queries never wait for the connection the lock sits on (a pool of one
/// connection still works). Closing that connection releases the lock;
/// [`Self::release`] does it, and dropping the lease closes the socket,
/// which the server treats the same way.
pub struct CompactionLease {
    container_id: String,
    /// `None` on a database that is not Postgres (unit tests on a mock),
    /// where there is no other process to exclude.
    conn: Option<sea_orm::sqlx::PgConnection>,
}

impl CompactionLease {
    /// A lease that locks nothing, for tests that drive one merge directly.
    #[cfg(test)]
    pub(crate) fn unlocked(container_id: &str) -> Self {
        Self {
            container_id: container_id.to_string(),
            conn: None,
        }
    }

    /// Whether the lock is still held: its connection still answers, within
    /// [`COMPACTION_LOCK_QUERY_TIMEOUT`], and still holds an advisory lock.
    /// A lock whose connection was lost may already belong to another pass,
    /// so a pass checks this right before it retires anything. A lease
    /// without a connection (no Postgres) is always held.
    pub async fn still_held(&mut self) -> bool {
        use sea_orm::sqlx;
        let Some(conn) = self.conn.as_mut() else {
            return true;
        };
        let held = tokio::time::timeout(
            COMPACTION_LOCK_QUERY_TIMEOUT,
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM pg_locks \
                 WHERE locktype = 'advisory' AND pid = pg_backend_pid() AND granted)",
            )
            .fetch_one(conn),
        )
        .await;
        match held {
            Ok(Ok(held)) => held,
            Ok(Err(e)) => {
                tracing::warn!(container_id = self.container_id, error = %e, "log compaction lock connection failed");
                false
            }
            Err(_) => {
                tracing::warn!(
                    container_id = self.container_id,
                    timeout = ?COMPACTION_LOCK_QUERY_TIMEOUT,
                    "log compaction lock connection did not answer"
                );
                false
            }
        }
    }

    pub async fn release(mut self) {
        use sea_orm::sqlx::Connection;
        let Some(conn) = self.conn.take() else {
            return;
        };
        if let Err(e) = conn.close().await {
            tracing::warn!(
                container_id = self.container_id,
                error = %e,
                "could not close a log compaction lock connection; the server releases its lock when the socket goes"
            );
        }
    }
}

/// How long opening the connection for a compaction lock may take.
const COMPACTION_LOCK_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a query on the compaction lock's connection (taking the lock,
/// checking it is still held) may take. A server that accepted the
/// connection and then stopped answering would otherwise stall the whole
/// compaction run.
const COMPACTION_LOCK_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How [`ManifestRepo::retire_if_all_live`] ended.
#[derive(Debug)]
pub enum Retirement {
    /// Every row was live and is now tombstoned.
    Retired,
    /// A row was no longer live, so nothing was changed.
    Refused,
    /// The transaction did not commit, so nothing was changed.
    NotApplied(LogAggregatorError),
    /// The commit failed and whether it was applied could not be established.
    InDoubt(LogAggregatorError),
}

/// Lookups of a failed commit's outcome before calling it in doubt.
const COMMIT_RESOLVE_ATTEMPTS: u32 = 10;
/// Wait between those lookups while the commit is still in progress.
const COMMIT_RESOLVE_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

/// What [`ManifestRepo::insert_reporting`] did with a manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inserted {
    /// This call created the row.
    Created(i64),
    /// A row was already stored under the storage key; `live` is false
    /// when it has been tombstoned.
    Existing { id: Uuid, seq: i64, live: bool },
}

/// What [`ManifestRepo::withdraw_merge`] did with a merged chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeWithdrawal {
    /// The chunk is tombstoned (now, or already by a purge), or its row is
    /// gone if reconciliation made it, and its line index forget is queued.
    Withdrawn(i64),
    /// Its swap had finished: its sources were retired in its favour, so it
    /// is the live copy of their lines and was left alone.
    Finished,
    /// No row has this id.
    Missing,
}

/// A merged chunk whose sources were never retired in its favour, from
/// [`ManifestRepo::unfinished_merges`].
#[derive(Debug, Clone)]
pub struct UnfinishedMerge {
    pub manifest: Manifest,
    /// The chunks it was merged from.
    pub sources: Vec<Uuid>,
    /// Whether the line index in use has accepted its lines.
    pub indexed: bool,
    /// Whether it is pending, not live as an earlier release left it.
    pub pending: bool,
}

/// Where a merged chunk stands, from [`ManifestRepo::merge_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeState {
    /// It was tombstoned: withdrawn, purged or retired.
    pub withdrawn: bool,
    /// Its sources have not been retired in its favour.
    pub unfinished: bool,
}

/// A live chunk or a pending merge of one container, as adoption compares it
/// with an object no manifest names ([`ManifestRepo::overlapping`]).
#[derive(Debug, Clone)]
pub struct OverlappingChunk {
    pub manifest: Manifest,
    pub unfinished_merge: bool,
    /// Not live yet: a pending merge.
    pub pending: bool,
}

/// What a purge or a retention run deleted ([`ManifestRepo::purge`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Purged {
    pub chunks: u64,
    pub lines: u64,
    pub bytes: u64,
    /// The `seq`s the line index has to forget, queued already: the deleted
    /// chunks' and those of the unfinished merges that held their lines.
    pub seqs: Vec<i64>,
}

/// Longest a reindexer write of one chunk's rows may take
/// ([`crate::services::reindexer`] gives up on it sooner), and so how long its
/// write intent waits before the sweeper settles it
/// ([`ManifestRepo::record_index_intent`]).
pub const INDEX_WRITE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// The `log_chunks` manifest repository.
pub struct ManifestRepo {
    db: Arc<DatabaseConnection>,
}

// ── Parameter binding ───────────────────────────────────────────────────

/// Accumulates positional parameters so no caller value is ever interpolated
/// into SQL text. Mirrors the pattern used by the retired
/// `TimescaleLogLineStore`.
struct Binder {
    values: Vec<Value>,
}

impl Binder {
    fn new() -> Self {
        Self { values: Vec::new() }
    }

    fn bind(&mut self, value: impl Into<Value>) -> String {
        self.values.push(value.into());
        format!("${}", self.values.len())
    }

    fn into_values(self) -> Vec<Value> {
        self.values
    }
}

// ── Predicate builders (pure, unit-tested) ─────────────────────────────

/// `WHERE` fragment for the authorization allow-list. `All` adds nothing;
/// `Allowed` with both lists empty is `FALSE`; otherwise an OR of the two
/// membership checks.
fn scope_condition(scope: &LogAccessScope, binder: &mut Binder) -> Option<String> {
    match scope {
        LogAccessScope::All => None,
        LogAccessScope::Allowed {
            project_ids,
            external_service_ids,
        } => Some(
            if project_ids.is_empty() && external_service_ids.is_empty() {
                "FALSE".to_string()
            } else {
                let projects = binder.bind(project_ids.clone());
                let services = binder.bind(external_service_ids.clone());
                format!(
                    "((external_service_id IS NULL AND project_id = ANY({projects}::int[])) \
                  OR (external_service_id = ANY({services}::int[])))"
                )
            },
        ),
    }
}

/// `WHERE` fragment for an explicit resource selection *within* the scope.
/// `Some` with both lists empty is `FALSE` — the caller asked for resources
/// that resolve to nothing, which is a well-formed empty answer.
fn selection_condition(selection: &Option<LogSelection>, binder: &mut Binder) -> Option<String> {
    let selection = selection.as_ref()?;
    Some(
        if selection.project_ids.is_empty() && selection.external_service_ids.is_empty() {
            "FALSE".to_string()
        } else {
            let projects = binder.bind(selection.project_ids.clone());
            let services = binder.bind(selection.external_service_ids.clone());
            format!(
                "((external_service_id IS NULL AND project_id = ANY({projects}::int[])) \
              OR (external_service_id = ANY({services}::int[])))"
            )
        },
    )
}

/// `WHERE` fragment narrowing to application (deployment) or managed-service
/// chunks. `Collected` (everything the caller can see) adds nothing.
fn source_condition(source: LogSourceKind) -> Option<&'static str> {
    match source {
        LogSourceKind::Application => Some("external_service_id IS NULL"),
        LogSourceKind::Service => Some("external_service_id IS NOT NULL"),
        LogSourceKind::Collected => None,
    }
}

/// `level_mask & wanted <> 0` — a chunk is a candidate if it may contain any
/// wanted level. `level_mask_for(&[])` is "all levels", so an unfiltered
/// query never excludes a chunk on this predicate alone.
fn level_condition(levels: &[crate::types::LogLevel], binder: &mut Binder) -> String {
    let wanted = level_mask_for(levels) as i16;
    let v = binder.bind(wanted);
    format!("(level_mask & {v}) <> 0")
}

/// Shared `WHERE` conditions for a [`LogQuery`]: liveness, time overlap,
/// authorization, source kind, selection and label filters. Level is
/// included only when `with_level` is set — `facets`/`sources` answer across
/// all levels, `candidates` does not.
fn build_conditions(query: &LogQuery, binder: &mut Binder, with_level: bool) -> Vec<String> {
    let mut conditions = vec!["deleted_at IS NULL".to_string()];

    let start = binder.bind(query.start_time);
    let end = binder.bind(query.end_time);
    conditions.push(format!("started_at <= {end} AND ended_at >= {start}"));

    if let Some(scope) = scope_condition(&query.scope, binder) {
        conditions.push(scope);
    }
    if let Some(source) = source_condition(query.source) {
        conditions.push(source.to_string());
    }
    if let Some(selection) = selection_condition(&query.selection, binder) {
        conditions.push(selection);
    }
    if !query.envs.is_empty() {
        let v = binder.bind(query.envs.clone());
        conditions.push(format!("env = ANY({v}::text[])"));
    }
    if !query.services.is_empty() {
        let v = binder.bind(query.services.clone());
        conditions.push(format!("service = ANY({v}::text[])"));
    }
    if !query.container_ids.is_empty() {
        let v = binder.bind(query.container_ids.clone());
        conditions.push(format!("container_id = ANY({v}::text[])"));
    }
    if !query.node_ids.is_empty() {
        let v = binder.bind(query.node_ids.clone());
        conditions.push(format!("node_id = ANY({v}::int[])"));
    }
    if let Some(deploy_id) = query.deploy_id {
        let v = binder.bind(deploy_id);
        conditions.push(format!("deploy_id = {v}"));
    }
    if let Some(seqs) = &query.chunk_seqs {
        let v = binder.bind(seqs.clone());
        conditions.push(format!("seq = ANY({v}::bigint[])"));
    }
    if with_level {
        conditions.push(level_condition(&query.levels, binder));
    }

    conditions
}

/// Keyset boundary: strictly after `after` in `(ended_at DESC, id DESC)`
/// order, i.e. `(ended_at, id) < (after.ended_at, after.id)`.
fn cursor_condition(after: &ManifestCursor, binder: &mut Binder) -> String {
    let ended_at = binder.bind(after.ended_at);
    let id = binder.bind(after.id);
    format!("(ended_at, id) < ({ended_at}, {id})")
}

// ── Row decoding ────────────────────────────────────────────────────────

fn row_to_manifest(row: &QueryResult) -> Result<Manifest, LogAggregatorError> {
    let project_id: i32 = row.try_get("", "project_id")?;
    let external_service_id: Option<i32> = row.try_get("", "external_service_id")?;
    let started_at: DateTime<Utc> = row.try_get("", "started_at")?;
    let ended_at: DateTime<Utc> = row.try_get("", "ended_at")?;
    let line_count: i32 = row.try_get("", "line_count")?;
    let level_mask: i16 = row.try_get("", "level_mask")?;
    let footer_offset: Option<i64> = row.try_get("", "footer_offset")?;
    let footer_len: Option<i32> = row.try_get("", "footer_len")?;
    let bloom_len: i32 = row.try_get("", "bloom_len")?;
    let format_version: i16 = row.try_get("", "format_version")?;
    let level_counts: Vec<i32> = row.try_get("", "level_counts").unwrap_or_default();
    let mut counts = [0u32; crate::chunk::LEVEL_COUNT];
    for (i, c) in level_counts
        .iter()
        .take(crate::chunk::LEVEL_COUNT)
        .enumerate()
    {
        counts[i] = (*c).max(0) as u32;
    }
    let compressed_size_bytes: i32 = row.try_get("", "compressed_size_bytes")?;

    Ok(Manifest {
        id: row.try_get("", "id")?,
        seq: row.try_get("", "seq")?,
        labels: ChunkLabels {
            project_id,
            external_service_id,
            env: row.try_get("", "env")?,
            service: row.try_get("", "service")?,
            container_id: row.try_get("", "container_id")?,
            deploy_id: row.try_get("", "deploy_id")?,
            node_id: row.try_get("", "node_id")?,
            node_name: row.try_get("", "node_name")?,
            started_at,
            ended_at,
            line_count: line_count.max(0) as u32,
            level_mask: level_mask.max(0) as u16,
            level_counts: counts,
        },
        storage_key: row.try_get("", "storage_key")?,
        format_version: format_version.max(0) as u16,
        level_mask: level_mask.max(0) as u16,
        footer_offset: footer_offset.map(|v| v.max(0) as u64),
        footer_len: footer_len.map(|v| v.max(0) as u32),
        bloom_len: bloom_len.max(0) as u32,
        line_count: line_count.max(0) as u32,
        compressed_size_bytes: compressed_size_bytes.max(0) as u32,
    })
}

/// Newest sealed event time for one container, across chunk rows (live or
/// tombstoned) and the durable collector position. `$1` = container_id.
pub(crate) const LATEST_SEALED_SQL: &str = "SELECT GREATEST( \
        (SELECT MAX(ended_at) FROM log_chunks WHERE container_id = $1), \
        (SELECT last_ts FROM log_collector_positions WHERE container_id = $1) \
     ) AS latest";

// ── The repository ─────────────────────────────────────────────────────

impl ManifestRepo {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    async fn query_all(
        &self,
        sql: String,
        values: Vec<Value>,
    ) -> Result<Vec<QueryResult>, LogAggregatorError> {
        Self::query_all_on(self.db.as_ref(), sql, values).await
    }

    async fn query_all_on(
        conn: &impl ConnectionTrait,
        sql: String,
        values: Vec<Value>,
    ) -> Result<Vec<QueryResult>, LogAggregatorError> {
        conn.query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            values,
        ))
        .await
        .map_err(LogAggregatorError::Database)
    }

    async fn query_manifests(
        &self,
        sql: String,
        values: Vec<Value>,
    ) -> Result<Vec<Manifest>, LogAggregatorError> {
        self.query_all(sql, values)
            .await?
            .iter()
            .map(row_to_manifest)
            .collect()
    }

    /// Planner step 1 (ADR-046 §3): live manifests overlapping the query's
    /// window, matching scope/selection/label/level filters, strictly after
    /// `after` when given, newest first.
    pub async fn candidates(
        &self,
        query: &LogQuery,
        after: Option<&ManifestCursor>,
        limit: u32,
    ) -> Result<Vec<Manifest>, LogAggregatorError> {
        let mut binder = Binder::new();
        let mut conditions = build_conditions(query, &mut binder, true);
        if let Some(after) = after {
            conditions.push(cursor_condition(after, &mut binder));
        }
        let limit_param = binder.bind(i64::from(limit));

        let sql = format!(
            "SELECT {MANIFEST_COLUMNS} FROM log_chunks WHERE {} \
             ORDER BY ended_at DESC, id DESC LIMIT {limit_param}",
            conditions.join(" AND ")
        );
        self.query_manifests(sql, binder.into_values()).await
    }

    /// Chunks of one container bracketing `at`, for reading raw context
    /// across a chunk edge: up to `n` ending at or before `at` (newest
    /// first) and up to `n` starting at or after `at` (oldest first).
    pub async fn around(
        &self,
        scope: &LogAccessScope,
        container_id: &str,
        at: DateTime<Utc>,
        n: u32,
    ) -> Result<(Vec<Manifest>, Vec<Manifest>), LogAggregatorError> {
        let mut before_binder = Binder::new();
        let mut before_conditions = vec!["deleted_at IS NULL".to_string()];
        if let Some(scope) = scope_condition(scope, &mut before_binder) {
            before_conditions.push(scope);
        }
        let container_param = before_binder.bind(container_id.to_string());
        before_conditions.push(format!("container_id = {container_param}"));
        let at_param = before_binder.bind(at);
        before_conditions.push(format!("ended_at <= {at_param}"));
        let limit_param = before_binder.bind(i64::from(n));
        let before_sql = format!(
            "SELECT {MANIFEST_COLUMNS} FROM log_chunks WHERE {} \
             ORDER BY ended_at DESC LIMIT {limit_param}",
            before_conditions.join(" AND ")
        );
        let before = self
            .query_manifests(before_sql, before_binder.into_values())
            .await?;

        let mut after_binder = Binder::new();
        let mut after_conditions = vec!["deleted_at IS NULL".to_string()];
        if let Some(scope) = scope_condition(scope, &mut after_binder) {
            after_conditions.push(scope);
        }
        let container_param = after_binder.bind(container_id.to_string());
        after_conditions.push(format!("container_id = {container_param}"));
        let at_param = after_binder.bind(at);
        after_conditions.push(format!("started_at >= {at_param}"));
        let limit_param = after_binder.bind(i64::from(n));
        let after_sql = format!(
            "SELECT {MANIFEST_COLUMNS} FROM log_chunks WHERE {} \
             ORDER BY started_at ASC LIMIT {limit_param}",
            after_conditions.join(" AND ")
        );
        let after = self
            .query_manifests(after_sql, after_binder.into_values())
            .await?;

        Ok((before, after))
    }

    /// The live chunk of `container_id` whose time span covers `at`, within
    /// scope — how a line is found again once the chunk its `line_id`
    /// named has been compacted away (the newest such chunk wins when
    /// spans overlap at a seal boundary).
    pub async fn containing(
        &self,
        scope: &LogAccessScope,
        container_id: &str,
        at: DateTime<Utc>,
    ) -> Result<Option<Manifest>, LogAggregatorError> {
        let mut binder = Binder::new();
        let mut conditions = vec!["deleted_at IS NULL".to_string()];
        if let Some(scope) = scope_condition(scope, &mut binder) {
            conditions.push(scope);
        }
        let container_param = binder.bind(container_id.to_string());
        conditions.push(format!("container_id = {container_param}"));
        let at_param = binder.bind(at);
        conditions.push(format!(
            "started_at <= {at_param} AND ended_at >= {at_param}"
        ));
        let sql = format!(
            "SELECT {MANIFEST_COLUMNS} FROM log_chunks WHERE {} \
             ORDER BY seq DESC LIMIT 1",
            conditions.join(" AND ")
        );
        Ok(self
            .query_manifests(sql, binder.into_values())
            .await?
            .into_iter()
            .next())
    }

    /// A single live manifest by its stable sequence number, within scope.
    pub async fn by_seq(
        &self,
        scope: &LogAccessScope,
        seq: i64,
    ) -> Result<Option<Manifest>, LogAggregatorError> {
        let mut binder = Binder::new();
        let mut conditions = vec!["deleted_at IS NULL".to_string()];
        if let Some(scope) = scope_condition(scope, &mut binder) {
            conditions.push(scope);
        }
        let seq_param = binder.bind(seq);
        conditions.push(format!("seq = {seq_param}"));

        let sql = format!(
            "SELECT {MANIFEST_COLUMNS} FROM log_chunks WHERE {} LIMIT 1",
            conditions.join(" AND ")
        );
        Ok(self
            .query_manifests(sql, binder.into_values())
            .await?
            .into_iter()
            .next())
    }

    /// Distinct values + `SUM(line_count)` per requested field, within the
    /// query's scope and window (level filter excluded — facets answer
    /// across all levels so the picker can offer values the current filter
    /// hides). [`FacetField::Level`] and [`FacetField::Stream`] are answered
    /// from `level_mask` rather than `GROUP BY`, since neither is a column:
    /// the level counts are an over-estimate (a chunk's `line_count` is
    /// attributed to every level bit it carries, not just the lines at that
    /// level), and the stream split returns the same total line count under
    /// both `stdout` and `stderr` — manifests do not record per-stream
    /// counts. Both are documented estimates, not exact counts.
    pub async fn facets(
        &self,
        query: &LogQuery,
        fields: &[FacetField],
    ) -> Result<FacetResult, LogAggregatorError> {
        let mut result = FacetResult::default();

        for field in fields {
            match field {
                FacetField::Level => {
                    let mut values = Vec::new();
                    for level in [
                        crate::types::LogLevel::Trace,
                        crate::types::LogLevel::Debug,
                        crate::types::LogLevel::Info,
                        crate::types::LogLevel::Warn,
                        crate::types::LogLevel::Error,
                    ] {
                        let bit = crate::chunk::level_bit(level) as i16;
                        // v2 rows carry exact per-level counts
                        // (`level_counts[idx]`, 1-based in SQL); v1 rows
                        // have an empty array and fall back to the mask
                        // estimate (whole chunk attributed to each bit).
                        let idx = i32::from(crate::chunk::level_to_u8(level)) + 1;
                        let mut binder = Binder::new();
                        let mut conditions = build_conditions(query, &mut binder, false);
                        let bit_param = binder.bind(bit);
                        let idx_param = binder.bind(idx);
                        conditions.push(format!("(level_mask & {bit_param}) <> 0"));
                        let sql = format!(
                            "SELECT COALESCE(SUM(CASE WHEN cardinality(level_counts) >= {idx_param} \
                                    THEN level_counts[{idx_param}] ELSE line_count END), 0)::bigint AS count \
                             FROM log_chunks WHERE {}",
                            conditions.join(" AND ")
                        );
                        let rows = self.query_all(sql, binder.into_values()).await?;
                        let count: i64 = rows
                            .first()
                            .map(|r| r.try_get::<i64>("", "count"))
                            .transpose()?
                            .unwrap_or(0);
                        if count > 0 {
                            values.push(FacetValue {
                                value: level.to_string(),
                                count,
                            });
                        }
                    }
                    values.sort_by_key(|v| std::cmp::Reverse(v.count));
                    result.fields.insert(field.as_str().to_string(), values);
                }
                FacetField::Stream => {
                    let mut binder = Binder::new();
                    let conditions = build_conditions(query, &mut binder, false);
                    let sql = format!(
                        "SELECT COALESCE(SUM(line_count), 0)::bigint AS count \
                         FROM log_chunks WHERE {}",
                        conditions.join(" AND ")
                    );
                    let rows = self.query_all(sql, binder.into_values()).await?;
                    let count: i64 = rows
                        .first()
                        .map(|r| r.try_get::<i64>("", "count"))
                        .transpose()?
                        .unwrap_or(0);
                    result.fields.insert(
                        field.as_str().to_string(),
                        vec![
                            FacetValue {
                                value: "stdout".to_string(),
                                count,
                            },
                            FacetValue {
                                value: "stderr".to_string(),
                                count,
                            },
                        ],
                    );
                }
                other => {
                    let mut binder = Binder::new();
                    let mut conditions = build_conditions(query, &mut binder, false);
                    let column = other.column();
                    conditions.push(format!("{column} IS NOT NULL"));
                    let limit = binder.bind(i64::from(MAX_FACET_VALUES) + 1);
                    let sql = format!(
                        "SELECT {column}::text AS value, COALESCE(SUM(line_count), 0)::bigint AS count \
                         FROM log_chunks WHERE {} GROUP BY {column} \
                         ORDER BY count DESC, value ASC LIMIT {limit}",
                        conditions.join(" AND ")
                    );
                    let rows = self.query_all(sql, binder.into_values()).await?;
                    let mut values: Vec<FacetValue> = rows
                        .iter()
                        .map(|row| {
                            Ok(FacetValue {
                                value: row.try_get::<String>("", "value")?,
                                count: row.try_get::<i64>("", "count")?,
                            })
                        })
                        .collect::<Result<_, LogAggregatorError>>()?;
                    if values.len() > MAX_FACET_VALUES as usize {
                        values.truncate(MAX_FACET_VALUES as usize);
                        result.partial = true;
                    }
                    result.fields.insert(other.as_str().to_string(), values);
                }
            }
        }

        Ok(result)
    }

    /// Distinct `(container_id, service, node_id, node_name)` in the query's
    /// scope and window, independent of level. Powers the source picker's
    /// filter dropdowns.
    pub async fn sources(&self, query: &LogQuery) -> Result<Vec<LogSource>, LogAggregatorError> {
        let mut binder = Binder::new();
        let conditions = build_conditions(query, &mut binder, false);
        let limit = binder.bind(i64::from(MAX_FACET_VALUES));

        let sql = format!(
            "SELECT DISTINCT ON (container_id) container_id, service, node_id, node_name \
             FROM log_chunks WHERE {} ORDER BY container_id, ended_at DESC LIMIT {limit}",
            conditions.join(" AND ")
        );
        let rows = self.query_all(sql, binder.into_values()).await?;
        rows.iter()
            .map(|row| {
                Ok(LogSource {
                    container_id: row.try_get("", "container_id")?,
                    service: row.try_get("", "service")?,
                    node_id: row.try_get("", "node_id")?,
                    node_name: row.try_get("", "node_name")?,
                })
            })
            .collect()
    }

    /// Record that every line of `container_id` up to `ended_at` is sealed.
    /// `log_collector_positions` outlives the chunk rows themselves (GC never
    /// touches it), so a restart after retention or a purge removed a
    /// container's every chunk still resumes after the last sealed line
    /// instead of replaying — and resurrecting — the purged history.
    async fn advance_position(
        conn: &impl ConnectionTrait,
        container_id: &str,
        ended_at: DateTime<Utc>,
    ) -> Result<(), LogAggregatorError> {
        Self::query_all_on(
            conn,
            "INSERT INTO log_collector_positions (container_id, last_ts, updated_at) \
             VALUES ($1, $2, now()) \
             ON CONFLICT (container_id) DO UPDATE \
             SET last_ts = GREATEST(log_collector_positions.last_ts, EXCLUDED.last_ts), \
                 updated_at = now()"
                .to_string(),
            vec![container_id.into(), ended_at.into()],
        )
        .await?;
        Ok(())
    }

    /// Event time of the newest line ever sealed for a container, if any:
    /// the newest stored chunk (tombstoned rows included) or, once GC has
    /// removed even those, the collector position recorded at seal time.
    /// Resume must never replay history a retention sweep or purge already
    /// accounted for.
    pub async fn latest_ended_at(
        &self,
        container_id: &str,
    ) -> Result<Option<DateTime<Utc>>, LogAggregatorError> {
        let rows = self
            .query_all(LATEST_SEALED_SQL.to_string(), vec![container_id.into()])
            .await?;
        match rows.first() {
            Some(row) => Ok(row.try_get::<Option<DateTime<Utc>>>("", "latest")?),
            None => Ok(None),
        }
    }

    /// Insert a v2 manifest row. Storage-key uniqueness applies only to v2
    /// chunks because legacy v1 metadata may contain multiple rows referring
    /// to the same object. A crash-and-replay of a v2 key is absorbed and
    /// returns the existing v2 row's `seq` (ADR-046 §8a.2).
    pub async fn insert(&self, meta: &ChunkMeta) -> Result<i64, LogAggregatorError> {
        Ok(match self.insert_reporting(meta).await? {
            Inserted::Created(seq) | Inserted::Existing { seq, .. } => seq,
        })
    }

    /// [`Self::insert`], saying whether this call created the row or found
    /// one already under the storage key, and whether that one is live.
    pub async fn insert_reporting(&self, meta: &ChunkMeta) -> Result<Inserted, LogAggregatorError> {
        Self::insert_row(self.db.as_ref(), meta, None).await
    }

    /// [`Self::insert_reporting`] for a merged chunk, recording the chunks
    /// it replaces (`merged_from`) in the same row. The row is pending, not
    /// live ([`MERGE_PENDING`]), until [`Self::retire_if_all_live`] retires
    /// them in its favour; if that never happens, a later pass finishes or
    /// withdraws it ([`Self::unfinished_merges`]).
    pub async fn insert_merged(
        &self,
        meta: &ChunkMeta,
        sources: &[Uuid],
    ) -> Result<Inserted, LogAggregatorError> {
        Self::insert_row(self.db.as_ref(), meta, Some(sources)).await
    }

    /// Insert a row for an object of the log store that no row names, unless
    /// it holds lines a purge or retention deleted: `oldest_end` is when the
    /// earliest chunk whose lines it holds ended. With `sources`, the live
    /// chunks it takes the place of, the row is pending, as
    /// [`Self::insert_merged`] inserts it. Returns `None` when it holds
    /// deleted lines.
    ///
    /// The cutoff is read and the row inserted in one transaction, under the
    /// lock a purge takes ([`Self::purge`]): either the purge sees the row and
    /// deletes it with the rest, or this sees the purge's cutoff.
    pub async fn insert_adopted(
        &self,
        meta: &ChunkMeta,
        sources: &[Uuid],
        oldest_end: DateTime<Utc>,
    ) -> Result<Option<Inserted>, LogAggregatorError> {
        let txn = self.db.begin().await?;
        Self::lock_purges(&txn, meta.project_id, "pg_advisory_xact_lock_shared").await?;
        let cutoff = temps_entities::log_purge_cutoffs::Entity::find_by_id(meta.project_id)
            .one(&txn)
            .await?;
        if cutoff.is_some_and(|cutoff| oldest_end < cutoff.purged_before) {
            txn.rollback().await?;
            return Ok(None);
        }
        let sources = (!sources.is_empty()).then_some(sources);
        let inserted = Self::insert_row(&txn, meta, sources).await?;
        txn.commit().await?;
        Ok(Some(inserted))
    }

    /// Take the lock that keeps purges of `project_id` and adoptions of its
    /// objects apart, with the advisory lock function `lock`, until `txn` ends.
    async fn lock_purges(
        txn: &impl ConnectionTrait,
        project_id: i32,
        lock: &str,
    ) -> Result<(), LogAggregatorError> {
        Self::query_all_on(
            txn,
            format!("SELECT {lock}(hashtextextended('log-purge:' || $1::int, 0))"),
            vec![project_id.into()],
        )
        .await?;
        Ok(())
    }

    async fn insert_row(
        conn: &impl ConnectionTrait,
        meta: &ChunkMeta,
        merged_from: Option<&[Uuid]>,
    ) -> Result<Inserted, LogAggregatorError> {
        let deleted_at = if merged_from.is_some() {
            MERGE_PENDING
        } else {
            "NULL"
        };
        let sql = format!(
            "INSERT INTO log_chunks \
                    (id, project_id, external_service_id, env, service, container_id, \
                     deploy_id, node_id, node_name, started_at, ended_at, storage_key, \
                     line_count, compressed_size_bytes, has_errors, line_offsets, \
                     format_version, level_mask, footer_offset, footer_len, bloom_len, \
                     level_counts, merged_from, deleted_at) \
                    VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,{deleted_at}) \
                    ON CONFLICT (storage_key) WHERE format_version >= 2 DO NOTHING \
                    RETURNING seq"
        );
        let values: Vec<Value> = vec![
            meta.id.into(),
            meta.project_id.into(),
            meta.external_service_id.into(),
            meta.env.clone().into(),
            meta.service.clone().into(),
            meta.container_id.clone().into(),
            meta.deploy_id.into(),
            meta.node_id.into(),
            meta.node_name.clone().into(),
            meta.started_at.into(),
            meta.ended_at.into(),
            meta.storage_key.clone().into(),
            meta.line_count.into(),
            meta.compressed_size_bytes.into(),
            meta.has_errors.into(),
            meta.line_offsets.clone().into(),
            (meta.format_version as i16).into(),
            (meta.level_mask as i16).into(),
            meta.footer_offset.map(|v| v as i64).into(),
            meta.footer_len.map(|v| v as i32).into(),
            (meta.bloom_len as i32).into(),
            meta.level_counts
                .iter()
                .map(|c| *c as i32)
                .collect::<Vec<i32>>()
                .into(),
            merged_from.map(<[Uuid]>::to_vec).into(),
        ];

        let rows = Self::query_all_on(conn, sql, values).await?;
        Self::advance_position(conn, &meta.container_id, meta.ended_at).await?;
        if let Some(row) = rows.first() {
            return Ok(Inserted::Created(row.try_get::<i64>("", "seq")?));
        }

        // Conflict: another writer already inserted this v2 storage_key.
        Self::stored_under_on(conn, &meta.storage_key)
            .await?
            .ok_or_else(|| LogAggregatorError::ManifestConflictUnresolved {
                storage_key: meta.storage_key.clone(),
            })
    }

    /// The v2 row stored under `storage_key`, as [`Inserted::Existing`]
    /// (live or tombstoned), or `None` when there is none. Legacy v1 rows
    /// that happen to refer to the same object are not considered.
    pub async fn stored_under(
        &self,
        storage_key: &str,
    ) -> Result<Option<Inserted>, LogAggregatorError> {
        Self::stored_under_on(self.db.as_ref(), storage_key).await
    }

    async fn stored_under_on(
        conn: &impl ConnectionTrait,
        storage_key: &str,
    ) -> Result<Option<Inserted>, LogAggregatorError> {
        let rows = Self::query_all_on(
            conn,
            "SELECT id, seq, deleted_at IS NULL AS live FROM log_chunks \
             WHERE storage_key = $1 AND format_version >= 2"
                .to_string(),
            vec![storage_key.into()],
        )
        .await?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        Ok(Some(Inserted::Existing {
            id: row.try_get::<Uuid>("", "id")?,
            seq: row.try_get::<i64>("", "seq")?,
            live: row.try_get::<bool>("", "live")?,
        }))
    }

    /// Claim `container_id` for compaction, or `None` when another process
    /// holds it. Passes over the same sources should not overlap: they would
    /// do the same work twice, and the slower one withdraws its merged
    /// chunk. Overlap is still safe (a server of an older release takes no
    /// lock), since each pass withdraws only the merged chunk it created.
    pub async fn try_lock_compaction(
        &self,
        container_id: &str,
    ) -> Result<Option<CompactionLease>, LogAggregatorError> {
        use sea_orm::sqlx::{self, Connection};
        let lock_error = |e: sqlx::Error| {
            LogAggregatorError::Database(sea_orm::DbErr::Conn(sea_orm::RuntimeErr::SqlxError(e)))
        };
        if !matches!(
            self.db.as_ref(),
            DatabaseConnection::SqlxPostgresPoolConnection(_)
        ) {
            return Ok(Some(CompactionLease {
                container_id: container_id.to_string(),
                conn: None,
            }));
        }
        let options = self.db.get_postgres_connection_pool().connect_options();
        let mut conn = tokio::time::timeout(
            COMPACTION_LOCK_CONNECT_TIMEOUT,
            sqlx::PgConnection::connect_with(&options),
        )
        .await
        .map_err(|_| {
            LogAggregatorError::Database(sea_orm::DbErr::Conn(sea_orm::RuntimeErr::Internal(
                format!(
                    "timed out after {COMPACTION_LOCK_CONNECT_TIMEOUT:?} opening a connection \
                     to lock log chunk compaction of container {container_id}"
                ),
            )))
        })?
        .map_err(lock_error)?;
        let locked: bool = tokio::time::timeout(
            COMPACTION_LOCK_QUERY_TIMEOUT,
            sqlx::query_scalar(
                "SELECT pg_try_advisory_lock(hashtextextended('log-chunk-compaction:' || $1, 0))",
            )
            .bind(container_id)
            .fetch_one(&mut conn),
        )
        .await
        .map_err(|_| LogAggregatorError::OperationTimedOut {
            operation: "take the log chunk compaction lock",
            target: format!("container {container_id} (after {COMPACTION_LOCK_QUERY_TIMEOUT:?})"),
        })?
        .map_err(lock_error)?;
        if !locked {
            conn.close().await.map_err(lock_error)?;
            return Ok(None);
        }
        Ok(Some(CompactionLease {
            container_id: container_id.to_string(),
            conn: Some(conn),
        }))
    }

    /// Tombstone every row in `ids` in one transaction, but only if all of
    /// them are still live. Compaction retires its sources this way, so a
    /// source that a purge or retention tombstoned while the merge was
    /// running is never stood in for by a replacement that still holds its
    /// lines. The retired rows are queued for the line index forget
    /// (`log_line_forget_backlog`) in the same transaction.
    ///
    /// With `merged`, the same transaction finishes that merged chunk's
    /// swap: it makes the chunk live and clears its `merged_from`, and
    /// refuses unless its swap is still unfinished, so its sources are never
    /// retired in favour of a chunk another pass withdrew, and never twice.
    /// Readers see either the sources or the merged chunk, never both.
    ///
    /// The answer is always definite about what happened except when the
    /// commit itself fails: the database can apply a commit and lose the
    /// reply. That outcome is then looked up by transaction id, waiting a
    /// short while for a commit still in progress, and reported as
    /// [`Retirement::InDoubt`] only if it cannot be established.
    pub async fn retire_if_all_live(&self, merged: Option<Uuid>, ids: &[Uuid]) -> Retirement {
        if ids.is_empty() {
            return Retirement::Retired;
        }
        let wanted = ids.iter().collect::<std::collections::HashSet<_>>().len() as u64;
        let txn = match self.db.begin().await {
            Ok(txn) => txn,
            Err(e) => return Retirement::NotApplied(LogAggregatorError::Database(e)),
        };
        let xid = match txn
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT txid_current() AS xid",
            ))
            .await
        {
            Ok(Some(row)) => match row.try_get::<i64>("", "xid") {
                Ok(xid) => xid,
                Err(e) => return Retirement::NotApplied(LogAggregatorError::Database(e)),
            },
            Ok(None) => {
                return Retirement::NotApplied(LogAggregatorError::Database(
                    sea_orm::DbErr::RecordNotFound(format!(
                        "txid_current() returned no row while retiring {wanted} log chunk(s)"
                    )),
                ))
            }
            Err(e) => return Retirement::NotApplied(LogAggregatorError::Database(e)),
        };
        if let Some(merged) = merged {
            // Locks the merged chunk's row first: a concurrent withdrawal of
            // it ([`Self::withdraw_merge`]) waits, then finds the swap done.
            let finished = match txn
                .execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    format!(
                        "UPDATE log_chunks SET merged_from = NULL, deleted_at = NULL \
                         WHERE id = $1 AND {}",
                        unfinished_merge("")
                    ),
                    [Value::from(merged)],
                ))
                .await
            {
                Ok(result) => result.rows_affected(),
                Err(e) => return Retirement::NotApplied(LogAggregatorError::Database(e)),
            };
            if finished != 1 {
                if let Err(e) = txn.rollback().await {
                    tracing::warn!(xid, error = %e, "rollback of a refused log chunk retirement failed; it was never committed");
                }
                return Retirement::Refused;
            }
        }
        // A source that is itself an unfinished merge is refused: its own
        // sources are still live, so the replacement holds their lines twice.
        let retired = match txn
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE log_chunks SET deleted_at = now() \
                 WHERE id = ANY($1::uuid[]) AND deleted_at IS NULL AND merged_from IS NULL",
                [Value::from(ids.to_vec())],
            ))
            .await
        {
            Ok(result) => result.rows_affected(),
            // Dropping the transaction rolls it back; it never reached COMMIT.
            Err(e) => return Retirement::NotApplied(LogAggregatorError::Database(e)),
        };
        if retired != wanted {
            // COMMIT is never sent, so nothing can have been applied even if
            // the rollback itself fails (the server aborts the transaction
            // when the connection goes).
            if let Err(e) = txn.rollback().await {
                tracing::warn!(xid, error = %e, "rollback of a refused log chunk retirement failed; it was never committed");
            }
            return Retirement::Refused;
        }
        // Queue the retired rows for the line index forget in the same
        // transaction, so the queue entries commit exactly when the
        // tombstones do. A COMMIT whose reply is lost then still leaves
        // `ForgetSweeper` the sources to forget, and one that did not apply
        // queues nothing that would forget live chunks.
        if let Err(e) = txn
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO log_line_forget_backlog (chunk_seq) \
                 SELECT seq FROM log_chunks WHERE id = ANY($1::uuid[]) \
                 ON CONFLICT (chunk_seq) DO NOTHING",
                [Value::from(ids.to_vec())],
            ))
            .await
        {
            return Retirement::NotApplied(LogAggregatorError::Database(e));
        }
        match txn.commit().await {
            Ok(()) => Retirement::Retired,
            Err(e) => {
                self.resolve_commit(xid, LogAggregatorError::Database(e))
                    .await
            }
        }
    }

    /// What became of transaction `xid` after its COMMIT returned `error`.
    pub(crate) async fn resolve_commit(&self, xid: i64, error: LogAggregatorError) -> Retirement {
        for attempt in 0..COMMIT_RESOLVE_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(COMMIT_RESOLVE_WAIT).await;
            }
            match self.transaction_status(xid).await {
                Ok(Some(status)) if status == "committed" => {
                    tracing::warn!(xid, error = %error, "log chunk retirement reported an error but committed");
                    return Retirement::Retired;
                }
                Ok(Some(status)) if status == "aborted" => return Retirement::NotApplied(error),
                // "in progress": the commit is still being resolved.
                Ok(Some(_)) => {}
                // Too old to look up, or the lookup failed: try again.
                Ok(None) | Err(_) => {}
            }
        }
        Retirement::InDoubt(error)
    }

    /// `txid_status` of a transaction: `committed`, `aborted` or
    /// `in progress`, or `None` when it is too old to tell.
    pub(crate) async fn transaction_status(
        &self,
        xid: i64,
    ) -> Result<Option<String>, LogAggregatorError> {
        let rows = self
            .query_all(
                "SELECT txid_status($1) AS status".to_string(),
                vec![xid.into()],
            )
            .await?;
        Ok(rows
            .first()
            .map(|row| row.try_get::<Option<String>>("", "status"))
            .transpose()?
            .flatten())
    }

    /// Tombstone: set `deleted_at = now()` for `ids`, returning how many rows
    /// were newly tombstoned.
    pub async fn mark_deleted(&self, ids: &[Uuid]) -> Result<u64, LogAggregatorError> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE log_chunks SET deleted_at = now() \
                 WHERE id = ANY($1::uuid[]) AND deleted_at IS NULL",
                [Value::from(ids.to_vec())],
            ))
            .await
            .map(|r| r.rows_affected())
            .map_err(LogAggregatorError::Database)
    }

    /// Withdraw the chunk `id`: tombstone it if it is still live and queue
    /// its line index forget (`log_line_forget_backlog`), in one
    /// transaction. The queue entry commits exactly when the tombstone
    /// does, so no stop between the two (a crash, a lost connection) can
    /// leave a chunk hidden from readers while its index rows stay counted
    /// with nothing queued to remove them. An already tombstoned chunk is
    /// queued too: whoever tombstoned it may have forgotten its rows before
    /// they were written. Returns the chunk's `seq`, or `None` when no row
    /// has this id.
    pub async fn withdraw(&self, id: Uuid) -> Result<Option<i64>, LogAggregatorError> {
        let txn = self.db.begin().await?;
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE log_chunks SET deleted_at = now() WHERE id = $1 AND deleted_at IS NULL",
            [Value::from(id)],
        ))
        .await?;
        let queued = txn
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO log_line_forget_backlog (chunk_seq) \
                 SELECT seq FROM log_chunks WHERE id = $1 \
                 ON CONFLICT (chunk_seq) DO UPDATE SET requested_at = GREATEST(log_line_forget_backlog.requested_at, EXCLUDED.requested_at) \
                 RETURNING chunk_seq",
                [Value::from(id)],
            ))
            .await?;
        let seq = queued
            .map(|row| row.try_get::<i64>("", "chunk_seq"))
            .transpose()?;
        txn.commit().await?;
        Ok(seq)
    }

    /// Withdraw the merged chunk `id` as [`Self::withdraw`] does, but only
    /// while its swap is unfinished: a merged chunk whose sources were
    /// retired in its favour (by this pass, or by another that finished the
    /// swap) is the only live copy of their lines and is left alone. The
    /// check and the tombstone happen under the row's lock, so a pass
    /// finishing the swap at the same moment either goes first, and the
    /// chunk is kept, or finds it withdrawn and retires nothing.
    ///
    /// The row of a merge reconciliation adopted is removed instead, and its
    /// object stays for a later run to judge again: it may hold lines of
    /// chunks the restored database does not know, which nothing else has.
    pub async fn withdraw_merge(&self, id: Uuid) -> Result<MergeWithdrawal, LogAggregatorError> {
        let txn = self.db.begin().await?;
        let unadopted = Self::query_all_on(
            &txn,
            format!(
                "WITH gone AS ( \
                     DELETE FROM log_chunks WHERE id = $1 AND {} AND {ADOPTED_MERGE} \
                     RETURNING seq) \
                 {QUEUE_FORGETS_OF_GONE}",
                unfinished_merge("")
            ),
            vec![id.into()],
        )
        .await?;
        if let Some(row) = unadopted.first() {
            let seq = row.try_get::<i64>("", "chunk_seq")?;
            txn.commit().await?;
            return Ok(MergeWithdrawal::Withdrawn(seq));
        }
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "UPDATE log_chunks SET deleted_at = now() WHERE id = $1 AND {}",
                unfinished_merge("")
            ),
            [Value::from(id)],
        ))
        .await?;
        let Some(row) = txn
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT deleted_at IS NULL AS live FROM log_chunks WHERE id = $1",
                [Value::from(id)],
            ))
            .await?
        else {
            txn.rollback().await?;
            return Ok(MergeWithdrawal::Missing);
        };
        if row.try_get::<bool>("", "live")? {
            txn.rollback().await?;
            return Ok(MergeWithdrawal::Finished);
        }
        let queued = txn
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO log_line_forget_backlog (chunk_seq) \
                 SELECT seq FROM log_chunks WHERE id = $1 \
                 ON CONFLICT (chunk_seq) DO UPDATE SET requested_at = GREATEST(log_line_forget_backlog.requested_at, EXCLUDED.requested_at) \
                 RETURNING chunk_seq",
                [Value::from(id)],
            ))
            .await?;
        let Some(seq) = queued
            .map(|row| row.try_get::<i64>("", "chunk_seq"))
            .transpose()?
        else {
            txn.rollback().await?;
            return Ok(MergeWithdrawal::Missing);
        };
        txn.commit().await?;
        Ok(MergeWithdrawal::Withdrawn(seq))
    }

    /// Where the merged chunk `id` stands, or `None` when no row has it.
    pub async fn merge_state(&self, id: Uuid) -> Result<Option<MergeState>, LogAggregatorError> {
        let rows = self
            .query_all(
                format!(
                    "SELECT deleted_at IS NOT NULL AND deleted_at <> {MERGE_PENDING} AS withdrawn, \
                            merged_from IS NOT NULL AS unfinished \
                     FROM log_chunks WHERE id = $1"
                ),
                vec![id.into()],
            )
            .await?;
        rows.first()
            .map(|row| {
                Ok(MergeState {
                    withdrawn: row.try_get("", "withdrawn")?,
                    unfinished: row.try_get("", "unfinished")?,
                })
            })
            .transpose()
    }

    /// Merged chunks of `container_id` whose swap never finished: a
    /// pass stopped (a restart, a lost compaction lock) between inserting
    /// the merged chunk and retiring its sources. Oldest first.
    ///
    /// A mark from before the line index last changed backends says nothing
    /// about the one in use, so it does not count. The change clears the marks
    /// it knows of ([`Self::activate_index_backend`]), but a release from
    /// before pending merges, run in between, leaves theirs.
    pub async fn unfinished_merges(
        &self,
        container_id: &str,
    ) -> Result<Vec<UnfinishedMerge>, LogAggregatorError> {
        let sql = format!(
            "SELECT {MANIFEST_COLUMNS}, merged_from, deleted_at IS NOT NULL AS pending, \
                    indexed_at IS NOT NULL AND NOT EXISTS ( \
                        SELECT 1 FROM log_line_index_state AS state \
                        WHERE state.changed_at > indexed_at) AS indexed \
             FROM log_chunks \
             WHERE container_id = $1 AND {} \
             ORDER BY ended_at ASC",
            unfinished_merge("")
        );
        self.query_all(sql, vec![container_id.into()])
            .await?
            .iter()
            .map(|row| {
                Ok(UnfinishedMerge {
                    manifest: row_to_manifest(row)?,
                    sources: row.try_get("", "merged_from")?,
                    indexed: row.try_get("", "indexed")?,
                    pending: row.try_get("", "pending")?,
                })
            })
            .collect()
    }

    /// The ones among `ids` that a merged chunk was merged from and has not
    /// yet replaced: an unfinished merge's sources.
    pub async fn unfinished_merge_sources_among(
        &self,
        ids: &[Uuid],
    ) -> Result<std::collections::HashSet<Uuid>, LogAggregatorError> {
        if ids.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let rows = self
            .query_all(
                format!(
                    "SELECT DISTINCT source AS id \
                     FROM log_chunks, unnest(merged_from) AS source \
                     WHERE {} AND merged_from && $1::uuid[] AND source = ANY($1::uuid[])",
                    unfinished_merge("")
                ),
                vec![Value::from(ids.to_vec())],
            )
            .await?;
        rows.iter().map(|row| Ok(row.try_get("", "id")?)).collect()
    }

    /// The live rows among `ids`, as `(id, seq, storage_key)`.
    pub async fn live_among(
        &self,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, i64, String)>, LogAggregatorError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self
            .query_all(
                "SELECT id, seq, storage_key FROM log_chunks \
                 WHERE id = ANY($1::uuid[]) AND deleted_at IS NULL ORDER BY seq"
                    .to_string(),
                vec![Value::from(ids.to_vec())],
            )
            .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("", "id")?,
                    row.try_get("", "seq")?,
                    row.try_get("", "storage_key")?,
                ))
            })
            .collect()
    }

    /// Tombstoned rows past `cutoff` (the GC grace period), oldest first.
    /// A shared object remains protected while any manifest with the same
    /// storage key is live or still within its grace period.
    pub async fn tombstoned_before(
        &self,
        cutoff: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<(Uuid, String)>, LogAggregatorError> {
        let rows = self
            .query_all(
                "SELECT candidate.id, candidate.storage_key FROM log_chunks AS candidate \
                 WHERE candidate.deleted_at IS NOT NULL AND candidate.deleted_at < $1 \
                   AND NOT EXISTS ( \
                       SELECT 1 FROM log_chunks AS sibling \
                       WHERE sibling.storage_key = candidate.storage_key \
                         AND (sibling.deleted_at IS NULL OR sibling.deleted_at >= $1) \
                   ) \
                 ORDER BY candidate.deleted_at ASC LIMIT $2"
                    .to_string(),
                vec![cutoff.into(), i64::from(limit).into()],
            )
            .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get::<Uuid>("", "id")?,
                    row.try_get::<String>("", "storage_key")?,
                ))
            })
            .collect()
    }

    /// Permanently remove tombstoned rows. Refuses to delete a row that is
    /// not tombstoned — hard delete is only ever the second half of the GC
    /// sweep, never a shortcut around it.
    pub async fn hard_delete(&self, ids: &[Uuid]) -> Result<u64, LogAggregatorError> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "DELETE FROM log_chunks WHERE id = ANY($1::uuid[]) AND deleted_at IS NOT NULL",
                [Value::from(ids.to_vec())],
            ))
            .await
            .map(|r| r.rows_affected())
            .map_err(LogAggregatorError::Database)
    }

    /// Live chunks past their retention cutoff, oldest first.
    pub async fn expired(
        &self,
        cutoff: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<Manifest>, LogAggregatorError> {
        let sql = format!(
            "SELECT {MANIFEST_COLUMNS} FROM log_chunks \
             WHERE deleted_at IS NULL AND ended_at < $1 ORDER BY ended_at ASC LIMIT $2"
        );
        self.query_manifests(sql, vec![cutoff.into(), i64::from(limit).into()])
            .await
    }

    /// Live chunks of one container ending within `[start, end)`, oldest
    /// first — the compactor's input for one stream-day. An unfinished merge
    /// is left out: its sources are still live, so merging it with them
    /// would store each of their lines twice. Its marker clears when its
    /// sources are retired, and from then on it is an input like any other.
    pub async fn for_container_window(
        &self,
        container_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<Manifest>, LogAggregatorError> {
        let sql = format!(
            "SELECT {MANIFEST_COLUMNS} FROM log_chunks \
             WHERE deleted_at IS NULL AND merged_from IS NULL AND container_id = $1 \
               AND ended_at >= $2 AND ended_at < $3 \
             ORDER BY ended_at ASC"
        );
        self.query_manifests(sql, vec![container_id.into(), start.into(), end.into()])
            .await
    }

    /// Compaction candidates: containers with an unfinished merge, of any
    /// day, so a stopped pass is settled even when its day has passed, then
    /// containers with at least `min_chunks` live chunks ending within
    /// `[start, end)` that are no unfinished merge.
    pub async fn fragmented_containers(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        min_chunks: u32,
        limit: u32,
    ) -> Result<Vec<String>, LogAggregatorError> {
        let rows = self
            .query_all(
                format!(
                    "SELECT container_id FROM ( \
                     SELECT container_id, 0 AS rank FROM log_chunks \
                     WHERE {} \
                     GROUP BY container_id \
                   UNION ALL \
                     SELECT container_id, 1 AS rank FROM log_chunks \
                     WHERE deleted_at IS NULL AND merged_from IS NULL \
                       AND ended_at >= $1 AND ended_at < $2 \
                     GROUP BY container_id HAVING COUNT(*) >= $3 \
                 ) AS candidates \
                 GROUP BY container_id ORDER BY min(rank) LIMIT $4",
                    unfinished_merge("")
                ),
                vec![
                    start.into(),
                    end.into(),
                    i64::from(min_chunks).into(),
                    i64::from(limit).into(),
                ],
            )
            .await?;
        rows.iter()
            .map(|row| Ok(row.try_get::<String>("", "container_id")?))
            .collect()
    }

    /// Delete the logs of `project_id` that ended before `before`, for a purge
    /// or for retention, all in one transaction or not at all:
    ///
    /// * every live chunk that ended before it is tombstoned;
    /// * every unfinished merge that holds one of those chunks' lines is taken
    ///   back. It is found by the ids of its sources, never by its time span,
    ///   which other chunks share. One that reconciliation adopted may hold
    ///   deleted lines of chunks no row names, so it is taken back whenever it
    ///   starts before `before`; its object is kept if it ends after it
    ///   ([`ADOPTED_MERGE`]);
    /// * the cutoff is recorded (`log_purge_cutoffs`). It outlives the
    ///   tombstones, which GC removes, so reconciliation can still tell an
    ///   object that holds deleted lines from one a restored database lost
    ///   the row of ([`Self::insert_adopted`]);
    /// * the line index forgets are queued.
    ///
    /// A `before` in the future deletes only what is stored now, so the cutoff
    /// recorded stops at now, or after the project's newest chunk. An earlier
    /// cutoff never replaces a later one.
    ///
    /// Merges are locked before chunks, in the order a swap locks them
    /// ([`Self::retire_if_all_live`]).
    pub async fn purge(
        &self,
        project_id: i32,
        before: DateTime<Utc>,
    ) -> Result<Purged, LogAggregatorError> {
        let txn = self.db.begin().await?;
        Self::lock_purges(&txn, project_id, "pg_advisory_xact_lock").await?;
        let window = || vec![Value::from(project_id), Value::from(before)];
        let sources = "merged_from && COALESCE((SELECT array_agg(source.id) \
             FROM log_chunks AS source WHERE source.deleted_at IS NULL \
             AND source.project_id = $1 AND source.ended_at < $2), '{}')";
        let unfinished = unfinished_merge("");
        // Every line of one that ends before the cutoff is deleted, and so is
        // its object, in the end.
        let withdrawn = Self::query_all_on(
            &txn,
            format!(
                "WITH unadopted AS ( \
                     DELETE FROM log_chunks WHERE project_id = $1 AND {unfinished} \
                         AND {ADOPTED_MERGE} AND started_at < $2 AND ended_at >= $2 \
                     RETURNING seq), \
                 withdrawn AS ( \
                     UPDATE log_chunks SET deleted_at = now() WHERE {unfinished} \
                         AND ((project_id = $1 AND ended_at < $2) \
                              OR (NOT {ADOPTED_MERGE} AND {sources})) \
                     RETURNING seq), \
                 gone AS (SELECT seq FROM unadopted UNION ALL SELECT seq FROM withdrawn) \
                 {QUEUE_FORGETS_OF_GONE}"
            ),
            window(),
        )
        .await?;
        let deleted = Self::query_all_on(
            &txn,
            "UPDATE log_chunks SET deleted_at = now() \
             WHERE deleted_at IS NULL AND project_id = $1 AND ended_at < $2 \
             RETURNING seq, line_count, compressed_size_bytes"
                .to_string(),
            window(),
        )
        .await?;
        let mut purged = Purged {
            chunks: deleted.len() as u64,
            ..Purged::default()
        };
        for row in &deleted {
            purged.seqs.push(row.try_get::<i64>("", "seq")?);
            purged.lines += u64::from(row.try_get::<i32>("", "line_count")?.max(0) as u32);
            let bytes = row.try_get::<i32>("", "compressed_size_bytes")?;
            purged.bytes += u64::from(bytes.max(0) as u32);
        }
        Self::query_all_on(
            &txn,
            format!("WITH gone AS (SELECT unnest($1::bigint[]) AS seq) {QUEUE_FORGETS_OF_GONE}"),
            vec![purged.seqs.clone().into()],
        )
        .await?;
        for row in &withdrawn {
            purged.seqs.push(row.try_get::<i64>("", "chunk_seq")?);
        }
        Self::query_all_on(
            &txn,
            "INSERT INTO log_purge_cutoffs (project_id, purged_before) \
             VALUES ($1, LEAST($2, GREATEST(now(), \
                 (SELECT max(ended_at) + interval '1 microsecond' FROM log_chunks \
                  WHERE project_id = $1)))) \
             ON CONFLICT (project_id) DO UPDATE SET \
                 purged_before = GREATEST(log_purge_cutoffs.purged_before, EXCLUDED.purged_before), \
                 updated_at = now()"
                .to_string(),
            window(),
        )
        .await?;
        txn.commit().await?;
        Ok(purged)
    }

    /// Whether a live chunk of `container_id` lies within `[start, end]`,
    /// as every source of a merged chunk spanning it does.
    pub async fn live_chunk_within(
        &self,
        container_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<bool, LogAggregatorError> {
        let rows = self
            .query_all(
                "SELECT 1 AS one FROM log_chunks \
                 WHERE deleted_at IS NULL AND container_id = $1 \
                   AND started_at >= $2 AND ended_at <= $3 \
                 LIMIT 1"
                    .to_string(),
                vec![container_id.into(), start.into(), end.into()],
            )
            .await?;
        Ok(!rows.is_empty())
    }

    /// The live chunks and pending merges of `container_id` that overlap
    /// `[start, end]`, oldest first: every chunk an object of that span may
    /// share a line with.
    pub async fn overlapping(
        &self,
        container_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<OverlappingChunk>, LogAggregatorError> {
        let sql = format!(
            "SELECT {MANIFEST_COLUMNS}, merged_from IS NOT NULL AS unfinished_merge, \
                    deleted_at IS NOT NULL AS pending \
             FROM log_chunks \
             WHERE {} AND container_id = $1 \
               AND started_at <= $3 AND ended_at >= $2 \
             ORDER BY seq ASC",
            indexable_chunk()
        );
        self.query_all(sql, vec![container_id.into(), start.into(), end.into()])
            .await?
            .iter()
            .map(|row| {
                Ok(OverlappingChunk {
                    manifest: row_to_manifest(row)?,
                    unfinished_merge: row.try_get("", "unfinished_merge")?,
                    pending: row.try_get("", "pending")?,
                })
            })
            .collect()
    }

    /// For each project whose logs were purged or expired, the time before
    /// which every chunk that ended was deleted ([`Self::purge`]). One small
    /// row per project.
    pub async fn purge_cutoffs(
        &self,
    ) -> Result<std::collections::HashMap<i32, DateTime<Utc>>, LogAggregatorError> {
        Ok(temps_entities::log_purge_cutoffs::Entity::find()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|cutoff| (cutoff.project_id, cutoff.purged_before))
            .collect())
    }

    /// Which of `keys` already have a manifest row (live or tombstoned).
    /// Used by the reconcile sweep to find orphaned objects.
    pub async fn known_storage_keys(
        &self,
        keys: &[String],
    ) -> Result<std::collections::HashSet<String>, LogAggregatorError> {
        if keys.is_empty() {
            return Ok(Default::default());
        }
        let rows = self
            .query_all(
                "SELECT storage_key FROM log_chunks WHERE storage_key = ANY($1)".to_string(),
                vec![keys.to_vec().into()],
            )
            .await?;
        rows.iter()
            .map(|r| r.try_get::<String>("", "storage_key").map_err(Into::into))
            .collect()
    }

    /// Live manifests, oldest first, paged by `seq` — for the reconcile
    /// sweep's "does the object still exist" pass.
    pub async fn live_after_seq(
        &self,
        after_seq: i64,
        limit: u32,
    ) -> Result<Vec<Manifest>, LogAggregatorError> {
        let sql = format!(
            "SELECT {MANIFEST_COLUMNS} FROM log_chunks \
             WHERE deleted_at IS NULL AND seq > $1 ORDER BY seq ASC LIMIT $2"
        );
        let rows = self
            .query_all(sql, vec![after_seq.into(), (limit as i64).into()])
            .await?;
        rows.iter().map(row_to_manifest).collect()
    }

    /// ADR-047 §4: record that chunk `seq` is fully present in the line
    /// index.
    pub async fn mark_indexed(&self, seq: i64) -> Result<(), LogAggregatorError> {
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE log_chunks SET indexed_at = now() WHERE seq = $1 AND indexed_at IS NULL",
                [seq.into()],
            ))
            .await
            .map(|_| ())
            .map_err(LogAggregatorError::Database)
    }

    /// Record, before the reindexer writes chunk `seq`'s rows, that the
    /// chunk must be forgotten if it turns out not to be live once the write
    /// is over: a withdrawal, purge or retention may tombstone it, and have
    /// its forget run, before those rows land. Returns the intent's id, which
    /// [`Self::finish_index_write`] takes to settle it; if that never runs (a
    /// database error, a stop), the forget sweeper settles it after
    /// [`INDEX_WRITE_DEADLINE`], by which time the write has landed or failed
    /// ([`Self::settle_abandoned_index_intents`]).
    ///
    /// Every attempt records an intent of its own. Two reindexers (two
    /// servers on one database) may write the same chunk at once: if they
    /// shared one, the first to finish would settle it while the other's
    /// rows were still landing, and a withdrawal after that, with the other
    /// stopped before it settled, would leave those rows with no forget owed.
    ///
    /// The intent is kept in `log_line_index_intents`, not as a future-dated
    /// forget request: the forget sweeper of an older release, still running
    /// during a rolling upgrade or back after a rollback, forgets every
    /// request it finds, and would hide the lines of a chunk that is live.
    pub async fn record_index_intent(&self, seq: i64) -> Result<i64, LogAggregatorError> {
        let rows = self
            .query_all(
                "INSERT INTO log_line_index_intents (chunk_seq, deadline) \
                 VALUES ($1, now() + make_interval(secs => $2)) RETURNING id"
                    .to_string(),
                vec![seq.into(), (INDEX_WRITE_DEADLINE.as_secs() as f64).into()],
            )
            .await?;
        let row = rows.first().ok_or_else(|| {
            LogAggregatorError::Database(sea_orm::DbErr::RecordNotFound(format!(
                "recording a line index write intent for chunk {seq} returned no id"
            )))
        })?;
        Ok(row.try_get::<i64>("", "id")?)
    }

    /// Settle the write intent `intent` ([`Self::record_index_intent`]) of
    /// chunk `seq` once the reindexer's write is over, and return whether the
    /// chunk is still live. A live chunk's intent is dropped, and the chunk
    /// marked indexed if `rows_written`. For a chunk tombstoned meanwhile the
    /// intent becomes a forget request made now, after the rows landed, so a
    /// forget that starts from here on covers them. Under the chunk's row
    /// lock, so a withdrawal committing at the same moment is seen either
    /// way. Only this attempt's intent is settled: another attempt writing
    /// the same chunk keeps its own.
    pub async fn finish_index_write(
        &self,
        seq: i64,
        intent: i64,
        rows_written: bool,
    ) -> Result<bool, LogAggregatorError> {
        let txn = self.db.begin().await?;
        let sql = if rows_written {
            "UPDATE log_chunks SET indexed_at = COALESCE(indexed_at, now()) \
             WHERE seq = $1 AND deleted_at IS NULL RETURNING seq"
        } else {
            "SELECT seq FROM log_chunks WHERE seq = $1 AND deleted_at IS NULL FOR SHARE"
        };
        let live = txn
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                [seq.into()],
            ))
            .await?
            .is_some();
        if !live {
            txn.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO log_line_forget_backlog (chunk_seq) VALUES ($1) \
                 ON CONFLICT (chunk_seq) DO UPDATE SET requested_at = GREATEST(log_line_forget_backlog.requested_at, EXCLUDED.requested_at)",
                [seq.into()],
            ))
            .await?;
        }
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "DELETE FROM log_line_index_intents WHERE id = $1",
            [intent.into()],
        ))
        .await?;
        txn.commit().await?;
        Ok(live)
    }

    /// Settle the write intents ([`Self::record_index_intent`]) past their
    /// deadline, whose reindexer never got to settle them: each one of a
    /// chunk that is no longer live becomes a forget request made now, after
    /// any rows of its write landed, and each one of a live chunk is
    /// dropped, since a live chunk is never forgotten. Returns how many were
    /// settled.
    pub async fn settle_abandoned_index_intents(&self) -> Result<u64, LogAggregatorError> {
        let rows = self
            .query_all(
                "WITH due AS ( \
                     DELETE FROM log_line_index_intents WHERE deadline <= now() \
                     RETURNING chunk_seq), \
                 owed AS ( \
                     INSERT INTO log_line_forget_backlog (chunk_seq) \
                     SELECT DISTINCT d.chunk_seq FROM due d \
                     WHERE NOT EXISTS (SELECT 1 FROM log_chunks c \
                                       WHERE c.seq = d.chunk_seq AND c.deleted_at IS NULL) \
                     ON CONFLICT (chunk_seq) DO UPDATE SET requested_at = GREATEST(log_line_forget_backlog.requested_at, EXCLUDED.requested_at) \
                     RETURNING chunk_seq) \
                 SELECT COUNT(*)::bigint AS n FROM due"
                    .to_string(),
                vec![],
            )
            .await?;
        match rows.first() {
            Some(row) => Ok(row.try_get::<i64>("", "n")?.max(0) as u64),
            None => Ok(0),
        }
    }

    /// Live manifests not yet in the line index, newest first (ADR-047 §6:
    /// the reindexer works from the present backwards so the explorer's
    /// "index current to" watermark moves immediately), paged by `seq`.
    pub async fn unindexed_before_seq(
        &self,
        before_seq: i64,
        limit: u32,
    ) -> Result<Vec<Manifest>, LogAggregatorError> {
        let sql = format!(
            "SELECT {MANIFEST_COLUMNS} FROM log_chunks \
             WHERE deleted_at IS NULL AND indexed_at IS NULL AND seq < $1 \
             ORDER BY seq DESC LIMIT $2"
        );
        let rows = self
            .query_all(sql, vec![before_seq.into(), (limit as i64).into()])
            .await?;
        rows.iter().map(row_to_manifest).collect()
    }

    /// Whether a live chunk overlapping `query`'s window and scope is not
    /// in the line index yet (its index write failed, or it was compacted
    /// or sealed while the index was down). The reindexer will add it; until
    /// then a count read from the index alone would miss its lines. Reads
    /// the partial index on unindexed chunks, which the reindexer keeps
    /// small.
    pub async fn has_unindexed(&self, query: &LogQuery) -> Result<bool, LogAggregatorError> {
        let mut binder = Binder::new();
        let mut conditions = build_conditions(query, &mut binder, false);
        conditions.push("indexed_at IS NULL".to_string());
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM log_chunks WHERE {}) AS pending",
            conditions.join(" AND ")
        );
        let rows = self.query_all(sql, binder.into_values()).await?;
        match rows.first() {
            Some(row) => Ok(row.try_get::<bool>("", "pending")?),
            None => Ok(false),
        }
    }

    /// Live chunk count and how many of them are indexed — the index
    /// coverage figure for the capabilities endpoint.
    pub async fn index_coverage(&self) -> Result<(u64, u64), LogAggregatorError> {
        let rows = self
            .query_all(
                "SELECT COUNT(*)::bigint AS live, \
                        COUNT(indexed_at)::bigint AS indexed \
                 FROM log_chunks WHERE deleted_at IS NULL"
                    .to_string(),
                vec![],
            )
            .await?;
        match rows.first() {
            Some(row) => {
                let live: i64 = row.try_get("", "live")?;
                let indexed: i64 = row.try_get("", "indexed")?;
                Ok((live.max(0) as u64, indexed.max(0) as u64))
            }
            None => Ok((0, 0)),
        }
    }

    /// Record which store the line index lives in (ADR-047 §8). Returns
    /// `true` when the backend changed since the last start, in which case
    /// every live chunk, and every pending merge, has been marked un-indexed
    /// so the reindexer rebuilds the index in the new store — rows left in the
    /// old store are never queried again and age out by its own retention.
    ///
    /// The new backend and the cleared marks commit in one transaction. Were
    /// they two statements, a stop (or a failed attempt the caller retries)
    /// between them would record the new backend and keep the old store's
    /// marks, and every later start would see the backend as unchanged: the
    /// reindexer would skip those chunks, and the compactor would trust their
    /// marks when it finishes an interrupted merge.
    pub async fn activate_index_backend(&self, backend: &str) -> Result<bool, LogAggregatorError> {
        let txn = self.db.begin().await?;
        let rows = txn
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO log_line_index_state (id, backend, changed_at) \
                 VALUES (1, $1, now()) \
                 ON CONFLICT (id) DO UPDATE \
                     SET backend = EXCLUDED.backend, changed_at = now() \
                     WHERE log_line_index_state.backend <> EXCLUDED.backend \
                 RETURNING backend",
                [backend.into()],
            ))
            .await?;
        // `RETURNING` yields a row only when the insert or the conditional
        // update actually wrote — i.e. first start or a real change.
        let changed = !rows.is_empty();
        if changed {
            txn.execute(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE log_chunks SET indexed_at = NULL \
                     WHERE {} AND indexed_at IS NOT NULL",
                    indexable_chunk()
                ),
            ))
            .await?;
        }
        txn.commit().await?;
        Ok(changed)
    }

    /// Durably record that `seqs` must be forgotten from the line index
    /// (ADR-047 §8a): retired manifests (compacted, purged, or tombstoned by
    /// retention) whose rows a caller has not yet confirmed removed from the
    /// index. Idempotent — a `seq` already queued keeps its original
    /// `requested_at` and attempt count.
    ///
    /// This is the durability half of the forget path: a caller enqueues
    /// *before* attempting the immediate forget, so a crash between the two
    /// still leaves [`crate::services::forget_sweeper::ForgetSweeper`]
    /// something to retry. A successful immediate forget resolves the entry
    /// right away ([`Self::resolve_forgets`]); the sweeper only ever sees
    /// the ones that failed or that never got to run.
    pub async fn enqueue_forget(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
        if seqs.is_empty() {
            return Ok(());
        }
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO log_line_forget_backlog (chunk_seq) \
                 SELECT * FROM unnest($1::bigint[]) \
                 ON CONFLICT (chunk_seq) DO NOTHING",
                vec![Value::from(seqs.to_vec())],
            ))
            .await
            .map_err(LogAggregatorError::Database)?;
        Ok(())
    }

    /// Oldest-first page of chunks still waiting to be forgotten from the
    /// line index, of chunks that are not live: a live chunk is never
    /// forgotten.
    pub async fn pending_forgets(&self, limit: u32) -> Result<Vec<i64>, LogAggregatorError> {
        let rows = self
            .query_all(
                "SELECT b.chunk_seq FROM log_line_forget_backlog b \
                 WHERE b.requested_at <= now() \
                   AND NOT EXISTS (SELECT 1 FROM log_chunks c \
                                   WHERE c.seq = b.chunk_seq AND c.deleted_at IS NULL) \
                 ORDER BY b.requested_at ASC LIMIT $1"
                    .to_string(),
                vec![Value::from(limit as i64)],
            )
            .await?;
        rows.iter()
            .map(|r| {
                r.try_get::<i64>("", "chunk_seq")
                    .map_err(LogAggregatorError::Database)
            })
            .collect()
    }

    /// The database's clock, read just before an attempt at forgetting
    /// chunks, for [`Self::resolve_forgets`] once the index confirms it.
    pub async fn forget_clock(&self) -> Result<DateTime<Utc>, LogAggregatorError> {
        let row = self
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT now() AS now",
            ))
            .await?
            .ok_or_else(|| {
                LogAggregatorError::Database(sea_orm::DbErr::RecordNotFound(
                    "SELECT now() returned no row".to_string(),
                ))
            })?;
        Ok(row.try_get("", "now")?)
    }

    /// Confirmed forgotten: drop the backlog entries the attempt covered,
    /// those requested no later than `attempted_from` ([`Self::forget_clock`]
    /// read before the attempt). A request made or renewed after the attempt
    /// started stays: it may be for rows written after that forget ran (a
    /// late reindex write of a withdrawn chunk), and a delayed confirmation
    /// of an earlier forget must not drop it.
    pub async fn resolve_forgets(
        &self,
        seqs: &[i64],
        attempted_from: DateTime<Utc>,
    ) -> Result<(), LogAggregatorError> {
        if seqs.is_empty() {
            return Ok(());
        }
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "DELETE FROM log_line_forget_backlog \
                 WHERE chunk_seq = ANY($1::bigint[]) AND requested_at <= $2",
                vec![Value::from(seqs.to_vec()), attempted_from.into()],
            ))
            .await
            .map_err(LogAggregatorError::Database)?;
        Ok(())
    }

    /// The attempt failed again: keep the entry, bump the counter, and keep
    /// the error for diagnostics. Never drops a row on its own — only
    /// [`Self::resolve_forgets`] does, and only once the index itself
    /// confirms the rows are gone.
    ///
    /// Upsert, not a plain UPDATE: the immediate forget can fail on the same
    /// call where [`Self::enqueue_forget`] itself also failed (e.g. a
    /// transient Postgres blip), in which case no backlog row exists yet to
    /// UPDATE and the retry would be silently lost — every call site enqueues
    /// best-effort before attempting, but this is the one place that must
    /// leave a durable row regardless of whether that enqueue landed.
    pub async fn record_forget_failure(
        &self,
        seqs: &[i64],
        error: &str,
    ) -> Result<(), LogAggregatorError> {
        if seqs.is_empty() {
            return Ok(());
        }
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO log_line_forget_backlog \
                     (chunk_seq, attempts, last_error, last_attempted_at) \
                 SELECT s, 1, $2, now() FROM unnest($1::bigint[]) AS s \
                 ON CONFLICT (chunk_seq) DO UPDATE \
                 SET attempts = log_line_forget_backlog.attempts + 1, \
                     last_error = EXCLUDED.last_error, \
                     last_attempted_at = EXCLUDED.last_attempted_at",
                vec![Value::from(seqs.to_vec()), Value::from(error)],
            ))
            .await
            .map_err(LogAggregatorError::Database)?;
        Ok(())
    }

    /// Count of chunks still waiting on a confirmed line-index forget — the
    /// capabilities endpoint's "forget backlog" figure, so a stuck Cloud
    /// outage is visible rather than a silent, slowly-growing discrepancy.
    pub async fn forget_backlog_size(&self) -> Result<u64, LogAggregatorError> {
        let rows = self
            .query_all(
                "SELECT COUNT(*)::bigint AS n FROM log_line_forget_backlog b \
                 WHERE NOT EXISTS (SELECT 1 FROM log_chunks c \
                                   WHERE c.seq = b.chunk_seq AND c.deleted_at IS NULL)"
                    .to_string(),
                vec![],
            )
            .await?;
        match rows.first() {
            Some(row) => {
                let n: i64 = row.try_get("", "n")?;
                Ok(n.max(0) as u64)
            }
            None => Ok(0),
        }
    }

    /// Total live bytes and chunk count — the "log storage used" figure.
    pub async fn usage(&self) -> Result<(u64, u64), LogAggregatorError> {
        let rows = self
            .query_all(
                "SELECT COALESCE(SUM(compressed_size_bytes), 0)::bigint AS bytes, \
                        COUNT(*)::bigint AS chunks \
                 FROM log_chunks WHERE deleted_at IS NULL"
                    .to_string(),
                vec![],
            )
            .await?;
        match rows.first() {
            Some(row) => {
                let bytes: i64 = row.try_get("", "bytes")?;
                let chunks: i64 = row.try_get("", "chunks")?;
                Ok((bytes.max(0) as u64, chunks.max(0) as u64))
            }
            None => Ok((0, 0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{LogSourceKind, MAX_PAGE_SIZE};
    use crate::types::LogLevel;

    fn query(scope: LogAccessScope) -> LogQuery {
        LogQuery {
            scope,
            start_time: "2026-01-01T00:00:00Z".parse().unwrap(),
            end_time: "2026-01-02T00:00:00Z".parse().unwrap(),
            source: LogSourceKind::Collected,
            selection: None,
            levels: vec![],
            envs: vec![],
            services: vec![],
            container_ids: vec![],
            node_ids: vec![],
            deploy_id: None,
            text: None,
            before: None,
            limit: MAX_PAGE_SIZE,
            context_lines: 0,
            attrs: Vec::new(),
            chunk_seqs: None,
        }
    }

    #[test]
    fn all_scope_adds_no_authorization_predicate() {
        let mut binder = Binder::new();
        assert!(scope_condition(&LogAccessScope::All, &mut binder).is_none());
    }

    #[test]
    fn allowed_scope_with_values_emits_an_or_predicate() {
        let mut binder = Binder::new();
        let condition = scope_condition(
            &LogAccessScope::Allowed {
                project_ids: vec![1, 2],
                external_service_ids: vec![7],
            },
            &mut binder,
        )
        .unwrap();
        assert!(condition.contains("project_id = ANY"));
        assert!(condition.contains("external_service_id"));
        assert_eq!(binder.into_values().len(), 2);
    }

    #[test]
    fn allowed_scope_with_both_lists_empty_is_literal_false() {
        let mut binder = Binder::new();
        let condition = scope_condition(
            &LogAccessScope::Allowed {
                project_ids: vec![],
                external_service_ids: vec![],
            },
            &mut binder,
        )
        .unwrap();
        assert_eq!(condition, "FALSE");
        assert!(
            binder.into_values().is_empty(),
            "no parameters bound for a literal FALSE"
        );
    }

    #[test]
    fn selection_none_adds_no_predicate() {
        let mut binder = Binder::new();
        assert!(selection_condition(&None, &mut binder).is_none());
    }

    #[test]
    fn selection_with_both_lists_empty_is_literal_false() {
        let mut binder = Binder::new();
        let condition = selection_condition(
            &Some(LogSelection {
                project_ids: vec![],
                external_service_ids: vec![],
            }),
            &mut binder,
        )
        .unwrap();
        assert_eq!(condition, "FALSE");
    }

    #[test]
    fn selection_with_values_narrows_within_scope() {
        let mut binder = Binder::new();
        let condition = selection_condition(
            &Some(LogSelection {
                project_ids: vec![1],
                external_service_ids: vec![],
            }),
            &mut binder,
        )
        .unwrap();
        assert!(condition.contains("project_id = ANY"));
    }

    #[test]
    fn source_kind_narrows_to_the_right_family() {
        assert_eq!(
            source_condition(LogSourceKind::Application),
            Some("external_service_id IS NULL")
        );
        assert_eq!(
            source_condition(LogSourceKind::Service),
            Some("external_service_id IS NOT NULL")
        );
        assert_eq!(source_condition(LogSourceKind::Collected), None);
    }

    #[test]
    fn level_condition_masks_on_wanted_bits() {
        let mut binder = Binder::new();
        let condition = level_condition(&[LogLevel::Error, LogLevel::Warn], &mut binder);
        assert_eq!(condition, "(level_mask & $1) <> 0");
        let values = binder.into_values();
        assert_eq!(values.len(), 1);
        // ERROR | WARN = 0b11000 = 24.
        assert_eq!(
            format!("{:?}", values[0]),
            format!("{:?}", Value::from(24_i16))
        );
    }

    #[test]
    fn level_condition_empty_wants_all_levels() {
        let mut binder = Binder::new();
        let condition = level_condition(&[], &mut binder);
        assert_eq!(condition, "(level_mask & $1) <> 0");
        let values = binder.into_values();
        assert_eq!(
            format!("{:?}", values[0]),
            format!("{:?}", Value::from(31_i16))
        );
    }

    #[test]
    fn cursor_condition_orders_strictly_after_in_desc_order() {
        let mut binder = Binder::new();
        let after = ManifestCursor {
            ended_at: "2026-01-01T12:00:00Z".parse().unwrap(),
            id: Uuid::nil(),
        };
        let condition = cursor_condition(&after, &mut binder);
        assert_eq!(condition, "(ended_at, id) < ($1, $2)");
        assert_eq!(binder.into_values().len(), 2);
    }

    #[test]
    fn build_conditions_always_filters_live_rows() {
        let mut binder = Binder::new();
        let conditions = build_conditions(&query(LogAccessScope::All), &mut binder, true);
        assert!(conditions.contains(&"deleted_at IS NULL".to_string()));
    }

    #[test]
    fn build_conditions_without_level_omits_the_level_predicate() {
        let mut binder = Binder::new();
        let conditions = build_conditions(&query(LogAccessScope::All), &mut binder, false);
        assert!(!conditions.iter().any(|c| c.contains("level_mask &")));
    }

    #[test]
    fn build_conditions_with_level_includes_the_level_predicate() {
        let mut binder = Binder::new();
        let conditions = build_conditions(&query(LogAccessScope::All), &mut binder, true);
        assert!(conditions.iter().any(|c| c.contains("level_mask &")));
    }

    #[test]
    fn no_filter_value_is_interpolated_into_sql() {
        let mut q = query(LogAccessScope::Allowed {
            project_ids: vec![1],
            external_service_ids: vec![],
        });
        q.selection = Some(LogSelection {
            project_ids: vec![1],
            external_service_ids: vec![],
        });
        q.envs = vec!["'; DROP TABLE log_chunks; --".to_string()];
        q.services = vec!["web".to_string()];
        q.container_ids = vec!["abc".to_string()];

        let mut binder = Binder::new();
        let conditions = build_conditions(&q, &mut binder, true);
        let sql = conditions.join(" AND ");
        assert!(!sql.contains("DROP TABLE"), "values must be bound: {sql}");
        assert!(!sql.contains("web"), "values must be bound: {sql}");
    }

    // ── Integration: insert → candidates → mark_deleted → tombstoned_before
    // → hard_delete round trip. Needs a live Postgres (via testcontainers);
    // run with `cargo test -p temps-log-aggregator --lib
    // store::manifest::tests::insert_candidates_delete_round_trip -- --ignored`
    // when Docker is available. Skips gracefully (rather than failing) when
    // it is not, matching `services::metadata`'s existing test convention.

    fn test_chunk_meta(project_id: i32, container_id: &str) -> ChunkMeta {
        // Postgres keeps microseconds; a Linux clock reads nanoseconds, so an
        // untruncated time never equals the one read back.
        let now =
            chrono::DurationRound::duration_trunc(Utc::now(), chrono::Duration::microseconds(1))
                .unwrap();
        ChunkMeta {
            id: Uuid::new_v4(),
            project_id,
            external_service_id: None,
            env: "prod".to_string(),
            service: "api".to_string(),
            container_id: container_id.to_string(),
            deploy_id: None,
            node_id: None,
            node_name: None,
            started_at: now - chrono::Duration::minutes(5),
            ended_at: now,
            storage_key: format!("test/{}/{}", project_id, Uuid::new_v4()),
            line_count: 10,
            compressed_size_bytes: 512,
            has_errors: false,
            line_offsets: vec![0],
            format_version: 2,
            level_mask: crate::chunk::level_bit(LogLevel::Info),
            level_counts: vec![],
            footer_offset: Some(1024),
            footer_len: Some(2048),
            bloom_len: 512,
        }
    }

    async fn legacy_regression_database() -> Option<temps_test_utils::TestDatabase> {
        if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_none() {
            let available = match bollard::Docker::connect_with_local_defaults() {
                Ok(docker) => docker.ping().await.is_ok(),
                Err(_) => false,
            };
            if !available {
                eprintln!("Skipping legacy manifest regression: Docker unavailable");
                return None;
            }
        }
        Some(
            temps_test_utils::TestDatabase::with_migrations()
                .await
                .expect("apply migrations for legacy manifest regression"),
        )
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn legacy_duplicates_preserve_v2_replay_and_shared_object_gc() {
        let Some(db) = legacy_regression_database().await else {
            return;
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let metadata = crate::services::LogMetadataService::new(db.connection_arc());
        let mut legacy = test_chunk_meta(990_003, "legacy-shared-object");
        legacy.format_version = 1;
        legacy.footer_offset = None;
        legacy.footer_len = None;
        metadata.insert_chunk_meta(&legacy).await.unwrap();
        let first_id = legacy.id;
        legacy.id = Uuid::new_v4();
        legacy.started_at += chrono::Duration::seconds(30);
        legacy.ended_at += chrono::Duration::seconds(30);
        legacy.compressed_size_bytes += 20;
        metadata.insert_chunk_meta(&legacy).await.unwrap();

        // Even if a legacy row has this key, replay must resolve the v2 seq.
        let mut current = test_chunk_meta(990_003, "legacy-shared-object");
        current.storage_key = legacy.storage_key.clone();
        let seq = repo.insert(&current).await.unwrap();
        let current_id = current.id;
        current.id = Uuid::new_v4();
        assert_eq!(repo.insert(&current).await.unwrap(), seq);
        let rows = repo
            .query_all(
                "SELECT seq FROM log_chunks WHERE storage_key = $1".to_string(),
                vec![legacy.storage_key.clone().into()],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 3, "replay must not duplicate the v2 manifest");

        let cutoff = Utc::now() - chrono::Duration::hours(1);
        let old = cutoff - chrono::Duration::seconds(1);
        repo.query_all(
            "UPDATE log_chunks SET deleted_at = $1 WHERE id = ANY($2::uuid[]) RETURNING id"
                .to_string(),
            vec![old.into(), vec![first_id, current_id].into()],
        )
        .await
        .unwrap();
        assert!(
            repo.tombstoned_before(cutoff, 100)
                .await
                .unwrap()
                .is_empty(),
            "a live legacy sibling must protect the shared object"
        );

        // Exactly at the cutoff is still protected, including across formats.
        repo.query_all(
            "UPDATE log_chunks SET deleted_at = $1 WHERE id = $2 RETURNING id".to_string(),
            vec![cutoff.into(), legacy.id.into()],
        )
        .await
        .unwrap();
        assert!(
            repo.tombstoned_before(cutoff, 100)
                .await
                .unwrap()
                .is_empty(),
            "a sibling still in its grace period must protect the object"
        );

        repo.query_all(
            "UPDATE log_chunks SET deleted_at = $1 WHERE id = $2 RETURNING id".to_string(),
            vec![old.into(), legacy.id.into()],
        )
        .await
        .unwrap();
        let eligible = repo.tombstoned_before(cutoff, 100).await.unwrap();
        assert_eq!(eligible.len(), 3);
        assert!(eligible.iter().all(|(_, key)| key == &legacy.storage_key));
        assert_eq!(
            repo.insert(&current).await.unwrap(),
            seq,
            "replay must not resurrect a tombstoned v2 manifest"
        );
        assert_eq!(
            repo.hard_delete(&[first_id, legacy.id, current_id])
                .await
                .unwrap(),
            3
        );
        assert!(repo
            .tombstoned_before(cutoff, 100)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn v2_replay_supports_previously_installed_full_unique_index() {
        let Some(db) = legacy_regression_database().await else {
            return;
        };
        let repo = ManifestRepo::new(db.connection_arc());
        db.execute_sql("DROP INDEX idx_log_chunks_storage_key")
            .await
            .unwrap();
        db.execute_sql("CREATE UNIQUE INDEX idx_log_chunks_storage_key ON log_chunks(storage_key)")
            .await
            .unwrap();
        let mut meta = test_chunk_meta(990_004, "already-upgraded-instance");
        let seq = repo.insert(&meta).await.unwrap();
        meta.id = Uuid::new_v4();
        assert_eq!(
            repo.insert(&meta).await.unwrap(),
            seq,
            "the new conflict predicate must also infer the old full unique index"
        );
    }

    /// The collector's resume position must survive the chunk rows: after
    /// a purge tombstones everything and GC hard-deletes the rows, a restart
    /// would otherwise replay the container's whole Docker log — bringing
    /// purged lines back.
    #[tokio::test]
    #[serial_test::serial]
    async fn resume_position_outlives_hard_deleted_chunk_rows() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let container = "container-position-outlives";
        assert_eq!(repo.latest_ended_at(container).await.unwrap(), None);

        let mut meta = test_chunk_meta(990_002, container);
        repo.insert(&meta).await.unwrap();
        let first_end = meta.ended_at;
        assert_eq!(
            repo.latest_ended_at(container).await.unwrap(),
            Some(first_end)
        );

        // A later chunk moves the mark forward; an older (replayed) one never
        // moves it back.
        meta.id = Uuid::new_v4();
        meta.storage_key = format!("{}-later", meta.storage_key);
        meta.ended_at = first_end + chrono::Duration::minutes(5);
        repo.insert(&meta).await.unwrap();
        let later_end = meta.ended_at;
        meta.id = Uuid::new_v4();
        meta.storage_key = format!("{}-older", meta.storage_key);
        meta.ended_at = first_end - chrono::Duration::minutes(5);
        repo.insert(&meta).await.unwrap();
        assert_eq!(
            repo.latest_ended_at(container).await.unwrap(),
            Some(later_end)
        );

        // Purge + GC: every row for the container is gone.
        repo.query_all(
            "DELETE FROM log_chunks WHERE container_id = $1".to_string(),
            vec![container.into()],
        )
        .await
        .unwrap();
        assert_eq!(
            repo.latest_ended_at(container).await.unwrap(),
            Some(later_end),
            "position must come from log_collector_positions once the rows are gone"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn insert_candidates_delete_round_trip() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let project_id = 990_001;
        let meta = test_chunk_meta(project_id, "container-round-trip");

        let seq = repo.insert(&meta).await.unwrap();
        assert!(seq >= 0);

        // Re-inserting the same storage_key is a no-op absorbed by
        // ON CONFLICT, and returns the same seq (crash-replay idempotency).
        let seq_again = repo.insert(&meta).await.unwrap();
        assert_eq!(seq, seq_again);

        let mut q = query(LogAccessScope::Allowed {
            project_ids: vec![project_id],
            external_service_ids: vec![],
        });
        q.start_time = meta.started_at - chrono::Duration::hours(1);
        q.end_time = meta.ended_at + chrono::Duration::hours(1);

        let candidates = repo.candidates(&q, None, 10).await.unwrap();
        assert_eq!(
            candidates.len(),
            1,
            "the inserted chunk must be a candidate"
        );
        assert_eq!(candidates[0].seq, seq);

        let deleted = repo.mark_deleted(&[meta.id]).await.unwrap();
        assert_eq!(deleted, 1);

        let candidates_after_delete = repo.candidates(&q, None, 10).await.unwrap();
        assert!(
            candidates_after_delete.is_empty(),
            "a tombstoned chunk must never be a candidate"
        );

        let tombstoned = repo
            .tombstoned_before(Utc::now() + chrono::Duration::hours(1), 10)
            .await
            .unwrap();
        assert!(tombstoned.iter().any(|(id, _)| *id == meta.id));

        let hard_deleted = repo.hard_delete(&[meta.id]).await.unwrap();
        assert_eq!(hard_deleted, 1);

        let tombstoned_after = repo
            .tombstoned_before(Utc::now() + chrono::Duration::hours(1), 10)
            .await
            .unwrap();
        assert!(!tombstoned_after.iter().any(|(id, _)| *id == meta.id));
    }

    /// A switch of line-index store records the new store and clears the
    /// old store's index marks together. A switch that fails between the two
    /// leaves the old store recorded, so the retry still sees a change and
    /// clears the marks, instead of finding the new store already recorded
    /// and keeping marks that describe rows nothing reads any more.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_backend_switch_that_fails_midway_clears_the_marks_when_retried() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping backend switch test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("backend switch test database setup failed: {error}"),
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let seq = repo
            .insert(&test_chunk_meta(990_010, "container-backend-switch"))
            .await
            .unwrap();
        assert!(repo.activate_index_backend("timescaledb").await.unwrap());
        repo.mark_indexed(seq).await.unwrap();
        assert_eq!(repo.index_coverage().await.unwrap(), (1, 1));

        // Clearing the marks fails, as a stop between the two writes would
        // leave them.
        let conn = db.connection_arc();
        conn.execute_unprepared(
            "CREATE FUNCTION test_refuse_index_reset() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'test: clearing index marks refused'; END $$; \
             CREATE TRIGGER test_refuse_index_reset BEFORE UPDATE OF indexed_at ON log_chunks \
             FOR EACH ROW EXECUTE FUNCTION test_refuse_index_reset()",
        )
        .await
        .unwrap();
        assert!(repo.activate_index_backend("clickhouse").await.is_err());
        conn.execute_unprepared(
            "DROP TRIGGER test_refuse_index_reset ON log_chunks; \
             DROP FUNCTION test_refuse_index_reset()",
        )
        .await
        .unwrap();

        assert!(
            repo.activate_index_backend("clickhouse").await.unwrap(),
            "the retry still sees the switch"
        );
        assert_eq!(
            repo.index_coverage().await.unwrap(),
            (1, 0),
            "the old store's mark is cleared"
        );
        assert!(!repo.activate_index_backend("clickhouse").await.unwrap());
    }

    /// A forget confirms only the requests made before it started. A chunk
    /// requested again because rows landed for it after an earlier forget (a
    /// late reindex write of a withdrawn chunk) keeps its request when a
    /// delayed confirmation of that earlier forget arrives.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_forget_resolves_only_requests_made_before_it_started() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping forget generation test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("forget generation test database setup failed: {error}"),
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let meta = test_chunk_meta(990_011, "container-forget-generation");
        let seq = repo.insert(&meta).await.unwrap();
        assert_eq!(repo.mark_deleted(&[meta.id]).await.unwrap(), 1);
        repo.enqueue_forget(&[seq]).await.unwrap();

        // A forget starts, and is delayed before it confirms; meanwhile rows
        // written for the deleted chunk land and it is requested again.
        let earlier = repo.forget_clock().await.unwrap();
        let intent = repo.record_index_intent(seq).await.unwrap();
        assert!(!repo.finish_index_write(seq, intent, true).await.unwrap());
        repo.resolve_forgets(&[seq], earlier).await.unwrap();
        assert!(
            repo.pending_forgets(10).await.unwrap().contains(&seq),
            "the later request outlives the earlier forget's confirmation"
        );

        let later = repo.forget_clock().await.unwrap();
        repo.resolve_forgets(&[seq], later).await.unwrap();
        assert!(!repo.pending_forgets(10).await.unwrap().contains(&seq));
    }

    /// When `seq`'s forget was last requested.
    async fn forget_requested_at(repo: &ManifestRepo, seq: i64) -> DateTime<Utc> {
        repo.query_all(
            "SELECT requested_at FROM log_line_forget_backlog WHERE chunk_seq = $1".to_string(),
            vec![seq.into()],
        )
        .await
        .unwrap()
        .first()
        .map(|row| row.try_get::<DateTime<Utc>>("", "requested_at").unwrap())
        .unwrap()
    }

    /// A forget request is never renewed to an earlier time. A transaction
    /// that started before a later renewal (rows that landed after a forget
    /// ran) and commits after it would otherwise move the request back to
    /// its own start, and the delayed confirmation of that forget would drop
    /// the request it does not cover. Every path that renews a request keeps
    /// the later time: a withdrawal, a merged chunk's withdrawal, a finished
    /// reindex write and a settled abandoned one.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_renewed_forget_request_never_moves_back() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping forget renewal test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("forget renewal test database setup failed: {error}"),
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let meta = test_chunk_meta(990_014, "container-forget-renewal");
        let seq = repo.insert(&meta).await.unwrap();
        assert_eq!(repo.withdraw(meta.id).await.unwrap(), Some(seq));
        // A renewal that committed first, from a transaction that started
        // after the ones below.
        repo.query_all(
            "UPDATE log_line_forget_backlog SET requested_at = now() + interval '1 hour' \
             WHERE chunk_seq = $1 RETURNING chunk_seq"
                .to_string(),
            vec![seq.into()],
        )
        .await
        .unwrap();
        let renewed = forget_requested_at(&repo, seq).await;

        assert_eq!(repo.withdraw(meta.id).await.unwrap(), Some(seq));
        assert_eq!(forget_requested_at(&repo, seq).await, renewed, "withdraw");
        assert_eq!(
            repo.withdraw_merge(meta.id).await.unwrap(),
            MergeWithdrawal::Withdrawn(seq)
        );
        assert_eq!(
            forget_requested_at(&repo, seq).await,
            renewed,
            "withdraw_merge"
        );
        let intent = repo.record_index_intent(seq).await.unwrap();
        assert!(!repo.finish_index_write(seq, intent, true).await.unwrap());
        assert_eq!(
            forget_requested_at(&repo, seq).await,
            renewed,
            "finish_index_write"
        );
        repo.record_index_intent(seq).await.unwrap();
        pass_intent_deadlines(&repo).await;
        assert_eq!(repo.settle_abandoned_index_intents().await.unwrap(), 1);
        assert_eq!(
            forget_requested_at(&repo, seq).await,
            renewed,
            "settle_abandoned_index_intents"
        );
    }

    /// Two reindexers writing one chunk at once each settle only their own
    /// write intent. The first to finish, with the chunk still live, leaves
    /// the other's in place; the chunk is withdrawn and its forget runs
    /// before the other's rows land, and that reindexer stops before it
    /// settles. Its intent still turns into a forget request once its
    /// deadline passes.
    #[tokio::test]
    #[serial_test::serial]
    async fn each_write_attempt_settles_only_its_own_intent() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping write intent test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("write intent test database setup failed: {error}"),
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let meta = test_chunk_meta(990_015, "container-write-intent-twice");
        let seq = repo.insert(&meta).await.unwrap();
        let first = repo.record_index_intent(seq).await.unwrap();
        let second = repo.record_index_intent(seq).await.unwrap();
        assert_ne!(first, second);
        assert!(repo.finish_index_write(seq, first, true).await.unwrap());

        assert_eq!(repo.withdraw(meta.id).await.unwrap(), Some(seq));
        let at = repo.forget_clock().await.unwrap();
        repo.resolve_forgets(&[seq], at).await.unwrap();
        assert!(!repo.pending_forgets(10).await.unwrap().contains(&seq));

        pass_intent_deadlines(&repo).await;
        assert_eq!(repo.settle_abandoned_index_intents().await.unwrap(), 1);
        assert!(
            repo.pending_forgets(10).await.unwrap().contains(&seq),
            "the second write's rows are still owed a forget"
        );
    }

    /// How the forget sweeper of the release before write intents picks
    /// its work: every backlog row, whatever its time and whether or not
    /// its chunk is live.
    const OLDER_RELEASE_FORGET_SWEEP: &str =
        "SELECT chunk_seq FROM log_line_forget_backlog ORDER BY requested_at ASC LIMIT 100";

    async fn older_release_forget_sweep(repo: &ManifestRepo) -> Vec<i64> {
        repo.query_all(OLDER_RELEASE_FORGET_SWEEP.to_string(), vec![])
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get::<i64>("", "chunk_seq").unwrap())
            .collect()
    }

    /// Moves every write intent's deadline into the past.
    async fn pass_intent_deadlines(repo: &ManifestRepo) {
        repo.query_all(
            "UPDATE log_line_index_intents SET deadline = now() - interval '1 minute' \
             RETURNING chunk_seq"
                .to_string(),
            vec![],
        )
        .await
        .unwrap();
    }

    /// A reindex write's intent for a chunk that is still live is never
    /// handed to a forget sweep, which would hide the live chunk's lines:
    /// not to this release's before or after its deadline (past it, it is
    /// dropped), and not to an older release's, which forgets every request
    /// it finds, during a rolling upgrade or after a rollback.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_live_chunks_write_intent_is_dropped_not_forgotten() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping write intent test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("write intent test database setup failed: {error}"),
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let seq = repo
            .insert(&test_chunk_meta(990_012, "container-write-intent"))
            .await
            .unwrap();
        repo.record_index_intent(seq).await.unwrap();
        assert!(!repo.pending_forgets(10).await.unwrap().contains(&seq));
        assert!(
            !older_release_forget_sweep(&repo).await.contains(&seq),
            "an older release's sweep never sees a write intent"
        );
        assert_eq!(repo.settle_abandoned_index_intents().await.unwrap(), 0);

        // Its deadline passes with the chunk still live.
        pass_intent_deadlines(&repo).await;
        assert!(!older_release_forget_sweep(&repo).await.contains(&seq));
        assert_eq!(repo.settle_abandoned_index_intents().await.unwrap(), 1);
        assert!(
            !repo.pending_forgets(10).await.unwrap().contains(&seq),
            "a live chunk is never forgotten"
        );
        assert!(!older_release_forget_sweep(&repo).await.contains(&seq));
        assert_eq!(repo.forget_backlog_size().await.unwrap(), 0);
        assert_eq!(repo.settle_abandoned_index_intents().await.unwrap(), 0);
    }

    /// A write intent whose reindexer never settled it, for a chunk
    /// withdrawn meanwhile, becomes a forget request once its deadline
    /// passes, made after any rows of that write landed.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_abandoned_write_intent_of_a_withdrawn_chunk_is_forgotten() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping write intent test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("write intent test database setup failed: {error}"),
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let meta = test_chunk_meta(990_013, "container-write-intent-withdrawn");
        let seq = repo.insert(&meta).await.unwrap();
        repo.record_index_intent(seq).await.unwrap();
        // The withdrawal's own forget runs and is confirmed before the
        // write lands.
        assert_eq!(repo.withdraw(meta.id).await.unwrap(), Some(seq));
        let at = repo.forget_clock().await.unwrap();
        repo.resolve_forgets(&[seq], at).await.unwrap();
        assert!(!repo.pending_forgets(10).await.unwrap().contains(&seq));

        assert_eq!(repo.settle_abandoned_index_intents().await.unwrap(), 0);
        pass_intent_deadlines(&repo).await;
        assert_eq!(repo.settle_abandoned_index_intents().await.unwrap(), 1);
        assert!(
            repo.pending_forgets(10).await.unwrap().contains(&seq),
            "the rows the write may have landed are still owed a forget"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn has_unindexed_sees_a_chunk_until_it_is_indexed() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let project_id = 990_011;
        let meta = test_chunk_meta(project_id, "container-unindexed");
        let seq = repo.insert(&meta).await.unwrap();

        let mut q = query(LogAccessScope::Allowed {
            project_ids: vec![project_id],
            external_service_ids: vec![],
        });
        q.start_time = meta.started_at - chrono::Duration::hours(1);
        q.end_time = meta.ended_at + chrono::Duration::hours(1);
        assert!(
            repo.has_unindexed(&q).await.unwrap(),
            "a new chunk is not indexed"
        );

        let mut other = q.clone();
        other.scope = LogAccessScope::Allowed {
            project_ids: vec![project_id + 1],
            external_service_ids: vec![],
        };
        assert!(
            !repo.has_unindexed(&other).await.unwrap(),
            "another project's chunk does not count"
        );
        let mut later = q.clone();
        later.start_time = meta.ended_at + chrono::Duration::hours(2);
        later.end_time = meta.ended_at + chrono::Duration::hours(3);
        assert!(
            !repo.has_unindexed(&later).await.unwrap(),
            "outside the window"
        );

        repo.mark_indexed(seq).await.unwrap();
        assert!(!repo.has_unindexed(&q).await.unwrap(), "indexed now");
    }

    /// The forget backlog round trip a `ForgetSweeper` relies on: enqueue is
    /// idempotent, `pending_forgets` returns oldest-first, a failure keeps
    /// the row and records why, and only `resolve_forgets` ever removes one.
    #[tokio::test]
    #[serial_test::serial]
    async fn forget_backlog_enqueue_fail_resolve_round_trip() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let repo = ManifestRepo::new(db.connection_arc());

        // Unique, out-of-range sequence numbers so this test never collides
        // with another test's or a real chunk's seq in the shared schema.
        let (a, b) = (-900_001_i64, -900_002_i64);

        repo.enqueue_forget(&[a]).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        repo.enqueue_forget(&[b]).await.unwrap();
        // Re-enqueuing `a` must not disturb its position or reset anything.
        repo.enqueue_forget(&[a]).await.unwrap();
        assert_eq!(repo.forget_backlog_size().await.unwrap(), 2);

        let pending = repo.pending_forgets(10).await.unwrap();
        assert_eq!(
            pending
                .iter()
                .filter(|s| **s == a || **s == b)
                .collect::<Vec<_>>(),
            vec![&a, &b],
            "oldest-first"
        );

        repo.record_forget_failure(&[a], "simulated ClickHouse timeout")
            .await
            .unwrap();
        assert_eq!(
            repo.forget_backlog_size().await.unwrap(),
            2,
            "a failure keeps the row, it does not drop it"
        );

        let at = repo.forget_clock().await.unwrap();
        repo.resolve_forgets(&[a], at).await.unwrap();
        let remaining = repo.pending_forgets(10).await.unwrap();
        assert!(!remaining.contains(&a), "resolved entries are gone");
        assert!(remaining.contains(&b), "unresolved entries survive");

        let at = repo.forget_clock().await.unwrap();
        repo.resolve_forgets(&[b], at).await.unwrap();
        let remaining = repo.pending_forgets(10).await.unwrap();
        assert!(!remaining.contains(&a) && !remaining.contains(&b));
    }

    /// A call site enqueues best-effort before attempting the immediate
    /// forget — if that enqueue itself fails (Postgres blip) there is no
    /// backlog row yet when the immediate forget also fails. This is the one
    /// path that must not lose the retry: `record_forget_failure` has to
    /// create its own row rather than assume one already exists.
    #[tokio::test]
    #[serial_test::serial]
    async fn record_forget_failure_creates_the_row_when_enqueue_never_ran() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let repo = ManifestRepo::new(db.connection_arc());
        let seq = -900_003_i64;

        assert!(!repo.pending_forgets(1000).await.unwrap().contains(&seq));

        repo.record_forget_failure(&[seq], "simulated: enqueue and forget both failed")
            .await
            .unwrap();

        assert!(
            repo.pending_forgets(1000).await.unwrap().contains(&seq),
            "the failure must be durably queued even though nothing enqueued it first"
        );

        let at = repo.forget_clock().await.unwrap();
        repo.resolve_forgets(&[seq], at).await.unwrap();
    }
}
