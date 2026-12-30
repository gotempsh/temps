// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which members a cluster was asked for, while it has none.
//!
//! The rows in `service_members` are of members that have a name and a port, and
//! whatever reads them goes by that: it polls them, removes what has their names
//! and counts them. So a creation or a Retry that ends before its members get that
//! far keeps the request on the service instead
//! (`external_services.requested_members`).

use temps_entities::external_services;

use crate::services::{ClusterMemberRequest, ExternalServiceError};

/// `members` as the service keeps them.
pub(super) fn requested_members_column(
    service_name: &str,
    members: &[ClusterMemberRequest],
) -> Result<serde_json::Value, ExternalServiceError> {
    serde_json::to_value(members).map_err(|error| ExternalServiceError::InternalError {
        reason: format!(
            "could not store the requested members of cluster '{service_name}': {error}"
        ),
    })
}

/// The members cluster `service` was last asked for, if it got none.
pub(super) fn requested_members(
    service: &external_services::Model,
) -> Result<Option<Vec<ClusterMemberRequest>>, ExternalServiceError> {
    let Some(members) = &service.requested_members else {
        return Ok(None);
    };
    serde::Deserialize::deserialize(members)
        .map(Some)
        .map_err(|error| ExternalServiceError::ParameterValidationFailed {
            service_id: service.id,
            reason: format!(
                "the members that cluster '{}' was asked for cannot be read ({error}); retry with \
                 a list of members",
                service.name
            ),
        })
}
