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
//! waits until the route reconciler gave it the route to the store's own
//! address (routes are installed one peer at a time, so a route to another
//! peer says nothing about the store's).

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tracing::{debug, info};

use crate::externalsvc::RestoreNetworkError;
use crate::services::ExternalServiceManager;

/// How long a restore's container may wait for its overlay peer routes. The
/// route reconciler installs them within a second of the attach or start.
const ROUTE_WAIT: Duration = Duration::from_secs(20);
const ROUTE_POLL: Duration = Duration::from_millis(250);

/// Whether `/proc/net/route` (`proc_net_route`, as the kernel prints it)
/// routes `target` through `gateway` by a route other than the default one:
/// the overlay peer routes are `<peer subnet> via <overlay gateway>`. The
/// file prints addresses and masks as little-endian hexadecimal, the same
/// byte order for all three, so masking compares them directly.
pub fn routes_to(proc_net_route: &str, gateway: Ipv4Addr, target: Ipv4Addr) -> bool {
    let wanted = u32::from_le_bytes(gateway.octets());
    let target = u32::from_le_bytes(target.octets());
    proc_net_route.lines().skip(1).any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let hex = |index: usize| {
            fields
                .get(index)
                .and_then(|field| u32::from_str_radix(field, 16).ok())
        };
        // Iface Destination Gateway Flags RefCnt Use Metric Mask ...
        let (Some(destination), Some(via), Some(mask)) = (hex(1), hex(2), hex(7)) else {
            return false;
        };
        mask != 0 && via == wanted && target & mask == destination
    })
}

/// The host of an endpoint URL (`http://store.example:9000/bucket` gives
/// `store.example`).
pub fn endpoint_host(endpoint: &str) -> Option<&str> {
    let rest = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let host = authority.split(':').next()?;
    (!host.is_empty()).then_some(host)
}

/// The line that names the namespace a route table was read in.
const NETNS_LINE: &str = "temps-netns ";

/// Reads, in one exec, the container's network namespace and the route
/// table of that same namespace.
fn namespace_and_routes_command() -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "printf '{NETNS_LINE}%s\\n' \"$({})\" && cat /proc/net/route",
            crate::externalsvc::RESTORE_NETNS_IDENTITY
        ),
    ]
}

/// The namespace and route table [`namespace_and_routes_command`] printed.
/// `None` unless the namespace is a well-formed `net:[<inode>]`.
fn namespace_and_routes(output: &str) -> Option<(&str, &str)> {
    let (first, table) = output.split_once('\n')?;
    let namespace = first.strip_prefix(NETNS_LINE)?.trim();
    let inode = namespace.strip_prefix("net:[")?.strip_suffix(']')?;
    (!inode.is_empty() && inode.bytes().all(|b| b.is_ascii_digit())).then_some((namespace, table))
}

/// Records `checked`, the namespace whose route table was just read and
/// found to reach the store, in `marker`, only if the container still runs
/// in it: a restart in between leaves a namespace nobody checked, and
/// writes nothing.
fn routed_marker_command(marker: &str, checked: &str) -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "n=$({}) && [ \"$n\" = '{checked}' ] && printf '%s\\n' \"$n\" > {marker}",
            crate::externalsvc::RESTORE_NETNS_IDENTITY
        ),
    ]
}

/// The first IPv4 address in `getent ahostsv4` output.
fn first_ipv4(getent: &str) -> Option<Ipv4Addr> {
    getent
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .find_map(|address| address.parse().ok())
}

impl ExternalServiceManager {
    /// The local Docker daemon a restore's container runs on, the policy
    /// checked first: a control-plane profile hears that it runs no local
    /// workloads, not that it has no daemon.
    fn restore_docker(
        &self,
        container: &str,
    ) -> Result<&Arc<bollard::Docker>, RestoreNetworkError> {
        if !self.local_workloads_enabled {
            return Err(RestoreNetworkError::LocalWorkloadsDisabled {
                container: container.to_string(),
            });
        }
        self.docker
            .get()
            .ok_or(RestoreNetworkError::DockerUnavailable)
    }

    /// Attach `container` (created or running) to this host's overlay with a
    /// fixed address, as a managed container is
    /// ([`Self::register_standalone_service_dns`]). Unlike that best-effort
    /// attach, a restore needs it: the error says why it cannot.
    pub async fn attach_restore_container_to_overlay(
        &self,
        container: &str,
    ) -> Result<(), RestoreNetworkError> {
        let names = temps_network::overlay_name::current();
        let network_config = temps_network::NetworkConfig::default().with_overlay_names(&names);
        let overlay = names.docker_network;
        let docker = self.restore_docker(container)?;
        temps_network::docker::validate_owned_network(docker, &network_config)
            .await
            .map_err(|error| RestoreNetworkError::OverlayNotSetUp {
                network: overlay.clone(),
                source: Box::new(error),
            })?;
        let address = temps_network::static_address::connect_with_stable_address(
            docker, &overlay, container, None,
        )
        .await
        .map_err(|error| RestoreNetworkError::AttachFailed {
            container: container.to_string(),
            network: overlay.clone(),
            source: Box::new(error),
        })?;
        info!(
            container,
            overlay = %overlay,
            address = ?address,
            "Attached a restore's container to the overlay network"
        );
        Ok(())
    }

    /// Wait until the running `container` routes to `store_host` (the
    /// store's overlay name, or its address) over the overlay. The name is
    /// resolved inside the container, by the resolver the restore uses.
    ///
    /// Every probe runs in the container, so a container that stops
    /// serving (its server exits on start, and Docker restarts it) fails
    /// them all: that is reported as the container's failure, with its last
    /// log lines ([`RestoreNetworkError::ContainerNotRunning`]), never as a
    /// store it could not resolve or reach.
    pub async fn await_restore_container_routes(
        &self,
        container: &str,
        store_host: &str,
    ) -> Result<(), RestoreNetworkError> {
        let overlay = temps_network::overlay_name::current().docker_network;
        let docker = self.restore_docker(container)?;
        let gateway = temps_network::static_address::inspect_occupancy(docker, &overlay)
            .await
            .map_err(|error| RestoreNetworkError::OverlayUnreadable {
                network: overlay.clone(),
                source: Box::new(error),
            })?
            .gateway
            .ok_or_else(|| RestoreNetworkError::NoGateway {
                network: overlay.clone(),
            })?;
        let exec = |command: Vec<String>| {
            crate::externalsvc::exec_util::run_exec(
                docker,
                container,
                command,
                None,
                Duration::from_secs(10),
            )
        };
        let restarts_before =
            crate::externalsvc::restore_container_state::restart_count(docker, container).await;
        let stopped = || {
            crate::externalsvc::restore_container_state::stopped_container_error(
                docker,
                container,
                restarts_before,
            )
        };
        let deadline = tokio::time::Instant::now() + ROUTE_WAIT;
        let mut store_address = store_host.parse::<Ipv4Addr>().ok();
        let marker = crate::externalsvc::RESTORE_STORE_ROUTED_MARKER;
        let mut marker_error = None;
        loop {
            if store_address.is_none() {
                match exec(vec![
                    "getent".to_string(),
                    "ahostsv4".to_string(),
                    store_host.to_string(),
                ])
                .await
                {
                    Ok(result) => store_address = first_ipv4(&result.output),
                    Err(error) => {
                        if let Some(stopped) = stopped().await {
                            return Err(stopped);
                        }
                        debug!(container, store_host, %error, "Could not resolve the store yet")
                    }
                }
            }
            if let Some(address) = store_address {
                match exec(namespace_and_routes_command()).await {
                    Ok(result) => match namespace_and_routes(&result.output) {
                        Some((namespace, table)) if routes_to(table, gateway, address) => {
                            debug!(
                                container,
                                store_host,
                                store_address = %address,
                                gateway = %gateway,
                                namespace,
                                "The restore's container routes to the store over the overlay"
                            );
                            // Releases a recovery already waiting on it.
                            match exec(routed_marker_command(marker, namespace)).await {
                                Ok(_) => return Ok(()),
                                // Restarted since the read: check again.
                                Err(error) => marker_error = Some(error),
                            }
                        }
                        _ => {}
                    },
                    Err(error) => {
                        if let Some(stopped) = stopped().await {
                            return Err(stopped);
                        }
                        debug!(container, %error, "Could not read the container's routes yet")
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                if let Some(stopped) = stopped().await {
                    return Err(stopped);
                }
                if let Some(error) = marker_error {
                    return Err(RestoreNetworkError::RoutedMarkerUnwritten {
                        container: container.to_string(),
                        marker,
                        source: Box::new(error),
                    });
                }
                let container = container.to_string();
                let store_host = store_host.to_string();
                let waited_secs = ROUTE_WAIT.as_secs();
                return Err(match store_address {
                    Some(address) => RestoreNetworkError::NoRouteToStore {
                        container,
                        store_host,
                        address,
                        gateway,
                        network: overlay,
                        waited_secs,
                    },
                    None => RestoreNetworkError::StoreUnresolved {
                        container,
                        store_host,
                        waited_secs,
                    },
                });
            }
            tokio::time::sleep(ROUTE_POLL).await;
        }
    }
}

/// [`crate::externalsvc::RestoreContainerNetwork`] through the manager.
pub struct OverlayRestoreNetwork {
    manager: Arc<ExternalServiceManager>,
    /// The store's host in its overlay endpoint.
    store_host: String,
}

impl OverlayRestoreNetwork {
    /// For a store reached at its overlay `store_endpoint`; `None` when the
    /// endpoint names no host.
    pub fn new(manager: Arc<ExternalServiceManager>, store_endpoint: &str) -> Option<Self> {
        let store_host = endpoint_host(store_endpoint)?.to_string();
        Some(Self {
            manager,
            store_host,
        })
    }
}

#[async_trait]
impl crate::externalsvc::RestoreContainerNetwork for OverlayRestoreNetwork {
    async fn attach(&self, container: &str) -> Result<(), RestoreNetworkError> {
        self.manager
            .attach_restore_container_to_overlay(container)
            .await
    }

    async fn await_routes(&self, container: &str) -> Result<(), RestoreNetworkError> {
        self.manager
            .await_restore_container_routes(container, &self.store_host)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/proc/net/route` of a container on the app network and the overlay
    /// (`10.210.0.0/24`, gateway `10.210.0.1`), before any peer route.
    const WITHOUT_PEERS: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
eth0\t00000000\t010012AC\t0003\t0\t0\t0\t00000000\t0\t0\t0\n\
eth0\t000012AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n\
eth1\t0000D20A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n";

    /// With the route to one peer, `10.211.0.0/24`, installed.
    fn with_peer() -> String {
        format!("{WITHOUT_PEERS}eth1\t0000D30A\t0100D20A\t0003\t0\t0\t0\t00FFFFFF\t0\t0\t0\n")
    }

    /// CodeRabbit on #2305: a control-plane profile has no Docker handle
    /// either, and the operator must hear the policy, not the capability.
    #[tokio::test]
    async fn a_control_plane_profile_is_refused_by_policy_before_docker() {
        use sea_orm::{DatabaseBackend, MockDatabase};

        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let manager = ExternalServiceManager::new_with_handle(
            db.clone(),
            Arc::new(
                temps_core::EncryptionService::new(&"0".repeat(64)).expect("a valid test key"),
            ),
            Arc::new(temps_core::DockerHandle::disabled(
                temps_core::PROFILE_CONTROL_PLANE,
                "control-plane profile",
            )),
            false,
            Arc::new(temps_dns::DnsRegistry::new(db)),
        );

        for error in [
            manager
                .attach_restore_container_to_overlay("postgres-copy")
                .await
                .expect_err("no local workloads"),
            manager
                .await_restore_container_routes("postgres-copy", "store.internal")
                .await
                .expect_err("no local workloads"),
        ] {
            assert!(
                matches!(&error, RestoreNetworkError::LocalWorkloadsDisabled { container } if container == "postgres-copy"),
                "{error:?}"
            );
            assert!(error.to_string().contains("--profile full"), "{error}");
        }
    }

    /// CodeRabbit on #2305: the routes and the namespace are read in one
    /// exec, and the marker is written only for that namespace, so it can
    /// never name one whose routes nobody checked.
    #[test]
    fn the_marker_names_only_the_namespace_whose_routes_were_read() {
        let read = namespace_and_routes_command();
        assert_eq!(&read[..2], &["sh".to_string(), "-c".to_string()]);
        assert!(
            read[2].starts_with("printf 'temps-netns %s\\n' \"$(readlink /proc/self/ns/net)\""),
            "{}",
            read[2]
        );
        assert!(read[2].ends_with("&& cat /proc/net/route"), "{}", read[2]);

        let output = format!("temps-netns net:[4026532002]\n{}", with_peer());
        let (namespace, table) = namespace_and_routes(&output).expect("namespace and routes");
        assert_eq!(namespace, "net:[4026532002]");
        assert!(routes_to(table, GATEWAY, STORE_ON_PEER));
        for garbled in [
            with_peer(),
            format!("temps-netns \n{}", with_peer()),
            format!("temps-netns net:[1'; rm -rf /tmp; ']\n{}", with_peer()),
        ] {
            assert!(namespace_and_routes(&garbled).is_none(), "{garbled}");
        }

        let write = routed_marker_command("/tmp/routed", namespace);
        assert!(
            write[2]
                .starts_with("n=$(readlink /proc/self/ns/net) && [ \"$n\" = 'net:[4026532002]' ]"),
            "{}",
            write[2]
        );
        assert!(write[2].ends_with("> /tmp/routed"), "{}", write[2]);
    }

    /// The written marker matches only the namespace it was read in, run
    /// under `sh` as the container runs it.
    #[test]
    fn the_marker_is_not_written_for_a_namespace_that_changed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let marker = dir.path().join("routed");
        let marker = marker.to_str().expect("utf-8 path");
        let run = |checked: &str| {
            let script = routed_marker_command(marker, checked)[2].replace(
                crate::externalsvc::RESTORE_NETNS_IDENTITY,
                "echo 'net:[4026532002]'",
            );
            std::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .status()
                .expect("sh runs")
        };

        assert!(
            !run("net:[4026532001]").success(),
            "restarted since the read"
        );
        assert!(std::fs::metadata(marker).is_err(), "nothing written");
        assert!(run("net:[4026532002]").success());
        assert_eq!(
            std::fs::read_to_string(marker).expect("marker"),
            "net:[4026532002]\n"
        );
    }

    const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 210, 0, 1);
    const STORE_ON_PEER: Ipv4Addr = Ipv4Addr::new(10, 211, 0, 7);
    const STORE_ON_OTHER_PEER: Ipv4Addr = Ipv4Addr::new(10, 212, 0, 7);

    #[test]
    fn the_route_to_the_stores_peer_counts() {
        assert!(routes_to(&with_peer(), GATEWAY, STORE_ON_PEER));
    }

    /// Greptile on #2305: routes are installed one peer at a time, so a
    /// route to another peer does not mean the store is reachable.
    #[test]
    fn a_route_to_another_peer_does_not_count() {
        assert!(!routes_to(&with_peer(), GATEWAY, STORE_ON_OTHER_PEER));
    }

    /// Only the overlay's own subnet and the app network's routes: no peer
    /// is reachable yet.
    #[test]
    fn a_container_without_peer_routes_does_not_reach_the_store() {
        assert!(!routes_to(WITHOUT_PEERS, GATEWAY, STORE_ON_PEER));
    }

    /// The default route, a route through another gateway, or a malformed
    /// line, never counts.
    #[test]
    fn the_default_route_other_gateways_and_garbage_do_not_count() {
        let table = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
eth1\t00000000\t0100D20A\t0003\t0\t0\t0\t00000000\n\
eth0\t0000D30A\t010012AC\t0003\t0\t0\t0\t00FFFFFF\n\
eth1\tnot-hex\t0100D20A\t0003\t0\t0\t0\t00FFFFFF\n\
eth1\n";
        assert!(!routes_to(table, GATEWAY, STORE_ON_PEER));
        assert!(!routes_to("", GATEWAY, STORE_ON_PEER));
    }

    #[test]
    fn the_store_host_is_read_from_its_endpoint() {
        assert_eq!(
            endpoint_host("http://store.overlay.internal:9000"),
            Some("store.overlay.internal")
        );
        assert_eq!(
            endpoint_host("https://user:secret@10.211.0.7:9000/bucket?x=1"),
            Some("10.211.0.7")
        );
        assert_eq!(
            endpoint_host("store.overlay.internal"),
            Some("store.overlay.internal")
        );
        assert_eq!(endpoint_host("http://"), None);
    }

    /// Greptile on #2305: the failure keeps its kind, and its message says
    /// what was waited for and where to look.
    #[test]
    fn a_missing_route_is_its_own_error_naming_the_store() {
        let error = RestoreNetworkError::NoRouteToStore {
            container: "postgres-copy".to_string(),
            store_host: "store.overlay.internal".to_string(),
            address: STORE_ON_PEER,
            gateway: GATEWAY,
            network: "temps0".to_string(),
            waited_secs: 20,
        };
        let message = error.to_string();
        for part in [
            "postgres-copy",
            "store.overlay.internal",
            "10.211.0.7",
            "10.210.0.1",
            "20s",
            "temps network status",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
        assert!(matches!(
            RestoreNetworkError::StoreUnresolved {
                container: "c".to_string(),
                store_host: "s".to_string(),
                waited_secs: 20,
            },
            RestoreNetworkError::StoreUnresolved { .. }
        ));
    }

    #[test]
    fn the_first_ipv4_address_is_taken_from_getent() {
        let getent = "10.211.0.7      STREAM store.overlay.internal\n\
10.211.0.7      DGRAM\n";
        assert_eq!(first_ipv4(getent), Some(STORE_ON_PEER));
        assert_eq!(first_ipv4(""), None);
    }
}
