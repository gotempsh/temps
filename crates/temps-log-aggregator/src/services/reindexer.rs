// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reindexer (ADR-047 §6): brings the ClickHouse line index up to date
//! from the chunks themselves.
//!
//! The index is derived data. Anything with `log_chunks.indexed_at IS NULL`
//! — chunks sealed while ClickHouse was down, chunks sealed before it was
//! configured, chunks written by the compactor — is read from object
//! storage, decoded, and handed to the same [`LineIndexSink`] the writer
//! uses. Newest first, so the explorer's "index current to" watermark
//! moves immediately and old history fills in behind it.
//!
//! Idempotent by construction: `log_lines_index` is a `ReplacingMergeTree`
//! keyed on `(chunk_seq, line_index)`, so re-inserting a chunk that was in
//! fact already indexed (e.g. `mark_indexed` lost a race) collapses on
//! merge.

use std::sync::Arc;

use tracing::{debug, info, warn};

use crate::error::LogAggregatorError;
use crate::index::{IndexOutcome, LineIndexSink};
use crate::services::compactor::{decoded_to_log_line, read_all_lines};
use crate::storage::LogStorage;
use crate::store::manifest::ManifestRepo;

/// Longest one chunk's write to the line index may take before it is given
/// up, well inside the deadline after which the forget sweeper settles its
/// write intent ([`crate::store::manifest::INDEX_WRITE_DEADLINE`]).
const INDEX_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Chunks examined per [`ReindexService::run_once`] call.
pub const DEFAULT_REINDEX_BATCH: u32 = 32;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReindexReport {
    /// Chunks whose rows the index accepted and that are now marked.
    pub indexed: u64,
    /// Lines inserted.
    pub lines: u64,
    /// Chunks that could not be read or inserted (retried next run).
    pub failed: u64,
    /// True when the batch was full, i.e. more work is likely waiting.
    pub more: bool,
}

pub struct ReindexService {
    manifests: Arc<ManifestRepo>,
    storage: Arc<dyn LogStorage>,
    line_index: Arc<dyn LineIndexSink>,
}

impl ReindexService {
    pub fn new(
        manifests: Arc<ManifestRepo>,
        storage: Arc<dyn LogStorage>,
        line_index: Arc<dyn LineIndexSink>,
    ) -> Self {
        Self {
            manifests,
            storage,
            line_index,
        }
    }

    /// Index up to `batch` unindexed chunks, newest first. Returns early
    /// (with `more = false`) when the sink reports itself unavailable, so
    /// the scheduler does not spin against an unconfigured index.
    pub async fn run_once(&self, batch: u32) -> ReindexReport {
        let mut report = ReindexReport::default();
        if self.line_index.unavailable_reason().is_some() {
            return report;
        }

        let page = match self.manifests.unindexed_before_seq(i64::MAX, batch).await {
            Ok(p) => p,
            Err(e) => {
                warn!(error = %e, "reindex: could not list unindexed chunks");
                report.failed += 1;
                return report;
            }
        };
        report.more = page.len() as u32 >= batch;

        for m in page {
            match self.index_one(&m).await {
                Ok(Some(lines)) => {
                    report.indexed += 1;
                    report.lines += lines;
                }
                // Skipped or withdrawn: nothing was indexed or marked.
                Ok(None) => {}
                Err(e) => {
                    warn!(seq = m.seq, storage_key = %m.storage_key, error = %e, "reindex: chunk failed");
                    report.failed += 1;
                }
            }
        }

        if report.indexed > 0 {
            info!(
                indexed = report.indexed,
                lines = report.lines,
                failed = report.failed,
                more = report.more,
                "reindex pass"
            );
        } else {
            debug!(failed = report.failed, "reindex pass: nothing to do");
        }
        report
    }

    /// Index one chunk, returning its line count when the index accepted
    /// it and it is now marked, or `None` when nothing was indexed (an
    /// indexed empty chunk is `Some(0)`).
    async fn index_one(
        &self,
        m: &crate::store::manifest::Manifest,
    ) -> Result<Option<u64>, LogAggregatorError> {
        let decoded = read_all_lines(self.storage.as_ref(), m).await?;
        let count = decoded.len() as u64;
        let lines: Vec<_> = decoded
            .into_iter()
            .map(|l| decoded_to_log_line(&m.labels, l))
            .collect();
        let segments = [Arc::new(lines)];
        // Durable before any row is written: if the chunk is withdrawn
        // while they are, the obligation to forget them outlives a failed
        // liveness check below, or a stop.
        let intent = self.manifests.record_index_intent(m.seq).await?;
        let outcome = match tokio::time::timeout(
            INDEX_WRITE_TIMEOUT,
            self.line_index.index_chunk(m.seq, &m.labels, &segments),
        )
        .await
        {
            Ok(outcome) => outcome?,
            Err(_) => {
                return Err(LogAggregatorError::OperationTimedOut {
                    operation: "write a log chunk's rows to the line index",
                    target: format!("chunk {}", m.seq),
                })
            }
        };
        let rows_written = matches!(outcome, IndexOutcome::Indexed);
        if self
            .manifests
            .finish_index_write(m.seq, intent, rows_written)
            .await?
        {
            return Ok(rows_written.then_some(count));
        }
        if rows_written {
            // Withdrawn or purged while its rows were written: they may have
            // landed after its forget did, so forget it again now (queued for
            // the forget sweeper if this fails).
            info!(
                seq = m.seq,
                storage_key = %m.storage_key,
                "reindex: chunk was deleted while it was indexed; forgetting its rows again"
            );
            self.forget_again(m.seq).await;
        }
        Ok(None)
    }

    /// The immediate attempt at forgetting `seq`, already queued in
    /// `log_line_forget_backlog`: resolves the entry once the index
    /// confirms, records the failure for the forget sweeper otherwise.
    async fn forget_again(&self, seq: i64) {
        let attempted_from = self.manifests.forget_clock().await;
        match self.line_index.forget_chunks(&[seq]).await {
            Ok(()) => {
                let resolved = match attempted_from {
                    Ok(at) => self.manifests.resolve_forgets(&[seq], at).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = resolved {
                    warn!(seq, error = %e, "reindex: forget succeeded but its backlog entry could not be cleared");
                }
            }
            Err(e) => {
                warn!(seq, error = %e, "reindex: forget failed; queued for the forget sweeper to retry");
                if let Err(record_err) = self
                    .manifests
                    .record_forget_failure(&[seq], &e.to_string())
                    .await
                {
                    warn!(seq, error = %record_err, "reindex: could not record the failed forget attempt");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkLabels;
    use crate::index::NoLineIndex;
    use crate::types::{LogLevel, LogLine, LogStream};
    use chrono::Utc;

    /// Answers every `index_chunk` with the same outcome.
    struct FixedOutcome(IndexOutcome);

    #[async_trait::async_trait]
    impl LineIndexSink for FixedOutcome {
        async fn index_chunk(
            &self,
            _seq: i64,
            _labels: &ChunkLabels,
            _segments: &[Arc<Vec<LogLine>>],
        ) -> Result<IndexOutcome, LogAggregatorError> {
            Ok(self.0)
        }

        async fn forget_chunks(&self, _seqs: &[i64]) -> Result<(), LogAggregatorError> {
            Ok(())
        }
    }

    /// Writes a chunk's rows while a compaction pass withdraws it: the
    /// chunk is tombstoned before the write returns, as if the withdrawal's
    /// forget ran (and its index tombstone was reclaimed) before the rows
    /// landed. Records every forget it is asked for.
    struct WithdrawnDuringWrite {
        db: Arc<sea_orm::DatabaseConnection>,
        forgotten: std::sync::Mutex<Vec<i64>>,
    }

    #[async_trait::async_trait]
    impl LineIndexSink for WithdrawnDuringWrite {
        async fn index_chunk(
            &self,
            seq: i64,
            _labels: &ChunkLabels,
            _segments: &[Arc<Vec<LogLine>>],
        ) -> Result<IndexOutcome, LogAggregatorError> {
            use sea_orm::ConnectionTrait;
            self.db
                .execute(sea_orm::Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    "UPDATE log_chunks SET deleted_at = now() WHERE seq = $1",
                    [seq.into()],
                ))
                .await
                .unwrap();
            Ok(IndexOutcome::Indexed)
        }

        async fn forget_chunks(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
            self.forgotten.lock().unwrap().extend_from_slice(seqs);
            Ok(())
        }
    }

    async fn write_chunks(
        storage: Arc<dyn LogStorage>,
        manifests: Arc<ManifestRepo>,
        wal: std::path::PathBuf,
        container: &str,
        chunks: usize,
    ) {
        let writer = crate::services::ChunkWriterService::open_with_index(
            storage,
            manifests,
            Some(wal),
            None,
            Arc::new(NoLineIndex::default()),
        )
        .await
        .unwrap();
        let mut ts = Utc::now() - chrono::Duration::hours(1);
        for chunk in 0..chunks {
            for i in 0..10 {
                ts += chrono::Duration::milliseconds(5);
                writer
                    .write_line(LogLine {
                        ts,
                        stream: LogStream::Stdout,
                        level: LogLevel::Info,
                        msg: format!("chunk {chunk} line {i}"),
                        fields: None,
                        container_id: container.to_string(),
                        service: "svc".into(),
                        env: "prod".into(),
                        project_id: 7,
                        external_service_id: None,
                        deploy_id: Some(1),
                        node_id: None,
                        node_name: None,
                    })
                    .await
                    .unwrap();
            }
            writer.flush_all().await;
        }
    }

    /// Rows written for a chunk that was withdrawn while they were being
    /// written may land after its forget: the chunk is forgotten again, and
    /// is neither marked nor counted as indexed.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_chunk_withdrawn_during_its_write_is_forgotten_again() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping reindex test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("reindex test database setup failed: {error}"),
        };
        let tmp = tempfile::tempdir().unwrap();
        let storage: Arc<dyn LogStorage> =
            Arc::new(crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap());
        let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
        write_chunks(
            storage.clone(),
            manifests.clone(),
            tmp.path().join("wal"),
            "reindex-withdrawn-write-01",
            1,
        )
        .await;
        let seq = manifests.unindexed_before_seq(i64::MAX, 10).await.unwrap()[0].seq;

        let sink = Arc::new(WithdrawnDuringWrite {
            db: db.connection_arc(),
            forgotten: std::sync::Mutex::new(Vec::new()),
        });
        let report = ReindexService::new(manifests.clone(), storage, sink.clone())
            .run_once(DEFAULT_REINDEX_BATCH)
            .await;
        assert_eq!(
            (report.indexed, report.lines, report.failed),
            (0, 0, 0),
            "{report:?}"
        );
        assert_eq!(*sink.forgotten.lock().unwrap(), [seq], "forgotten again");
        assert!(
            manifests.pending_forgets(10).await.unwrap().is_empty(),
            "the confirmed forget leaves nothing queued"
        );
    }

    /// Writes a chunk's rows while it is withdrawn, then leaves the database
    /// refusing every update of `log_chunks`, so the reindexer's check of
    /// the chunk after its write fails.
    struct WithdrawnThenDatabaseFails {
        db: Arc<sea_orm::DatabaseConnection>,
    }

    #[async_trait::async_trait]
    impl LineIndexSink for WithdrawnThenDatabaseFails {
        async fn index_chunk(
            &self,
            seq: i64,
            _labels: &ChunkLabels,
            _segments: &[Arc<Vec<LogLine>>],
        ) -> Result<IndexOutcome, LogAggregatorError> {
            use sea_orm::ConnectionTrait;
            self.db
                .execute(sea_orm::Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    "UPDATE log_chunks SET deleted_at = now() WHERE seq = $1",
                    [seq.into()],
                ))
                .await
                .unwrap();
            self.db
                .execute_unprepared(
                    "CREATE FUNCTION test_refuse_chunk_update() RETURNS trigger \
                     LANGUAGE plpgsql AS \
                     $$ BEGIN RAISE EXCEPTION 'test: log_chunks unavailable'; END $$; \
                     CREATE TRIGGER test_refuse_chunk_update BEFORE UPDATE ON log_chunks \
                     FOR EACH STATEMENT EXECUTE FUNCTION test_refuse_chunk_update()",
                )
                .await
                .unwrap();
            Ok(IndexOutcome::Indexed)
        }

        async fn forget_chunks(&self, _seqs: &[i64]) -> Result<(), LogAggregatorError> {
            Ok(())
        }
    }

    /// Rows written for a chunk withdrawn meanwhile must be forgotten even
    /// when the check after the write fails: the intent recorded before the
    /// write stays, and once its deadline passes the forget sweeper turns it
    /// into a forget request, since the chunk is not live.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_failed_check_after_the_write_keeps_the_forget_owed() {
        use sea_orm::ConnectionTrait;
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping reindex test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("reindex test database setup failed: {error}"),
        };
        let tmp = tempfile::tempdir().unwrap();
        let storage: Arc<dyn LogStorage> =
            Arc::new(crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap());
        let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
        write_chunks(
            storage.clone(),
            manifests.clone(),
            tmp.path().join("wal"),
            "reindex-check-fails-00001",
            1,
        )
        .await;
        let seq = manifests.unindexed_before_seq(i64::MAX, 10).await.unwrap()[0].seq;

        let report = ReindexService::new(
            manifests.clone(),
            storage,
            Arc::new(WithdrawnThenDatabaseFails {
                db: db.connection_arc(),
            }),
        )
        .run_once(DEFAULT_REINDEX_BATCH)
        .await;
        let conn = db.connection_arc();
        conn.execute_unprepared(
            "DROP TRIGGER test_refuse_chunk_update ON log_chunks; \
             DROP FUNCTION test_refuse_chunk_update()",
        )
        .await
        .unwrap();
        assert_eq!((report.indexed, report.failed), (0, 1), "{report:?}");
        assert!(
            !manifests.pending_forgets(10).await.unwrap().contains(&seq),
            "not due while a write may still land"
        );

        // The write's deadline passes, and the sweeper settles its intent.
        conn.execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "UPDATE log_line_index_intents \
             SET deadline = now() - interval '1 minute' WHERE chunk_seq = $1",
            [seq.into()],
        ))
        .await
        .unwrap();
        assert_eq!(manifests.settle_abandoned_index_intents().await.unwrap(), 1);
        assert!(
            manifests.pending_forgets(10).await.unwrap().contains(&seq),
            "the withdrawn chunk's late rows are still owed a forget"
        );
    }

    /// A chunk the index declines (withdrawn while it was read) is neither
    /// counted as indexed nor marked, so it is not reported as progress.
    #[tokio::test]
    #[serial_test::serial]
    async fn withdrawn_chunks_are_not_counted_as_indexed() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping reindex test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("reindex test database setup failed: {error}"),
        };
        let tmp = tempfile::tempdir().unwrap();
        let storage: Arc<dyn LogStorage> =
            Arc::new(crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap());
        let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
        write_chunks(
            storage.clone(),
            manifests.clone(),
            tmp.path().join("wal"),
            "reindex-withdrawn-0000001",
            2,
        )
        .await;

        let withdrawn = ReindexService::new(
            manifests.clone(),
            storage.clone(),
            Arc::new(FixedOutcome(IndexOutcome::Withdrawn)),
        )
        .run_once(DEFAULT_REINDEX_BATCH)
        .await;
        assert_eq!(
            (withdrawn.indexed, withdrawn.lines, withdrawn.failed),
            (0, 0, 0),
            "{withdrawn:?}"
        );

        let indexed = ReindexService::new(
            manifests,
            storage,
            Arc::new(FixedOutcome(IndexOutcome::Indexed)),
        )
        .run_once(DEFAULT_REINDEX_BATCH)
        .await;
        assert_eq!(
            (indexed.indexed, indexed.lines, indexed.failed),
            (2, 20, 0),
            "{indexed:?}"
        );
    }
}
