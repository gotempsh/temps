// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Retention for `otel_trace_summaries`, a plain table no TimescaleDB policy expires: swept in bounded batches on the window of the `otel_spans` retention policy, once the chunks holding a summary's spans are dropped.

use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use crate::error::{db_err_kind, OtelError};
use crate::storage::StorageResult;

/// How much one pass may delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceSummaryRetentionLimits {
    /// Rows per `DELETE` statement.
    pub batch_size: i64,
    /// Statements per pass.
    pub max_batches: usize,
}

impl Default for TraceSummaryRetentionLimits {
    fn default() -> Self {
        // At most one million rows per hourly pass, 5,000 per statement.
        Self {
            batch_size: 5_000,
            max_batches: 200,
        }
    }
}

/// What one pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceSummaryRetentionPass {
    /// The cut applied by the last batch, or `None` when `otel_spans` has no retention policy.
    pub cutoff: Option<DateTime<Utc>>,
    /// Summaries deleted.
    pub deleted: u64,
    /// False when the pass stopped at `max_batches` with rows left to delete.
    pub complete: bool,
}

fn storage_error(operation: &str, error: sea_orm::DbErr) -> OtelError {
    OtelError::Storage {
        message: format!("otel_trace_summaries retention: {operation}: {error}"),
        kind: db_err_kind(&error),
    }
}

/// The instant before which a summary may go: the `otel_spans` retention policy's cut, held back to the
/// start of the oldest `otel_spans` chunk still stored, so a summary never goes while its spans remain.
///
/// TimescaleDB drops whole chunks on its own schedule, so spans outlive `drop_after` by up to a chunk
/// interval plus the job interval, and a paused policy drops nothing. A summary deleted on the policy
/// alone would be lost for good if the retention were then lengthened while its spans were still stored.
pub async fn span_retention_cutoff(
    db: &DatabaseConnection,
) -> StorageResult<Option<DateTime<Utc>>> {
    let installed = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT to_regclass('timescaledb_information.jobs') IS NOT NULL AS present".to_string(),
        ))
        .await
        .map_err(|e| storage_error("check for the TimescaleDB jobs view", e))?
        .and_then(|row| row.try_get::<bool>("", "present").ok())
        .unwrap_or(false);
    if !installed {
        return Ok(None);
    }
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT LEAST( \
                 now() - (j.config ->> 'drop_after')::interval, \
                 (SELECT min(c.range_start) FROM timescaledb_information.chunks c \
                  WHERE c.hypertable_schema = j.hypertable_schema \
                    AND c.hypertable_name = j.hypertable_name) \
             ) AS cutoff \
             FROM timescaledb_information.jobs j \
             WHERE j.proc_name = 'policy_retention' \
               AND j.hypertable_schema = current_schema() \
               AND j.hypertable_name = 'otel_spans' \
             ORDER BY j.job_id \
             LIMIT 1"
                .to_string(),
        ))
        .await
        .map_err(|e| storage_error("read the otel_spans retention policy", e))?;
    match row {
        Some(row) => row
            .try_get::<Option<DateTime<Utc>>>("", "cutoff")
            .map_err(|e| storage_error("decode the otel_spans retention cutoff", e)),
        None => Ok(None),
    }
}

/// Delete the summaries whose newest span is older than the `otel_spans` retention.
pub async fn sweep_trace_summaries(
    db: &DatabaseConnection,
    limits: TraceSummaryRetentionLimits,
) -> StorageResult<TraceSummaryRetentionPass> {
    let batch_size = limits.batch_size.max(1);
    let mut deleted = 0u64;
    let mut applied = None;
    for _ in 0..limits.max_batches {
        // Re-read before every batch, so a retention change or a chunk drop during the pass is followed.
        let Some(cutoff) = span_retention_cutoff(db).await? else {
            return Ok(TraceSummaryRetentionPass {
                cutoff: None,
                deleted,
                complete: true,
            });
        };
        applied = Some(cutoff);
        // The DELETE repeats the age test, so a summary a late span refreshed after the scan is kept.
        let result = db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "DELETE FROM otel_trace_summaries s \
                 USING (SELECT project_id, trace_id FROM otel_trace_summaries \
                        WHERE last_span_start_time < $1 AND start_time < $1 \
                        ORDER BY last_span_start_time \
                        LIMIT $2) old \
                 WHERE s.project_id = old.project_id AND s.trace_id = old.trace_id \
                   AND s.last_span_start_time < $1 AND s.start_time < $1",
                [cutoff.into(), batch_size.into()],
            ))
            .await
            .map_err(|e| storage_error("delete a batch of expired summaries", e))?;
        let rows = result.rows_affected();
        deleted += rows;
        if rows < batch_size.unsigned_abs() {
            return Ok(TraceSummaryRetentionPass {
                cutoff: applied,
                deleted,
                complete: true,
            });
        }
    }
    Ok(TraceSummaryRetentionPass {
        cutoff: applied,
        deleted,
        complete: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_test_utils::TestDatabase;

    async fn database() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error) => {
                println!("Docker/TestDatabase not available, skipping test: {error}");
                None
            }
        }
    }

    async fn set_span_retention(db: &DatabaseConnection, days: u32) {
        db.execute_unprepared(&format!(
            "SELECT remove_retention_policy('otel_spans', if_exists => true); \
             SELECT add_retention_policy('otel_spans', INTERVAL '{days} days')"
        ))
        .await
        .expect("replace the otel_spans retention policy");
    }

    async fn insert_summary(db: &DatabaseConnection, trace_id: &str, age_days: i64) {
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO otel_trace_summaries (project_id, trace_id, start_time, last_span_start_time) \
             VALUES (1, $1, now() - make_interval(days => $2::int), now() - make_interval(days => $2::int))",
            [trace_id.into(), (age_days as i32).into()],
        ))
        .await
        .expect("insert a summary");
    }

    async fn trace_ids(db: &DatabaseConnection) -> Vec<String> {
        db.query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT trace_id FROM otel_trace_summaries ORDER BY trace_id".to_string(),
        ))
        .await
        .expect("list summaries")
        .into_iter()
        .map(|row| row.try_get::<String>("", "trace_id").expect("trace_id"))
        .collect()
    }

    /// A summary past the span retention goes, a recent one stays, and the cut follows the configured policy.
    #[tokio::test]
    async fn summaries_follow_the_configured_span_retention() {
        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.db.as_ref();
        insert_summary(db, "old", 40).await;
        insert_summary(db, "middle", 10).await;
        insert_summary(db, "recent", 1).await;

        set_span_retention(db, 30).await;
        let pass = sweep_trace_summaries(db, TraceSummaryRetentionLimits::default())
            .await
            .unwrap();
        assert_eq!(pass.deleted, 1);
        assert!(pass.complete);
        assert!(pass.cutoff.is_some());
        assert_eq!(trace_ids(db).await, vec!["middle", "recent"]);

        // Lowering the configured retention moves the cut.
        set_span_retention(db, 7).await;
        let pass = sweep_trace_summaries(db, TraceSummaryRetentionLimits::default())
            .await
            .unwrap();
        assert_eq!(pass.deleted, 1);
        assert_eq!(trace_ids(db).await, vec!["recent"]);
    }

    /// Without a retention policy on `otel_spans` the spans never expire, so neither do their summaries.
    #[tokio::test]
    async fn no_span_retention_policy_keeps_every_summary() {
        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.db.as_ref();
        insert_summary(db, "ancient", 4000).await;
        db.execute_unprepared("SELECT remove_retention_policy('otel_spans', if_exists => true)")
            .await
            .unwrap();

        let pass = sweep_trace_summaries(db, TraceSummaryRetentionLimits::default())
            .await
            .unwrap();
        assert_eq!(pass.cutoff, None);
        assert_eq!(pass.deleted, 0);
        assert_eq!(trace_ids(db).await, vec!["ancient"]);
    }

    /// A backlog larger than one batch is drained batch by batch, and a pass stops at its batch limit.
    #[tokio::test]
    async fn a_backlog_is_deleted_in_bounded_batches() {
        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.db.as_ref();
        set_span_retention(db, 7).await;
        db.execute_unprepared(
            "INSERT INTO otel_trace_summaries (project_id, trace_id, start_time, last_span_start_time) \
             SELECT 1, 'old-' || n, now() - INTERVAL '30 days', now() - INTERVAL '30 days' \
             FROM generate_series(1, 25) AS n",
        )
        .await
        .unwrap();
        insert_summary(db, "recent", 1).await;

        let limits = TraceSummaryRetentionLimits {
            batch_size: 10,
            max_batches: 2,
        };
        let pass = sweep_trace_summaries(db, limits).await.unwrap();
        assert_eq!(pass.deleted, 20);
        assert!(!pass.complete);

        let pass = sweep_trace_summaries(db, limits).await.unwrap();
        assert_eq!(pass.deleted, 5);
        assert!(pass.complete);
        assert_eq!(trace_ids(db).await, vec!["recent"]);
    }

    async fn insert_span(db: &DatabaseConnection, trace_id: &str, age_days: i64) {
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO otel_spans (project_id, service_name, trace_id, span_id, name, kind, \
                                     start_time, end_time, duration_ms) \
             VALUES (1, 'svc', $1, $1 || '-root', 'GET /', 'SERVER', \
                     now() - make_interval(days => $2::int), now() - make_interval(days => $2::int), 5)",
            [trace_id.into(), (age_days as i32).into()],
        ))
        .await
        .expect("insert a span");
    }

    /// A summary past the policy whose spans are still stored stays until TimescaleDB drops their chunk,
    /// so lengthening the retention before that keeps both; once the chunk is dropped the summary goes.
    #[tokio::test]
    async fn a_summary_stays_while_its_spans_are_still_stored() {
        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.db.as_ref();
        insert_span(db, "stored", 40).await;
        insert_summary(db, "stored", 40).await;
        insert_summary(db, "recent", 1).await;
        set_span_retention(db, 30).await;

        // The policy says 30 days, but the 40-day-old chunk has not been dropped yet.
        let pass = sweep_trace_summaries(db, TraceSummaryRetentionLimits::default())
            .await
            .unwrap();
        assert_eq!(pass.deleted, 0);
        assert_eq!(trace_ids(db).await, vec!["recent", "stored"]);

        // The policy job drops the chunk; the next pass removes the summary and nothing else.
        db.execute_unprepared("SELECT drop_chunks('otel_spans', older_than => INTERVAL '30 days')")
            .await
            .unwrap();
        let pass = sweep_trace_summaries(db, TraceSummaryRetentionLimits::default())
            .await
            .unwrap();
        assert_eq!(pass.deleted, 1);
        assert_eq!(trace_ids(db).await, vec!["recent"]);
    }

    /// A summary still waiting for the rebuild (no last span time yet) is judged by its start time.
    #[tokio::test]
    async fn a_summary_without_a_last_span_time_is_kept_while_its_trace_is_recent() {
        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.db.as_ref();
        set_span_retention(db, 7).await;
        db.execute_unprepared(
            "INSERT INTO otel_trace_summaries (project_id, trace_id, start_time) \
             VALUES (1, 'unrebuilt', now() - INTERVAL '1 day')",
        )
        .await
        .unwrap();

        let pass = sweep_trace_summaries(db, TraceSummaryRetentionLimits::default())
            .await
            .unwrap();
        assert_eq!(pass.deleted, 0);
        assert_eq!(trace_ids(db).await, vec!["unrebuilt"]);
    }
}
