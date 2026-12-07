// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a create answers with for the container it just started: its ID and
//! the host port it publishes. Never a success without either.

use bollard::models::ContainerInspectResponse;

/// The ID of a container just started: the one its inspect read, else the
/// one its create returned; `None` when neither is known.
pub(super) fn started_container_id(
    inspected: Option<String>,
    created: Option<String>,
) -> Option<String> {
    inspected
        .filter(|id| !id.is_empty())
        .or(created.filter(|id| !id.is_empty()))
}

/// The host port Docker bound for one of the container's published ports,
/// as its inspect read it; `None` while none is bound (or the read is of a
/// container that publishes none).
pub(super) fn assigned_host_port(info: &ContainerInspectResponse) -> Option<u16> {
    info.network_settings
        .as_ref()?
        .ports
        .as_ref()?
        .values()
        .flatten()
        .flatten()
        .find_map(|binding| binding.host_port.as_deref()?.parse::<u16>().ok())
        .filter(|port| *port != 0)
}

/// The host port a started container answers on: the fixed one it was
/// created with, else the one Docker assigned (`assigned`, read by its
/// inspect). `None` when the port was left to Docker and no read saw it: a
/// create answers that with an error, never with port 0.
pub(super) fn started_host_port(fixed: Option<u16>, assigned: Option<u16>) -> Option<u16> {
    fixed
        .filter(|port| *port != 0)
        .or(assigned.filter(|port| *port != 0))
}

#[cfg(test)]
mod tests {
    use super::{assigned_host_port, started_container_id, started_host_port};
    use bollard::models::{ContainerInspectResponse, NetworkSettings, PortBinding};
    use std::collections::HashMap;

    /// A create whose inspect after start failed or timed out still answers
    /// with the ID of the container it started (from the create itself);
    /// with neither, there is no ID to answer with.
    #[test]
    fn a_started_container_keeps_the_id_its_create_returned() {
        let created = || Some("created-id".to_string());
        assert_eq!(
            started_container_id(None, created()).as_deref(),
            Some("created-id")
        );
        assert_eq!(
            started_container_id(Some(String::new()), created()).as_deref(),
            Some("created-id")
        );
        assert_eq!(
            started_container_id(Some("inspected-id".to_string()), created()).as_deref(),
            Some("inspected-id")
        );
        assert_eq!(started_container_id(None, None), None);
    }

    fn inspected_with(host_port: Option<&str>) -> ContainerInspectResponse {
        let binding = PortBinding {
            host_ip: Some("10.0.0.5".to_string()),
            host_port: host_port.map(str::to_string),
        };
        ContainerInspectResponse {
            network_settings: Some(NetworkSettings {
                ports: Some(HashMap::from([(
                    "5432/tcp".to_string(),
                    Some(vec![binding]),
                )])),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A port left to Docker is answered only once a read saw it bound: an
    /// inspect that timed out, or saw no binding yet, gives no port, never
    /// port 0. A fixed port needs no read.
    #[test]
    fn a_port_left_to_docker_is_never_answered_as_zero() {
        assert_eq!(started_host_port(None, None), None);
        assert_eq!(
            started_host_port(None, assigned_host_port(&inspected_with(None))),
            None
        );
        assert_eq!(
            started_host_port(None, assigned_host_port(&inspected_with(Some("0")))),
            None
        );
        assert_eq!(
            started_host_port(
                None,
                assigned_host_port(&ContainerInspectResponse::default())
            ),
            None
        );
        assert_eq!(
            started_host_port(None, assigned_host_port(&inspected_with(Some("49153")))),
            Some(49153)
        );
        assert_eq!(started_host_port(Some(5432), None), Some(5432));
        assert_eq!(started_host_port(Some(5432), Some(49153)), Some(5432));
    }
}
