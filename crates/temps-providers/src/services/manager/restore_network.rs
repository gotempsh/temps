// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The overlay network a restore's container joins on the control plane.
//!
//! A managed service's container on the control plane is created on
//! `temps-app-network`, a per-host bridge, and then attached to the overlay
//! (ADR 059), where it gets a route to every worker's overlay subnet
//! (`temps_network::overlay_route_events`). A container a restore creates
//! is not created through that path, so without this it reached a store on a
//! worker by its overlay name but had no route to it: the restore's store
//! check failed, after a long hang before that check existed.
//!
//! [`OverlayRestoreNetwork`] is what the restore hands the engine
//! ([`crate::externalsvc::RestoreContainerNetwork`]): it attaches the
//! container with a fixed overlay address, as a managed container is, and
//! waits until the route reconciler gave it its peer routes.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tracing::{debug, info};

use crate::services::ExternalServiceManager;

/// How long a restore's container may wait for its overlay peer routes. The
/// route reconciler installs them within a second of the attach or start.
const ROUTE_WAIT: Duration = Duration::from_secs(20);
const ROUTE_POLL: Duration = Duration::from_millis(250);

/// Whether `/proc/net/route` (`proc_net_route`, as the kernel prints it)
/// has a route other than the default one through `gateway`: the overlay
/// peer routes are `<peer subnet> via <overlay gateway>`. The file prints
/// addresses as little-endian hexadecimal.
pub fn routes_via(proc_net_route: &str, gateway: Ipv4Addr) -> bool {
    let wanted = u32::from_le_bytes(gateway.octets());
    proc_net_route.lines().skip(1).any(|line| {
        let mut fields = line.split_whitespace();
        let (Some(_iface), Some(destination), Some(via)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        let hex = |field: &str| u32::from_str_radix(field, 16).ok();
        hex(destination).is_some_and(|destination| destination != 0) && hex(via) == Some(wanted)
    })
}

impl ExternalServiceManager {
    /// Attach `container` (created or running) to this host's overlay with a
    /// fixed address, as a managed container is
    /// ([`Self::register_standalone_service_dns`]). Unlike that best-effort
    /// attach, a restore needs it: the error says why it cannot.
    pub async fn attach_restore_container_to_overlay(&self, container: &str) -> Result<(), String> {
        let names = temps_network::overlay_name::current();
        let network_config = temps_network::NetworkConfig::default().with_overlay_names(&names);
        let overlay = names.docker_network;
        let docker = self
            .docker
            .get()
            .ok_or_else(|| "Docker is not available on the control plane".to_string())?;
        temps_network::docker::validate_owned_network(docker, &network_config)
            .await
            .map_err(|error| {
                format!("the overlay network '{overlay}' is not set up on this host: {error}")
            })?;
        let address = temps_network::static_address::connect_with_stable_address(
            docker, &overlay, container, None,
        )
        .await
        .map_err(|error| {
            format!("could not attach it to the overlay network '{overlay}': {error}")
        })?;
        info!(
            container,
            overlay = %overlay,
            address = ?address,
            "Attached a restore's container to the overlay network"
        );
        Ok(())
    }

    /// Wait until the running `container` routes to the overlay's peers.
    pub async fn await_restore_container_routes(&self, container: &str) -> Result<(), String> {
        let overlay = temps_network::overlay_name::current().docker_network;
        let docker = self
            .docker
            .get()
            .ok_or_else(|| "Docker is not available on the control plane".to_string())?;
        let gateway = temps_network::static_address::inspect_occupancy(docker, &overlay)
            .await
            .map_err(|error| format!("could not read the overlay network '{overlay}': {error}"))?
            .gateway
            .ok_or_else(|| format!("the overlay network '{overlay}' has no gateway"))?;
        let deadline = tokio::time::Instant::now() + ROUTE_WAIT;
        loop {
            let table = crate::externalsvc::exec_util::run_exec(
                docker,
                container,
                vec!["cat".to_string(), "/proc/net/route".to_string()],
                None,
                Duration::from_secs(10),
            )
            .await
            .map(|result| result.output);
            match table {
                Ok(table) if routes_via(&table, gateway) => {
                    debug!(container, gateway = %gateway, "The restore's container routes over the overlay");
                    return Ok(());
                }
                Ok(_) => {}
                Err(error) => {
                    debug!(container, %error, "Could not read the container's routes yet")
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "it got no route through the overlay gateway {gateway} within {}s; the \
                     control plane's overlay route reconciler gives every container on '{overlay}' \
                     its peer routes, so check that the control plane's overlay is up \
                     (`temps network status`)",
                    ROUTE_WAIT.as_secs()
                ));
            }
            tokio::time::sleep(ROUTE_POLL).await;
        }
    }
}

/// [`crate::externalsvc::RestoreContainerNetwork`] through the manager.
pub struct OverlayRestoreNetwork {
    manager: Arc<ExternalServiceManager>,
}

impl OverlayRestoreNetwork {
    pub fn new(manager: Arc<ExternalServiceManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl crate::externalsvc::RestoreContainerNetwork for OverlayRestoreNetwork {
    async fn attach(&self, container: &str) -> Result<(), String> {
        self.manager
            .attach_restore_container_to_overlay(container)
            .await
    }

    async fn await_routes(&self, container: &str) -> Result<(), String> {
        self.manager.await_restore_container_routes(container).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/proc/net/route` of a container on the app network and the overlay
    /// (`10.210.0.0/24`, gateway `10.210.0.1`), before and after its peer
    /// route to `10.211.0.0/24` was installed.
    const WITHOUT_PEERS: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
eth0\t00000000\t010012AC\t0003\t0\t0\t0\t00000000\t0\t0\t0\n\
eth0\t000012AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n\
eth1\t0000D20A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n";

    fn with_peer() -> String {
        format!("{WITHOUT_PEERS}eth1\t0000D30A\t0100D20A\t0003\t0\t0\t0\t00FFFFFF\t0\t0\t0\n")
    }

    const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 210, 0, 1);

    #[test]
    fn a_peer_route_through_the_overlay_gateway_counts() {
        assert!(routes_via(&with_peer(), GATEWAY));
    }

    /// Only the overlay's own subnet and the app network's routes: no peer
    /// is reachable yet.
    #[test]
    fn a_container_without_peer_routes_does_not_route_over_the_overlay() {
        assert!(!routes_via(WITHOUT_PEERS, GATEWAY));
    }

    /// The default route through another gateway, or a malformed line,
    /// never counts.
    #[test]
    fn the_default_route_and_garbage_do_not_count() {
        let default_via_overlay = "Iface\tDestination\tGateway\n\
eth1\t00000000\t0100D20A\t0003\n\
eth1\tnot-hex\t0100D20A\n\
eth1\n";
        assert!(!routes_via(default_via_overlay, GATEWAY));
        assert!(!routes_via("", GATEWAY));
    }
}
