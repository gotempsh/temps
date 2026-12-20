// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Attaching a service container to the workload overlay, the address it
//! holds there, and whether the container is one this agent created as
//! that service: the control plane stores and publishes the address only
//! then.

/// Pull the container's IP on the multi-host overlay (`temps-overlay`) out
/// of a `docker inspect` result. Returns `None` when the container isn't
/// attached to the overlay (single-host clusters), or when the inspect
/// payload doesn't carry network settings yet (rare, transient post-start).
///
/// We deliberately don't hard-code the network name — the agent's overlay
/// is whatever `temps_network::overlay_name::current()` names (`temps0`
/// unless the control plane chose another, ADR 059).
pub(super) fn extract_overlay_ip(
    info: &bollard::models::ContainerInspectResponse,
) -> Option<String> {
    let overlay_name = temps_network::overlay_name::current().docker_network;
    let networks = info.network_settings.as_ref()?.networks.as_ref()?;
    let entry = networks.get(&overlay_name)?;
    let ip = entry.ip_address.as_deref()?.trim();
    if ip.is_empty() {
        None
    } else {
        Some(ip.to_string())
    }
}

/// Whether `info` is a container this agent created as managed service
/// container `name`: it carries the labels [`super::create_service`] gives one,
/// naming that container. A container someone else started under the same
/// name (a legacy service's canonical name, say) has none of them.
pub(super) fn created_as_managed_service(
    info: &bollard::models::ContainerInspectResponse,
    name: &str,
) -> bool {
    let Some(labels) = info.config.as_ref().and_then(|c| c.labels.as_ref()) else {
        return false;
    };
    let label = |key: &str| labels.get(key).map(String::as_str);
    label("sh.temps.managed") == Some("true")
        && label("sh.temps.service") == Some("true")
        && label("sh.temps.service.type").is_some_and(|kind| !kind.is_empty())
        && label("sh.temps.service.name") == Some(name)
}

/// Attach a container to the multi-host overlay network (ADR-011) if the
/// overlay exists on this host. Best-effort: returns `Ok(())` when the
/// overlay isn't bootstrapped yet (single-host mode) or when the
/// container is already attached.
///
/// The agent calls this between `create_container` and `start_container`
/// for service members so they come up dual-attached to both the legacy
/// `temps-app-network` (so existing single-host code paths keep working)
/// AND `temps-overlay` (so cross-node DNS records can be written and
/// apps anywhere on the overlay can reach the container by FQDN VIP).
///
/// The overlay address is fixed (`IPAMConfig.IPv4Address`), so a restart or
/// a reboot gives the container its own address back rather than whichever
/// one Docker hands out first, which another container may have had.
///
/// A recreate's replacement takes over the address of the original it
/// replaces (set aside, stopped, under `<name>-pre-recreate-<stamp>`), so
/// the service's records keep naming it. `hint` comes from the control
/// plane with a create: the address the service's records name now, kept
/// when free, and the addresses other records on this node still name,
/// which are never handed out.
pub(crate) async fn attach_to_overlay_if_present(
    docker: &bollard::Docker,
    container_id: &str,
    hint: Option<&temps_service_protocol::OverlayAddressHint>,
) -> std::result::Result<(), temps_network::NetworkError> {
    let overlay_name = temps_network::overlay_name::current().docker_network;

    // Cheap existence probe — if the overlay isn't here, skip silently.
    let networks = docker
        .list_networks(None::<bollard::query_parameters::ListNetworksOptions>)
        .await
        .map_err(|error| temps_network::NetworkError::Docker {
            op: "list_networks",
            network: overlay_name.clone(),
            reason: error.to_string(),
        })?;
    let exists = networks
        .iter()
        .any(|n| n.name.as_deref() == Some(overlay_name.as_str()));
    if !exists {
        tracing::debug!(
            container = %container_id,
            overlay = %overlay_name,
            "overlay network not present on this host; skipping attach (single-host mode)"
        );
        return Ok(());
    }

    // The name decides which set-aside original this container replaces.
    let name = docker
        .inspect_container(
            container_id,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .map_err(|error| temps_network::NetworkError::Docker {
            op: "inspect_container",
            network: overlay_name.clone(),
            reason: format!("container {container_id}: {error}"),
        })?
        .name
        .map(|name| name.trim_start_matches('/').to_string())
        .unwrap_or_default();
    let constraints = overlay_constraints(hint);
    let replaces = |other: &str| {
        !name.is_empty() && temps_service_protocol::overlay_address::is_set_aside_name(&name, other)
    };
    let address = temps_network::static_address::connect_with_constraints(
        docker,
        &overlay_name,
        container_id,
        &constraints,
        &replaces,
    )
    .await?;
    tracing::info!(
        container = %container_id,
        name = %name,
        overlay = %overlay_name,
        address = ?address,
        reserved = constraints.reserved.len(),
        "service container is on the overlay"
    );
    Ok(())
}

/// The control plane's hint as the address planner's constraints.
fn overlay_constraints(
    hint: Option<&temps_service_protocol::OverlayAddressHint>,
) -> temps_network::static_address::AddressConstraints {
    let Some(hint) = hint else {
        return Default::default();
    };
    temps_network::static_address::AddressConstraints {
        preferred: hint.preferred,
        reserved: hint.reserved.iter().copied().collect(),
    }
}

/// Whether `info` is labelled as a managed service container, by either
/// scheme a managed service is created under: the agent's own service
/// labels, or the workload labels of a service created from its workload
/// spec (`sh.temps.kind=service`, ADR-055). A deployment replica, a
/// sandbox, a Compose container or an unlabelled container is not.
pub(super) fn labelled_as_managed_service(
    info: &bollard::models::ContainerInspectResponse,
) -> bool {
    let Some(labels) = info.config.as_ref().and_then(|c| c.labels.as_ref()) else {
        return false;
    };
    let label = |key: &str| labels.get(key).map(String::as_str);
    let agent_service = label("sh.temps.managed") == Some("true")
        && label("sh.temps.service") == Some("true")
        && label("sh.temps.service.type").is_some_and(|kind| !kind.is_empty());
    let workload_service =
        label(temps_workload::labels::KIND) == Some(temps_workload::WorkloadKind::Service.as_str());
    agent_service || workload_service
}
