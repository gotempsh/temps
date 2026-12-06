// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keeping standalone managed services' records on the address their
//! containers hold, from what a worker reports in its heartbeat.
//!
//! [`crate::DnsRegistry::follow_member_addresses`] does this for cluster
//! members, whose address is a column. A standalone service's address lives
//! in its encrypted parameters, which only the providers crate reads, so the
//! node heartbeat hands the report to a [`ServiceAddressFollower`] the
//! providers crate implements.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::net::IpAddr;
use thiserror::Error;

/// A standalone service whose recorded overlay address differed from the
/// one its container holds, and was moved to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceAddressDrift {
    pub service_id: i32,
    pub service_name: String,
    pub node_id: i32,
    pub container_name: String,
    /// What the service's parameters and records named before.
    pub recorded: Option<String>,
    /// What its container holds.
    pub actual: IpAddr,
}

#[derive(Debug, Error)]
pub enum ServiceAddressFollowError {
    #[error("could not list the standalone services on node {node_id} to follow their addresses: {reason}")]
    List { node_id: i32, reason: String },
}

/// Follows the standalone services of one node to the overlay addresses its
/// heartbeat reported (container name → address of every running managed
/// container). Moves the record and stored address of each service whose
/// container holds another address than recorded, logs and alarms each
/// move, and returns them. A service that could not be followed is logged
/// and the others still go ahead.
///
/// `observed_at` is when the report was received. A report followed after
/// waiting in a queue is older than an address stored meanwhile (from the
/// agent, or a recreate), and does not replace it.
#[async_trait]
pub trait ServiceAddressFollower: Send + Sync {
    async fn follow_service_addresses(
        &self,
        node_id: i32,
        observed: &[(String, IpAddr)],
        observed_at: DateTime<Utc>,
    ) -> Result<Vec<ServiceAddressDrift>, ServiceAddressFollowError>;
}
