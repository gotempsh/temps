// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a workload kind tells this crate about its workloads.

use async_trait::async_trait;
use sea_orm::DatabaseTransaction;
use temps_entities::workload_public_ports::PublicPortTransport;
use temps_workload::{WorkloadKind, WorkloadRef};

use crate::error::PublicPortError;

/// Which server a workload's ports go on. `None` is the control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerPin {
    /// It already belongs to this server, and a claim can only be there.
    Fixed(Option<i32>),
    /// Nothing ties it to a server yet: this one unless the claim names
    /// another.
    Free { default: Option<i32> },
}

impl ServerPin {
    pub fn default_server(self) -> Option<i32> {
        match self {
            Self::Fixed(node) => node,
            Self::Free { default } => default,
        }
    }
}

/// A setting that stops a workload from holding a port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocker {
    /// `replicas`, `on_demand`, `preview`, `several_servers` or `workload`.
    pub code: &'static str,
    /// What is in the way and what to change.
    pub reason: String,
}

/// A container port the workload's image or Compose file mentions. Offered in
/// the form; it opens nothing by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuggestedPort {
    pub container_port: u16,
    pub transport: PublicPortTransport,
}

/// One thing a claim can name: a Compose service, or the single container of
/// an image deployment (`name: None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadService {
    pub name: Option<String>,
    pub suggested_ports: Vec<SuggestedPort>,
}

/// One workload as its own product's tables describe it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortsWorkload {
    pub workload: WorkloadRef,
    pub project_id: i32,
    /// Set for an environment: its claims are deleted with it.
    pub environment_id: Option<i32>,
    /// What its owner calls it, in messages.
    pub name: String,
    pub server: ServerPin,
    pub blockers: Vec<Blocker>,
    /// Protections it has turned on that a public port bypasses, by the names
    /// the console uses (`Password protection`).
    pub unprotected_by: Vec<String>,
    /// How long a process gets to save and exit when it is replaced.
    pub stop_timeout_seconds: i32,
    /// A Docker Compose stack: a claim names one of its services.
    pub compose: bool,
    /// What a claim can name. Empty for a stack that was never deployed.
    pub services: Vec<WorkloadService>,
}

/// What came of asking for a container without a released port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Republish {
    /// A deployment is on its way; the claim is freed when it settles.
    Started,
    /// Nothing of the workload runs, so nothing publishes the port.
    NothingRunning,
}

/// One workload kind's side of public ports.
#[async_trait]
pub trait WorkloadPortsAdapter: Send + Sync {
    /// The kind of [`WorkloadRef`] this adapter answers for.
    fn kind(&self) -> WorkloadKind;

    /// What users call one of these, in messages: `environment`.
    fn noun(&self) -> &'static str;

    /// The workload as the database has it now, or
    /// [`PublicPortError::WorkloadNotFound`].
    async fn load(&self, id: i64) -> Result<PortsWorkload, PublicPortError>;

    /// Ties the workload to `node` inside the claim's own transaction, after
    /// locking its row and checking again that it can hold a port there. A
    /// change of its settings made since [`Self::load`] is then seen here, or
    /// waits for the claim and sees it.
    async fn pin(
        &self,
        txn: &DatabaseTransaction,
        id: i64,
        node: Option<i32>,
    ) -> Result<(), PublicPortError>;

    /// Whether `deployment_id`, which took the workload's ports up, may still
    /// publish them without serving yet: it is under way, or ended so recently
    /// that its container may be there. Asked in the removal's own
    /// transaction, which holds the port's row.
    async fn is_deploying(
        &self,
        txn: &DatabaseTransaction,
        id: i64,
        deployment_id: i32,
    ) -> Result<bool, PublicPortError>;

    /// Recreates the workload's container from what it runs now, without the
    /// ports being released. A deployment that is under way and did not take
    /// them up does the same, and is left to it.
    async fn republish(&self, id: i64) -> Result<Republish, PublicPortError>;
}
