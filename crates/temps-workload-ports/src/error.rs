// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Why a pool or a claim was refused.

use temps_entities::workload_public_ports::PublicPortTransport;
use temps_workload::WorkloadKind;

use crate::pool::PoolRefused;
use crate::server::ServerRefusal;

/// What holds a port somebody else asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortHolder {
    /// Another claim. Only callers who can see the project are told which.
    Project { project_id: i32, name: String },
    /// A database cluster member on the same server.
    DatabaseCluster,
    /// Some other process on the server.
    OtherProcess,
}

#[derive(Debug, thiserror::Error)]
pub enum PublicPortError {
    #[error("{noun} {id} not found")]
    WorkloadNotFound { noun: &'static str, id: i64 },

    #[error("Public port {port_id} not found on {noun} {id}")]
    ClaimNotFound {
        noun: &'static str,
        id: i64,
        port_id: i64,
    },

    #[error("Server {node_id} not found")]
    ServerNotFound { node_id: i32 },

    #[error("{kind} workloads cannot hold public ports")]
    KindNotSupported { kind: WorkloadKind },

    #[error("Public ports are not available on server '{server}': {refusal}")]
    Unavailable {
        server: String,
        refusal: ServerRefusal,
    },

    #[error("{noun} '{name}' cannot have a public port: {reason}")]
    Blocked {
        noun: &'static str,
        name: String,
        code: &'static str,
        reason: String,
    },

    #[error(
        "Connections to a public port do not pass through the Temps proxy, so these protections \
         of {noun} '{name}' will not apply to it: {protections}. Confirm that the service is \
         safe to expose without them"
    )]
    NotAcknowledged {
        noun: &'static str,
        name: String,
        protections: String,
    },

    #[error("Invalid public port for {noun} {id}: {reason}")]
    InvalidClaim {
        noun: &'static str,
        id: i64,
        reason: String,
    },

    #[error("Port {port} is not in the pool of server '{server}' ({pool})")]
    OutsidePool {
        port: u16,
        server: String,
        pool: String,
    },

    /// The message names no holder; the handler adds it for callers who may
    /// know.
    #[error("{} port {port} on server '{server}' is already taken", transport.as_str().to_uppercase())]
    PortTaken {
        port: u16,
        transport: PublicPortTransport,
        server: String,
        holder: PortHolder,
    },

    #[error(
        "Every port in the pool of server '{server}' ({pool}) is taken. Remove a public port \
         that is no longer needed, or ask an administrator to add ports to the pool"
    )]
    PoolExhausted { server: String, pool: String },

    /// Somebody else saved it since the caller read it.
    #[error(
        "The pool of server '{server}' was changed by somebody else in the meantime. Load it \
         again, then make your change"
    )]
    PoolChanged { server: String },

    #[error(
        "The address ports are published on cannot change from {address} while server '{server}' \
         has ports open there: {ports}. Their containers would stay on the old address. Remove \
         those public ports from their environments first"
    )]
    PublishAddressInUse {
        server: String,
        address: String,
        ports: String,
    },

    #[error("Invalid port pool for server '{server}': {source}")]
    InvalidPool {
        server: String,
        #[source]
        source: PoolRefused,
    },

    #[error(
        "The pool of server '{server}' cannot drop ports that are in use: {ports}. Remove those \
         public ports from their environments first"
    )]
    PoolInUse { server: String, ports: String },

    /// What an adapter says of its own deployment. [`Self::RepublishFailed`]
    /// says what it means for the port.
    #[error("{noun} {id} could not be deployed again: {reason}")]
    NotRedeployed {
        noun: &'static str,
        id: i64,
        reason: String,
    },

    #[error(
        "The port stays reserved and may still be open, because recreating the container of \
         {noun} {id} without it did not start: {reason}. Try removing it again"
    )]
    RepublishFailed {
        noun: &'static str,
        id: i64,
        reason: String,
    },

    #[error(
        "Port {port} of {noun} {id} cannot be removed now: deployment {deployment_id} is opening \
         it. Wait for that deployment to finish, or cancel it, then remove the port"
    )]
    StillDeploying {
        noun: &'static str,
        id: i64,
        port: i32,
        deployment_id: i32,
    },

    #[error("database error while {operation}: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
}

impl PublicPortError {
    /// Maps a database error, naming the operation that failed.
    pub fn db(operation: &'static str) -> impl FnOnce(sea_orm::DbErr) -> Self {
        move |source| Self::Database { operation, source }
    }
}
