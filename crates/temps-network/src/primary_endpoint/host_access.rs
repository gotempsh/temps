// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keeping this node's PostgreSQL HA primary endpoints reachable from its
//! apps, and saying so when they are not.
//!
//! The forwarder listens on the app network's gateway, an address of the
//! host itself, so a container's connection to it crosses the host's `INPUT`
//! chain. A host firewall that drops inbound traffic by default (ufw's stock
//! policy on Debian and Ubuntu) drops it, and every new database connection
//! then waits out the client's connect timeout (`PGCONNECT_TIMEOUT`) before
//! it falls back to the members. firewalld accepts traffic from Docker's
//! bridges, so it is not affected.
//!
//! [`keep_reachable`] runs beside the forwarder:
//!
//! * it keeps one tagged `INPUT` accept per port the forwarder listens on,
//!   from the app network's subnet on its bridge to its gateway, the way the
//!   DNS resolver and the internal proxy are opened
//!   ([`crate::resolver_access`], owner
//!   [`ResolverAccessOwner::ControlPlaneEndpoints`] or
//!   [`ResolverAccessOwner::NodeEndpoints`]); a cluster that goes away
//!   loses its rule on the next pass;
//! * it connects to each port from inside a running app container's network
//!   namespace, the path an app's own connection takes. A port that does not
//!   open is recorded in the slot ([`NodeEndpointSlot::set_unreachable`]),
//!   so the node stops reporting it as served and apps are given the
//!   members' addresses; the log says which ports and the rule to add (a
//!   pure-nftables firewall cannot be opened from iptables).
//!
//! Load: a Docker inspect at most every [`BRIDGE_REFRESH`], an iptables read
//! at most every [`crate::resolver_access::RESOLVER_ACCESS_RECHECK`] or when
//! the ports change, and one connection per port per [`PROBE_INTERVAL`].

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use ipnet::Ipv4Net;
use tracing::{debug, info, warn};

use super::{NodeEndpointSlot, PrimaryEndpointError};
use crate::iptables_user::note_failure;
use crate::resolver_access::{
    NetnsConnectError, ResolverAccess, ResolverAccessGuard, ResolverAccessOwner,
    ResolverAccessReport,
};

/// Between two passes.
pub const PASS_INTERVAL: Duration = Duration::from_secs(5);

/// How long the app network's bridge description is reused.
pub const BRIDGE_REFRESH: Duration = Duration::from_secs(60);

/// How often the ports are probed when nothing changed.
pub const PROBE_INTERVAL: Duration = Duration::from_secs(60);

/// How long one probe connection may take. Above the clients' own
/// `PGCONNECT_TIMEOUT` would be pointless: they gave up by then.
const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Probe connections open at once: one pass then takes at most
/// `ceil(ports / PROBE_CONCURRENCY) * PROBE_CONNECT_TIMEOUT`.
const PROBE_CONCURRENCY: usize = 8;

/// The app network as the host firewall sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppBridge {
    /// The Linux interface Docker created for the network.
    pub interface: String,
    pub subnet: Ipv4Net,
    pub gateway: Ipv4Addr,
}

/// Describe Docker network `network` for its firewall rules.
pub async fn describe_app_bridge(
    docker: &bollard::Docker,
    network: &str,
) -> Result<AppBridge, PrimaryEndpointError> {
    let inspected = docker
        .inspect_network(
            network,
            None::<bollard::query_parameters::InspectNetworkOptions>,
        )
        .await
        .map_err(|error| PrimaryEndpointError::InspectNetwork {
            network: network.to_string(),
            reason: error.to_string(),
        })?;
    if let Some(driver) = inspected
        .driver
        .as_deref()
        .filter(|driver| *driver != "bridge")
    {
        return Err(PrimaryEndpointError::NotABridge {
            network: network.to_string(),
            driver: driver.to_string(),
        });
    }
    let interface = crate::resolver_access::bridge_interface_name(
        inspected.id.as_deref(),
        inspected.options.as_ref(),
    )
    .ok_or_else(|| PrimaryEndpointError::NoBridgeInterface {
        network: network.to_string(),
    })?;
    let (subnet, gateway) = inspected
        .ipam
        .and_then(|ipam| ipam.config)
        .unwrap_or_default()
        .into_iter()
        .find_map(|config| {
            let gateway = config.gateway?.parse::<Ipv4Addr>().ok()?;
            let subnet = config.subnet?.parse::<Ipv4Net>().ok()?;
            Some((subnet, gateway))
        })
        .ok_or_else(|| PrimaryEndpointError::NoGateway {
            network: network.to_string(),
        })?;
    Ok(AppBridge {
        interface,
        subnet,
        gateway,
    })
}

/// What one probe of the ports found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// No app container runs on the network to probe from: nothing is known.
    NoContainer,
    /// The probe could not enter a container's network namespace (no
    /// `CAP_SYS_ADMIN`): nothing is known.
    NotRun { reason: String },
    /// From inside `container`, these ports did not open.
    Ran {
        container: String,
        unreachable: BTreeSet<u16>,
    },
}

/// Connect to each of `ports` on `gateway` from inside one running
/// container on `network`.
async fn probe(docker: &bollard::Docker, network: &str, gateway: Ipv4Addr, ports: &[u16]) -> Probe {
    let Some((container, pid)) =
        crate::resolver_access::running_container_pid_on_network(docker, network).await
    else {
        return Probe::NoContainer;
    };
    let connect = |port: u16| {
        crate::resolver_access::tcp_connect_in_process_netns(
            pid,
            SocketAddr::new(gateway.into(), port),
            PROBE_CONNECT_TIMEOUT,
        )
    };
    match probe_ports(ports, connect).await {
        Ok(unreachable) => Probe::Ran {
            container,
            unreachable,
        },
        Err(error) => Probe::NotRun {
            reason: format!("from container {container}: {error}"),
        },
    }
}

/// Try `connect` on each of `ports`, [`PROBE_CONCURRENCY`] at a time, so a
/// firewall dropping many ports does not hold the firewall upkeep for
/// [`PROBE_CONNECT_TIMEOUT`] per port. The ports whose connection did not
/// open, or the namespace error that means nothing was learnt.
async fn probe_ports<F, Fut>(ports: &[u16], connect: F) -> Result<BTreeSet<u16>, NetnsConnectError>
where
    F: Fn(u16) -> Fut,
    Fut: std::future::Future<Output = Result<(), NetnsConnectError>>,
{
    let outcomes: Vec<(u16, Result<(), NetnsConnectError>)> =
        futures::stream::iter(ports.iter().copied())
            .map(|port| {
                let attempt = connect(port);
                async move { (port, attempt.await) }
            })
            .buffer_unordered(PROBE_CONCURRENCY)
            .collect()
            .await;
    let mut unreachable = BTreeSet::new();
    for (port, outcome) in outcomes {
        match outcome {
            Ok(()) => {}
            Err(NetnsConnectError::Connect { .. }) => {
                unreachable.insert(port);
            }
            Err(error @ NetnsConnectError::Namespace(_)) => return Err(error),
        }
    }
    Ok(unreachable)
}

/// What the passes remember, to log each condition once and to know when
/// to probe again.
#[derive(Debug, Default)]
pub struct ReachState {
    probed: Option<(Vec<u16>, Instant)>,
    reported_unreachable: BTreeSet<u16>,
    firewall_failure: Option<String>,
    bridge_failure: Option<String>,
    probe_not_run: Option<String>,
}

impl ReachState {
    /// Whether `ports` should be probed now: they changed since the last
    /// probe, the firewall was just rewritten, or [`PROBE_INTERVAL`] passed.
    pub fn probe_due(&self, ports: &[u16], firewall_changed: bool, now: Instant) -> bool {
        if ports.is_empty() {
            return false;
        }
        match &self.probed {
            Some((probed, at)) => {
                firewall_changed
                    || probed.as_slice() != ports
                    || now.saturating_duration_since(*at) >= PROBE_INTERVAL
            }
            None => true,
        }
    }

    /// Record `probe` of `ports` in `slot`. A probe that could not run
    /// keeps what the last one found, for the ports still listened on.
    pub fn apply_probe(
        &mut self,
        slot: &NodeEndpointSlot,
        ports: &[u16],
        probe: Probe,
        manual_rule: &str,
        now: Instant,
    ) {
        self.probed = Some((ports.to_vec(), now));
        let unreachable = match probe {
            Probe::Ran {
                container,
                unreachable,
            } => {
                self.probe_not_run = None;
                if unreachable != self.reported_unreachable {
                    if unreachable.is_empty() {
                        info!(
                            container = %container,
                            "Apps on this node reach its PostgreSQL HA primary endpoints again"
                        );
                    } else {
                        warn!(
                            container = %container,
                            ports = ?unreachable,
                            manual_rule = %manual_rule,
                            "Apps on this node cannot connect to its PostgreSQL HA primary \
                             endpoints on these ports: the host firewall drops them. This node \
                             no longer reports them as served, so newly deployed apps are given \
                             the cluster members' addresses; open the ports to restore the \
                             endpoint, which follows switchovers without a redeploy"
                        );
                    }
                }
                unreachable
            }
            Probe::NoContainer => {
                debug!(
                    "No running app container to probe the PostgreSQL HA primary endpoints from"
                );
                self.reported_unreachable.clone()
            }
            Probe::NotRun { reason } => {
                if self.probe_not_run.as_ref() != Some(&reason) {
                    warn!(
                        reason = %reason,
                        "Could not check from inside an app container that this node's \
                         PostgreSQL HA primary endpoints are reachable"
                    );
                    self.probe_not_run = Some(reason);
                }
                self.reported_unreachable.clone()
            }
        };
        let unreachable: BTreeSet<u16> = unreachable
            .into_iter()
            .filter(|port| ports.contains(port))
            .collect();
        slot.set_unreachable(unreachable.iter().copied());
        self.reported_unreachable = unreachable;
    }

    /// Log what a firewall pass did, each failure once until it changes.
    fn apply_firewall(&mut self, access: &ResolverAccess, report: &ResolverAccessReport) {
        if !report.changed.is_empty() {
            info!(
                bridge = access.bridge(),
                ports = ?access.ports(),
                backends = ?report.changed,
                "Allowed apps' connections to this node's PostgreSQL HA primary endpoints \
                 through the host firewall"
            );
        }
        let failure = report.failure_to_log();
        if note_failure(
            &mut self.firewall_failure,
            failure,
            !report.failed.is_empty(),
        ) {
            if let Some(reason) = &self.firewall_failure {
                warn!(
                    bridge = access.bridge(),
                    reason = %reason,
                    manual_rule = %access.manual_rule_hint(),
                    "Could not open the host firewall to this node's PostgreSQL HA primary \
                     endpoints"
                );
            }
        }
    }

    fn note_bridge_failure(&mut self, error: &PrimaryEndpointError) {
        let reason = error.to_string();
        if self.bridge_failure.as_ref() != Some(&reason) {
            warn!(
                error = %reason,
                "Cannot describe the app network for the PostgreSQL HA primary endpoints' \
                 firewall rules; retrying"
            );
            self.bridge_failure = Some(reason);
        }
    }
}

/// Keep the host firewall open to the forwarder's ports and probe them, for
/// as long as the forwarder runs (the caller aborts this task with it).
pub async fn keep_reachable(
    docker: Arc<bollard::Docker>,
    network: String,
    owner: ResolverAccessOwner,
    slot: NodeEndpointSlot,
) {
    let mut guard = ResolverAccessGuard::new();
    let mut state = ReachState::default();
    let mut bridge: Option<(AppBridge, Instant)> = None;
    loop {
        let now = Instant::now();
        if bridge
            .as_ref()
            .is_none_or(|(_, at)| now.saturating_duration_since(*at) >= BRIDGE_REFRESH)
        {
            match describe_app_bridge(&docker, &network).await {
                Ok(described) => {
                    state.bridge_failure = None;
                    bridge = Some((described, now));
                }
                Err(error) => state.note_bridge_failure(&error),
            }
        }
        if let Some((app_bridge, _)) = &bridge {
            let ports = slot.bound_ports();
            match ResolverAccess::new(
                owner,
                &app_bridge.interface,
                app_bridge.subnet,
                app_bridge.gateway,
            ) {
                Ok(access) => {
                    let access = access.with_ports(ports.iter().copied());
                    let report = guard.ensure(&access).await;
                    let firewall_changed = report
                        .as_ref()
                        .is_some_and(|report| !report.changed.is_empty());
                    if let Some(report) = &report {
                        state.apply_firewall(&access, report);
                    }
                    if ports.is_empty() {
                        slot.set_unreachable([]);
                        state.reported_unreachable.clear();
                    } else if state.probe_due(&ports, firewall_changed, Instant::now()) {
                        let found = probe(&docker, &network, app_bridge.gateway, &ports).await;
                        state.apply_probe(
                            &slot,
                            &ports,
                            found,
                            &access.manual_rule_hint(),
                            Instant::now(),
                        );
                    }
                }
                Err(error) => {
                    state.note_bridge_failure(&PrimaryEndpointError::InvalidBridge {
                        network: network.clone(),
                        reason: error.to_string(),
                    });
                    // Described afresh on the next pass.
                    bridge = None;
                }
            }
        }
        tokio::time::sleep(PASS_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primary_endpoint::EndpointState;

    fn served_slot(ports: &[u16]) -> NodeEndpointSlot {
        let slot = NodeEndpointSlot::new();
        slot.publish(EndpointState::Served("172.20.5.1".parse().unwrap()));
        slot.set_listening(ports.iter().copied());
        slot
    }

    fn ran(unreachable: &[u16]) -> Probe {
        Probe::Ran {
            container: "app-1".to_string(),
            unreachable: unreachable.iter().copied().collect(),
        }
    }

    /// A port containers cannot reach is not reported as served, so apps
    /// are not given an endpoint every connection would wait on; it is
    /// reported again once a probe gets through.
    #[test]
    fn a_blocked_port_is_not_reported_until_containers_reach_it() {
        let slot = served_slot(&[6010, 6020]);
        let mut state = ReachState::default();
        let now = Instant::now();
        state.apply_probe(&slot, &[6010, 6020], ran(&[6010]), "allow it", now);
        assert_eq!(slot.listening_ports(), vec![6020]);
        assert!(!slot.listens_on(6010));
        assert!(slot.listens_on(6020));
        assert_eq!(slot.bound_ports(), vec![6010, 6020], "still listened on");

        state.apply_probe(&slot, &[6010, 6020], ran(&[]), "allow it", now);
        assert_eq!(slot.listening_ports(), vec![6010, 6020]);
        assert!(slot.listens_on(6010));
    }

    /// iptables refusing the user Temps runs as is told once for every step,
    /// so this one neither logs it nor takes it for a recovery.
    #[test]
    fn a_refusal_is_not_this_steps_failure_and_not_its_recovery() {
        let access = ResolverAccess::new(
            ResolverAccessOwner::ControlPlane,
            "br-0a1b2c3d4e5f",
            "172.18.0.0/16".parse().unwrap(),
            "172.18.0.1".parse().unwrap(),
        )
        .unwrap();
        let report = |failed: &[(&'static str, &str)]| ResolverAccessReport {
            failed: failed
                .iter()
                .map(|(backend, reason)| (*backend, reason.to_string()))
                .collect(),
            ..Default::default()
        };
        let refused = ("iptables-legacy", crate::iptables_user::tests::LOCK);
        let mut state = ReachState::default();
        state.apply_firewall(&access, &report(&[refused]));
        assert_eq!(state.firewall_failure, None);
        state.apply_firewall(&access, &report(&[("iptables", "exit 4"), refused]));
        assert_eq!(state.firewall_failure.as_deref(), Some("iptables: exit 4"));
        state.apply_firewall(&access, &report(&[refused]));
        assert_eq!(state.firewall_failure.as_deref(), Some("iptables: exit 4"));
        state.apply_firewall(&access, &report(&[]));
        assert_eq!(state.firewall_failure, None);
    }

    /// A probe that could not run (no container, no namespace access) knows
    /// nothing, so it keeps the last finding for the ports still listened
    /// on, and a port no longer listened on is forgotten.
    #[test]
    fn a_probe_that_could_not_run_keeps_the_last_finding() {
        let slot = served_slot(&[6010, 6020]);
        let mut state = ReachState::default();
        let now = Instant::now();
        state.apply_probe(&slot, &[6010, 6020], ran(&[6010, 6020]), "", now);
        state.apply_probe(&slot, &[6010, 6020], Probe::NoContainer, "", now);
        assert!(slot.listening_ports().is_empty());
        state.apply_probe(
            &slot,
            &[6010],
            Probe::NotRun {
                reason: "no CAP_SYS_ADMIN".to_string(),
            },
            "",
            now,
        );
        assert_eq!(slot.unreachable_ports(), BTreeSet::from([6010]));

        // Unknown before any probe ran: reported, as before probing existed.
        let fresh = served_slot(&[6030]);
        ReachState::default().apply_probe(&fresh, &[6030], Probe::NoContainer, "", now);
        assert_eq!(fresh.listening_ports(), vec![6030]);
    }

    fn refused(port: u16) -> NetnsConnectError {
        NetnsConnectError::Connect {
            target: SocketAddr::new(Ipv4Addr::new(172, 20, 5, 1).into(), port),
            source: std::io::Error::from(std::io::ErrorKind::TimedOut),
        }
    }

    /// Ports are probed concurrently, so many dropped ports cost about one
    /// timeout per PROBE_CONCURRENCY ports, not one per port, and each
    /// dropped port is reported.
    #[tokio::test]
    async fn dropped_ports_are_probed_concurrently() {
        let ports: Vec<u16> = (6010..6026).collect();
        let started = Instant::now();
        let unreachable = probe_ports(&ports, |port| async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if port % 2 == 0 {
                Err(refused(port))
            } else {
                Ok(())
            }
        })
        .await
        .expect("the namespace was entered");
        assert_eq!(
            unreachable,
            ports.iter().copied().filter(|port| port % 2 == 0).collect()
        );
        // 16 ports, 8 at a time: two rounds of 300 ms, not sixteen.
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "took {:?}",
            started.elapsed()
        );
    }

    /// A namespace that cannot be entered says nothing about the ports.
    #[tokio::test]
    async fn a_namespace_error_means_nothing_was_learnt() {
        let outcome = probe_ports(&[6010, 6020], |port| async move {
            if port == 6020 {
                Err(NetnsConnectError::Namespace(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied,
                )))
            } else {
                Err(refused(port))
            }
        })
        .await;
        assert!(matches!(outcome, Err(NetnsConnectError::Namespace(_))));
    }

    #[test]
    fn ports_are_probed_when_they_change_the_firewall_changes_or_the_interval_passes() {
        let slot = served_slot(&[6010]);
        let mut state = ReachState::default();
        let start = Instant::now();
        assert!(!state.probe_due(&[], false, start), "nothing to probe");
        assert!(state.probe_due(&[6010], false, start), "never probed");
        state.apply_probe(&slot, &[6010], ran(&[]), "", start);
        assert!(!state.probe_due(&[6010], false, start));
        assert!(
            state.probe_due(&[6010, 6020], false, start),
            "a new cluster"
        );
        assert!(
            state.probe_due(&[6010], true, start),
            "the firewall was rewritten"
        );
        assert!(state.probe_due(&[6010], false, start + PROBE_INTERVAL));
    }
}
