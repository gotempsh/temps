// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Why a step that stops or removes a member's container failed.

use super::removal_drop::DropFailure;
use crate::services::manager::cluster_lifecycle::ClusterWorkConflict;
use crate::services::ExternalServiceError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum MemberStepError {
    #[error(transparent)]
    Service(#[from] ExternalServiceError),
    #[error(transparent)]
    Busy(#[from] ClusterWorkConflict),
    #[error("{step} timed out after {seconds}s")]
    TimedOut { step: String, seconds: u64 },
    #[error("container '{container_name}' cannot be stopped here: this server has no local Docker daemon")]
    NoLocalDaemon { container_name: String },
    #[error("could not stop container '{container_name}': {source}")]
    Stop {
        container_name: String,
        source: bollard::errors::Error,
    },
    #[error(transparent)]
    Remove(#[from] temps_service_protocol::removal::RemovalError),
    #[error(
        "the name '{container_name}' belongs to another container on {place} now ({container_id}), \
         not to the one Temps created for this member, so nothing was deleted. Remove that \
         container by hand if it is not needed, then try again"
    )]
    Replaced {
        container_name: String,
        place: String,
        container_id: String,
    },
    #[error(
        "the agent on node '{node}' is older than this server and deletes a container by its name \
         alone, which another one may have by now: container '{container_name}' is kept until the \
         node's agent is updated"
    )]
    AgentCannotCompare {
        node: String,
        container_name: String,
    },
    #[error(
        "the container '{container_name}' on node {node_id} is gone, but its data volume could \
         not be removed: {volumes}"
    )]
    VolumesLeft {
        container_name: String,
        node_id: i32,
        volumes: String,
    },
    #[error(
        "the container '{container_name}' on node {node_id} is gone, but the node's agent is too \
         old to say whether its data volume is: no new member is given that name until the agent \
         is updated and has cleared the volume"
    )]
    VolumesNotReported {
        container_name: String,
        node_id: i32,
    },
    #[error("the monitor could not be read: {reason}")]
    MonitorUnreadable { reason: String },
    #[error("the monitor reports it as the primary: trigger a failover first")]
    StillPrimary,
    #[error(
        "the failover monitor has not confirmed that it dropped '{container_name}', so its \
         container and data are kept: {source}"
    )]
    DropNotConfirmed {
        container_name: String,
        source: Box<MemberStepError>,
    },
}

impl From<DropFailure> for MemberStepError {
    fn from(failure: DropFailure) -> Self {
        Self::Service(failure.error)
    }
}
