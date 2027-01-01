// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Retention service for cleaning up expired log data
//!
//! - Nightly job: deletes S3/filesystem chunks where ended_at < NOW() - retention_interval
//! - Never deletes anything directly: expired chunks are tombstoned and the
//!   compactor's GC removes object + row after a grace period
//! - Manual purge API for GDPR compliance

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use tracing::{debug, error, info};

use uuid::Uuid;

use crate::error::LogAggregatorError;
use crate::index::{LineIndexSink, NoLineIndex};
use crate::services::{ChunkWriterService, LogMetadataService};
use crate::store::manifest::ManifestRepo;
use crate::types::{ChunkMeta, RetentionConfig};

/// Result of a retention cleanup run
#[derive(Debug, Clone)]
pub struct RetentionResult {
    /// Number of chunks deleted from storage
    pub chunks_deleted: u64,
    /// Number of chunks that failed to delete
    pub chunks_failed: u64,
    /// Total bytes reclaimed from storage
    pub bytes_reclaimed: u64,
}

/// Service for managing log data retention.
pub struct RetentionService {
    manifests: Arc<ManifestRepo>,
    metadata_service: Arc<LogMetadataService>,
    /// ADR-047: rows of expired chunks are forgotten in the line index, and
    /// the index TTL is kept equal to the retention window.
    line_index: Arc<dyn LineIndexSink>,
    chunk_writer: Option<Arc<ChunkWriterService>>,
}

fn next_purge_cutoff(
    previous: Option<DateTime<Utc>>,
    requested: DateTime<Utc>,
    chunks_failed: u64,
) -> Option<DateTime<Utc>> {
    if chunks_failed > 0 {
        previous
    } else {
        Some(previous.map_or(requested, |cutoff| cutoff.max(requested)))
    }
}

impl RetentionService {
    pub fn new(manifests: Arc<ManifestRepo>, metadata_service: Arc<LogMetadataService>) -> Self {
        Self {
            manifests,
            metadata_service,
            line_index: Arc::new(NoLineIndex::default()),
            chunk_writer: None,
        }
    }

    pub fn with_chunk_writer(mut self, chunk_writer: Arc<ChunkWriterService>) -> Self {
        self.chunk_writer = Some(chunk_writer);
        self
    }

    pub fn with_line_index(mut self, line_index: Arc<dyn LineIndexSink>) -> Self {
        self.line_index = line_index;
        self
    }

    /// Align the line index's TTL with `config` (no-op without an index;
    /// idempotent — the sink skips the ALTER when nothing changed).
    pub async fn sync_index_retention(&self, config: &RetentionConfig) {
        if let Err(e) = self
            .line_index
            .set_retention_days(config.chunk_retention_days)
            .await
        {
            error!(error = %e, days = config.chunk_retention_days, "could not sync line index TTL");
        }
    }

    /// Tombstone manifests; objects are removed by the compactor's GC once
    /// the tombstone is older than [`crate::services::compactor::GC_GRACE`],
    /// so an in-flight reader is never pulled out from under (ADR-046 §8a.3).
    async fn tombstone(&self, chunks: &[ChunkMeta]) -> (u64, u64, u64) {
        if chunks.is_empty() {
            return (0, 0, 0);
        }
        let ids: Vec<Uuid> = chunks.iter().map(|c| c.id).collect();
        let bytes: u64 = chunks.iter().map(|c| c.compressed_size_bytes as u64).sum();
        match self.manifests.mark_deleted_returning_seqs(&ids).await {
            Ok(mut seqs) => {
                let n = seqs.len() as u64;
                // A merge of these chunks that has not replaced them yet
                // holds their lines too. If this fails, the next compaction
                // pass finds its sources gone and withdraws it.
                match self.manifests.withdraw_merges_of(&ids).await {
                    Ok(merges) => seqs.extend(merges),
                    Err(e) => {
                        error!(error = %e, chunks = ids.len(), "could not withdraw unfinished merges of expired log chunks; the next compaction will")
                    }
                }
                debug!(tombstoned = n, "Tombstoned expired log chunks");
                // Durably queued before the immediate attempt (ADR-047 §8a):
                // a failure here must not leave expired rows queryable in
                // the index for the rest of its retention window —
                // `ForgetSweeper` retries whatever this attempt could not
                // confirm.
                if let Err(e) = self.manifests.enqueue_forget(&seqs).await {
                    error!(error = %e, chunks = seqs.len(), "could not durably queue expired chunks for line index forget");
                }
                let attempted_from = self.manifests.forget_clock().await;
                match self.line_index.forget_chunks(&seqs).await {
                    Ok(()) => {
                        let resolved = match attempted_from {
                            Ok(at) => self.manifests.resolve_forgets(&seqs, at).await,
                            Err(e) => Err(e),
                        };
                        if let Err(e) = resolved {
                            error!(error = %e, chunks = seqs.len(), "line index forget succeeded but the backlog entry could not be cleared");
                        }
                    }
                    Err(e) => {
                        error!(error = %e, chunks = seqs.len(), "line index forget after retention failed; queued for the forget sweeper to retry");
                        if let Err(record_err) = self
                            .manifests
                            .record_forget_failure(&seqs, &e.to_string())
                            .await
                        {
                            error!(error = %record_err, chunks = seqs.len(), "could not record the failed forget attempt");
                        }
                    }
                }
                (n, ids.len() as u64 - n.min(ids.len() as u64), bytes)
            }
            Err(e) => {
                error!(error = %e, count = ids.len(), "Failed to tombstone expired log chunks");
                (0, ids.len() as u64, 0)
            }
        }
    }

    /// Run retention cleanup for a specific project.
    ///
    /// Tombstones chunks older than the configured retention period so they
    /// immediately leave search results. Deferred GC removes their objects and
    /// manifest rows after the reader-safety grace period; index cleanup is
    /// durably queued and retried by the forget sweeper.
    pub async fn cleanup_project(
        &self,
        project_id: i32,
        config: &RetentionConfig,
    ) -> Result<RetentionResult, LogAggregatorError> {
        let cutoff = Utc::now() - Duration::days(config.chunk_retention_days as i64);
        let expired_chunks = self
            .metadata_service
            .find_expired_chunks(project_id, cutoff)
            .await?;

        if expired_chunks.is_empty() {
            return Ok(RetentionResult {
                chunks_deleted: 0,
                chunks_failed: 0,
                bytes_reclaimed: 0,
            });
        }

        info!(
            project_id = %project_id,
            chunk_count = expired_chunks.len(),
            cutoff = %cutoff,
            "Starting retention cleanup"
        );

        self.manifests.record_purge(project_id, cutoff).await?;
        let (deleted, failed, bytes) = self.tombstone(&expired_chunks).await;

        info!(
            project_id = %project_id,
            deleted = deleted,
            failed = failed,
            bytes_reclaimed = bytes,
            "Retention cleanup completed"
        );

        Ok(RetentionResult {
            chunks_deleted: deleted,
            chunks_failed: failed,
            bytes_reclaimed: bytes,
        })
    }

    /// Manual purge: delete all log data for a project before a given timestamp.
    ///
    /// Used for GDPR compliance or accidental sensitive data logging. Matching
    /// manifests are tombstoned so their lines immediately leave search;
    /// object deletion and index cleanup follow through the same deferred GC
    /// and durable forget queue as scheduled retention.
    pub async fn manual_purge(
        &self,
        project_id: i32,
        before: DateTime<Utc>,
    ) -> Result<RetentionResult, LogAggregatorError> {
        info!(
            project_id = %project_id,
            before = %before,
            "Starting manual purge"
        );

        // Search includes the writer's unsealed heads. Seal them before
        // selecting manifests so a successful purge cannot leave live-tail
        // lines visible with synthetic HEAD_LINE_ID_BASE identifiers.
        let mut project_purge_guard = if let Some(writer) = &self.chunk_writer {
            let guard = writer.prepare_project_for_purge(project_id).await?;
            Some(guard)
        } else {
            None
        };

        let chunks = self
            .metadata_service
            .find_expired_chunks(project_id, before)
            .await?;

        // Recorded even when no chunk matched: the store may hold an object
        // with these lines that no manifest names.
        self.manifests.record_purge(project_id, before).await?;
        let (deleted, failed, bytes) = self.tombstone(&chunks).await;

        if let Some(guard) = project_purge_guard.as_mut() {
            **guard = next_purge_cutoff(**guard, before, failed);
        }

        info!(
            project_id = %project_id,
            deleted = deleted,
            failed = failed,
            bytes_reclaimed = bytes,
            "Manual purge completed"
        );

        Ok(RetentionResult {
            chunks_deleted: deleted,
            chunks_failed: failed,
            bytes_reclaimed: bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::next_purge_cutoff;
    use chrono::{Duration, Utc};

    #[test]
    fn partial_tombstone_failure_does_not_advance_delayed_ingest_cutoff() {
        let previous = Utc::now() - Duration::hours(2);
        let requested = Utc::now();
        assert_eq!(next_purge_cutoff(None, requested, 1), None);
        assert_eq!(
            next_purge_cutoff(Some(previous), requested, 1),
            Some(previous)
        );
        assert_eq!(
            next_purge_cutoff(Some(previous), requested, 0),
            Some(requested)
        );
    }
}
