// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Typed errors for drives: the resource, its attachments and the node-side
//! mounter.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum DriveError {
    #[error("drive '{drive}' not found")]
    NotFound { drive: String },

    #[error(
        "drive name '{name}' is invalid: expected 2-64 characters of [a-z0-9_.-], starting with a letter or digit, not starting with 'drv_' and not 'capability'"
    )]
    InvalidName { name: String },

    #[error("a drive named '{name}' already exists for user {user_id}")]
    NameTaken { user_id: i32, name: String },

    #[error("mount path '{path}' is invalid: {reason}")]
    InvalidMountPath { path: String, reason: String },

    #[error("mount paths '{first}' and '{second}' overlap; each drive needs its own directory")]
    OverlappingMountPaths { first: String, second: String },

    #[error("drive '{name}' is attached twice; attach a drive to a workload once")]
    DuplicateDrive { name: String },

    #[error("a workload may attach at most {max} drives, and {requested} were requested")]
    TooManyAttachments { requested: usize, max: usize },

    #[error(
        "drive {drive_id} ('{name}') is attached to {attachments} workload(s); detach or delete them before deleting the drive"
    )]
    InUse {
        drive_id: i64,
        name: String,
        attachments: u64,
    },

    #[error("S3 source {s3_source_id} not found; a drive stores its files in an S3 source")]
    SourceNotFound { s3_source_id: i32 },

    #[error(
        "no S3 source is configured; add one under Settings, S3 sources, then create the drive"
    )]
    NoSource,

    #[error(
        "no S3 source here can hold a drive: each is managed by Temps Cloud or uses a temporary credential. Add an S3 source with a long-lived access key"
    )]
    NoUsableSource,

    #[error(
        "several S3 sources exist and none is the default; pass s3_source_id to say which one holds the drive"
    )]
    AmbiguousSource,

    #[error("the {field} of S3 source {s3_source_id} could not be decrypted: {reason}")]
    Credential {
        s3_source_id: i32,
        field: &'static str,
        reason: String,
    },

    #[error("S3 source {s3_source_id} ('{name}') cannot hold a drive: {reason}")]
    UnsupportedSource {
        s3_source_id: i32,
        name: String,
        reason: String,
    },

    #[error(
        "drive '{drive}' cannot be mounted on {node}: S3 source '{source_name}' does not let worker nodes receive its credential (worker credentials: scoped), and a drive needs it on every node that mounts it. Set the source's worker credentials to allow_full, or run the workload on the control plane"
    )]
    WorkerCredentialRefused {
        drive: String,
        source_name: String,
        node: String,
    },

    #[error(
        "no S3 source lets worker nodes receive its credential, so no drive can be mounted on {node}. Set a source's worker credentials to allow_full, or use drives on the control plane"
    )]
    NoWorkerSource { node: String },

    #[error("no {kind} adapter is registered, so {kind} workloads cannot attach drives")]
    UnsupportedWorkload { kind: String },

    #[error("drives are not wired to any node runtime on this server")]
    NoNodeRuntime,

    #[error("drives are not available on {node}: {reason}")]
    HostUnavailable { node: String, reason: String },

    #[error("drive {drive_id} ('{name}') could not be mounted: {reason}")]
    MountFailed {
        drive_id: i64,
        name: String,
        reason: String,
    },

    #[error("drive {drive_id} could not be unmounted from {path}: {reason}")]
    UnmountFailed {
        drive_id: i64,
        path: String,
        reason: String,
    },

    #[error(
        "the drive could not be put back at {path} in the mounts of process {pid}: {reason}. The workload sees it again after a restart"
    )]
    Reattach {
        pid: u32,
        path: String,
        reason: String,
    },

    #[error("drive {drive_id}: {operation} on {path} failed: {source}")]
    Io {
        drive_id: i64,
        operation: &'static str,
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("node {node} did not take its drives: {reason}")]
    NodeSync { node: String, reason: String },

    #[error("database error while {operation}: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
}

impl DriveError {
    /// Why a mount failed, without the sentence naming the drive: what a
    /// node reports per drive, for the caller to put into its own error.
    pub(crate) fn into_reason(self) -> String {
        match self {
            DriveError::MountFailed { reason, .. } => reason,
            other => other.to_string(),
        }
    }

    pub(crate) fn db(operation: &'static str) -> impl FnOnce(sea_orm::DbErr) -> DriveError {
        move |source| DriveError::Database { operation, source }
    }
}
