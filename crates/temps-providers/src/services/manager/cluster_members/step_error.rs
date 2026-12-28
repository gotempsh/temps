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
