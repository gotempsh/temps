// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Repair managed service containers after the Docker app's VM restarts.
//!
//! A Mac worker's service containers publish their ports on the mesh
//! address, which exists only once the agent has configured `temps-wg0` in
//! the sidecar. When the VM boots, Docker restarts those containers (their
//! restart policy says so) before the agent is even running, so publishing
//! the port fails with "cannot assign requested address". Docker then either
//! leaves the container exited, or keeps it running with its network
//! attachment dropped: no address on its network, no published port. The
//! container still names its network (`HostConfig.NetworkMode`), so nothing
//! looks wrong until a workload cannot resolve it.
//!
//! [`repair_service_containers`] finds those containers and puts them back:
//! it reconnects a container to the network it names and starts it again,
//! once the mesh address exists. It only touches containers Temps manages as
//! external services, that publish on this node's mesh address, and that are
//! in one of those two broken states. A stopped container is only started
//! when Docker recorded the missing mesh address as the reason, or when this
//! agent stopped it itself and has not managed to start it again yet
//! ([`PendingStarts`]), so a service someone stopped stays stopped.
//!
//! App replicas also publish on the mesh address, but on a host port Docker
//! picks, which a restart would change under the control plane's routes.
//! They are left to the node runtime's reconciliation.

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;

use serde::Deserialize;
use temps_wireguard::vm::DockerEndpoint;

use super::{docker, docker_ok, strings, MacWorker, MacWorkerError};

/// Label every container Temps manages carries.
const MANAGED_LABEL: &str = "sh.temps.managed";
/// Label only external-service containers carry (`postgres`, `redis`, ...).
const SERVICE_TYPE_LABEL: &str = "sh.temps.service.type";
/// What Docker reports when a port cannot bind an address the VM lacks.
const ADDRESS_MISSING: &str = "cannot assign requested address";

/// The fields of `docker container inspect` this module reads.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InspectedContainer {
    pub name: String,
    pub state: ContainerState,
    pub host_config: HostConfig,
    #[serde(default)]
    pub network_settings: NetworkSettings,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ContainerState {
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub error: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct HostConfig {
    #[serde(default)]
    pub network_mode: String,
    #[serde(default)]
    pub port_bindings: Option<HashMap<String, Option<Vec<PortBinding>>>>,
    #[serde(default)]
    pub restart_policy: RestartPolicy,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PortBinding {
    #[serde(default)]
    pub host_ip: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RestartPolicy {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NetworkSettings {
    #[serde(default)]
    pub networks: Option<HashMap<String, serde_json::Value>>,
}

impl InspectedContainer {
    /// The name without Docker's leading `/`.
    fn container_name(&self) -> &str {
        self.name.trim_start_matches('/')
    }

    fn publishes_on(&self, mesh_address: Ipv4Addr) -> bool {
        let address = mesh_address.to_string();
        self.host_config
            .port_bindings
            .iter()
            .flat_map(|bindings| bindings.values())
            .flatten()
            .flatten()
            .any(|binding| binding.host_ip == address)
    }

    /// The user-defined network the container was created on, if any.
    fn named_network(&self) -> Option<&str> {
        let mode = self.host_config.network_mode.as_str();
        let builtin = matches!(mode, "" | "default" | "bridge" | "host" | "none");
        (!builtin && !mode.starts_with("container:")).then_some(mode)
    }

    fn attached_to(&self, network: &str) -> bool {
        self.network_settings
            .networks
            .as_ref()
            .is_some_and(|networks| networks.contains_key(network))
    }
}

/// What a broken service container needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceRepair {
    /// It lost the network it was created on: stop it if it runs, reconnect
    /// it, start it.
    Reattach {
        container: String,
        network: String,
        running: bool,
    },
    /// It exited because its port could not bind the mesh address.
    Start { container: String },
}

impl ServiceRepair {
    pub fn container(&self) -> &str {
        match self {
            ServiceRepair::Reattach { container, .. } | ServiceRepair::Start { container } => {
                container
            }
        }
    }
}

/// Containers this agent stopped or reconnected and has not started again
/// yet, by name. A repair interrupted between `network connect` and `start`
/// leaves a container stopped, attached and with no Docker error, which
/// would otherwise look exactly like one someone stopped on purpose. Kept for
/// the agent's lifetime; it holds at most the service containers of this
/// node.
#[derive(Debug, Default)]
pub struct PendingStarts(HashSet<String>);

impl PendingStarts {
    pub fn contains(&self, container: &str) -> bool {
        self.0.contains(container)
    }
}

/// Decide what, if anything, one service container needs. `pending_start`
/// says this agent still owes it a start (see [`PendingStarts`]). Pure, so
/// every case is tested without Docker.
pub fn plan_repair(
    container: &InspectedContainer,
    mesh_address: Ipv4Addr,
    pending_start: bool,
) -> Option<ServiceRepair> {
    if !container.publishes_on(mesh_address) {
        return None;
    }
    // Only what Docker itself was meant to keep running.
    if matches!(
        container.host_config.restart_policy.name.as_str(),
        "" | "no"
    ) {
        return None;
    }
    // A stopped container is only brought back when it stopped because the
    // mesh address was missing, or because this agent stopped it mid-repair:
    // anything else is someone's decision to keep it stopped.
    let running = container.state.running;
    if !running && !pending_start && !container.state.error.contains(ADDRESS_MISSING) {
        return None;
    }
    let name = container.container_name().to_string();
    if let Some(network) = container.named_network() {
        if !container.attached_to(network) {
            return Some(ServiceRepair::Reattach {
                container: name,
                network: network.to_string(),
                running,
            });
        }
    }
    (!running).then_some(ServiceRepair::Start { container: name })
}

/// What [`repair_service_containers`] did to one container.
#[derive(Debug)]
pub struct RepairOutcome {
    pub repair: ServiceRepair,
    pub result: Result<(), MacWorkerError>,
}

/// Find the managed service containers a VM restart broke and repair them.
///
/// Costs one `docker ps` and one `docker inspect` when nothing is broken.
/// Repairs nothing while the mesh address is missing from the VM, since a
/// restart would fail the same way: the next pass repairs them. A container
/// is recorded in `pending` before it is touched and forgotten once it runs,
/// so a repair that fails half way is finished by a later pass.
pub fn repair_service_containers(
    worker: &MacWorker,
    pending: &mut PendingStarts,
) -> Result<Vec<RepairOutcome>, MacWorkerError> {
    let endpoint = worker.endpoint();
    let containers = inspect_service_containers(&endpoint)?;
    // Forget what runs again, or no longer exists.
    pending.0.retain(|name| {
        containers
            .iter()
            .any(|container| container.container_name() == name && !container.state.running)
    });
    let repairs: Vec<ServiceRepair> = containers
        .iter()
        .filter_map(|container| {
            let owed = pending.contains(container.container_name());
            plan_repair(container, worker.mesh_address, owed)
        })
        .collect();
    if repairs.is_empty() || !mesh_address_present(worker.mesh_address)? {
        return Ok(Vec::new());
    }
    Ok(repairs
        .into_iter()
        .map(|repair| {
            pending.0.insert(repair.container().to_string());
            let result = apply_repair(&endpoint, &repair);
            if result.is_ok() {
                pending.0.remove(repair.container());
            }
            RepairOutcome { repair, result }
        })
        .collect())
}

fn inspect_service_containers(
    endpoint: &DockerEndpoint,
) -> Result<Vec<InspectedContainer>, MacWorkerError> {
    let ids = docker_ok(
        endpoint,
        &strings(&[
            "ps",
            "--all",
            "--quiet",
            "--filter",
            &format!("label={MANAGED_LABEL}=true"),
            "--filter",
            &format!("label={SERVICE_TYPE_LABEL}"),
        ]),
        None,
    )?;
    let ids: Vec<&str> = ids.split_whitespace().collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = strings(&["container", "inspect"]);
    args.extend(ids.iter().map(|id| id.to_string()));
    let output = docker(endpoint, &args, None)?;
    // A container removed between the two calls makes `inspect` exit
    // non-zero, but it still prints the others: parse what it printed.
    let containers: Vec<InspectedContainer> =
        serde_json::from_slice(&output.stdout).map_err(|error| MacWorkerError::Docker {
            operation: "container inspect".to_string(),
            host: endpoint.host.clone(),
            reason: format!("unexpected output for the managed service containers: {error}"),
        })?;
    Ok(containers)
}

fn mesh_address_present(mesh_address: Ipv4Addr) -> Result<bool, MacWorkerError> {
    let interface = temps_wireguard::mesh::MESH_INTERFACE;
    match temps_wireguard::vm::run(
        "read the mesh interface's addresses",
        &["ip", "-4", "-o", "addr", "show", "dev", interface],
        None,
    ) {
        Ok(text) => Ok(temps_wireguard::vm::parse_addresses(&text)
            .iter()
            .any(|address| address.split('/').next() == Some(&mesh_address.to_string()))),
        // No interface yet (the network sync loop has not configured it).
        Err(error) => {
            tracing::debug!(%error, "mesh interface not readable yet; repairing later");
            Ok(false)
        }
    }
}

fn apply_repair(endpoint: &DockerEndpoint, repair: &ServiceRepair) -> Result<(), MacWorkerError> {
    match repair {
        ServiceRepair::Reattach {
            container,
            network,
            running,
        } => {
            if *running {
                docker_ok(endpoint, &strings(&["stop", container]), None)?;
            }
            docker_ok(
                endpoint,
                &strings(&["network", "connect", network, container]),
                None,
            )?;
            docker_ok(endpoint, &strings(&["start", container]), None)?;
        }
        ServiceRepair::Start { container } => {
            docker_ok(endpoint, &strings(&["start", container]), None)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESH: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 9);

    fn service(running: bool, attached: bool, error: &str) -> InspectedContainer {
        serde_json::from_value(serde_json::json!({
            "Name": "/postgres-orders-db",
            "State": { "Running": running, "Error": error },
            "HostConfig": {
                "NetworkMode": "temps-app-network",
                "PortBindings": { "5432/tcp": [{ "HostIp": "10.0.0.9", "HostPort": "6115" }] },
                "RestartPolicy": { "Name": "unless-stopped" }
            },
            "NetworkSettings": {
                "Networks": if attached {
                    serde_json::json!({ "temps-app-network": { "IPAddress": "172.20.0.2" } })
                } else {
                    serde_json::json!({})
                }
            }
        }))
        .unwrap()
    }

    #[test]
    fn a_running_service_that_lost_its_network_is_reattached() {
        let repair = plan_repair(&service(true, false, ""), MESH, false);
        assert_eq!(
            repair,
            Some(ServiceRepair::Reattach {
                container: "postgres-orders-db".to_string(),
                network: "temps-app-network".to_string(),
                running: true,
            })
        );
    }

    #[test]
    fn a_service_that_exited_on_the_missing_mesh_address_is_started() {
        let error = "driver failed programming external connectivity on endpoint x: failed to \
                     bind host port 10.0.0.9:6115/tcp: cannot assign requested address";
        let repair = plan_repair(&service(false, true, error), MESH, false);
        assert_eq!(
            repair,
            Some(ServiceRepair::Start {
                container: "postgres-orders-db".to_string()
            })
        );
    }

    #[test]
    fn a_healthy_service_is_left_alone() {
        assert_eq!(plan_repair(&service(true, true, ""), MESH, false), None);
    }

    #[test]
    fn a_detached_service_someone_stopped_is_left_alone() {
        // Detached by the VM restart, then stopped before a repair pass ran:
        // stopped on purpose, with no Docker error.
        assert_eq!(plan_repair(&service(false, false, ""), MESH, false), None);
    }

    #[test]
    fn a_detached_service_that_exited_on_the_missing_address_is_reattached() {
        let error = "failed to bind host port 10.0.0.9:6115/tcp: cannot assign requested address";
        assert_eq!(
            plan_repair(&service(false, false, error), MESH, false),
            Some(ServiceRepair::Reattach {
                container: "postgres-orders-db".to_string(),
                network: "temps-app-network".to_string(),
                running: false,
            })
        );
    }

    #[test]
    fn a_start_this_agent_owes_is_retried() {
        // Reconnected, then `docker start` failed: stopped, attached, no error.
        assert_eq!(
            plan_repair(&service(false, true, ""), MESH, true),
            Some(ServiceRepair::Start {
                container: "postgres-orders-db".to_string()
            })
        );
    }

    #[test]
    fn an_owed_start_of_a_running_container_needs_nothing() {
        assert_eq!(plan_repair(&service(true, true, ""), MESH, true), None);
    }

    #[test]
    fn a_service_someone_stopped_is_left_alone() {
        // A clean stop keeps the network attachment and records no error.
        assert_eq!(plan_repair(&service(false, true, ""), MESH, false), None);
    }

    #[test]
    fn a_service_that_exited_for_another_reason_is_left_alone() {
        let error = "OCI runtime create failed: no such file";
        assert_eq!(plan_repair(&service(false, true, error), MESH, false), None);
    }

    #[test]
    fn only_containers_publishing_on_this_mesh_address_are_repaired() {
        assert_eq!(
            plan_repair(
                &service(true, false, ""),
                Ipv4Addr::new(10, 0, 0, 10),
                false
            ),
            None
        );
    }

    #[test]
    fn a_container_docker_is_not_meant_to_restart_is_left_alone() {
        let mut container = service(true, false, "");
        container.host_config.restart_policy.name = "no".to_string();
        assert_eq!(plan_repair(&container, MESH, false), None);
    }

    #[test]
    fn builtin_network_modes_are_never_reattached() {
        for mode in ["bridge", "host", "none", "default", "container:abc"] {
            let mut container = service(true, false, "");
            container.host_config.network_mode = mode.to_string();
            assert_eq!(plan_repair(&container, MESH, false), None, "{mode}");
        }
    }

    #[test]
    fn inspect_output_with_null_ports_and_networks_parses() {
        let containers: Vec<InspectedContainer> = serde_json::from_value(serde_json::json!([{
            "Name": "/redis-cache",
            "State": { "Running": true },
            "HostConfig": { "NetworkMode": "temps-app-network", "PortBindings": null },
            "NetworkSettings": { "Networks": null }
        }]))
        .unwrap();
        assert_eq!(plan_repair(&containers[0], MESH, false), None);
    }
}
