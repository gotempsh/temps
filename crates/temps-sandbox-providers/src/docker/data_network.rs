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
//! Deleting a sandbox removes its own data network. The sweep for networks
//! left behind ([`DockerSandboxProvider::release_orphaned_data_networks`])
//! can only infer that a sandbox is gone, so it also needs positive evidence:
//! - the network is labelled with this Temps instance's preview gateway
//!   ([`SANDBOX_PREVIEW_GATEWAY_LABEL`], the instance scope isolated sandbox
//!   networks already carry), so it never races another instance on the same
//!   Docker daemon that is (re)attaching one of its sandboxes;
//! - the sandbox's home volume is gone: a rebuild or restore keeps it, and the
//!   data network with it, while the container is replaced;
//! - nothing in this process is creating the sandbox or changing who is on its
//!   data network (the claim a create holds).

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

/// How long deleting a sandbox waits for a change of who is on its data
/// network to finish before leaving the network to the sweep.
const DELETE_CLAIM_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// How often a claim is tried again while something else holds it.
const CLAIM_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Whether releasing the leftovers of a sandbox whose container is gone also
/// removes its data network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReleaseDataNetwork {
    /// The sandbox is deleted.
    Remove,
    /// The sandbox comes back under the same name (a rebuild or restore).
    Keep,
}

/// What [`DockerSandboxProvider::remove_data_network_if_unused`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DataNetworkRemoval {
    /// The network was removed.
    Removed,
    /// There was no such network: already removed, or never created.
    Absent,
    /// The network exists but Temps did not create it; it was not touched.
    NotManaged,
    /// A sandbox container (running or stopped) is still on the network, so
    /// it was left as it was. Holds the containers' names.
    InUse(Vec<String>),
    /// Docker refused or failed; the reason says which step and why.
    Failed(String),
}

impl DockerSandboxProvider {
    /// Claim the sandbox `container_name` for a change of who is on its data
    /// network, waiting at most `deadline` for a sweep or delete of it to
    /// finish. The claim is the one a create holds, so a sweep skips the
    /// sandbox while it is held. Past the deadline the change is refused with
    /// a conflict that says why, and nothing was changed.
    pub(super) async fn claim_for_membership_change(
        &self,
        container_name: &str,
        deadline: std::time::Duration,
    ) -> Result<CreateInFlight<'_>, AgentError> {
        let give_up = tokio::time::Instant::now() + deadline;
        loop {
            // The deadline first: a claim that frees up only at or after it
            // is not taken.
            let now = tokio::time::Instant::now();
            if now >= give_up {
                return Err(AgentError::SandboxConflictOnNode {
                    sandbox: container_name.to_string(),
                    node_name: "this node".to_string(),
                    reason: format!(
                        "the sandbox's networks were still being cleaned up after {}s, \
                         so its data network was not changed; try again",
                        deadline.as_secs()
                    ),
                });
            }
            if let Some(guard) = CreateInFlight::try_new(&self.creates_in_flight, container_name) {
                return Ok(guard);
            }
            // Never sleep past the deadline.
            tokio::time::sleep(CLAIM_POLL.min(give_up - now)).await;
        }
    }

    /// Wait at most `deadline` to claim the sandbox `container_name` for
    /// removing its data networks, so no change of who is on them runs at the
    /// same time. `None` when the deadline passed.
    async fn claim_for_data_network_removal(
        &self,
        container_name: &str,
        deadline: std::time::Duration,
    ) -> Option<ReapClaim<'_>> {
        let give_up = tokio::time::Instant::now() + deadline;
        loop {
            let now = tokio::time::Instant::now();
            if now >= give_up {
                return None;
            }
            if let Some(claim) = ReapClaim::try_new(&self.creates_in_flight, container_name) {
                return Some(claim);
            }
            tokio::time::sleep(CLAIM_POLL.min(give_up - now)).await;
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
                     only the one named after it is removed now: {error}"
                );
                Vec::new()
            }
        };
        networks.extend(data_network_for_container(&handle.sandbox_name));
        networks.sort();
        networks.dedup();
        networks
    }

    /// Whether the sandbox `container_name`, whose container is gone, may be
    /// coming back under the same name, so its data network must stay: its
    /// home volume still exists. A rebuild, restore or runtime replacement
    /// keeps that volume while it replaces the container, and only a full
    /// delete removes it. When Docker cannot say, the sandbox may be kept.
    pub(super) async fn sandbox_may_be_kept(&self, container_name: &str) -> bool {
        let home_volume = Self::home_volume_name(container_name);
        match self.docker.inspect_volume(&home_volume).await {
            Err(error) if docker_error_is_not_found(&error) => false,
            Ok(_) => {
                tracing::debug!(
                    sandbox = container_name,
                    volume = %home_volume,
                    "Keeping a sandbox's data network: its home volume still exists"
                );
                true
            }
            Err(error) => {
                tracing::warn!(
                    sandbox = container_name,
                    volume = %home_volume,
                    "Could not check whether a sandbox is kept for a rebuild; \
                     leaving its data network: {error}"
                );
                true
            }
        }
    }

    /// Remove the data networks `networks` of the deleted sandbox
    /// `container_name`, once no change of who is on them is running (one
    /// that started before the delete finishes first; one that starts after
    /// finds the container gone and changes nothing). Best effort: what cannot
    /// be removed is logged and never fails the delete.
    pub(super) async fn remove_deleted_sandbox_data_networks(
        &self,
        container_name: &str,
        networks: &[String],
    ) {
        if networks.is_empty() {
            return;
        }
        let Some(_claim) = self
            .claim_for_data_network_removal(container_name, DELETE_CLAIM_DEADLINE)
            .await
        else {
            tracing::warn!(
                sandbox = container_name,
                networks = ?networks,
                "A change of the deleted sandbox's data network did not finish within {}s; \
                 leaving its data networks",
                DELETE_CLAIM_DEADLINE.as_secs()
            );
            return;
        };
        for network in networks {
            self.remove_data_network_if_unused(network).await;
        }
    }

    /// Remove the sandbox data network `target` (its name or ID), if Temps
    /// created it and no sandbox container, running or stopped, is on it any
    /// more.
    ///
    /// The other containers on it are the data services Temps attached for
    /// that sandbox; they are detached first (as when a service is taken off
    /// a sandbox) and keep running. Idempotent: a network that is already
    /// gone is [`DataNetworkRemoval::Absent`]. Never fails the caller; every
    /// outcome but `Removed` and `Absent` is logged with its reason.
    pub(super) async fn remove_data_network_if_unused(&self, target: &str) -> DataNetworkRemoval {
        let network = match self
            .docker
            .inspect_network(
                target,
                None::<bollard::query_parameters::InspectNetworkOptions>,
            )
            .await
        {
            Ok(network) => network,
            Err(error) if docker_error_is_not_found(&error) => return DataNetworkRemoval::Absent,
            Err(error) => {
                let reason = format!("inspect sandbox data network '{target}': {error}");
                tracing::warn!(
                    network = target,
                    "Could not remove a sandbox data network: {reason}"
                );
                return DataNetworkRemoval::Failed(reason);
            }
        };
        if !is_temps_data_network(network.name.as_deref(), network.labels.as_ref()) {
            tracing::warn!(
                network = target,
                "Leaving a network named like a sandbox data network that Temps did not create \
                 (it lacks the {SANDBOX_DATA_NETWORK_LABEL}=true label)"
            );
            return DataNetworkRemoval::NotManaged;
        }
        let name = network.name.clone().unwrap_or_else(|| target.to_string());
        // Detaching and removing go by the ID of the network just checked,
        // never by `target`: a name could by now point at a network created
        // since under the same name, which this check did not cover.
        let Some(id) = network.id.clone() else {
            let reason = format!("Docker reported no ID for sandbox data network '{name}'");
            tracing::warn!(
                network = %name,
                "Could not remove a sandbox data network: {reason}"
            );
            return DataNetworkRemoval::Failed(reason);
        };

        // Stopped containers keep their endpoint configuration, and are not
        // in the network's own list, so ask for every container on it. Docker
        // matches a stopped container by the network's name only, a running
        // one by name or ID: ask for both (either matches), so the answer
        // covers the network just checked and errs towards keeping it.
        let members = match self
            .docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                filters: Some(HashMap::from([(
                    "network".to_string(),
                    vec![name.clone(), id.clone()],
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
                    network = %name,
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
                network = %name,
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
                    &id,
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
                        network = %name,
                        container = %container,
                        "Could not detach a service from the data network of a removed sandbox: {error}"
                    );
                }
            }
        }

        match self.docker.remove_network(&id).await {
            Ok(()) => {
                tracing::info!(
                    network = %name,
                    "Removed the data network of a removed sandbox"
                );
                DataNetworkRemoval::Removed
            }
            Err(error) if docker_error_is_not_found(&error) => DataNetworkRemoval::Absent,
            Err(error) => {
                let reason = format!("remove sandbox data network '{name}': {error}");
                tracing::warn!(
                    network = %name,
                    "Could not remove the data network of a removed sandbox; it is still in \
                     use: {reason}"
                );
                DataNetworkRemoval::Failed(reason)
            }
        }
    }

    /// Remove the sandbox data networks left behind by sandboxes that no
    /// longer exist (deleted before data networks were removed with them,
    /// whose removal failed, or removed behind Temps' back), and log how many.
    /// Run it in the background after start-up: it is best effort, and each
    /// network takes a few Docker calls.
    pub async fn release_orphaned_data_networks(&self) -> usize {
        let reaped = self
            .reap_orphaned_data_networks(ORPHANED_NETWORK_MIN_AGE)
            .await;
        if reaped > 0 {
            tracing::info!(
                networks = reaped,
                "Released data networks of sandboxes that no longer exist"
            );
        }
        reaped
    }

    /// Remove the sandbox data networks at least `min_age` old that nothing
    /// needs any more. A candidate must be one Temps created
    /// ([`is_temps_data_network`]) for this instance (labelled with its
    /// preview gateway: another instance on the same daemon may be attaching
    /// one of its sandboxes right now, which this instance cannot see); its
    /// sandbox must have no home volume (a rebuild or restore keeps the volume
    /// and the data network while it replaces the container); and nothing in
    /// this process may be creating that sandbox or changing who is on its
    /// data network. The age keeps a network that is being set up right now.
    /// Each is removed by the ID it was listed with, so a network created
    /// under the same name since is not. Returns how many were removed. Best
    /// effort: failures are logged and never block the caller.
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
            let (Some(name), Some(id)) = (network.name.as_deref(), network.id.as_deref()) else {
                continue;
            };
            let Some(owner) = container_for_data_network(name) else {
                continue;
            };
            // A create of the sandbox this network is named for, or a change
            // of who is on its data network, waits for the reap, and the reap
            // skips a sandbox that is in either right now.
            let Some(_claim) = ReapClaim::try_new(&self.creates_in_flight, &owner) else {
                continue;
            };
            if self.sandbox_may_be_kept(&owner).await {
                continue;
            }
            if self.remove_data_network_if_unused(id).await == DataNetworkRemoval::Removed {
                reaped += 1;
            }
        }
        reaped
    }
}

#[cfg(test)]
mod tests;
