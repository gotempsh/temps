// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stable overlay addresses for service containers.
//!
//! Docker hands a container a free address on a network each time the
//! container starts, starting from the lowest free one. After a host
//! reboot the containers come back in whatever order Docker restarts them,
//! so an application replica can start first and take the address a
//! database member had before, while the member comes back on another one.
//! Every DNS record that still names the old address then sends the
//! member's traffic to the replica: a different workload, possibly another
//! project's.
//!
//! A service container is therefore attached with a fixed address
//! (`IPAMConfig.IPv4Address`). Docker keeps it in the container's endpoint
//! configuration and asks for the same address on every start, so a restart
//! or a reboot gives the container its own address back. Addresses are
//! picked from the top of the subnet down, away from the low end Docker
//! hands out dynamically, and never one another container holds or has
//! pinned.
//!
//! Docker does not reserve a stopped container's fixed address: a
//! dynamically addressed container may take it while the owner is stopped,
//! and the owner then fails to start. [`repin_if_taken`] gives such a
//! stopped container a new free address so its next start works. It never
//! touches a running container, whose connections a re-attach would cut.

use crate::error::NetworkError;
use bollard::models::{
    EndpointIpamConfig, EndpointSettings, NetworkConnectRequest, NetworkDisconnectRequest,
};
use bollard::query_parameters::{InspectNetworkOptions, ListContainersOptions};
use bollard::Docker;
use ipnet::Ipv4Net;
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::str::FromStr;
use tracing::{debug, error, info, warn};

/// How many addresses one attach tries before giving up. A connect only
/// fails on a free-looking address when another attach raced this one to
/// it, so a handful of attempts is plenty.
const MAX_CONNECT_ATTEMPTS: usize = 8;

/// One container attached to a network, running or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub container_id: String,
    /// Without the leading `/`.
    pub container_name: String,
    pub running: bool,
    /// The address it holds now. Docker only reports one while it runs.
    pub address: Option<Ipv4Addr>,
    /// The fixed address in its endpoint configuration, if it has one.
    pub pinned: Option<Ipv4Addr>,
}

impl Attachment {
    fn is(&self, container: &str) -> bool {
        let container = container.trim_start_matches('/');
        self.container_id == container
            || self.container_name == container
            || (container.len() >= 12 && self.container_id.starts_with(container))
    }
}

/// What a network's address plan and its attached containers say about
/// which addresses are free. Built by [`inspect_occupancy`]: one network
/// inspect and one container list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkOccupancy {
    pub network: String,
    pub subnet: Ipv4Net,
    pub gateway: Option<Ipv4Addr>,
    /// The sub-range Docker hands out dynamically, when the network sets
    /// one (`IPRange`). Fixed addresses are then picked outside it.
    pub dynamic_range: Option<Ipv4Net>,
    pub attachments: Vec<Attachment>,
}

/// A stopped container that was given a new fixed address because another
/// container held its old one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repinned {
    pub container_name: String,
    pub previous: Ipv4Addr,
    /// The container that holds `previous`.
    pub holder: String,
    pub address: Ipv4Addr,
}

impl NetworkOccupancy {
    /// The attachment of `container` (an id, an id prefix or a name).
    pub fn attachment(&self, container: &str) -> Option<&Attachment> {
        self.attachments.iter().find(|a| a.is(container))
    }

    /// Every address another container than `container` holds or has
    /// pinned.
    pub fn taken_by_others(&self, container: &str) -> HashSet<Ipv4Addr> {
        self.attachments
            .iter()
            .filter(|a| !a.is(container))
            .flat_map(|a| a.address.into_iter().chain(a.pinned))
            .collect()
    }

    /// The running container, other than `container`, that holds `address`.
    pub fn holder_of(&self, address: Ipv4Addr, container: &str) -> Option<&Attachment> {
        self.attachments
            .iter()
            .find(|a| a.running && a.address == Some(address) && !a.is(container))
    }

    /// `(container name, address)` of every running container on the
    /// network, sorted by name.
    pub fn running_addresses(&self) -> Vec<(String, Ipv4Addr)> {
        let mut out: Vec<_> = self
            .attachments
            .iter()
            .filter(|a| a.running)
            .filter_map(|a| Some((a.container_name.clone(), a.address?)))
            .collect();
        out.sort();
        out
    }

    /// When `container` is stopped and its fixed address is held by another
    /// running container: that address and the holder's name. Starting it
    /// would fail with Docker's "Address already in use".
    pub fn pinned_address_taken(&self, container: &str) -> Option<(Ipv4Addr, String)> {
        let own = self.attachment(container)?;
        if own.running {
            return None;
        }
        let pinned = own.pinned?;
        self.holder_of(pinned, container)
            .map(|holder| (pinned, holder.container_name.clone()))
    }
}

/// What a new attachment must respect beyond what the network reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddressConstraints {
    /// Kept when usable: the address the container's records name now.
    pub preferred: Option<Ipv4Addr>,
    /// Never picked, even when no container holds them: a DNS record still
    /// names them, so a container given one would receive that record's
    /// traffic.
    pub reserved: HashSet<Ipv4Addr>,
}

impl NetworkOccupancy {
    /// The fixed address `container` takes over from the stopped container
    /// it replaces: one whose name `is_predecessor` accepts (a recreate's
    /// set-aside original), when no running container holds it. Docker does
    /// not reserve a stopped container's fixed address, so the replacement
    /// can be attached on it while the original still exists.
    pub fn inheritable_address(
        &self,
        container: &str,
        is_predecessor: &dyn Fn(&str) -> bool,
    ) -> Option<Ipv4Addr> {
        self.attachments
            .iter()
            .filter(|a| !a.running && !a.is(container) && is_predecessor(&a.container_name))
            .filter_map(|a| a.pinned)
            .find(|address| self.holder_of(*address, container).is_none())
    }

    /// The addresses an attach of `container` must not pick, and the one it
    /// tries first: the inherited address when there is one, otherwise the
    /// preferred one. Reserved addresses count as taken, always: an
    /// inherited address another record names is not taken over (the
    /// container gets another free address), since that record's traffic
    /// would reach it.
    pub fn attach_plan(
        &self,
        container: &str,
        constraints: &AddressConstraints,
        inherited: Option<Ipv4Addr>,
    ) -> (HashSet<Ipv4Addr>, Option<Ipv4Addr>) {
        let mut taken = self.taken_by_others(container);
        taken.extend(constraints.reserved.iter().copied());
        let inherited = inherited.filter(|address| !constraints.reserved.contains(address));
        if let Some(inherited) = inherited {
            taken.remove(&inherited);
        }
        (taken, inherited.or(constraints.preferred))
    }

    /// The address a first attach of `container` would be given, from this
    /// read of the network. `None` when none is free.
    pub fn planned_address(
        &self,
        container: &str,
        constraints: &AddressConstraints,
        is_predecessor: &dyn Fn(&str) -> bool,
    ) -> Option<Ipv4Addr> {
        let inherited = self.inheritable_address(container, is_predecessor);
        let (taken, preferred) = self.attach_plan(container, constraints, inherited);
        choose_stable_address(
            self.subnet,
            self.gateway,
            self.dynamic_range,
            &taken,
            preferred,
        )
    }
}

/// Pick a fixed address on `subnet`: `preferred` when it is usable,
/// otherwise the highest usable one. Usable means inside the subnet, not
/// its network or broadcast address, not the gateway, not in `taken`, and
/// outside `dynamic_range` when the network has one. `None` when no address
/// is left.
pub fn choose_stable_address(
    subnet: Ipv4Net,
    gateway: Option<Ipv4Addr>,
    dynamic_range: Option<Ipv4Net>,
    taken: &HashSet<Ipv4Addr>,
    preferred: Option<Ipv4Addr>,
) -> Option<Ipv4Addr> {
    let network = u32::from(subnet.network());
    let broadcast = u32::from(subnet.broadcast());
    // /31 and /32 have no host addresses in a bridge network.
    if broadcast.saturating_sub(network) < 2 {
        return None;
    }
    let usable = |address: Ipv4Addr| {
        let raw = u32::from(address);
        raw > network
            && raw < broadcast
            && Some(address) != gateway
            && !taken.contains(&address)
            && !dynamic_range.is_some_and(|range| range.contains(&address))
    };
    if let Some(address) = preferred.filter(|address| usable(*address)) {
        return Some(address);
    }
    (network + 1..broadcast)
        .rev()
        .map(Ipv4Addr::from)
        .find(|address| usable(*address))
}

fn docker_error(
    op: &'static str,
    network: &str,
) -> impl Fn(bollard::errors::Error) -> NetworkError {
    let network = network.to_string();
    move |error| NetworkError::Docker {
        op,
        network: network.clone(),
        reason: error.to_string(),
    }
}

fn parse_v4(raw: Option<&str>) -> Option<Ipv4Addr> {
    let raw = raw?.trim();
    // Docker reports `IPAddress` bare and some fields as CIDR.
    let raw = raw.split('/').next()?;
    Ipv4Addr::from_str(raw).ok()
}

/// Read `network`'s IPv4 address plan and every container attached to it,
/// running or stopped.
pub async fn inspect_occupancy(
    docker: &Docker,
    network: &str,
) -> Result<NetworkOccupancy, NetworkError> {
    let inspect = docker
        .inspect_network(network, None::<InspectNetworkOptions>)
        .await
        .map_err(docker_error("inspect_network", network))?;
    let ipam = inspect
        .ipam
        .and_then(|ipam| ipam.config)
        .unwrap_or_default()
        .into_iter()
        .find_map(|config| {
            let subnet = Ipv4Net::from_str(config.subnet.as_deref()?).ok()?;
            Some((subnet, config))
        });
    let Some((subnet, config)) = ipam else {
        return Err(NetworkError::InvalidConfig {
            reason: format!(
                "Docker network '{network}' has no IPv4 subnet, so its containers cannot be \
                 given fixed addresses"
            ),
        });
    };
    let gateway = parse_v4(config.gateway.as_deref());
    let dynamic_range = config
        .ip_range
        .as_deref()
        .and_then(|raw| Ipv4Net::from_str(raw).ok());

    let containers = docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            filters: Some(HashMap::from([(
                "network".to_string(),
                vec![network.to_string()],
            )])),
            ..Default::default()
        }))
        .await
        .map_err(docker_error("list_containers", network))?;
    let attachments = containers
        .into_iter()
        .filter_map(|container| {
            let container_id = container.id?;
            let container_name = container
                .names
                .as_ref()
                .and_then(|names| names.first())
                .map(|name| name.trim_start_matches('/').to_string())
                .unwrap_or_else(|| container_id.clone());
            // A paused container keeps its address.
            let running = container.state.as_ref().is_some_and(|state| {
                matches!(
                    state,
                    bollard::models::ContainerSummaryStateEnum::RUNNING
                        | bollard::models::ContainerSummaryStateEnum::PAUSED
                )
            });
            let endpoint = container
                .network_settings
                .and_then(|settings| settings.networks)
                .and_then(|mut networks| networks.remove(network));
            let pinned = endpoint
                .as_ref()
                .and_then(|endpoint| endpoint.ipam_config.as_ref())
                .and_then(|ipam| parse_v4(ipam.ipv4_address.as_deref()));
            let address = endpoint
                .as_ref()
                .and_then(|endpoint| parse_v4(endpoint.ip_address.as_deref()))
                .filter(|_| running);
            Some(Attachment {
                container_id,
                container_name,
                running,
                address,
                pinned,
            })
        })
        .collect();
    Ok(NetworkOccupancy {
        network: network.to_string(),
        subnet,
        gateway,
        dynamic_range,
        attachments,
    })
}

/// Attach `container` to `network` with a fixed address and return it.
///
/// A container already on the network is left as it is and its address
/// returned (its fixed one, else the one it holds; `None` for a stopped
/// container without a fixed address): re-attaching a running container
/// would cut its connections. Otherwise `preferred` is used when it is free,
/// else the highest free address. An address another attach took between
/// the read and the connect is skipped and the next one tried.
pub async fn connect_with_stable_address(
    docker: &Docker,
    network: &str,
    container: &str,
    preferred: Option<Ipv4Addr>,
) -> Result<Option<Ipv4Addr>, NetworkError> {
    let constraints = AddressConstraints {
        preferred,
        reserved: HashSet::new(),
    };
    connect_with_constraints(docker, network, container, &constraints, &|_| false).await
}

/// [`connect_with_stable_address`] that also takes over the fixed address of
/// the stopped container `container` replaces (one `is_predecessor`
/// accepts; see [`NetworkOccupancy::inheritable_address`]), and never picks
/// an address in `constraints.reserved`.
///
/// A recreate sets the original aside and creates the replacement while the
/// original still exists and still pins its address. Without this the
/// replacement got another address, the original's was freed when it was
/// removed, and the service's record kept naming it: the next container
/// given that address received the service's traffic.
pub async fn connect_with_constraints(
    docker: &Docker,
    network: &str,
    container: &str,
    constraints: &AddressConstraints,
    is_predecessor: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Option<Ipv4Addr>, NetworkError> {
    let occupancy = inspect_occupancy(docker, network).await?;
    if let Some(existing) = occupancy.attachment(container) {
        return Ok(existing.pinned.or(existing.address));
    }
    let inherited = occupancy.inheritable_address(container, is_predecessor);
    let (taken, preferred) = occupancy.attach_plan(container, constraints, inherited);
    let address = connect_pinned(docker, &occupancy, container, taken, preferred).await?;
    if let Some(inherited) = inherited {
        if address == inherited {
            info!(
                container,
                network,
                %address,
                "replacement container took over the overlay address of the container it replaces"
            );
        } else {
            warn!(
                container,
                network,
                %inherited,
                %address,
                "replacement container could not take over the overlay address of the container \
                 it replaces; its records must follow the new one"
            );
        }
    }
    Ok(Some(address))
}

async fn connect_pinned(
    docker: &Docker,
    occupancy: &NetworkOccupancy,
    container: &str,
    mut taken: HashSet<Ipv4Addr>,
    preferred: Option<Ipv4Addr>,
) -> Result<Ipv4Addr, NetworkError> {
    let network = occupancy.network.as_str();
    let mut last_error = None;
    for _ in 0..MAX_CONNECT_ATTEMPTS {
        let Some(address) = choose_stable_address(
            occupancy.subnet,
            occupancy.gateway,
            occupancy.dynamic_range,
            &taken,
            preferred,
        ) else {
            break;
        };
        let request = NetworkConnectRequest {
            container: container.to_string(),
            endpoint_config: Some(EndpointSettings {
                ipam_config: Some(EndpointIpamConfig {
                    ipv4_address: Some(address.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };
        match docker.connect_network(network, request).await {
            Ok(()) => {
                info!(
                    container,
                    network,
                    %address,
                    "attached container to the overlay with a fixed address"
                );
                return Ok(address);
            }
            Err(error) if is_address_conflict(&error) => {
                warn!(
                    container,
                    network,
                    %address,
                    %error,
                    "fixed address was taken meanwhile; trying the next one"
                );
                taken.insert(address);
                last_error = Some(error.to_string());
            }
            Err(error) => return Err(docker_error("connect_network", network)(error)),
        }
    }
    Err(NetworkError::NoFreeAddress {
        network: network.to_string(),
        subnet: occupancy.subnet,
        container: container.to_string(),
        reason: last_error.unwrap_or_else(|| "every usable address is held or pinned".to_string()),
    })
}

/// Docker's IPAM refusal of an address another endpoint holds. Not a host
/// port conflict, which Docker reports as `bind: address already in use`.
fn is_address_conflict(error: &bollard::errors::Error) -> bool {
    let message = error.to_string();
    message.contains("Address already in use") && !message.contains("bind:")
}

/// Give a stopped `container` a new fixed address on `network` when a
/// running container holds its current one, so its next start works.
/// `Ok(None)` when there is nothing to do: the container is running, is not
/// on the network, has no fixed address, or its address is free.
/// [`NetworkError::NoFreeAddress`] when no address is free, with the
/// container left attached as it was; when the reconnect fails after the
/// disconnect, the container is put back on its previous address before the
/// error is returned.
pub async fn repin_if_taken(
    docker: &Docker,
    network: &str,
    container: &str,
) -> Result<Option<Repinned>, NetworkError> {
    repin_if_taken_avoiding(docker, network, container, &HashSet::new()).await
}

/// [`repin_if_taken`] that never moves the container onto one of
/// `reserved`: addresses no container holds but a DNS record still names,
/// as a create's hint carries them.
pub async fn repin_if_taken_avoiding(
    docker: &Docker,
    network: &str,
    container: &str,
    reserved: &HashSet<Ipv4Addr>,
) -> Result<Option<Repinned>, NetworkError> {
    let occupancy = inspect_occupancy(docker, network).await?;
    repin_in(docker, &occupancy, container, reserved).await
}

/// [`repin_if_taken`] for every stopped container on `network` whose name
/// `select` accepts, from one read of the network.
pub async fn repin_taken(
    docker: &Docker,
    network: &str,
    select: impl Fn(&str) -> bool,
) -> Result<Vec<Repinned>, NetworkError> {
    let occupancy = inspect_occupancy(docker, network).await?;
    let candidates: Vec<String> = occupancy
        .attachments
        .iter()
        .filter(|a| select(&a.container_name))
        .filter(|a| occupancy.pinned_address_taken(&a.container_id).is_some())
        .map(|a| a.container_id.clone())
        .collect();
    let mut repinned = Vec::new();
    for container in candidates {
        // Each re-pin changes what is free, so read the network again.
        let occupancy = inspect_occupancy(docker, network).await?;
        if let Some(moved) = repin_in(docker, &occupancy, &container, &HashSet::new()).await? {
            repinned.push(moved);
        }
    }
    Ok(repinned)
}

async fn repin_in(
    docker: &Docker,
    occupancy: &NetworkOccupancy,
    container: &str,
    reserved: &HashSet<Ipv4Addr>,
) -> Result<Option<Repinned>, NetworkError> {
    let Some((previous, holder)) = occupancy.pinned_address_taken(container) else {
        return Ok(None);
    };
    let network = occupancy.network.as_str();
    let container_name = occupancy
        .attachment(container)
        .map(|a| a.container_name.clone())
        .unwrap_or_else(|| container.to_string());
    // Make sure there is somewhere to move it before touching the
    // attachment: with no free address the container keeps its endpoint and
    // its pin, so a later pass (or a freed address) can still repair it.
    let mut taken = occupancy.taken_by_others(container);
    taken.extend(reserved.iter().copied());
    if choose_stable_address(
        occupancy.subnet,
        occupancy.gateway,
        occupancy.dynamic_range,
        &taken,
        None,
    )
    .is_none()
    {
        return Err(NetworkError::NoFreeAddress {
            network: network.to_string(),
            subnet: occupancy.subnet,
            container: container_name,
            reason: format!(
                "its fixed address {previous} is held by '{holder}' and every other usable \
                 address is held or pinned; it was left attached on {previous}"
            ),
        });
    }
    docker
        .disconnect_network(
            network,
            NetworkDisconnectRequest {
                container: container.to_string(),
                force: Some(true),
            },
        )
        .await
        .map_err(docker_error("disconnect_network", network))?;
    let address = match connect_pinned(docker, occupancy, container, taken, None).await {
        Ok(address) => address,
        Err(error) => {
            restore_pin(docker, network, container, &container_name, previous).await;
            return Err(error);
        }
    };
    debug!(
        container = %container_name,
        network,
        %previous,
        %holder,
        %address,
        "a stopped container's fixed overlay address was taken by another container; \
         gave it a new one"
    );
    Ok(Some(Repinned {
        container_name,
        previous,
        holder,
        address,
    }))
}

/// Put a stopped container that a failed re-pin detached back on `network`
/// with its previous fixed address, so it is not left off the overlay and a
/// later repair pass still finds it. Docker only reserves the address when
/// the container starts, so this succeeds even while another container
/// holds it. A failure is logged with the command that fixes it: the caller
/// already returns the error that made the re-pin fail.
async fn restore_pin(
    docker: &Docker,
    network: &str,
    container: &str,
    container_name: &str,
    previous: Ipv4Addr,
) {
    let request = NetworkConnectRequest {
        container: container.to_string(),
        endpoint_config: Some(EndpointSettings {
            ipam_config: Some(EndpointIpamConfig {
                ipv4_address: Some(previous.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }),
    };
    match docker.connect_network(network, request).await {
        Ok(()) => warn!(
            container = %container_name,
            network,
            %previous,
            "re-pinning a stopped container failed; reattached it with its previous fixed \
             address so a later pass can retry"
        ),
        Err(error) => error!(
            container = %container_name,
            network,
            %previous,
            %error,
            "re-pinning a stopped container failed and it could not be reattached: it is no \
             longer on the overlay. Fix: docker network connect --ip <free address> {network} \
             {container_name}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(raw: &str) -> Ipv4Net {
        raw.parse().unwrap()
    }

    fn ip(raw: &str) -> Ipv4Addr {
        raw.parse().unwrap()
    }

    fn attachment(
        name: &str,
        running: bool,
        address: Option<&str>,
        pinned: Option<&str>,
    ) -> Attachment {
        Attachment {
            container_id: format!("{name}-0123456789abcdef"),
            container_name: name.to_string(),
            running,
            address: address.map(ip),
            pinned: pinned.map(ip),
        }
    }

    fn occupancy(attachments: Vec<Attachment>) -> NetworkOccupancy {
        NetworkOccupancy {
            network: "overlay-test".into(),
            subnet: net("10.20.30.0/24"),
            gateway: Some(ip("10.20.30.1")),
            dynamic_range: None,
            attachments,
        }
    }

    /// An attachment whose id, like Docker's, shares no prefix with any
    /// container name.
    fn hex_attachment(
        name: &str,
        running: bool,
        address: Option<&str>,
        pinned: Option<&str>,
    ) -> Attachment {
        let mut attachment = attachment(name, running, address, pinned);
        attachment.container_id =
            format!("{:064x}", name.len() * 7919 + name.as_bytes()[0] as usize);
        attachment
    }

    fn set_aside(name: &str) -> impl Fn(&str) -> bool + '_ {
        move |other: &str| other.starts_with(&format!("{name}-pre-recreate-"))
    }

    /// The reported failure: enabling WAL archiving recreated a database's
    /// container. The original was set aside (stopped, still pinning its
    /// address) while the replacement was attached, so the replacement got
    /// another address, and the original's was handed to the next service
    /// while the database's record still named it.
    #[test]
    fn a_replacement_takes_over_the_address_of_the_container_it_replaces() {
        let network = occupancy(vec![
            hex_attachment(
                "postgres-appdb-pre-recreate-20261206101010000000000",
                false,
                None,
                Some("10.20.30.254"),
            ),
            hex_attachment(
                "redis-cache",
                true,
                Some("10.20.30.253"),
                Some("10.20.30.253"),
            ),
        ]);
        let none = AddressConstraints::default();
        assert_eq!(
            network.planned_address("postgres-appdb", &none, &set_aside("postgres-appdb")),
            Some(ip("10.20.30.254")),
            "the replacement keeps the address its records name"
        );
        // Without the inheritance the set-aside original's pin counts as
        // taken and the replacement moves: the failure.
        assert_eq!(
            network.planned_address("postgres-appdb", &none, &|_| false),
            Some(ip("10.20.30.252"))
        );
        // Another service's set-aside original is not this one's.
        assert_eq!(
            network.planned_address("postgres-other", &none, &set_aside("postgres-other")),
            Some(ip("10.20.30.252"))
        );
    }

    /// An inherited address another service's record still names is not
    /// taken over: that record's traffic would reach the replacement.
    #[test]
    fn an_inherited_address_another_record_names_is_not_taken_over() {
        let network = occupancy(vec![hex_attachment(
            "postgres-appdb-pre-recreate-20261206101010000000000",
            false,
            None,
            Some("10.20.30.254"),
        )]);
        let reserved = AddressConstraints {
            preferred: None,
            reserved: HashSet::from([ip("10.20.30.254")]),
        };
        assert_eq!(
            network.planned_address("postgres-appdb", &reserved, &set_aside("postgres-appdb")),
            Some(ip("10.20.30.253"))
        );
    }

    #[test]
    fn an_inherited_address_a_running_container_holds_is_not_taken_over() {
        let network = occupancy(vec![
            hex_attachment(
                "postgres-appdb-pre-recreate-20261206101010000000000",
                false,
                None,
                Some("10.20.30.254"),
            ),
            hex_attachment("intruder", true, Some("10.20.30.254"), None),
        ]);
        assert_eq!(
            network.inheritable_address("postgres-appdb", &set_aside("postgres-appdb")),
            None
        );
        assert_eq!(
            network.planned_address(
                "postgres-appdb",
                &AddressConstraints::default(),
                &set_aside("postgres-appdb")
            ),
            Some(ip("10.20.30.253"))
        );
    }

    /// The second half of the failure: an address no container holds any
    /// more but a DNS record still names is never handed to a new service.
    #[test]
    fn an_address_a_record_still_names_is_never_handed_out() {
        let network = occupancy(vec![hex_attachment(
            "redis-cache",
            true,
            Some("10.20.30.253"),
            Some("10.20.30.253"),
        )]);
        let constraints = AddressConstraints {
            preferred: None,
            reserved: HashSet::from([ip("10.20.30.254"), ip("10.20.30.252")]),
        };
        assert_eq!(
            network.planned_address("postgres-new", &constraints, &|_| false),
            Some(ip("10.20.30.251"))
        );
        // A reserved address is not given out even when asked for.
        let constraints = AddressConstraints {
            preferred: Some(ip("10.20.30.254")),
            reserved: HashSet::from([ip("10.20.30.254")]),
        };
        assert_eq!(
            network.planned_address("postgres-new", &constraints, &|_| false),
            Some(ip("10.20.30.252"))
        );
    }

    #[test]
    fn a_recreated_service_keeps_the_address_its_records_name_when_free() {
        let network = occupancy(vec![hex_attachment(
            "redis-cache",
            true,
            Some("10.20.30.254"),
            Some("10.20.30.254"),
        )]);
        let constraints = AddressConstraints {
            preferred: Some(ip("10.20.30.200")),
            reserved: HashSet::new(),
        };
        assert_eq!(
            network.planned_address("postgres-appdb", &constraints, &|_| false),
            Some(ip("10.20.30.200"))
        );
        // Held by another container: the highest free one instead.
        let constraints = AddressConstraints {
            preferred: Some(ip("10.20.30.254")),
            reserved: HashSet::new(),
        };
        assert_eq!(
            network.planned_address("postgres-appdb", &constraints, &|_| false),
            Some(ip("10.20.30.253"))
        );
    }

    #[test]
    fn picks_from_the_top_of_the_subnet_away_from_dynamic_addresses() {
        let none = HashSet::new();
        assert_eq!(
            choose_stable_address(
                net("10.20.30.0/24"),
                Some(ip("10.20.30.1")),
                None,
                &none,
                None
            ),
            Some(ip("10.20.30.254")),
            "the broadcast address is never handed out"
        );
        let taken = HashSet::from([ip("10.20.30.254"), ip("10.20.30.253")]);
        assert_eq!(
            choose_stable_address(net("10.20.30.0/24"), None, None, &taken, None),
            Some(ip("10.20.30.252"))
        );
    }

    #[test]
    fn a_free_preferred_address_is_kept() {
        let taken = HashSet::from([ip("10.20.30.254")]);
        let subnet = net("10.20.30.0/24");
        let gateway = Some(ip("10.20.30.1"));
        assert_eq!(
            choose_stable_address(subnet, gateway, None, &taken, Some(ip("10.20.30.40"))),
            Some(ip("10.20.30.40"))
        );
        // Taken, the gateway, outside the subnet, the network or broadcast
        // address: fall back to the highest free one.
        for refused in [
            "10.20.30.254",
            "10.20.30.1",
            "10.20.31.5",
            "10.20.30.0",
            "10.20.30.255",
        ] {
            assert_eq!(
                choose_stable_address(subnet, gateway, None, &taken, Some(ip(refused))),
                Some(ip("10.20.30.253")),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_dynamic_range_is_never_used_for_fixed_addresses() {
        let none = HashSet::new();
        let subnet = net("10.20.30.0/24");
        let dynamic = Some(net("10.20.30.128/25"));
        assert_eq!(
            choose_stable_address(subnet, None, dynamic, &none, None),
            Some(ip("10.20.30.127"))
        );
        assert_eq!(
            choose_stable_address(subnet, None, dynamic, &none, Some(ip("10.20.30.200"))),
            Some(ip("10.20.30.127"))
        );
    }

    #[test]
    fn a_full_or_hostless_subnet_has_no_address() {
        let subnet = net("10.20.30.0/30");
        let taken = HashSet::from([ip("10.20.30.2")]);
        assert_eq!(
            choose_stable_address(subnet, Some(ip("10.20.30.1")), None, &taken, None),
            None
        );
        let none = HashSet::new();
        assert_eq!(
            choose_stable_address(net("10.20.30.4/31"), None, None, &none, None),
            None
        );
        assert_eq!(
            choose_stable_address(net("10.20.30.4/32"), None, None, &none, None),
            None
        );
    }

    #[test]
    fn held_and_pinned_addresses_of_other_containers_are_taken() {
        let occupancy = occupancy(vec![
            attachment("member", false, None, Some("10.20.30.254")),
            attachment("replica", true, Some("10.20.30.2"), None),
            attachment("stopped-member", false, None, Some("10.20.30.253")),
        ]);
        assert_eq!(
            occupancy.taken_by_others("member"),
            HashSet::from([ip("10.20.30.2"), ip("10.20.30.253")]),
            "a container's own pin does not block it"
        );
        assert_eq!(
            occupancy.running_addresses(),
            vec![("replica".to_string(), ip("10.20.30.2"))]
        );
    }

    /// The reboot case: a dynamically addressed replica started first and
    /// took the stopped member's fixed address.
    #[test]
    fn a_stopped_containers_fixed_address_held_by_another_is_detected() {
        let taken = occupancy(vec![
            attachment("member", false, None, Some("10.20.30.254")),
            attachment("replica", true, Some("10.20.30.254"), None),
        ]);
        assert_eq!(
            taken.pinned_address_taken("member"),
            Some((ip("10.20.30.254"), "replica".to_string()))
        );
        // By id prefix as well as by name.
        assert!(taken.pinned_address_taken("member-012345").is_some());

        let free = occupancy(vec![
            attachment("member", false, None, Some("10.20.30.254")),
            attachment("replica", true, Some("10.20.30.2"), None),
        ]);
        assert_eq!(free.pinned_address_taken("member"), None);

        let running = occupancy(vec![attachment(
            "member",
            true,
            Some("10.20.30.254"),
            Some("10.20.30.254"),
        )]);
        assert_eq!(running.pinned_address_taken("member"), None);
    }

    #[test]
    fn only_an_ipam_refusal_counts_as_an_address_conflict() {
        let refusal = bollard::errors::Error::DockerResponseServerError {
            status_code: 403,
            message: "Address already in use".to_string(),
        };
        assert!(is_address_conflict(&refusal));
        let port = bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "driver failed programming external connectivity: listen tcp4 \
                      127.0.0.1:6010: bind: Address already in use"
                .to_string(),
        };
        assert!(!is_address_conflict(&port));
    }

    /// Against a real daemon: a pinned container gets its address back, a
    /// stopped container whose address was taken is moved to a free one and
    /// then starts, an attach never takes another container's address, and a
    /// re-pin that cannot complete leaves the container attached on its
    /// previous address.
    #[tokio::test]
    async fn docker_pins_and_repins_addresses() {
        let docker = match Docker::connect_with_local_defaults() {
            Ok(docker) => docker,
            Err(error) => {
                eprintln!("Docker not available, skipping: {error}");
                return;
            }
        };
        if docker.ping().await.is_err() {
            eprintln!("Docker daemon not responding, skipping");
            return;
        }
        let Some(mut fixture) = DockerFixture::create(&docker).await else {
            return;
        };
        let result = fixture.run(&docker).await;
        fixture.cleanup(&docker).await;
        result.unwrap();
    }

    /// The recreate of the reported failure against a real daemon: the
    /// original is stopped and renamed aside, still pinning its address,
    /// and the replacement must come up on that address; a later attach
    /// never takes an address a record still names.
    #[tokio::test]
    async fn docker_replacement_inherits_the_set_aside_originals_address() {
        let docker = match Docker::connect_with_local_defaults() {
            Ok(docker) => docker,
            Err(error) => {
                eprintln!("Docker not available, skipping: {error}");
                return;
            }
        };
        if docker.ping().await.is_err() {
            eprintln!("Docker daemon not responding, skipping");
            return;
        }
        let Some(mut fixture) = DockerFixture::create(&docker).await else {
            return;
        };
        let result = fixture.run_recreate(&docker).await;
        fixture.cleanup(&docker).await;
        result.unwrap();
    }

    fn ensure(condition: bool, message: String) -> Result<(), String> {
        condition.then_some(()).ok_or(message)
    }

    struct DockerFixture {
        network: String,
        /// The network every test container is created on, as a service
        /// container is created on the app network before it joins the
        /// overlay. Without one a container uses the default bridge, and a
        /// daemon run with `--bridge=none` (the kernel test harness) then
        /// starts it even when its fixed address on `network` is held,
        /// silently leaving it off that network.
        home: String,
        containers: Vec<String>,
        subnet: Ipv4Net,
    }

    impl DockerFixture {
        async fn create(docker: &Docker) -> Option<Self> {
            use bollard::models::{Ipam, IpamConfig, NetworkCreateRequest};
            let suffix = &uuid::Uuid::new_v4().simple().to_string()[..10];
            let network = format!("temps-static-addr-it-{suffix}");
            // A private /29: five usable addresses, so a conflict is easy to
            // stage. Several candidates in case one overlaps the host's.
            for third in [231u8, 232, 233, 234, 235, 236, 237, 238] {
                let subnet = net(&format!("10.251.{third}.0/29"));
                let created = docker
                    .create_network(NetworkCreateRequest {
                        name: network.clone(),
                        driver: Some("bridge".into()),
                        ipam: Some(Ipam {
                            config: Some(vec![IpamConfig {
                                subnet: Some(subnet.to_string()),
                                gateway: Some(format!("10.251.{third}.1")),
                                ..Default::default()
                            }]),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .await;
                if created.is_ok() {
                    let home = format!("{network}-home");
                    let home_created = docker
                        .create_network(NetworkCreateRequest {
                            name: home.clone(),
                            driver: Some("bridge".into()),
                            ..Default::default()
                        })
                        .await;
                    if let Err(error) = home_created {
                        let _ = docker.remove_network(&network).await;
                        eprintln!(
                            "could not create the containers' home network, skipping: {error}"
                        );
                        return None;
                    }
                    return Some(Self {
                        network,
                        home,
                        containers: Vec::new(),
                        subnet,
                    });
                }
            }
            eprintln!("could not create a test network on any candidate subnet, skipping");
            None
        }

        fn addr(&self, last: u8) -> Ipv4Addr {
            let base = self.subnet.network().octets();
            Ipv4Addr::new(base[0], base[1], base[2], last)
        }

        async fn container(
            &mut self,
            docker: &Docker,
            name: &str,
        ) -> Result<String, bollard::errors::Error> {
            use bollard::models::{ContainerCreateBody, HostConfig};
            use bollard::query_parameters::CreateContainerOptionsBuilder;
            let name = format!("{}-{name}", self.network);
            let response = docker
                .create_container(
                    Some(CreateContainerOptionsBuilder::new().name(&name).build()),
                    ContainerCreateBody {
                        image: Some("alpine:3".into()),
                        cmd: Some(vec!["sleep".into(), "300".into()]),
                        host_config: Some(HostConfig {
                            network_mode: Some(self.home.clone()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .await?;
            self.containers.push(response.id);
            Ok(name)
        }

        async fn run(&mut self, docker: &Docker) -> Result<(), String> {
            use bollard::query_parameters::{
                CreateImageOptionsBuilder, StartContainerOptions, StopContainerOptionsBuilder,
            };
            use futures::StreamExt;
            let mut pull = docker.create_image(
                Some(
                    CreateImageOptionsBuilder::new()
                        .from_image("alpine")
                        .tag("3")
                        .build(),
                ),
                None,
                None,
            );
            while let Some(step) = pull.next().await {
                step.map_err(|e| format!("pulling alpine: {e}"))?;
            }
            let network = self.network.clone();
            let start = |name: String| async move {
                docker
                    .start_container(&name, None::<StartContainerOptions>)
                    .await
            };

            // A pinned member gets the top address, keeps it across a
            // restart, and a second attach of it changes nothing.
            let member = self
                .container(docker, "member")
                .await
                .map_err(|e| e.to_string())?;
            let pinned = connect_with_stable_address(docker, &network, &member, None)
                .await
                .map_err(|e| e.to_string())?;
            ensure(pinned == Some(self.addr(6)), format!("pinned {pinned:?}"))?;
            start(member.clone()).await.map_err(|e| e.to_string())?;
            let again = connect_with_stable_address(docker, &network, &member, None)
                .await
                .map_err(|e| e.to_string())?;
            ensure(
                again == Some(self.addr(6)),
                format!("already attached, left as it is: {again:?}"),
            )?;
            docker
                .stop_container(
                    &member,
                    Some(StopContainerOptionsBuilder::new().t(0).build()),
                )
                .await
                .map_err(|e| e.to_string())?;

            // While it is stopped another container is given its address.
            let squatter = self
                .container(docker, "squatter")
                .await
                .map_err(|e| e.to_string())?;
            docker
                .connect_network(
                    &network,
                    NetworkConnectRequest {
                        container: squatter.clone(),
                        endpoint_config: Some(EndpointSettings {
                            ipam_config: Some(EndpointIpamConfig {
                                ipv4_address: Some(self.addr(6).to_string()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            start(squatter.clone()).await.map_err(|e| e.to_string())?;
            let refused = start(member.clone()).await;
            ensure(
                refused.is_err(),
                format!("the member's address is held: {refused:?}"),
            )?;

            // A new attach never picks the held address or the member's pin.
            let other = self
                .container(docker, "other")
                .await
                .map_err(|e| e.to_string())?;
            let other_address = connect_with_stable_address(docker, &network, &other, None)
                .await
                .map_err(|e| e.to_string())?;
            ensure(
                other_address == Some(self.addr(5)),
                format!("other {other_address:?}"),
            )?;

            // With no free address left, re-pinning refuses before touching
            // the member: it stays attached with its pin, so a later pass
            // can still repair it.
            let mut fillers = Vec::new();
            for (index, last) in [4u8, 3, 2].into_iter().enumerate() {
                let filler = self
                    .container(docker, &format!("filler-{index}"))
                    .await
                    .map_err(|e| e.to_string())?;
                let address = connect_with_stable_address(docker, &network, &filler, None)
                    .await
                    .map_err(|e| e.to_string())?;
                ensure(
                    address == Some(self.addr(last)),
                    format!("filler {index} {address:?}"),
                )?;
                fillers.push(filler);
            }
            let full = repin_if_taken(docker, &network, &member).await;
            ensure(
                matches!(&full, Err(NetworkError::NoFreeAddress { .. })),
                format!("a full subnet is refused before the disconnect: {full:?}"),
            )?;
            let occupancy = inspect_occupancy(docker, &network)
                .await
                .map_err(|e| e.to_string())?;
            let kept = occupancy
                .attachment(&member)
                .ok_or("member still attached")?;
            ensure(
                kept.pinned == Some(self.addr(6)),
                format!("member keeps its pin when nothing is free: {kept:?}"),
            )?;
            for filler in &fillers {
                docker
                    .remove_container(
                        filler,
                        Some(
                            bollard::query_parameters::RemoveContainerOptionsBuilder::new()
                                .force(true)
                                .build(),
                        ),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
            }

            // The recovery path of a failed re-pin: a detached stopped
            // member is put back on its previous address even though a
            // running container holds it.
            docker
                .disconnect_network(
                    &network,
                    NetworkDisconnectRequest {
                        container: member.clone(),
                        force: Some(true),
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            restore_pin(docker, &network, &member, &member, self.addr(6)).await;
            let occupancy = inspect_occupancy(docker, &network)
                .await
                .map_err(|e| e.to_string())?;
            let restored = occupancy.attachment(&member).ok_or("member reattached")?;
            ensure(
                restored.pinned == Some(self.addr(6)) && !restored.running,
                format!("member restored on its previous pin: {restored:?}"),
            )?;

            // Re-pinning moves the stopped member to a free address that no
            // record still names (the highest free one is reserved here),
            // and it starts.
            let reserved = HashSet::from([self.addr(4)]);
            let moved = repin_if_taken_avoiding(docker, &network, &member, &reserved)
                .await
                .map_err(|e| e.to_string())?
                .ok_or("the member should have been re-pinned")?;
            ensure(
                moved.previous == self.addr(6)
                    && moved.holder == squatter
                    && moved.address != self.addr(4)
                    && moved.address != self.addr(6),
                format!("moved {moved:?}"),
            )?;
            start(member.clone()).await.map_err(|e| e.to_string())?;
            let occupancy = inspect_occupancy(docker, &network)
                .await
                .map_err(|e| e.to_string())?;
            let attached = occupancy.attachment(&member).ok_or("member attached")?;
            ensure(
                attached.address == Some(moved.address) && attached.pinned == Some(moved.address),
                format!("member after start {attached:?}"),
            )?;
            let running = repin_if_taken(docker, &network, &member)
                .await
                .map_err(|e| e.to_string())?;
            ensure(
                running.is_none(),
                format!("a running container is never re-pinned: {running:?}"),
            )?;
            Ok(())
        }

        async fn run_recreate(&mut self, docker: &Docker) -> Result<(), String> {
            use bollard::query_parameters::{
                RenameContainerOptions, StartContainerOptions, StopContainerOptionsBuilder,
            };
            self.pull_alpine(docker).await?;
            let network = self.network.clone();
            let original = self
                .container(docker, "db")
                .await
                .map_err(|e| e.to_string())?;
            let address = connect_with_stable_address(docker, &network, &original, None)
                .await
                .map_err(|e| e.to_string())?;
            ensure(
                address == Some(self.addr(6)),
                format!("original {address:?}"),
            )?;
            docker
                .start_container(&original, None::<StartContainerOptions>)
                .await
                .map_err(|e| e.to_string())?;

            // The recreate guard: stop the original and set it aside.
            docker
                .stop_container(
                    &original,
                    Some(StopContainerOptionsBuilder::new().t(0).build()),
                )
                .await
                .map_err(|e| e.to_string())?;
            let aside = format!("{original}-pre-recreate-{}", "1".repeat(23));
            docker
                .rename_container(
                    &original,
                    RenameContainerOptions {
                        name: aside.clone(),
                    },
                )
                .await
                .map_err(|e| e.to_string())?;

            // The replacement under the original's name.
            let replacement = self
                .container(docker, "db")
                .await
                .map_err(|e| e.to_string())?;
            let is_original = |name: &str| name == aside;
            let inherited = connect_with_constraints(
                docker,
                &network,
                &replacement,
                &AddressConstraints::default(),
                &is_original,
            )
            .await
            .map_err(|e| e.to_string())?;
            ensure(
                inherited == Some(self.addr(6)),
                format!("the replacement keeps the original's address: {inherited:?}"),
            )?;
            docker
                .start_container(&replacement, None::<StartContainerOptions>)
                .await
                .map_err(|e| format!("the replacement starts on the inherited address: {e}"))?;
            let occupancy = inspect_occupancy(docker, &network)
                .await
                .map_err(|e| e.to_string())?;
            let held = occupancy.attachment(&replacement).and_then(|a| a.address);
            ensure(held == Some(self.addr(6)), format!("held {held:?}"))?;

            // The original is removed once the replacement is verified. A
            // record that still names an address nothing holds keeps it
            // from the next service.
            docker
                .remove_container(
                    &aside,
                    Some(
                        bollard::query_parameters::RemoveContainerOptionsBuilder::new()
                            .force(true)
                            .build(),
                    ),
                )
                .await
                .map_err(|e| e.to_string())?;
            let next = self
                .container(docker, "next")
                .await
                .map_err(|e| e.to_string())?;
            let constraints = AddressConstraints {
                preferred: None,
                reserved: HashSet::from([self.addr(5)]),
            };
            let given = connect_with_constraints(docker, &network, &next, &constraints, &|_| false)
                .await
                .map_err(|e| e.to_string())?;
            ensure(
                given == Some(self.addr(4)),
                format!("a reserved address is skipped: {given:?}"),
            )
        }

        async fn pull_alpine(&self, docker: &Docker) -> Result<(), String> {
            use bollard::query_parameters::CreateImageOptionsBuilder;
            use futures::StreamExt;
            let mut pull = docker.create_image(
                Some(
                    CreateImageOptionsBuilder::new()
                        .from_image("alpine")
                        .tag("3")
                        .build(),
                ),
                None,
                None,
            );
            while let Some(step) = pull.next().await {
                step.map_err(|e| format!("pulling alpine: {e}"))?;
            }
            Ok(())
        }

        async fn cleanup(&self, docker: &Docker) {
            use bollard::query_parameters::RemoveContainerOptionsBuilder;
            for container in &self.containers {
                let _ = docker
                    .remove_container(
                        container,
                        Some(RemoveContainerOptionsBuilder::new().force(true).build()),
                    )
                    .await;
            }
            let _ = docker.remove_network(&self.network).await;
            let _ = docker.remove_network(&self.home).await;
        }
    }
}
