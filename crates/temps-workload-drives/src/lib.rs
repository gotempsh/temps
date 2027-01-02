// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Drives: a directory, backed by a prefix of an S3 bucket, that several
//! workloads on several nodes mount at the same time.
//!
//! - [`spec`]: what crosses between the control plane, a node and a workload.
//! - [`host`]: the node-side mounter. No database.
//! - [`service`]: the records, the attachments and what each node must hold.
//! - [`adapter`]: what a workload kind and the node runtime answer.
//! - [`handlers`], [`plugin`]: the `/drives` API and its registration.
//! - [`error`]: the typed errors of all of it.
//!
//! What a workload sees is a normal directory. Workloads on one node share
//! one mount, so they see each other's changes at once. Workloads on
//! different nodes meet in the bucket: a file is uploaded shortly after it
//! is closed and the other nodes list it a few seconds later. There are no
//! locks across nodes and the last writer of a file wins, so a drive suits
//! shared data, artifacts and results, not two nodes editing one file.

pub mod adapter;
pub mod error;
pub mod graft;
pub mod handlers;
pub mod host;
pub mod plugin;
pub mod service;
pub mod spec;

pub use adapter::{node_label, DriveNodes, DriveWorkloadAdapter, WorkloadPlacement};
pub use error::DriveError;
pub use host::{DriveHost, DriveOwner};
pub use plugin::WorkloadDrivesPlugin;
pub use service::{DriveService, DriveViewer, RequestedAttachment};
pub use spec::{
    default_mount_path, validate_attachments, validate_drive_name, validate_mount_path,
    DriveAttachment, DriveHostCapability, DriveMountStatus, DriveSource, DriveSpec,
    DriveSyncReport,
};
