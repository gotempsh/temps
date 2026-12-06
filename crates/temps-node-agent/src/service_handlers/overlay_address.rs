// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The address a service container holds on the workload overlay, and
//! whether the container is one this agent created as that service: the
//! control plane stores and publishes the address only then.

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
