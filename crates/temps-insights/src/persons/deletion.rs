// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deleting a person as a unit (ADR-126 D3).
//!
//! A request queues a row in `analytics_person_deletions`; a background
//! worker leases one job at a time and deletes the person's visitors in
//! committed batches:
//!
//! - their `events` (PostgreSQL, and the ClickHouse copies when the replica
//!   is enabled, deleted before the PostgreSQL batch commits so a failure
//!   rolls the batch back for retry);
//! - their replays, through the visitor's `ON DELETE CASCADE`;
//! - the visitor rows. Error events and request logs keep their rows with the
//!   visitor link cleared by the existing `ON DELETE SET NULL`.
//!
//! The job never stores the user id, only its SHA-256, which the worker also
//! uses to catch visitors identified after the request. A crashed worker's
//! lease expires and another pass resumes; a job that fails five times is
//! marked `failed` with its last error.

use std::sync::Arc;
use std::time::Duration as StdDuration;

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
/// Visitors deleted per transaction.
const BATCH_VISITORS: usize = 50;
/// Attempts before a job is marked failed.
const MAX_ATTEMPTS: i32 = 5;
/// How long a worker owns a job before another may resume it.
const LEASE_SECS: i64 = 600;
/// Same bound the visitor retention job uses for compressed chunks.
const DECOMPRESSION_LIMIT: i64 = 500_000;
const POLL_INTERVAL: StdDuration = StdDuration::from_secs(10);
const CLICKHOUSE_TIMEOUT: StdDuration = StdDuration::from_secs(120);

pub fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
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
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
}

const JOB_COLUMNS: &str = "id, project_id, subject_kind, user_id_sha256, visitor_ids, status, \
     visitors_deleted, events_deleted, replays_deleted, attempts, last_error, created_at, \
     started_at, completed_at";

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

/// What one pass of the worker deleted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeletionProgress {
    pub visitors: i32,
    pub events: i64,
    pub replays: i32,
}

pub struct PersonDeletionService {
    db: Arc<DatabaseConnection>,
    clickhouse: Option<clickhouse::Client>,
}

impl PersonDeletionService {
    pub fn new(db: Arc<DatabaseConnection>, clickhouse: Option<clickhouse::Client>) -> Self {
        Self { db, clickhouse }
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

    /// Lease the oldest open job, if any.
    async fn claim(&self) -> Result<Option<JobRow>, sea_orm::DbErr> {
        let sql = format!(
            "UPDATE analytics_person_deletions SET status = 'running', attempts = attempts + 1, \
                 lease_until = now() + interval '{LEASE_SECS} seconds', \
                 started_at = COALESCE(started_at, now()), updated_at = now() \
             WHERE id = ( \
                 SELECT id FROM analytics_person_deletions \
                 WHERE (status = 'pending' OR (status = 'running' AND lease_until < now())) \
                 ORDER BY created_at LIMIT 1 FOR UPDATE SKIP LOCKED \
             ) RETURNING {JOB_COLUMNS}"
        );
        JobRow::find_by_statement(statement(sql, Binds::default()))
            .one(self.db.as_ref())
            .await
    }

    /// Run at most one job. Returns whether one was found.
    pub async fn run_once(&self) -> Result<bool, InsightsError> {
        let Some(job) = self
            .claim()
            .await
            .map_err(InsightsError::db(0, "claim a person deletion job"))?
        else {
            return Ok(false);
        };
        let outcome = self.execute(&job).await;
        let mut b = Binds::default();
        let id = b.push(job.id);
        let sql = match &outcome {
            Ok(()) => format!(
                "UPDATE analytics_person_deletions SET status = 'completed', lease_until = NULL, \
                     last_error = NULL, completed_at = now(), updated_at = now() WHERE id = {id}"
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
                         last_error = {}, updated_at = now() WHERE id = {id}",
                    b.push(status),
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
        match outcome {
            Ok(()) => info!(
                project_id = job.project_id,
                deletion_id = job.id,
                "Person deletion completed"
            ),
            Err(e) => warn!(
                project_id = job.project_id,
                deletion_id = job.id,
                attempt = job.attempts,
                error = %e,
                "Person deletion pass failed; it will be retried unless attempts are exhausted"
            ),
        }
        Ok(true)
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

    async fn execute(&self, job: &JobRow) -> Result<(), InsightsError> {
        let targets = self.targets(job).await?;
        debug!(
            deletion_id = job.id,
            visitors = targets.len(),
            "Deleting person visitors"
        );
        for batch in targets.chunks(BATCH_VISITORS) {
            let progress = self.delete_batch(job.project_id, batch).await?;
            let mut b = Binds::default();
            let sql = format!(
                "UPDATE analytics_person_deletions SET visitors_deleted = visitors_deleted + {}, \
                     events_deleted = events_deleted + {}, replays_deleted = replays_deleted + {}, \
                     lease_until = now() + interval '{LEASE_SECS} seconds', updated_at = now() \
                 WHERE id = {}",
                b.push(progress.visitors),
                b.push(progress.events),
                b.push(progress.replays),
                b.push(job.id)
            );
            self.db
                .execute(statement(sql, b))
                .await
                .map_err(InsightsError::db(
                    job.project_id,
                    format!("record progress of person deletion {}", job.id),
                ))?;
        }
        Ok(())
    }

    /// Delete one batch of visitors in one transaction.
    pub async fn delete_batch(
        &self,
        project_id: i32,
        visitor_ids: &[i32],
    ) -> Result<DeletionProgress, InsightsError> {
        let op = |what: &str| format!("{what} for {} visitors", visitor_ids.len());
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
            b.push(DECOMPRESSION_LIMIT.to_string())
        );
        txn.execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(
                project_id,
                op("raise the decompression limit"),
            ))?;
        if self.clickhouse.is_some() {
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
            b.push(visitor_ids.to_vec())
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
            b.push(visitor_ids.to_vec())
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
            b.push(visitor_ids.to_vec())
        );
        let visitors = txn
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(project_id, op("delete visitors")))?
            .rows_affected();
        if let Some(client) = &self.clickhouse {
            let pairs: Vec<(i32, i32)> = visitor_ids.iter().map(|id| (project_id, *id)).collect();
            tokio::time::timeout(
                CLICKHOUSE_TIMEOUT,
                temps_analytics_backend::retention::delete_visitor_events(client, &pairs),
            )
            .await
            .map_err(|_| InsightsError::ClickHouse {
                project_id,
                operation: op("delete ClickHouse events"),
                reason: "timed out after 120s; the PostgreSQL batch was rolled back for retry"
                    .into(),
            })?
            .map_err(|e| InsightsError::ClickHouse {
                project_id,
                operation: op("delete ClickHouse events"),
                reason: e.to_string(),
            })?;
        }
        txn.commit()
            .await
            .map_err(InsightsError::db(project_id, op("commit the deletion")))?;
        Ok(DeletionProgress {
            visitors: visitors as i32,
            events: events as i64,
            replays: replays as i32,
        })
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
        let svc = service(db);
        assert!(svc.run_once().await.unwrap());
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
