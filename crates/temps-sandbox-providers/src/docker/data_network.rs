// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A sandbox's data network, which joins it to the data services (Postgres,
//! Redis, S3, ...) it may reach: the request it is created with, and removing
//! it when the sandbox is deleted.
//!
//! Each data network holds a subnet from Docker's finite address pools for as
//! long as it exists. Before, nothing removed one, so every sandbox ever joined
//! to a service left its network behind until the host could not create any
//! more networks.
//!
//! Only networks Temps created are ever removed: they carry
//! [`SANDBOX_DATA_NETWORK_LABEL`] *and* are named
//! [`SANDBOX_DATA_NETWORK_PREFIX`]`<id>`. One that a sandbox container,
//! running or stopped, is still on is left alone, since a stopped sandbox
//! gets its endpoint back from it when it starts.
//!
//! Each new data network is also labelled with this Temps instance's preview
//! gateway ([`SANDBOX_PREVIEW_GATEWAY_LABEL`]), the instance scope isolated
//! sandbox networks already carry. The start-up sweep only removes networks
//! with that label for this instance, so it never races another instance on
//! the same Docker daemon that is (re)attaching one of its sandboxes, and no
//! removal touches a network labelled for another instance. Within this
//! process, a membership change and a sweep of the same sandbox exclude each
//! other through the same claim a create holds.

use super::*;

/// Label (value `"true"`) on every sandbox data network.
pub(super) const SANDBOX_DATA_NETWORK_LABEL: &str = "sh.temps.sandbox-data-network";

/// Every sandbox data network is named this, then the sandbox's opaque id
/// (the same id its container is named after, see [`SANDBOX_NAME_PREFIX`]).
pub(super) const SANDBOX_DATA_NETWORK_PREFIX: &str = "temps-sandbox-data-";

/// The request a sandbox data network is created with: an internal,
/// IPv4-only bridge labelled as Temps', for the instance whose preview
/// gateway is `gateway`.
pub(super) fn sandbox_data_network_request(
    network_name: &str,
    gateway: &str,
) -> bollard::models::NetworkCreateRequest {
    bollard::models::NetworkCreateRequest {
        name: network_name.to_string(),
        driver: Some("bridge".to_string()),
        internal: Some(true),
        enable_ipv6: Some(false),
        labels: Some(HashMap::from([
            (SANDBOX_DATA_NETWORK_LABEL.to_string(), "true".to_string()),
            (
                SANDBOX_PREVIEW_GATEWAY_LABEL.to_string(),
                gateway.to_string(),
            ),
        ])),
        ..Default::default()
    }
}

/// Whether a network is labelled for the instance whose preview gateway is
/// `gateway`: positive ownership, which a network created before data
/// networks carried the label does not have.
fn labelled_for_gateway(labels: Option<&HashMap<String, String>>, gateway: &str) -> bool {
    labels
        .and_then(|labels| labels.get(SANDBOX_PREVIEW_GATEWAY_LABEL))
        .is_some_and(|labelled| labelled == gateway)
}

/// The data network Temps names for the sandbox container `container_name`
/// (`temps-sandbox-<id>` → `temps-sandbox-data-<id>`), or `None` for a name
/// that is not a sandbox container's.
pub(super) fn data_network_for_container(container_name: &str) -> Option<String> {
    let id = container_name.strip_prefix(SANDBOX_NAME_PREFIX)?;
    (!id.is_empty()).then(|| format!("{SANDBOX_DATA_NETWORK_PREFIX}{id}"))
}

/// The sandbox container a data network is named for: the inverse of
/// [`data_network_for_container`].
fn container_for_data_network(network_name: &str) -> Option<String> {
    let id = network_name.strip_prefix(SANDBOX_DATA_NETWORK_PREFIX)?;
    (!id.is_empty()).then(|| format!("{SANDBOX_NAME_PREFIX}{id}"))
}

/// Whether `network` is a data network Temps created: labelled as one *and*
/// named like one. A network that has only one of the two is someone else's.
/// Takes the name and labels Docker reports, from a listing or an inspection.
pub(super) fn is_temps_data_network(
    name: Option<&str>,
    labels: Option<&HashMap<String, String>>,
) -> bool {
    let labelled = labels
        .and_then(|labels| labels.get(SANDBOX_DATA_NETWORK_LABEL))
        .is_some_and(|value| value == "true");
    let named = name.and_then(container_for_data_network).is_some();
    labelled && named
}

/// Whether `network` is at least `min_age` old at `now_unix`. One without a
/// creation time is treated as new.
fn is_old_enough(
    network: &bollard::models::Network,
    now_unix: i64,
    min_age: std::time::Duration,
) -> bool {
    network
        .created
        .and_then(|created| now_unix.checked_sub(created.unix_timestamp()))
        .and_then(|age| u64::try_from(age).ok())
        .is_some_and(|age| age >= min_age.as_secs())
}

/// The data networks among a container's networks, by name. Whether each is
/// really Temps' is checked when it is removed.
pub(super) fn data_networks_of(info: &bollard::models::ContainerInspectResponse) -> Vec<String> {
    let mut names: Vec<String> = info
        .network_settings
        .as_ref()
        .and_then(|settings| settings.networks.as_ref())
        .map(|networks| {
            networks
                .keys()
                .filter(|name| container_for_data_network(name).is_some())
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// How long a change of who is on a sandbox's data network waits for a sweep
/// of that sandbox to finish. Removing one network takes a few Docker calls,
/// so a wait this long means the daemon is not answering.
pub(super) const MEMBERSHIP_CHANGE_CLAIM_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(60);

/// What [`DockerSandboxProvider::remove_data_network_if_unused`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DataNetworkRemoval {
    /// The network was removed.
    Removed,
    /// There was no such network: already removed, or never created.
    Absent,
    /// The network exists but Temps did not create it; it was not touched.
    NotManaged,
    /// The network is labelled for another Temps instance's preview gateway
    /// (another instance on the same Docker daemon); it was not touched.
    OtherInstance(String),
    /// A sandbox container (running or stopped) is still on the network, so
    /// it was left as it was. Holds the containers' names.
    InUse(Vec<String>),
    /// Docker refused or failed; the reason says which step and why.
    Failed(String),
}

impl DockerSandboxProvider {
    /// Claim the sandbox `container_name` for a change of who is on its data
    /// network, waiting at most `deadline` for a sweep of it to finish. The
    /// claim is the one a create holds, so a sweep skips the sandbox while it
    /// is held. Past the deadline the change is refused with a conflict that
    /// says why, and nothing was changed.
    pub(super) async fn claim_for_membership_change(
        &self,
        container_name: &str,
        deadline: std::time::Duration,
    ) -> Result<CreateInFlight<'_>, AgentError> {
        let give_up = tokio::time::Instant::now() + deadline;
        loop {
            if let Some(guard) = CreateInFlight::try_new(&self.creates_in_flight, container_name) {
                return Ok(guard);
            }
            if tokio::time::Instant::now() >= give_up {
                return Err(AgentError::SandboxConflictOnNode {
                    sandbox: container_name.to_string(),
                    node_name: "this node".to_string(),
                    reason: format!(
                        "the sandbox's leftover networks were still being cleaned up after {}s, \
                         so its data network was not changed; try again",
                        deadline.as_secs()
                    ),
                });
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// The data networks of the sandbox `handle`, read before its container
    /// is removed (afterwards Docker no longer says which networks it was on),
    /// plus the one Temps names after its container, which covers a container
    /// that is already gone or that could not be inspected.
    pub(super) async fn sandbox_data_networks(&self, handle: &SandboxHandle) -> Vec<String> {
        let mut networks = match self
            .docker
            .inspect_container(
                &handle.sandbox_id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => data_networks_of(&info),
            Err(error) if docker_error_is_not_found(&error) => Vec::new(),
            Err(error) => {
                tracing::warn!(
                    sandbox = %handle.sandbox_name,
                    "Could not read the data networks of a sandbox before removing it; \
                     only the one named after it is removed now, the start-up sweep \
                     removes any other: {error}"
                );
                Vec::new()
            }
        };
        networks.extend(data_network_for_container(&handle.sandbox_name));
        networks.sort();
        networks.dedup();
        networks
    }

    /// Remove the sandbox data network `name`, if Temps created it and no
    /// sandbox container, running or stopped, is on it any more.
    ///
    /// The other containers on it are the data services Temps attached for
    /// that sandbox; they are detached first (as when a service is taken off
    /// a sandbox) and keep running. Idempotent: a network that is already
    /// gone is [`DataNetworkRemoval::Absent`]. Never fails the caller; every
    /// outcome but `Removed` and `Absent` is logged with its reason.
    pub(super) async fn remove_data_network_if_unused(&self, name: &str) -> DataNetworkRemoval {
        let network = match self
            .docker
            .inspect_network(
                name,
                None::<bollard::query_parameters::InspectNetworkOptions>,
            )
            .await
        {
            Ok(network) => network,
            Err(error) if docker_error_is_not_found(&error) => return DataNetworkRemoval::Absent,
            Err(error) => {
                let reason = format!("inspect sandbox data network '{name}': {error}");
                tracing::warn!(
                    network = name,
                    "Could not remove a sandbox data network: {reason}"
                );
                return DataNetworkRemoval::Failed(reason);
            }
        };
        if !is_temps_data_network(network.name.as_deref(), network.labels.as_ref()) {
            tracing::warn!(
                network = name,
                "Leaving a network named like a sandbox data network that Temps did not create \
                 (it lacks the {SANDBOX_DATA_NETWORK_LABEL}=true label)"
            );
            return DataNetworkRemoval::NotManaged;
        }
        let gateway = self
            .config
            .preview_gateway_container_name
            .read()
            .await
            .clone();
        if let Some(labelled) = network_labelled_for_another_gateway(&network, &gateway) {
            tracing::warn!(
                network = name,
                network_gateway = %labelled,
                "Leaving a sandbox data network that belongs to another Temps instance's preview gateway"
            );
            return DataNetworkRemoval::OtherInstance(labelled.to_string());
        }

        // Stopped containers keep their endpoint configuration, and are not
        // in the network's own list, so ask for every container on it.
        let members = match self
            .docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                filters: Some(HashMap::from([(
                    "network".to_string(),
                    vec![name.to_string()],
                )])),
                ..Default::default()
            }))
            .await
        {
            Ok(members) => members,
            Err(error) => {
                let reason =
                    format!("list the containers on sandbox data network '{name}': {error}");
                tracing::warn!(
                    network = name,
                    "Could not remove a sandbox data network: {reason}"
                );
                return DataNetworkRemoval::Failed(reason);
            }
        };
        let sandboxes: Vec<String> = members
            .iter()
            .filter(|container| {
                container
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get(SANDBOX_CONTAINER_LABEL))
                    .is_some_and(|value| value == "true")
            })
            .map(|container| {
                container
                    .names
                    .as_ref()
                    .and_then(|names| names.first())
                    .map(|name| name.trim_start_matches('/').to_string())
                    .or_else(|| container.id.clone())
                    .unwrap_or_default()
            })
            .collect();
        if !sandboxes.is_empty() {
            tracing::info!(
                network = name,
                sandboxes = ?sandboxes,
                "Leaving a sandbox data network that a sandbox is still on"
            );
            return DataNetworkRemoval::InUse(sandboxes);
        }

        // Every service endpoint, running or stopped: a stopped service still
        // on a removed network could not start again.
        let mut services: Vec<String> = members
            .into_iter()
            .filter_map(|container| container.id)
            .chain(network.containers.unwrap_or_default().into_keys())
            .collect();
        services.sort();
        services.dedup();
        for container in services {
            match self
                .docker
                .disconnect_network(
                    name,
                    bollard::models::NetworkDisconnectRequest {
                        container: container.clone(),
                        force: Some(true),
                    },
                )
                .await
            {
                Ok(()) => {}
                Err(error) if docker_error_is_not_found(&error) => {}
                Err(error) => {
                    // Docker refuses the removal below while it is attached,
                    // which is reported there.
                    tracing::warn!(
                        network = name,
                        container = %container,
                        "Could not detach a service from the data network of a removed sandbox: {error}"
                    );
                }
            }
        }

        match self.docker.remove_network(name).await {
            Ok(()) => {
                tracing::info!(
                    network = name,
                    "Removed the data network of a removed sandbox"
                );
                DataNetworkRemoval::Removed
            }
            Err(error) if docker_error_is_not_found(&error) => DataNetworkRemoval::Absent,
            Err(error) => {
                let reason = format!("remove sandbox data network '{name}': {error}");
                tracing::warn!(
                    network = name,
                    "Could not remove the data network of a removed sandbox; it is still in \
                     use, and the start-up sweep tries again: {reason}"
                );
                DataNetworkRemoval::Failed(reason)
            }
        }
    }

    /// Remove the sandbox data networks at least `min_age` old that no
    /// sandbox container is on: those whose removal with their sandbox failed,
    /// or whose sandbox was removed behind Temps' back. Only networks Temps
    /// created ([`is_temps_data_network`]) *and* labelled for this instance's
    /// preview gateway are candidates: another instance on the same daemon may
    /// be attaching one of its sandboxes right now, which this instance cannot
    /// see. A sandbox of this instance whose network is being reconfigured,
    /// or which is being created, holds a claim that makes the sweep skip it,
    /// and the age keeps a network that is being set up right now. Returns how
    /// many were removed. Best effort: failures are logged and never block
    /// the caller.
    pub(super) async fn reap_orphaned_data_networks(&self, min_age: std::time::Duration) -> usize {
        let networks = match self
            .docker
            .list_networks(Some(
                bollard::query_parameters::ListNetworksOptionsBuilder::new()
                    .filters(&HashMap::from([(
                        "label".to_string(),
                        vec![format!("{SANDBOX_DATA_NETWORK_LABEL}=true")],
                    )]))
                    .build(),
            ))
            .await
        {
            Ok(networks) => networks,
            Err(error) => {
                tracing::warn!("Could not list sandbox data networks to reap orphans: {error}");
                return 0;
            }
        };
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
            });
        let gateway = self
            .config
            .preview_gateway_container_name
            .read()
            .await
            .clone();
        let mut reaped = 0;
        for network in &networks {
            // Docker's label filter is trusted for nothing: check again.
            if !is_temps_data_network(network.name.as_deref(), network.labels.as_ref())
                || !labelled_for_gateway(network.labels.as_ref(), &gateway)
                || !is_old_enough(network, now_unix, min_age)
            {
                continue;
            }
            let Some(name) = network.name.as_deref() else {
                continue;
            };
            // A create of the sandbox this network is named for, or a change
            // of who is on its data network, waits for the reap, and the reap
            // skips a sandbox that is in either right now.
            let owner = container_for_data_network(name).unwrap_or_default();
            let Some(_claim) = ReapClaim::try_new(&self.creates_in_flight, &owner) else {
                continue;
            };
            if self.remove_data_network_if_unused(name).await == DataNetworkRemoval::Removed {
                reaped += 1;
            }
        }
        reaped
    }
}

#[cfg(test)]
mod tests;
