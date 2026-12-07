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
use std::net::IpAddr;
use temps_service_protocol::ObservationOrder;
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
    /// What its internal DNS record named before it was moved: where its
    /// name sent connections. `None` when no record named another address
    /// (none existed, or the record already named `actual`).
    pub published_before: Option<String>,
    /// What its container holds.
    pub actual: IpAddr,
}

#[derive(Debug, Error)]
pub enum ServiceAddressFollowError {
    #[error("could not list the standalone services on node {node_id} to follow their addresses: {reason}")]
    List { node_id: i32, reason: String },
    /// Some services were followed (`moved` of them moved, each already
    /// alarmed); those in `failed` could not be, and are followed again
    /// when the report is resent.
    #[error(
        "could not follow the overlay address of service(s) {failed:?} on node {node_id} \
         ({moved} other service(s) moved); the report stays unfollowed so a resend retries them"
    )]
    Incomplete {
        node_id: i32,
        failed: Vec<i32>,
        moved: usize,
    },
}

/// Follows the standalone services of one node to the overlay addresses its
/// heartbeat reported (container name → address of every running managed
/// container). Moves the record and stored address of each service whose
/// container holds another address than recorded, logs and alarms each
/// move, and returns them. A service that could not be followed is logged
/// and the others still go ahead; the follow then fails
/// ([`ServiceAddressFollowError::Incomplete`]), so the report is not
/// recorded as followed and a resend retries it.
///
/// `order` is the [`ObservationStamp`](temps_service_protocol::ObservationStamp) the agent gave the report when it
/// listed its containers, or, from an agent that does not stamp, when the
/// report was received ([`ObservationOrder`]). An address stored from a
/// later observation (the agent's answer to a status call, a create) is not
/// replaced by it, and an unstamped report never replaces a stamped address.
#[async_trait]
pub trait ServiceAddressFollower: Send + Sync {
    async fn follow_service_addresses(
        &self,
        node_id: i32,
        observed: &[(String, IpAddr)],
        order: &ObservationOrder,
    ) -> Result<Vec<ServiceAddressDrift>, ServiceAddressFollowError>;
}
