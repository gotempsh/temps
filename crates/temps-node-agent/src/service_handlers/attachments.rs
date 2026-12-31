// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a managed-service create may attach its container to. The volumes
//! and the network of a request are raw Docker input, so they are checked
//! before any Docker call, with or without a host policy file: see
//! [`AttachmentGuard`].

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use temps_service_protocol::AdmittedWorkload;
use temps_workload::{AttachmentGuard, AttachmentRefused, ManagedNetworks};

use super::error_response;
use crate::ServiceCreateRequest;

/// The Docker networks Temps manages on this machine: the app network and
/// the overlay, under the names this agent uses for them. The only ones a
/// container the control plane asks for is joined to.
pub(crate) fn managed_networks() -> ManagedNetworks {
    ManagedNetworks::new(
        temps_core::NETWORK_NAME.as_str(),
        [temps_network::overlay_name::current().docker_network],
    )
}

/// `POST /agent/services`. Answers the network to join: this machine's own
/// name for the one the request asks for.
pub(super) fn ensure_create_allowed(
    request: &ServiceCreateRequest,
) -> Result<Option<String>, AttachmentRefused> {
    create_allowed_on(&managed_networks(), request)
}

pub(super) fn create_allowed_on(
    networks: &ManagedNetworks,
    request: &ServiceCreateRequest,
) -> Result<Option<String>, AttachmentRefused> {
    let guard = AttachmentGuard::new(&request.name, networks);
    for (volume, path) in &request.volumes {
        guard.mount(volume, path)?;
    }
    guard.network(request.network.as_deref())
}

/// `POST /agent/services/workload`, which also recreates a database.
/// Admission already refuses a volume that is a path; the network is not
/// part of the plan it admits. Answers the network to join.
pub(super) fn ensure_plan_allowed(
    plan: &dyn AdmittedWorkload,
    network: Option<&str>,
) -> Result<Option<String>, AttachmentRefused> {
    plan_allowed_on(&managed_networks(), plan, network)
}

pub(super) fn plan_allowed_on(
    networks: &ManagedNetworks,
    plan: &dyn AdmittedWorkload,
    network: Option<&str>,
) -> Result<Option<String>, AttachmentRefused> {
    let guard = AttachmentGuard::new(plan.container_name(), networks);
    for volume in plan.volumes() {
        guard.volume(&volume)?;
    }
    guard.network(network)
}

pub(super) fn refused(refused: &AttachmentRefused) -> Response {
    tracing::warn!("Refused a managed-service create: {refused}");
    error_response(StatusCode::BAD_REQUEST, refused.to_string()).into_response()
}
