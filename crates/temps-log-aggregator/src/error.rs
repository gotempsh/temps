// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Typed error handling for the log aggregator crate

use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryClass {
    Transient,
    RepairRequired,
    Permanent,
}

#[derive(Error, Debug)]
pub enum LogAggregatorError {
    #[error("Log WAL recovery is incomplete: generation '{path}' is still in the WAL directory after a recovery pass that neither replayed nor deferred it; log collection and purge stay paused until the next pass handles it")]
    WalRecoveryIncomplete { path: String },

    /// `merged_chunk` says what became of this pass's merged chunk: it is
    /// withdrawn, unless withdrawing it failed too.
    #[error(
        "Lost the compaction lock of container '{container_id}' before retiring the sources of \
         merged log chunk {seq}; the sources stay, and the merged chunk {merged_chunk}"
    )]
    CompactionLockLost {
        container_id: String,
        seq: i64,
        merged_chunk: &'static str,
    },

    #[error("Timed out waiting to {operation} for {target}; in-flight I/O continues safely")]
    OperationTimedOut {
        operation: &'static str,
        target: String,
    },

    // ── Storage errors ──────────────────────────────────────────────────
    #[error("Failed to write chunk {chunk_id} for service '{service}' in project {project_id}: {reason}")]
    ChunkWriteFailed {
        chunk_id: Uuid,
        project_id: i32,
        service: String,
        reason: String,
    },

    #[error("Failed to read chunk {chunk_id} at key '{storage_key}': {reason}")]
    ChunkReadFailed {
        chunk_id: Uuid,
        storage_key: String,
        reason: String,
    },

    #[error("Chunk {chunk_id} not found at key '{storage_key}'")]
    ChunkNotFound { chunk_id: Uuid, storage_key: String },

    #[error("Failed to delete chunk {chunk_id} at key '{storage_key}': {reason}")]
    ChunkDeleteFailed {
        chunk_id: Uuid,
        storage_key: String,
        reason: String,
    },

    #[error("Failed to list chunks for project {project_id}, service '{service}': {reason}")]
    ChunkListFailed {
        project_id: i32,
        service: String,
        reason: String,
    },

    // ── Compression errors ──────────────────────────────────────────────
    #[error("Zstd compression failed for chunk {chunk_id}: {reason}")]
    CompressionFailed { chunk_id: Uuid, reason: String },

    #[error("Zstd decompression failed for chunk {chunk_id}: {reason}")]
    DecompressionFailed { chunk_id: Uuid, reason: String },

    // ── Database errors ─────────────────────────────────────────────────
    #[error("Database error in log aggregator: {0}")]
    Database(#[from] sea_orm::DbErr),

    // ── Docker errors ───────────────────────────────────────────────────
    #[error("Docker streaming error for container '{container_id}': {reason}")]
    DockerStreamFailed {
        container_id: String,
        reason: String,
    },

    #[error("Container '{container_id}' not found")]
    ContainerNotFound { container_id: String },

    /// The database lookup that decides whether (and under which owner) a
    /// container's logs are collected failed. Kept apart from
    /// [`Self::DockerStreamFailed`] so its [`sea_orm::DbErr`] still decides
    /// whether discovery retries the container.
    #[error("Could not decide whether to collect logs for container '{container_id}': {source}")]
    ContainerContextLookupFailed {
        container_id: String,
        #[source]
        source: sea_orm::DbErr,
    },

    /// The local Docker daemon is not available in this serve profile.
    /// Container log streaming requires a Docker daemon on the same host.
    /// Remote logs are collected via the `RemoteLogCollectorService`.
    #[error(transparent)]
    DockerUnavailable(#[from] temps_core::DockerUnavailable),

    // ── Search errors ───────────────────────────────────────────────────
    #[error("Search requires project_id and time range")]
    SearchMissingRequiredParams,

    #[error("Search time range exceeds maximum of {max_hours} hours for {search_type} search")]
    SearchTimeRangeExceeded { max_hours: u32, search_type: String },

    #[error("Invalid search cursor: {cursor}")]
    InvalidCursor { cursor: String },

    #[error(
        "Log line {line_id} on container '{container_id}' was not found; it may have aged out \
         of the log retention window"
    )]
    LineNotFound { container_id: String, line_id: i64 },

    // ── Authorization errors ────────────────────────────────────────────
    /// Log access could not be resolved to an allow-list.
    ///
    /// Always a refusal, never a fallback to an unfiltered query — see
    /// [`crate::store::access`].
    #[error("Could not resolve log access: {reason}")]
    AccessResolutionFailed { reason: String },

    // ── Validation errors ───────────────────────────────────────────────
    #[error("Validation error: {message}")]
    Validation { message: String },

    // ── Saved searches and log ingest (ADR 108 D1) ──────────────────────
    #[error("Saved log search {saved_search_id} not found in project {project_id}")]
    SavedSearchNotFound {
        project_id: i32,
        saved_search_id: i32,
    },

    #[error("Project {project_id} already has a saved log search named '{name}'")]
    SavedSearchNameTaken { project_id: i32, name: String },

    #[error("Saved log search {saved_search_id} is used by {alert_count} log alert rule(s); detach or delete them first")]
    SavedSearchInUse {
        saved_search_id: i32,
        alert_count: u64,
    },

    #[error("Project {project_id} already has {existing} saved log searches; the limit is {limit}. Delete or reuse an existing search")]
    SavedSearchLimitReached {
        project_id: i32,
        existing: u64,
        limit: u64,
    },

    #[error("Log ingest key {key_id} not found in project {project_id}")]
    IngestKeyNotFound { project_id: i32, key_id: i32 },

    #[error("The presented log ingest key is not an active key")]
    IngestKeyRejected,

    #[error(
        "Project {project_id} has no environment {environment_id} to scope a log ingest key to"
    )]
    IngestKeyEnvironmentNotFound {
        project_id: i32,
        environment_id: i32,
    },

    #[error("Project {project_id} not found")]
    ProjectNotFound { project_id: i32 },

    #[error("Log ingest batch of {total} lines refused ({accepted} stored): project {project_id}'s log ingestion budget is exhausted ({reason}). Retry the whole batch after a few seconds")]
    IngestBudgetExceeded {
        project_id: i32,
        accepted: usize,
        total: usize,
        reason: String,
    },

    #[error("Log ingest line {line} is not a usable JSON log record: {reason}")]
    IngestLineInvalid { line: usize, reason: String },

    #[error("Log ingest body exceeds the {limit_bytes} byte limit for one request")]
    IngestBodyTooLarge { limit_bytes: usize },

    // ── Configuration errors ────────────────────────────────────────────
    #[error("Storage configuration error: {message}")]
    StorageConfiguration { message: String },

    // ── I/O errors ──────────────────────────────────────────────────────
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Failed to recover WAL '{path}' at byte offset {offset}: {reason}")]
    WalRecoveryReadFailed {
        path: String,
        offset: u64,
        reason: String,
    },

    // ── Serialization errors ────────────────────────────────────────────
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    // ── S3 errors ───────────────────────────────────────────────────────
    #[error("S3 operation failed for bucket '{bucket}', key '{key}': {reason}")]
    S3 {
        bucket: String,
        key: String,
        reason: String,
    },

    // ── Chunk format errors (ADR-046) ──────────────────────────────────
    #[error("Chunk format error: {reason}")]
    ChunkFormat { reason: String },

    // ── Line index errors (ADR-047) ─────────────────────────────────────
    /// The ClickHouse line index rejected or could not take a write. Never
    /// fatal for sealing: the chunk stays unindexed until the reindexer
    /// retries it.
    #[error("Line index error: {reason}")]
    LineIndex { reason: String },

    // ── Manifest errors (ADR-046) ───────────────────────────────────────
    /// The `ON CONFLICT (storage_key) DO NOTHING` insert found no row to
    /// insert (a concurrent write already claimed the key) but the
    /// follow-up lookup by that same key also found nothing. This should be
    /// unreachable — the conflicting row must exist for the conflict to have
    /// fired — so it is surfaced as a distinct, loud error rather than
    /// silently treated as "no chunk".
    #[error(
        "Manifest insert for storage_key '{storage_key}' hit a conflict but the existing row \
         could not be found"
    )]
    ManifestConflictUnresolved { storage_key: String },
}

impl LogAggregatorError {
    /// Classify recovery failures without inspecting error strings. Recovery
    /// may wait out unavailable infrastructure, poll retained WAL after an
    /// operator repairs it in place, and stop on invalid configuration or
    /// deterministic malformed input that cannot change without a restart.
    pub(crate) fn retry_class(&self) -> RetryClass {
        match self {
            Self::WalRecoveryIncomplete { .. } | Self::WalRecoveryReadFailed { .. } => {
                RetryClass::RepairRequired
            }
            Self::OperationTimedOut { .. }
            | Self::CompactionLockLost { .. }
            | Self::ChunkWriteFailed { .. }
            | Self::ChunkReadFailed { .. }
            | Self::ChunkDeleteFailed { .. }
            | Self::ChunkListFailed { .. }
            | Self::DockerStreamFailed { .. }
            | Self::DockerUnavailable(_)
            | Self::S3 { .. }
            | Self::LineIndex { .. } => RetryClass::Transient,
            Self::Io(error) => match error.kind() {
                std::io::ErrorKind::NotFound
                | std::io::ErrorKind::PermissionDenied
                | std::io::ErrorKind::InvalidInput
                | std::io::ErrorKind::InvalidData
                | std::io::ErrorKind::Unsupported => RetryClass::Permanent,
                _ => RetryClass::Transient,
            },
            Self::Database(error) | Self::ContainerContextLookupFailed { source: error, .. } => {
                db_retry_class(error)
            }
            Self::CompressionFailed { .. }
            | Self::DecompressionFailed { .. }
            | Self::ChunkNotFound { .. }
            | Self::ContainerNotFound { .. }
            | Self::SearchMissingRequiredParams
            | Self::SearchTimeRangeExceeded { .. }
            | Self::InvalidCursor { .. }
            | Self::LineNotFound { .. }
            | Self::AccessResolutionFailed { .. }
            | Self::Validation { .. }
            // Saved-search and log-ingest failures are all decisions about a
            // request or a row, not infrastructure that may recover: a name
            // is taken, a key is not active, a line is not JSON.
            | Self::SavedSearchNotFound { .. }
            | Self::SavedSearchNameTaken { .. }
            | Self::SavedSearchInUse { .. }
            | Self::SavedSearchLimitReached { .. }
            | Self::IngestKeyNotFound { .. }
            | Self::IngestKeyRejected
            | Self::IngestKeyEnvironmentNotFound { .. }
            | Self::ProjectNotFound { .. }
            | Self::IngestBudgetExceeded { .. }
            | Self::IngestLineInvalid { .. }
            | Self::IngestBodyTooLarge { .. }
            | Self::StorageConfiguration { .. }
            | Self::Serialization(_)
            | Self::ChunkFormat { .. }
            | Self::ManifestConflictUnresolved { .. } => RetryClass::Permanent,
        }
    }
}

/// Connection loss and non-constraint runtime failures can clear on their
/// own; conversion, constraint and shape errors cannot.
fn db_retry_class(error: &sea_orm::DbErr) -> RetryClass {
    match error {
        sea_orm::DbErr::ConnectionAcquire(_) | sea_orm::DbErr::Conn(_) => RetryClass::Transient,
        sea_orm::DbErr::Exec(_) | sea_orm::DbErr::Query(_) => {
            if error.sql_err().is_some() {
                RetryClass::Permanent
            } else {
                // `sql_err` identifies the supported constraint errors. Other
                // runtime failures can include serialization failures,
                // deadlocks, and lost connections, so stopping would strand
                // recoverable work.
                RetryClass::Transient
            }
        }
        sea_orm::DbErr::TryIntoErr { .. }
        | sea_orm::DbErr::ConvertFromU64(_)
        | sea_orm::DbErr::UnpackInsertId
        | sea_orm::DbErr::UpdateGetPrimaryKey
        | sea_orm::DbErr::RecordNotFound(_)
        | sea_orm::DbErr::AttrNotSet(_)
        | sea_orm::DbErr::Custom(_)
        | sea_orm::DbErr::Type(_)
        | sea_orm::DbErr::Json(_)
        | sea_orm::DbErr::Migration(_)
        | sea_orm::DbErr::RecordNotInserted
        | sea_orm::DbErr::RecordNotUpdated => RetryClass::Permanent,
    }
}

impl From<bollard::errors::Error> for LogAggregatorError {
    fn from(error: bollard::errors::Error) -> Self {
        LogAggregatorError::DockerStreamFailed {
            container_id: "unknown".to_string(),
            reason: error.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_display_includes_context() {
        let err = LogAggregatorError::ChunkWriteFailed {
            chunk_id: Uuid::nil(),
            project_id: 0,
            service: "web".to_string(),
            reason: "disk full".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("web"), "should include service name");
        assert!(msg.contains("disk full"), "should include reason");
    }

    #[test]
    fn test_search_missing_params_error() {
        let err = LogAggregatorError::SearchMissingRequiredParams;
        assert!(err.to_string().contains("project_id"));
    }

    #[test]
    fn test_s3_error_display() {
        let err = LogAggregatorError::S3 {
            bucket: "my-bucket".to_string(),
            key: "logs/test.ndjson.zst".to_string(),
            reason: "access denied".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("my-bucket"));
        assert!(msg.contains("logs/test.ndjson.zst"));
        assert!(msg.contains("access denied"));
    }
}
