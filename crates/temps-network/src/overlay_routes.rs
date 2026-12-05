// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Inject per-peer routes into a container's network namespace so that
//! traffic destined for *another* worker's overlay `/24` leaves through
//! the local overlay interface (eth1) instead of falling through the
//! container's default route on the primary network.
//!
//! Why this is needed
//! ------------------
//! Docker's IPAM gives each container a single `/24` subnet on the
//! overlay (`temps0`) — the worker's own `compute_cidr`. The container's
//! kernel learns:
//!   - `default via <eth0_gateway> dev eth0`     (primary network)
//!   - `<own /24> dev eth1 proto kernel`         (overlay, this worker)
//!   - `<own /24> dev eth0 proto kernel`         (other side, primary)
//!
//! When the container dials a peer at e.g. `172.20.5.2`, the kernel
//! has no route for `172.20.5.0/24`, falls through to default, sources
//! the connection from the primary IP, and packets either get dropped
//! at the worker's iptables FORWARD chain or take the wrong path
//! entirely.
//!
//! The fix is one route per peer (`<peer.compute_cidr> via <local
//! gateway> dev eth1`). The kernel then sources the connection from
//! the overlay IP and hands the packet to `br-temps0`, which the
//! VXLAN data plane carries to the right worker.
//!
//! We inject the routes *after* Docker has connected the container to
//! the overlay — the `eth1` interface and its IP only exist after
//! `docker network connect` has run.

use crate::config::Peer;
use crate::error::NetworkError;
use ipnet::Ipv4Net;
use std::process::Stdio;
use tracing::{debug, warn};

/// Add `peer.compute_cidr → <gateway> dev <iface>` routes to the
/// container's network namespace, idempotently. Already-present routes
/// are replaced in place. Every peer is attempted even after one fails,
/// because partial routing is strictly better than none; the result is
/// still an error when any route could not be written, or when the overlay
/// interface never appeared, so a caller never caches a partial install as
/// complete and the next pass retries it.
///
/// `pid` is the container's main process PID inside the agent host's
/// PID namespace (read from `docker inspect`). The agent runs with
/// CAP_NET_ADMIN, which is what `nsenter -n` + `ip route add` needs.
///
/// The function discovers the overlay-side interface by name (eth1 by
/// convention — Docker creates one veth per attached network in
/// attach order, and the overlay is always the second attach). If the
/// expected interface isn't there yet, we wait a short time and retry,
/// since `connect_network` returns before veth creation has fully
/// propagated.
pub async fn install_peer_routes_in_container(
    container_pid: i32,
    _iface_hint: &str,
    local_gateway: &str,
    peers: &[Peer],
) -> Result<(), NetworkError> {
    if peers.is_empty() {
        return Ok(());
    }

    // Discover the overlay interface inside the container's netns by
    // matching its IP against the local gateway's /24. We can't trust
    // a fixed name like "eth1" because Docker's interface ordering
    // depends on attach order, sort order in `NetworkSettings.Networks`,
    // and image conventions — none of those are stable. Matching by IP
    // is unambiguous: the only interface in the gateway's subnet IS
    // the overlay one.
    let mut iface_name: Option<String> = None;
    let mut tries = 0;
    while tries < 20 {
        if let Some(name) = find_iface_for_gateway(container_pid, local_gateway).await {
            iface_name = Some(name);
            break;
        }
        tries += 1;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let Some(iface) = iface_name else {
        return Err(NetworkError::ContainerOverlayInterfaceMissing {
            pid: container_pid,
            gateway: local_gateway.to_string(),
        });
    };

    let cidrs: Vec<Ipv4Net> = peers.iter().map(|peer| peer.compute_cidr).collect();
    for_each_prefix(
        "ip route replace",
        container_pid,
        local_gateway,
        &cidrs,
        |cidr| {
            let iface = iface.clone();
            async move {
                add_route(container_pid, &cidr, local_gateway, &iface).await?;
                debug!(
                    container_pid,
                    peer_cidr = %cidr,
                    via = %local_gateway,
                    %iface,
                    "Installed peer route in container netns"
                );
                Ok(())
            }
        },
    )
    .await
}

/// Remove the routes this module installed for prefixes that are no longer
/// peers (`<cidr> via <gateway>`), so a container does not keep sending a
/// departed node's subnet through the overlay. A route that is already gone
/// counts as removed. Every prefix is attempted; any other failure is an
/// error after the loop.
pub async fn withdraw_peer_routes_in_container(
    container_pid: i32,
    local_gateway: &str,
    prefixes: &[Ipv4Net],
) -> Result<(), NetworkError> {
    for_each_prefix(
        "ip route del",
        container_pid,
        local_gateway,
        prefixes,
        |cidr| async move { delete_route(container_pid, &cidr, local_gateway).await },
    )
    .await
}

/// Run `one` for every prefix, even after one fails, and report every
/// failure together: a container whose routes are only partly in place is
/// not reported as done.
async fn for_each_prefix<F, Fut>(
    op: &'static str,
    container_pid: i32,
    local_gateway: &str,
    prefixes: &[Ipv4Net],
    mut one: F,
) -> Result<(), NetworkError>
where
    F: FnMut(Ipv4Net) -> Fut,
    Fut: std::future::Future<Output = Result<(), NetworkError>>,
{
    let mut failures = Vec::new();
    for cidr in prefixes {
        if let Err(error) = one(*cidr).await {
            warn!(
                container_pid,
                peer_cidr = %cidr,
                op,
                %error,
                "overlay peer route operation failed inside the container netns; trying the rest"
            );
            failures.push(format!("{cidr}: {error}"));
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    Err(NetworkError::ContainerRoutesIncomplete {
        op,
        pid: container_pid,
        gateway: local_gateway.to_string(),
        failed: failures.len(),
        total: prefixes.len(),
        reasons: failures.join("; "),
    })
}

/// Find the interface inside the container's netns whose IPv4 address
/// shares a `/24` with `gateway`. Returns the interface name (e.g.
/// `eth0`, `eth1`) or `None` if nothing matches yet.
async fn find_iface_for_gateway(container_pid: i32, gateway: &str) -> Option<String> {
    let gw_v4: std::net::Ipv4Addr = gateway.parse().ok()?;
    let gw_octets = gw_v4.octets();

    let mut output = tokio::process::Command::new("nsenter");
    output
        .arg("-t")
        .arg(container_pid.to_string())
        .arg("-n")
        .arg("ip")
        .arg("-o")
        .arg("-4")
        .arg("addr")
        .arg("show")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let output = run_bounded(
        output,
        "nsenter ip addr show",
        format!("pid={container_pid}"),
    )
    .await
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Each line looks like:
    //   3: eth0    inet 172.20.0.2/24 brd 172.20.0.255 scope global eth0\       valid_lft forever preferred_lft forever
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        // index, ifname, family, addr/prefix
        let _idx = parts.next();
        let ifname = match parts.next() {
            Some(n) => n.trim_end_matches(':'),
            None => continue,
        };
        if ifname == "lo" {
            continue;
        }
        let _family = parts.next();
        let addr = match parts.next() {
            Some(a) => a,
            None => continue,
        };
        let ip_str = addr.split('/').next().unwrap_or("");
        let Ok(ip): Result<std::net::Ipv4Addr, _> = ip_str.parse() else {
            continue;
        };
        let octets = ip.octets();
        if octets[0] == gw_octets[0] && octets[1] == gw_octets[1] && octets[2] == gw_octets[2] {
            return Some(ifname.to_string());
        }
    }
    None
}

/// The longest a command in a container's netns may take. `ip` answers in
/// milliseconds; a stuck one must not hold up every later route pass.
const NETNS_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run `command` to completion within [`NETNS_COMMAND_TIMEOUT`]. The child
/// is killed when the wait ends early, on the timeout or because the route
/// work that ran it was dropped (a new peer set, a retired overlay), so an
/// abandoned `ip route` cannot land after the work that replaced it.
async fn run_bounded(
    command: tokio::process::Command,
    op: &'static str,
    path: String,
) -> Result<std::process::Output, NetworkError> {
    run_bounded_for(command, op, path, NETNS_COMMAND_TIMEOUT).await
}

async fn run_bounded_for(
    mut command: tokio::process::Command,
    op: &'static str,
    path: String,
    limit: std::time::Duration,
) -> Result<std::process::Output, NetworkError> {
    command.kill_on_drop(true);
    match tokio::time::timeout(limit, command.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(NetworkError::Io {
            op,
            path,
            reason: e.to_string(),
        }),
        Err(_) => Err(NetworkError::Io {
            op,
            path,
            reason: format!(
                "timed out after {} s; the command was killed",
                limit.as_secs_f32()
            ),
        }),
    }
}

/// Add `<cidr> via <gateway> dev <iface>` if not already present.
/// Idempotent: an existing route returns successfully (we treat
/// "RTNETLINK answers: File exists" as a no-op).
async fn add_route(
    container_pid: i32,
    cidr: &Ipv4Net,
    gateway: &str,
    iface: &str,
) -> Result<(), NetworkError> {
    let mut command = tokio::process::Command::new("nsenter");
    command
        .arg("-t")
        .arg(container_pid.to_string())
        .arg("-n")
        .arg("ip")
        .arg("route")
        .arg("replace")
        .arg(cidr.to_string())
        .arg("via")
        .arg(gateway)
        .arg("dev")
        .arg(iface);
    let output = run_bounded(
        command,
        "nsenter ip route replace",
        format!("pid={} cidr={}", container_pid, cidr),
    )
    .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        return Err(NetworkError::Io {
            op: "ip route replace",
            path: format!("pid={} cidr={} dev={}", container_pid, cidr, iface),
            reason: stderr.trim().to_string(),
        });
    }
    Ok(())
}

/// Delete `<cidr> via <gateway>`; a route that is not there counts as
/// deleted (`RTNETLINK answers: No such process`).
async fn delete_route(
    container_pid: i32,
    cidr: &Ipv4Net,
    gateway: &str,
) -> Result<(), NetworkError> {
    let mut command = tokio::process::Command::new("nsenter");
    command
        .arg("-t")
        .arg(container_pid.to_string())
        .arg("-n")
        .arg("ip")
        .arg("route")
        .arg("del")
        .arg(cidr.to_string())
        .arg("via")
        .arg(gateway);
    let output = run_bounded(
        command,
        "nsenter ip route del",
        format!("pid={} cidr={}", container_pid, cidr),
    )
    .await?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if route_already_gone(&stderr) {
        return Ok(());
    }
    Err(NetworkError::Route {
        op: "ip route del",
        cidr: *cidr,
        via: gateway.to_string(),
        reason: format!("pid={container_pid}: {}", stderr.trim()),
    })
}

/// Whether `ip route del` failed only because the route was not there.
fn route_already_gone(stderr: &str) -> bool {
    stderr.contains("No such process")
}

/// What a sweep or a single-container reconcile installs routes for: the
/// overlay's Docker network, this node's bridge address on it (the
/// containers' gateway) and the peers whose subnets go through it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteSweep {
    /// The overlay's Docker network.
    pub overlay_network: String,
    /// This node's overlay bridge address, the containers' gateway.
    pub bridge_gateway: String,
    /// The peers whose subnets are routed through the gateway.
    pub peers: Vec<Peer>,
}

/// Why installing one container's overlay routes failed.
#[derive(Debug, thiserror::Error)]
pub enum OverlayRouteError {
    /// Docker could not inspect the container (gone, or the daemon failed).
    #[error("inspecting container {container_id} to install its overlay routes failed: {reason}")]
    Inspect {
        container_id: String,
        reason: String,
    },
    /// Docker could not list the containers on the overlay network.
    #[error("listing the containers on overlay network {network} failed: {reason}")]
    List { network: String, reason: String },
    /// The routes could not be written into the container's netns.
    #[error(
        "installing overlay peer routes in container {container_id} (pid {pid}, gateway \
         {gateway}) failed: {source}"
    )]
    Install {
        container_id: String,
        pid: i32,
        gateway: String,
        #[source]
        source: Box<NetworkError>,
    },
    /// A full pass could not reach every container on the overlay to
    /// remove departed peers' routes; it is retried.
    #[error(
        "removing the routes of departed peers {subnets} failed in {failed} container(s) on \
         overlay network {network}"
    )]
    Withdrawal {
        network: String,
        failed: usize,
        subnets: String,
    },
    /// Routes for prefixes that are no longer peers could not be removed
    /// from the container's netns.
    #[error(
        "removing departed peers' overlay routes from container {container_id} (pid {pid}, \
         gateway {gateway}) failed: {source}"
    )]
    Withdraw {
        container_id: String,
        pid: i32,
        gateway: String,
        #[source]
        source: Box<NetworkError>,
    },
}

/// What [`install_container_routes`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerRoutes {
    /// The container runs on the overlay: its peer routes are in place,
    /// and the withdrawn prefixes' routes are gone.
    Installed,
    /// The container is not running (any more): it has no netns to enter.
    NotRunning,
    /// The container is not attached to the overlay, or has no gateway on it.
    NotOnOverlay,
    /// No peers are known yet: there is nothing to route.
    NoPeers,
}

/// Install the peer routes in one container, the unit of work of both the
/// sweep and the event-driven reconcile (a container that just started has
/// a new netns without them). Idempotent: routes are `ip route replace`d.
///
/// `withdrawn` are prefixes that were peers and no longer are: their routes
/// are removed first (pass `&[]` when no peer left). Both steps are
/// attempted; either one failing is an error, so the container is not
/// reported as done.
pub async fn install_container_routes(
    docker: &bollard::Docker,
    container_id: &str,
    target: &RouteSweep,
    withdrawn: &[Ipv4Net],
) -> Result<ContainerRoutes, OverlayRouteError> {
    use bollard::query_parameters::InspectContainerOptions;

    if target.peers.is_empty() && withdrawn.is_empty() {
        return Ok(ContainerRoutes::NoPeers);
    }
    let inspect = docker
        .inspect_container(container_id, None::<InspectContainerOptions>)
        .await
        .map_err(|e| OverlayRouteError::Inspect {
            container_id: container_id.to_string(),
            reason: e.to_string(),
        })?;
    let Some(pid) = inspect
        .state
        .as_ref()
        .and_then(|s| s.pid)
        .filter(|p| *p > 0)
        .and_then(|p| i32::try_from(p).ok())
    else {
        return Ok(ContainerRoutes::NotRunning);
    };
    // Only for containers that have an overlay gateway recorded: a
    // stopped or half-attached container may have a network entry
    // without one.
    let has_overlay_gw = inspect
        .network_settings
        .as_ref()
        .and_then(|ns| ns.networks.as_ref())
        .and_then(|nets| nets.get(&target.overlay_network))
        .and_then(|n| n.gateway.as_deref())
        .is_some_and(|g| !g.is_empty());
    if !has_overlay_gw {
        return Ok(ContainerRoutes::NotOnOverlay);
    }
    let withdrawal = if withdrawn.is_empty() {
        Ok(())
    } else {
        withdraw_peer_routes_in_container(pid, &target.bridge_gateway, withdrawn).await
    };
    install_peer_routes_in_container(
        pid,
        "eth1", // hint only; actual iface is discovered by IP match
        &target.bridge_gateway,
        &target.peers,
    )
    .await
    .map_err(|source| OverlayRouteError::Install {
        container_id: container_id.to_string(),
        pid,
        gateway: target.bridge_gateway.clone(),
        source: Box::new(source),
    })?;
    withdrawal.map_err(|source| OverlayRouteError::Withdraw {
        container_id: container_id.to_string(),
        pid,
        gateway: target.bridge_gateway.clone(),
        source: Box::new(source),
    })?;
    Ok(ContainerRoutes::Installed)
}

/// What a sweep could not finish.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Containers on the overlay whose routes could not be installed or
    /// withdrawn; the next pass retries them.
    pub failed: usize,
}

/// Walk every container currently attached to `overlay_network` and
/// re-install the per-peer routes inside their netns. Run on every overlay
/// reconcile tick, by worker agents and by the control plane alike, to
/// cover containers attached since the last tick, routes lost across
/// container restarts, and peers that joined since. A container that
/// starts between ticks gets its routes at once from
/// [`crate::overlay_route_events`]; this pass is the fallback.
///
/// These routes are what gives a container attached to another network
/// first (whose default route is not the overlay) a return path to remote
/// overlay subnets. Cross-node traffic is therefore never SNATed, and a
/// remote workload reaches a local one under its own address, which is
/// its identity to network policy.
///
/// `routed` holds the containers already given their routes: they are
/// skipped, newly routed ones are added, and gone ones dropped. Pass an
/// empty set for a full pass (needed after the peers change, and
/// periodically, since a restarted container keeps its id but loses its
/// routes); keep it between calls for a cheap pass that only enters new
/// containers.
///
/// `withdrawn` are prefixes that stopped being peers: their routes are
/// removed from every container the pass enters (a full pass, so pass an
/// empty `routed` with them).
///
/// Best-effort: any container that fails individually is logged, skipped
/// and counted in the [`SweepReport`], and retried on the next pass. The
/// sweep itself only errors when we can't even talk to the local Docker
/// daemon.
pub async fn sweep_container_routes(
    docker: &bollard::Docker,
    overlay_network: &str,
    bridge_gateway: &str,
    peers: &[Peer],
    withdrawn: &[Ipv4Net],
    routed: &mut std::collections::HashSet<String>,
) -> Result<SweepReport, OverlayRouteError> {
    use bollard::query_parameters::ListContainersOptions;

    if peers.is_empty() && withdrawn.is_empty() {
        return Ok(SweepReport::default());
    }

    // network=temps0 filter narrows the list to running containers that
    // are actually on the overlay.
    let mut filters = std::collections::HashMap::new();
    filters.insert("network".to_string(), vec![overlay_network.to_string()]);
    let opts = ListContainersOptions {
        all: false,
        filters: Some(filters),
        ..Default::default()
    };

    let containers =
        docker
            .list_containers(Some(opts))
            .await
            .map_err(|e| OverlayRouteError::List {
                network: overlay_network.to_string(),
                reason: e.to_string(),
            })?;

    let listed: std::collections::HashSet<String> =
        containers.iter().filter_map(|c| c.id.clone()).collect();
    routed.retain(|id| listed.contains(id));
    let target = RouteSweep {
        overlay_network: overlay_network.to_string(),
        bridge_gateway: bridge_gateway.to_string(),
        peers: peers.to_vec(),
    };
    let mut report = SweepReport::default();
    for c in containers {
        let Some(id) = c.id.as_deref() else {
            continue;
        };
        if routed.contains(id) {
            continue;
        }
        match install_container_routes(docker, id, &target, withdrawn).await {
            Ok(ContainerRoutes::Installed) => {
                routed.insert(id.to_string());
            }
            Ok(_) => {}
            Err(e) => {
                report.failed += 1;
                debug!(
                    container = %id,
                    error = %e,
                    "Failed to (re)install overlay peer routes; will retry next tick"
                );
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn cidrs(texts: &[&str]) -> Vec<Ipv4Net> {
        texts
            .iter()
            .map(|text| text.parse().expect("cidr"))
            .collect()
    }

    /// One peer's route fails: the others are still attempted, and the
    /// container is reported as incomplete, never as done.
    #[tokio::test]
    async fn a_failed_peer_route_is_reported_after_trying_every_peer() {
        let attempted = Mutex::new(Vec::new());
        let prefixes = cidrs(&["10.0.2.0/24", "10.0.3.0/24", "10.0.4.0/24"]);
        let failing = prefixes[1];
        let result = for_each_prefix("ip route replace", 4242, "10.0.1.1", &prefixes, |cidr| {
            attempted.lock().expect("lock").push(cidr);
            async move {
                if cidr == failing {
                    return Err(NetworkError::Io {
                        op: "ip route replace",
                        path: format!("pid=4242 cidr={cidr}"),
                        reason: "Nexthop has invalid gateway".into(),
                    });
                }
                Ok(())
            }
        })
        .await;
        assert_eq!(*attempted.lock().expect("lock"), prefixes);
        match result {
            Err(NetworkError::ContainerRoutesIncomplete {
                op,
                pid,
                failed,
                total,
                reasons,
                ..
            }) => {
                assert_eq!((op, pid, failed, total), ("ip route replace", 4242, 1, 3));
                assert!(reasons.contains("10.0.3.0/24"), "{reasons}");
            }
            other => panic!("expected an incomplete install, got {other:?}"),
        }
        let all_ok = for_each_prefix("ip route replace", 4242, "10.0.1.1", &prefixes, |_| async {
            Ok(())
        })
        .await;
        assert!(all_ok.is_ok());
    }

    /// A container whose overlay interface never shows up (here: a process
    /// that does not exist) is an error, not a silent success that a sweep
    /// would cache as routed.
    #[tokio::test]
    async fn a_missing_overlay_interface_is_an_error() {
        let peers = [Peer {
            node_id: uuid::Uuid::nil(),
            compute_cidr: "10.0.2.0/24".parse().expect("cidr"),
            underlay_address: "192.0.2.2".parse().expect("ip"),
        }];
        // Above any pid_max, so no process has it.
        let result = install_peer_routes_in_container(i32::MAX, "eth1", "10.0.1.1", &peers).await;
        match result {
            Err(NetworkError::ContainerOverlayInterfaceMissing { pid, gateway }) => {
                assert_eq!((pid, gateway.as_str()), (i32::MAX, "10.0.1.1"));
            }
            other => panic!("expected a missing interface, got {other:?}"),
        }
    }

    /// A command that hangs is killed at the limit and reported with what
    /// it was doing, instead of holding up every later route pass.
    #[tokio::test]
    async fn a_stuck_netns_command_times_out() {
        let mut command = tokio::process::Command::new("sleep");
        command.arg("30");
        let started = std::time::Instant::now();
        let result = run_bounded_for(
            command,
            "ip route del",
            "pid=4242 cidr=10.0.3.0/24".into(),
            std::time::Duration::from_millis(200),
        )
        .await;
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        match result {
            Err(NetworkError::Io { op, path, reason }) => {
                assert_eq!(op, "ip route del");
                assert!(path.contains("10.0.3.0/24"), "{path}");
                assert!(reason.contains("timed out"), "{reason}");
            }
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    #[test]
    fn only_a_missing_route_counts_as_already_withdrawn() {
        assert!(route_already_gone("RTNETLINK answers: No such process\n"));
        assert!(!route_already_gone(
            "RTNETLINK answers: Operation not permitted\n"
        ));
        assert!(!route_already_gone(
            "nsenter: cannot open /proc/1/ns/net: Permission denied"
        ));
    }
}
