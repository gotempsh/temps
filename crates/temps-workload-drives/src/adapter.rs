// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the drive service asks of the products around it.
//!
//! Everything about drives is the same for every kind of workload and lives
//! in this crate. A kind answers one question ([`DriveWorkloadAdapter`]:
//! which of its workloads still exist, and on which node), and whoever runs
//! workloads on nodes carries a node's drives to it ([`DriveNodes`]).

use async_trait::async_trait;
use temps_workload::{WorkloadKind, WorkloadRef};

use crate::error::DriveError;
use crate::spec::{DriveHostCapability, DriveSpec, DriveSyncReport};

/// One workload as its own product's tables describe it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadPlacement {
    pub workload: WorkloadRef,
    /// The id its own API names it by (`sbx_...`), shown next to a drive.
    pub public_id: String,
    /// The node it is on. `None` is the control plane.
    pub node_id: Option<i32>,
    /// `false` once it is destroyed or deleted. It holds no drive any more,
    /// and its attachments are removed.
    pub live: bool,
}

/// One workload kind's side of drives.
#[async_trait]
pub trait DriveWorkloadAdapter: Send + Sync {
    /// The kind of [`WorkloadRef`] this adapter answers for.
    fn kind(&self) -> WorkloadKind;

    /// The workloads with these ids, as the database has them now, in one
    /// query. An id with no row is left out.
    async fn placements(&self, ids: &[i64]) -> Result<Vec<WorkloadPlacement>, DriveError>;

    /// The live workloads on `node` that attach a drive, in one query that
    /// reads that node's workloads only.
    async fn attached_on(&self, node: Option<i32>) -> Result<Vec<i64>, DriveError>;
}

/// Carries the drives a node should hold to that node.
#[async_trait]
pub trait DriveNodes: Send + Sync {
    /// Make `node` (`None` is this host) hold exactly `drives`: mount what
    /// is missing and unmount the rest.
    async fn sync(
        &self,
        node: Option<i32>,
        drives: &[DriveSpec],
    ) -> Result<DriveSyncReport, DriveError>;

    /// Whether `node` can mount drives, and what is missing when not.
    async fn capability(&self, node: Option<i32>) -> DriveHostCapability;
}

/// How a node is named in messages.
pub fn node_label(node: Option<i32>) -> String {
    match node {
        None => "the control plane".to_string(),
        Some(id) => format!("node {id}"),
    }
}
