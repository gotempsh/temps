// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keep the control-plane DNS resolver reachable *from containers*.
//!
//! The resolver's readiness probe runs on the host and arrives on loopback,
//! so it passes on a host whose firewall drops every query from the app
//! bridge. Containers then lose all name resolution -- public names too --
//! while Temps reports DNS as healthy. This reconciler closes that gap on
//! every pass of the DNS bootstrap loop:
//!
//! 1. Keeps the narrowly scoped allow rule in the host's `INPUT` chain
//!    ([`temps_network::resolver_access`]), so a reboot, a firewall reload or
//!    a recreated bridge heals without recreating any container.
//! 2. Sends the readiness query from inside a running container's network
//!    namespace -- the path the containers actually use -- and logs a
//!    diagnostic naming the bridge, the gateway and the rule an operator
//!    must add when Temps cannot open the path itself (nftables-only or
//!    firewalld hosts).
//!
//! Only state transitions are logged, so a healthy host stays quiet.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use temps_network::resolver_access::{
    udp_socket_in_process_netns, ResolverAccess, ResolverAccessGuard, ResolverAccessReport,
};
use tracing::{debug, error, info, warn};

use crate::docker::DockerRuntime;

/// Probe cadence while containers can reach the resolver, or while no probe
/// is possible (nothing running yet, or no namespace access).
const HEALTHY_PROBE_INTERVAL: Duration = Duration::from_secs(300);
/// Probe cadence while they cannot, so a fixed firewall is noticed quickly.
const UNHEALTHY_PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// Probe attempts per pass: one lost UDP datagram is not an outage.
const PROBE_ATTEMPTS: usize = 2;

/// What the last probe from a container's namespace found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerDnsReachability {
    Reachable {
        container: String,
    },
    Unreachable {
        container: String,
    },
    /// No probe was possible: nothing is running on the network yet, or the
    /// namespace could not be entered.
    Unverified {
        reason: String,
    },
}

/// Owned by the control-plane DNS bootstrap loop; one per process.
#[derive(Debug, Default)]
pub struct ResolverReachability {
    guard: ResolverAccessGuard,
    access: Option<ResolverAccess>,
    firewall: Option<FirewallState>,
    last_probe: Option<Instant>,
    state: Option<ContainerDnsReachability>,
}

/// What the last firewall reconcile achieved, for the diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FirewallState {
    /// The allow rule is in place on these iptables backends.
    Open(Vec<&'static str>),
    /// No iptables backend filters `INPUT` here, so no rule was needed.
    NoIptables,
    /// At least one backend could not be read or written.
    Failed(String),
}

impl ResolverReachability {
    pub fn new() -> Self {
        Self::default()
    }

    /// Last known reachability from containers, `None` before the first probe.
    pub fn state(&self) -> Option<&ContainerDnsReachability> {
        self.state.as_ref()
    }

    /// Record the bridge this pass is for. A different bridge is a different
    /// path: everything learned about the old one is dropped, so its first
    /// probe result is reported even if it matches the old bridge's. Returns
    /// whether the bridge changed (and a probe is due now).
    fn note_access(&mut self, access: &ResolverAccess) -> bool {
        if self.access.as_ref() == Some(access) {
            return false;
        }
        self.access = Some(access.clone());
        self.firewall = None;
        self.state = None;
        self.last_probe = None;
        true
    }

    /// Run one pass for the resolver bound on `gateway:53`.
    pub async fn reconcile(&mut self, runtime: &DockerRuntime, gateway: IpAddr) {
        let Some(access) = runtime.inspect_app_network_resolver_access().await else {
            debug!(gateway = %gateway, "App bridge could not be described; skipping container DNS reachability pass");
            return;
        };
        if IpAddr::V4(access.gateway()) != gateway {
            debug!(gateway = %gateway, bridge_gateway = %access.gateway(), "App bridge gateway changed under the resolver; next pass rebinds");
            return;
        }
        let mut force_probe = self.note_access(&access);

        if let Some(report) = self.guard.ensure(&access).await {
            let firewall = firewall_state(&report);
            if !report.changed.is_empty() {
                info!(
                    bridge = access.bridge(),
                    subnet = %access.subnet(),
                    gateway = %access.gateway(),
                    backends = ?report.changed,
                    "Allowed container DNS and internal-name calls to the control plane through the host firewall"
                );
                force_probe = true;
            }
            let warning =
                firewall_warning(self.firewall.as_ref(), &firewall, report.failure_to_log());
            if let Some(reason) = warning {
                warn!(
                    bridge = access.bridge(),
                    gateway = %access.gateway(),
                    reason = %reason,
                    manual_rule = %access.manual_rule_hint(),
                    "Could not install the host firewall rules that let containers reach the Temps DNS resolver and internal proxy"
                );
            }
            self.firewall = Some(firewall);
        }

        let now = Instant::now();
        if !probe_due(now, self.last_probe, self.state.as_ref(), force_probe) {
            return;
        }
        self.last_probe = Some(now);
        let state = probe_from_container(runtime, gateway).await;
        if self.state.as_ref() != Some(&state) {
            self.log_transition(&access, &state);
        }
        if matches!(state, ContainerDnsReachability::Unreachable { .. }) {
            // Re-read the firewall next pass instead of trusting the cache.
            self.guard.invalidate();
        }
        self.state = Some(state);
    }

    fn log_transition(&self, access: &ResolverAccess, state: &ContainerDnsReachability) {
        match state {
            ContainerDnsReachability::Reachable { container } => info!(
                bridge = access.bridge(),
                gateway = %access.gateway(),
                probed_from = %container,
                "Containers can reach the Temps DNS resolver"
            ),
            ContainerDnsReachability::Unreachable { container } => error!(
                bridge = access.bridge(),
                subnet = %access.subnet(),
                gateway = %access.gateway(),
                probed_from = %container,
                firewall = %describe_firewall(self.firewall.as_ref()),
                manual_rule = %access.manual_rule_hint(),
                "{}",
                unreachable_message(access, container, self.firewall.as_ref())
            ),
            ContainerDnsReachability::Unverified { reason } => debug!(
                bridge = access.bridge(),
                gateway = %access.gateway(),
                reason = %reason,
                "Container DNS reachability not verified"
            ),
        }
    }
}

/// The failure to warn about after a pass: `own`, what is this step's to log
/// (iptables refusing the user Temps runs as is not), when `now` is news.
fn firewall_warning(
    last: Option<&FirewallState>,
    now: &FirewallState,
    own: Option<String>,
) -> Option<String> {
    own.filter(|_| last != Some(now))
}

fn firewall_state(report: &ResolverAccessReport) -> FirewallState {
    if !report.failed.is_empty() {
        let reasons: Vec<String> = report
            .failed
            .iter()
            .map(|(backend, reason)| format!("{backend}: {reason}"))
            .collect();
        return FirewallState::Failed(reasons.join("; "));
    }
    if report.no_iptables() {
        return FirewallState::NoIptables;
    }
    let mut backends = report.changed.clone();
    backends.extend(report.current.iter().copied());
    FirewallState::Open(backends)
}

fn describe_firewall(firewall: Option<&FirewallState>) -> String {
    match firewall {
        Some(FirewallState::Open(backends)) => {
            format!("allow rule installed via {}", backends.join(", "))
        }
        Some(FirewallState::NoIptables) => "iptables does not filter INPUT on this host".into(),
        Some(FirewallState::Failed(reason)) => format!("allow rule not installed: {reason}"),
        None => "not checked yet".into(),
    }
}

/// The diagnostic for a container that got no valid answer. It states only
/// what the probe observed -- no valid reply, while the host's own probe got
/// one -- and names a filtering firewall as the likely cause, not a certain
/// one: a timeout, a socket error and a malformed reply all look the same.
fn unreachable_message(
    access: &ResolverAccess,
    container: &str,
    firewall: Option<&FirewallState>,
) -> String {
    format!(
        "No valid answer from the Temps DNS resolver at {gateway}:53 when queried from container \
         {container} on bridge {bridge} ({PROBE_ATTEMPTS} attempts), although the host's own \
         query is answered. Containers on this bridge may be unable to resolve *.temps.local or \
         public names. A host firewall dropping DNS from the bridge is the most likely cause. {}",
        remediation(firewall, access),
        gateway = access.gateway(),
        bridge = access.bridge(),
    )
}

/// The operator's next step, given what Temps could do itself.
fn remediation(firewall: Option<&FirewallState>, access: &ResolverAccess) -> String {
    match firewall {
        Some(FirewallState::Open(_)) | Some(FirewallState::NoIptables) => format!(
            "Temps' own iptables rule is in place, so if a firewall is the cause it is one that \
             iptables does not control, such as an nftables ruleset or firewalld; add a rule \
             there to {}.",
            access.manual_rule_hint()
        ),
        Some(FirewallState::Failed(_)) | None => format!(
            "Temps could not add its own iptables rule (it needs CAP_NET_ADMIN and the iptables \
             tools); if a firewall is the cause, add a rule to {}.",
            access.manual_rule_hint()
        ),
    }
}

/// Whether to probe this pass.
fn probe_due(
    now: Instant,
    last_probe: Option<Instant>,
    state: Option<&ContainerDnsReachability>,
    forced: bool,
) -> bool {
    let Some(last) = last_probe else {
        return true;
    };
    if forced {
        return true;
    }
    let interval = match state {
        Some(ContainerDnsReachability::Unreachable { .. }) => UNHEALTHY_PROBE_INTERVAL,
        Some(ContainerDnsReachability::Reachable { .. })
        | Some(ContainerDnsReachability::Unverified { .. })
        | None => HEALTHY_PROBE_INTERVAL,
    };
    now.saturating_duration_since(last) >= interval
}

async fn probe_from_container(
    runtime: &DockerRuntime,
    gateway: IpAddr,
) -> ContainerDnsReachability {
    let Some((container, pid)) = runtime.running_app_network_container_pid().await else {
        return ContainerDnsReachability::Unverified {
            reason: "no running container on the app network to probe from".into(),
        };
    };
    let address = SocketAddr::new(gateway, 53);
    for _ in 0..PROBE_ATTEMPTS {
        let socket = match udp_socket_in_process_netns(pid).await {
            Ok(socket) => socket,
            Err(error) => {
                return ContainerDnsReachability::Unverified {
                    reason: format!(
                        "cannot enter the network namespace of container {container} (pid {pid}): {error}"
                    ),
                }
            }
        };
        let socket = match tokio::net::UdpSocket::from_std(socket) {
            Ok(socket) => socket,
            Err(error) => {
                return ContainerDnsReachability::Unverified {
                    reason: format!(
                        "cannot register probe socket for container {container}: {error}"
                    ),
                }
            }
        };
        if temps_node_dns::probe::probe_resolver_from(socket, address).await {
            return ContainerDnsReachability::Reachable { container };
        }
    }
    ContainerDnsReachability::Unreachable { container }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access() -> ResolverAccess {
        ResolverAccess::new(
            temps_network::resolver_access::ResolverAccessOwner::ControlPlane,
            "br-0a1b2c3d4e5f",
            "172.18.0.0/16".parse().unwrap(),
            "172.18.0.1".parse().unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn a_replacement_bridge_forgets_the_old_bridges_result() {
        let mut reachability = ResolverReachability::new();
        assert!(reachability.note_access(&access()));
        reachability.state = Some(ContainerDnsReachability::Unreachable {
            container: "app".into(),
        });
        reachability.last_probe = Some(Instant::now());
        // Same bridge: the result is kept, so a repeat stays quiet.
        assert!(!reachability.note_access(&access()));
        assert!(reachability.state().is_some());
        // A recreated bridge (new interface name) starts from nothing, so an
        // identical `Unreachable` for it is reported again.
        let replacement = ResolverAccess::new(
            temps_network::resolver_access::ResolverAccessOwner::ControlPlane,
            "br-ffffffffffff",
            "172.18.0.0/16".parse().unwrap(),
            "172.18.0.1".parse().unwrap(),
        )
        .unwrap();
        assert!(reachability.note_access(&replacement));
        assert_eq!(reachability.state(), None);
        assert_eq!(reachability.last_probe, None);
    }

    #[test]
    fn a_warning_names_this_steps_own_failure_once() {
        let state = |reason: &str| FirewallState::Failed(reason.to_string());
        let own = || Some("iptables: exit 4".to_string());
        let both = state("iptables: exit 4; iptables-legacy: refused");
        // The refusal is told for all steps, but the diagnostic keeps it.
        let refused = state("iptables-legacy: refused");
        assert_eq!(firewall_warning(None, &refused, None), None);
        assert_eq!(firewall_warning(Some(&refused), &both, own()), own());
        assert_eq!(firewall_warning(Some(&both), &both, own()), None);
    }

    #[test]
    fn the_first_pass_and_forced_passes_always_probe() {
        let now = Instant::now();
        assert!(probe_due(now, None, None, false));
        let healthy = ContainerDnsReachability::Reachable {
            container: "app".into(),
        };
        assert!(probe_due(now, Some(now), Some(&healthy), true));
    }

    #[test]
    fn a_healthy_host_is_probed_rarely_and_an_unhealthy_one_often() {
        let start = Instant::now();
        let healthy = ContainerDnsReachability::Reachable {
            container: "app".into(),
        };
        let broken = ContainerDnsReachability::Unreachable {
            container: "app".into(),
        };
        let later = start + Duration::from_secs(60);
        assert!(!probe_due(later, Some(start), Some(&healthy), false));
        assert!(probe_due(later, Some(start), Some(&broken), false));
        assert!(probe_due(
            start + HEALTHY_PROBE_INTERVAL,
            Some(start),
            Some(&healthy),
            false
        ));
    }

    #[test]
    fn a_failed_backend_wins_over_working_ones() {
        let report = ResolverAccessReport {
            changed: vec!["iptables-nft"],
            current: vec![],
            failed: vec![("iptables-legacy", "locked".into())],
        };
        assert_eq!(
            firewall_state(&report),
            FirewallState::Failed("iptables-legacy: locked".into())
        );
        let report = ResolverAccessReport {
            changed: vec!["iptables"],
            current: vec!["iptables-nft"],
            failed: vec![],
        };
        assert_eq!(
            firewall_state(&report),
            FirewallState::Open(vec!["iptables", "iptables-nft"])
        );
        assert_eq!(
            firewall_state(&ResolverAccessReport::default()),
            FirewallState::NoIptables
        );
    }

    #[test]
    fn the_remediation_names_the_exact_path_to_open() {
        let access = access();
        let text = remediation(Some(&FirewallState::Open(vec!["iptables"])), &access);
        assert!(text.contains("nftables ruleset or firewalld"), "{text}");
        assert!(
            text.contains("interface br-0a1b2c3d4e5f from 172.18.0.0/16 to 172.18.0.1"),
            "{text}"
        );
        let text = remediation(Some(&FirewallState::Failed("denied".into())), &access);
        assert!(text.contains("CAP_NET_ADMIN"), "{text}");
    }

    #[test]
    fn the_unreachable_diagnostic_states_only_what_was_observed() {
        let access = access();
        for firewall in [
            Some(FirewallState::Open(vec!["iptables"])),
            Some(FirewallState::Failed("denied".into())),
            Some(FirewallState::NoIptables),
            None,
        ] {
            let text = unreachable_message(&access, "app", firewall.as_ref());
            assert!(text.starts_with("No valid answer from the Temps DNS resolver at 172.18.0.1:53 when queried from container app on bridge br-0a1b2c3d4e5f"), "{text}");
            assert!(text.contains("most likely cause"), "{text}");
            // A failed probe cannot tell a dropped packet from a timeout or a
            // bad reply, so no firewall is named as the certain cause.
            assert!(!text.contains("is dropping"), "{text}");
            assert!(!text.contains("which means"), "{text}");
            assert!(text.contains("from 172.18.0.0/16 to 172.18.0.1"), "{text}");
        }
    }
}
