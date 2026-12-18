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
        match self
            .line_index
            .index_chunk(m.seq, &m.labels, &segments)
            .await?
        {
            IndexOutcome::Indexed => {
                self.manifests.mark_indexed(m.seq).await?;
                Ok(Some(count))
            }
            // Withdrawn: the chunk is no longer live, so it is not listed
            // again and there is nothing to mark.
            IndexOutcome::Skipped | IndexOutcome::Withdrawn => Ok(None),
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
        let writer = crate::services::ChunkWriterService::open_with_index(
            storage.clone(),
            manifests.clone(),
            Some(tmp.path().join("wal")),
            None,
            Arc::new(NoLineIndex::default()),
        )
        .await
        .unwrap();
        let container = "reindex-withdrawn-0000001";
        let mut ts = Utc::now() - chrono::Duration::hours(1);
        for chunk in 0..2 {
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
