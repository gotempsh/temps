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
//! 3. deletes the visitors' `events`, their replays (through the visitor's
//!    `ON DELETE CASCADE`) and the visitor rows;
//! 4. records its progress and, when the ClickHouse replica is enabled, the
//!    visitors whose replica copies still have to be purged.
//!
//! The ClickHouse purge runs after the commit, outside the delivery fence,
//! so a slow replica never blocks event delivery for every project. A purge
//! that fails stays recorded on the job and runs first on the next pass.
//!
//! A batch that hits TimescaleDB's decompression limit on compressed chunks
//! is halved and retried; a single visitor over the limit is retried with the
//! limit lifted, since a data-subject deletion cannot skip anyone. A failed
//! pass returns the job to `pending` with an exponential `retry_after` (30
//! seconds doubling up to one hour); after five attempts it is `failed` with
//! its last error.
//!
//! The job never stores the user id, only its SHA-256, which the worker also
//! uses to catch visitors identified after the request. A crashed worker's
//! lease expires and another pass resumes.

use std::sync::Arc;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, FromQueryResult, TransactionTrait};
use sha2::{Digest, Sha256};
use tracing::{debug, error, info, warn};

use super::service::PersonKey;
use super::types::*;
use crate::common::{normalize_page, statement, Binds};
use crate::error::InsightsError;

/// Visitors resolved and stored with a request.
const MAX_REQUEST_VISITORS: i64 = 10_000;
/// Visitors deleted per transaction, before any halving.
const BATCH_VISITORS: usize = 50;
/// Visitors per ClickHouse purge statement.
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
}

/// The ClickHouse replica of `events`.
pub struct ClickHouseReplica {
    client: clickhouse::Client,
}

impl ClickHouseReplica {
    pub fn new(client: clickhouse::Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl ReplicaPurge for ClickHouseReplica {
    async fn purge_visitors(
        &self,
        project_id: i32,
        visitor_ids: &[i32],
    ) -> Result<(), InsightsError> {
        let operation = format!(
            "delete ClickHouse events for {} visitors",
            visitor_ids.len()
        );
        let pairs: Vec<(i32, i32)> = visitor_ids.iter().map(|id| (project_id, *id)).collect();
        tokio::time::timeout(
            CLICKHOUSE_TIMEOUT,
            temps_analytics_backend::retention::delete_visitor_events(&self.client, &pairs),
        )
        .await
        .map_err(|_| InsightsError::ClickHouse {
            project_id,
            operation: operation.clone(),
            reason: "timed out after 120s; the purge is retried on the next pass".into(),
        })?
        .map_err(|e| InsightsError::ClickHouse {
            project_id,
            operation,
            reason: e.to_string(),
        })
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
    attempts: i32,
    last_error: Option<String>,
    retry_after: Option<DateTime<Utc>>,
    replica_pending: Vec<i32>,
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
}

const JOB_COLUMNS: &str = "id, project_id, subject_kind, user_id_sha256, visitor_ids, status, \
     visitors_deleted, events_deleted, replays_deleted, attempts, last_error, retry_after, \
     replica_pending, created_at, started_at, completed_at";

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
            attempts: self.attempts,
            last_error: self.last_error,
            retry_after: self.retry_after,
            replica_visitors_pending: self.replica_pending.len() as i32,
            created_at: self.created_at,
            started_at: self.started_at,
            completed_at: self.completed_at,
        }
    }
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
}

/// What one batch deleted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeletionProgress {
    pub visitors: i32,
    pub events: i64,
    pub replays: i32,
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
        }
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
        let mut b = Binds::default();
        let p = b.push(project_id);
        let (kind, hash, condition) = match key {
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
        Ok(row.into_response())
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
                     retry_after = NULL, last_error = NULL, completed_at = now(), updated_at = now() \
                 WHERE id = {id}"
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
                         last_error = {}, updated_at = now() WHERE id = {id}",
                    b.push(status),
                    b.push(backoff_secs(job.attempts) as f64),
                    b.push(message)
                )
            }
        };
        self.db
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(
                job.project_id,
                format!("record the outcome of person deletion {}", job.id),
            ))?;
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

    /// Every visitor the job covers now: the stored ids still present, plus
    /// visitors identified with the same user id since the request.
    async fn targets(&self, job: &JobRow) -> Result<Vec<i32>, InsightsError> {
        let mut b = Binds::default();
        let p = b.push(job.project_id);
        let ids = b.push(job.visitor_ids.clone());
        let by_hash = match &job.user_id_sha256 {
            Some(hash) => format!(
                " OR (user_id IS NOT NULL AND encode(sha256(convert_to(user_id, 'UTF8')), 'hex') = {})",
                b.push(hash.clone())
            ),
            None => String::new(),
        };
        let sql = format!(
            "SELECT id FROM visitor WHERE project_id = {p} AND (id = ANY({ids}::int4[]){by_hash}) ORDER BY id"
        );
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
        let mut size = BATCH_VISITORS;
        let mut lifted = false;
        while !rest.is_empty() {
            let take = size.min(rest.len());
            let batch = &rest[..take];
            // 0 disables TimescaleDB's limit.
            let limit = if lifted { 0 } else { self.decompression_limit };
            match self.delete_batch(job, batch, limit).await {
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

    /// Delete one batch of visitors in one transaction, recording progress
    /// and the replica purge still owed in the same commit.
    async fn delete_batch(
        &self,
        job: &JobRow,
        visitor_ids: &[i32],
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
        // the foreign key until this transaction ends, then fails.
        let mut b = Binds::default();
        let sql = format!(
            "SELECT id FROM visitor WHERE project_id = {} AND id = ANY({}::int4[]) ORDER BY id FOR UPDATE",
            b.push(project_id),
            b.push(visitor_ids.to_vec())
        );
        let locked: Vec<i32> = IdRow::find_by_statement(statement(sql, b))
            .all(&txn)
            .await
            .map_err(InsightsError::db(project_id, op("lock visitors")))?
            .into_iter()
            .map(|r| r.id)
            .collect();
        if locked.is_empty() {
            return Ok(DeletionProgress::default());
        }
        if self.replica.is_some() {
            temps_analytics_backend::retention::lock_event_delivery(&txn, true)
                .await
                .map_err(InsightsError::db(
                    project_id,
                    op("fence ClickHouse delivery"),
                ))?;
        }
        let mut b = Binds::default();
        let sql = format!(
            "SELECT COUNT(*)::bigint AS count FROM session_replay_sessions WHERE project_id = {} AND visitor_id = ANY({}::int4[])",
            b.push(project_id),
            b.push(locked.clone())
        );
        let replays = CountRow::find_by_statement(statement(sql, b))
            .one(&txn)
            .await
            .map_err(InsightsError::db(project_id, op("count replays")))?
            .map_or(0, |r| r.count);
        let mut b = Binds::default();
        let sql = format!(
            "DELETE FROM events WHERE project_id = {} AND visitor_id = ANY({}::int4[])",
            b.push(project_id),
            b.push(locked.clone())
        );
        let events = txn
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(project_id, op("delete events")))?
            .rows_affected();
        let mut b = Binds::default();
        let sql = format!(
            "DELETE FROM visitor WHERE project_id = {} AND id = ANY({}::int4[])",
            b.push(project_id),
            b.push(locked.clone())
        );
        let visitors = txn
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(project_id, op("delete visitors")))?
            .rows_affected();
        let progress = DeletionProgress {
            visitors: visitors as i32,
            events: events as i64,
            replays: replays as i32,
        };
        let owed: Vec<i32> = if self.replica.is_some() {
            locked
        } else {
            Vec::new()
        };
        let mut b = Binds::default();
        let sql = format!(
            "UPDATE analytics_person_deletions SET visitors_deleted = visitors_deleted + {}, \
                 events_deleted = events_deleted + {}, replays_deleted = replays_deleted + {}, \
                 replica_pending = ARRAY(SELECT DISTINCT v FROM unnest(replica_pending || {}::int4[]) AS v), \
                 lease_until = now() + interval '{LEASE_SECS} seconds', updated_at = now() \
             WHERE id = {}",
            b.push(progress.visitors),
            b.push(progress.events),
            b.push(progress.replays),
            b.push(owed),
            b.push(job.id)
        );
        txn.execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(project_id, op("record progress")))?;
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
            "SELECT replica_pending FROM analytics_person_deletions WHERE id = {}",
            b.push(job.id)
        );
        let pending = PendingRow::find_by_statement(statement(sql, b))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                job.project_id,
                format!("load the replica purge owed by person deletion {}", job.id),
            ))?
            .map(|r| r.replica_pending)
            .unwrap_or_default();
        for chunk in pending.chunks(PURGE_VISITORS) {
            replica.purge_visitors(job.project_id, chunk).await?;
            let mut b = Binds::default();
            let sql = format!(
                "UPDATE analytics_person_deletions \
                 SET replica_pending = ARRAY(SELECT v FROM unnest(replica_pending) AS v WHERE v <> ALL({}::int4[])), \
                     updated_at = now() \
                 WHERE id = {}",
                b.push(chunk.to_vec()),
                b.push(job.id)
            );
            self.db
                .execute(statement(sql, b))
                .await
                .map_err(InsightsError::db(
                    job.project_id,
                    format!("record the replica purge of person deletion {}", job.id),
                ))?;
        }
        Ok(())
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
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::collections::BTreeMap;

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
            ("attempts".to_string(), 1.into()),
            ("last_error".to_string(), Option::<String>::None.into()),
            (
                "retry_after".to_string(),
                Option::<DateTime<Utc>>::None.into(),
            ),
            ("replica_pending".to_string(), Vec::<i32>::new().into()),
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
            .append_query_results([vec![
                BTreeMap::from([("id".to_string(), sea_orm::Value::from(10))]),
                BTreeMap::from([("id".to_string(), sea_orm::Value::from(11))]),
            ]])
            // replay count
            .append_query_results([vec![BTreeMap::from([(
                "count".to_string(),
                sea_orm::Value::from(2i64),
            )])]])
            .append_exec_results([
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }, // set_config
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 40,
                }, // events
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 2,
                }, // visitors
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }, // progress
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }, // completed
            ]);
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
