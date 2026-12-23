// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keeps the route table's direct-dial slots ([`temps_routes::direct_dial`])
//! current from Docker.
//!
//! For every container port the route table routes to on this host, the
//! watcher looks up the container's IPv4 addresses on its Docker networks and
//! connects to each in turn; the first that accepts becomes the slot's address.
//! Only an address the watcher connected to is used, so where the proxy
//! cannot reach container networks (Docker Desktop, a firewalled bridge) the
//! slots stay empty and requests keep using the published port.
//!
//! Docker events clear a container's slots the moment it stops, pauses or
//! leaves a network, before Docker can hand its address to another container.
//! While the events stream is down every slot is cleared, since a stop could
//! go unseen. A full pass runs every [`RESYNC_INTERVAL`], at once when the
//! route table asks for a new slot or a container starts, and every
//! [`NEW_SLOT_RETRY_INTERVAL`] while a new slot's container is running but not
//! yet listening.
//!
//! Cost: one `GET /containers/json` per pass and one local TCP connect per
//! unverified slot; nothing on the request path.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bollard::models::{ContainerSummary, EventMessage, EventMessageTypeEnum};
use bollard::query_parameters::{EventsOptions, ListContainersOptions};
use bollard::Docker;
use futures_util::StreamExt;
use temps_routes::direct_dial::{short_container_id, DirectDialRegistry, WantedDirectDial};
use tracing::{debug, info, warn};

/// How often every slot is checked against Docker when nothing changes.
const RESYNC_INTERVAL: Duration = Duration::from_secs(30);
/// How often a new slot whose container runs but does not accept yet is retried.
const NEW_SLOT_RETRY_INTERVAL: Duration = Duration::from_secs(2);
/// How long a new slot is retried at [`NEW_SLOT_RETRY_INTERVAL`].
const NEW_SLOT_WINDOW: Duration = Duration::from_secs(120);
/// A connect to a container on this host answers in microseconds; one that
/// takes longer is not a route the proxy should take.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const EVENTS_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);
/// Probes in flight at once, however many slots a pass checks (after a
/// restart, or once the events stream is back, that is every slot).
const PROBE_CONCURRENCY: usize = 8;

/// Container actions after which its address may no longer be its own.
const STOP_ACTIONS: [&str; 6] = ["die", "kill", "stop", "pause", "oom", "destroy"];
/// Container actions after which it may accept again.
const START_ACTIONS: [&str; 2] = ["start", "unpause"];
/// Network actions; the container is in the event's `container` attribute.
const NETWORK_ACTIONS: [&str; 2] = ["connect", "disconnect"];

/// What a Docker event means for the slots.
#[derive(Debug, PartialEq, Eq)]
enum EventEffect {
    /// Clear the container's slots, then check every slot again.
    Clear(String),
    /// Check every slot again.
    Resync,
    Ignore,
}

fn event_effect(event: &EventMessage) -> EventEffect {
    let Some(action) = event.action.as_deref() else {
        return EventEffect::Ignore;
    };
    let actor = event.actor.as_ref();
    match event.typ {
        Some(EventMessageTypeEnum::CONTAINER) => {
            let Some(id) = actor.and_then(|a| a.id.as_deref()) else {
                return EventEffect::Ignore;
            };
            if STOP_ACTIONS.contains(&action) {
                EventEffect::Clear(id.to_string())
            } else if START_ACTIONS.contains(&action) {
                EventEffect::Resync
            } else {
                EventEffect::Ignore
            }
        }
        Some(EventMessageTypeEnum::NETWORK) => {
            let Some(container) = actor
                .and_then(|a| a.attributes.as_ref())
                .and_then(|attributes| attributes.get("container"))
            else {
                return EventEffect::Ignore;
            };
            match action {
                "disconnect" => EventEffect::Clear(container.clone()),
                "connect" => EventEffect::Resync,
                _ => EventEffect::Ignore,
            }
        }
        _ => EventEffect::Ignore,
    }
}

/// A running container's IPv4 addresses, ordered by network name so the
/// choice among several networks is stable from pass to pass.
fn container_ipv4s(summary: &ContainerSummary) -> Vec<Ipv4Addr> {
    let Some(networks) = summary
        .network_settings
        .as_ref()
        .and_then(|settings| settings.networks.as_ref())
    else {
        return Vec::new();
    };
    let mut named: Vec<(&String, Ipv4Addr)> = networks
        .iter()
        .filter_map(|(name, endpoint)| {
            let ip = endpoint.ip_address.as_deref()?.parse::<Ipv4Addr>().ok()?;
            (!ip.is_unspecified()).then_some((name, ip))
        })
        .collect();
    named.sort();
    let mut ips: Vec<Ipv4Addr> = named.into_iter().map(|(_, ip)| ip).collect();
    ips.dedup();
    ips
}

async fn accepts(address: SocketAddrV4) -> bool {
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect(address)).await,
        Ok(Ok(_))
    )
}

/// Brings every slot in line with the running containers, and returns when
/// the next pass is due. `probe` connects to a candidate address.
async fn verify<F, Fut>(
    wanted: Vec<WantedDirectDial>,
    running: &HashMap<String, Vec<Ipv4Addr>>,
    probe: F,
) -> Duration
where
    F: Fn(SocketAddrV4) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    // Each slot is judged against the version `wanted` captured before the
    // containers were listed: a stop or disconnect Docker reports meanwhile
    // clears the slot and moves it to a new version, so nothing found from
    // the older listing is published over it.
    let mut pending = Vec::new();
    for mut want in wanted {
        let Some(ips) = running.get(&want.container_id) else {
            want.slot.clear();
            continue;
        };
        match want.version.address() {
            Some(current) if ips.contains(current.ip()) => {}
            Some(_) => {
                // The container left the network that address is on.
                if let Some(version) = want.slot.clear_if_unchanged(want.version) {
                    want.version = version;
                    pending.push((want, ips.clone()));
                }
            }
            None => pending.push((want, ips.clone())),
        }
    }

    let targets: Vec<(u16, Vec<Ipv4Addr>)> = pending
        .iter_mut()
        .map(|(want, ips)| (want.container_port, std::mem::take(ips)))
        .collect();
    let results: Vec<Option<SocketAddrV4>> = futures::stream::iter(targets)
        .map(|(port, ips)| {
            let probe = &probe;
            async move {
                for ip in ips {
                    let address = SocketAddrV4::new(ip, port);
                    if probe(address).await {
                        return Some(address);
                    }
                }
                None
            }
        })
        .buffered(PROBE_CONCURRENCY)
        .collect()
        .await;

    let mut retry_soon = false;
    for ((want, _), found) in pending.iter().zip(results) {
        match found {
            Some(address) if want.slot.set_if_unchanged(want.version, address) => {
                debug!(
                    container_id = %want.container_id,
                    container_port = want.container_port,
                    %address,
                    "Dialing container directly on its Docker network"
                );
            }
            // Docker reported a change while it was probed; the event that
            // cleared the slot asked for another pass.
            Some(_) => {}
            None => retry_soon |= want.slot.age() < NEW_SLOT_WINDOW,
        }
    }
    if retry_soon {
        NEW_SLOT_RETRY_INTERVAL
    } else {
        RESYNC_INTERVAL
    }
}

/// How far back the events subscription replays, so events from the moment it
/// was requested are not missed while the request is still being sent. Docker
/// timestamps events in whole seconds or finer; replaying a little more than
/// needed only costs an extra pass.
const EVENTS_REPLAY_MARGIN: Duration = Duration::from_secs(2);

/// The events this watcher follows, starting a little before `now`. The
/// daemon is local (direct dial is only enabled for a local socket), so its
/// clock is this host's.
fn events_options(now: std::time::SystemTime) -> EventsOptions {
    let since = now
        .checked_sub(EVENTS_REPLAY_MARGIN)
        .and_then(|since| since.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_secs().to_string());
    let filters = HashMap::from([
        (
            "type".to_string(),
            vec!["container".to_string(), "network".to_string()],
        ),
        (
            "event".to_string(),
            STOP_ACTIONS
                .iter()
                .chain(START_ACTIONS.iter())
                .chain(NETWORK_ACTIONS.iter())
                .map(|action| action.to_string())
                .collect(),
        ),
    ]);
    EventsOptions {
        since,
        filters: Some(filters),
        ..Default::default()
    }
}

/// A host as Docker's `info` and this process each describe it.
#[derive(Debug)]
struct HostIdentity {
    name: Option<String>,
    kernel: Option<String>,
}

impl HostIdentity {
    /// The same hostname and kernel release: the daemon shares this kernel.
    /// A VM or another machine has its own hostname, and anything unknown
    /// counts as different.
    fn is_same_host(&self, other: &HostIdentity) -> bool {
        let same = |a: &Option<String>, b: &Option<String>| match (a, b) {
            (Some(a), Some(b)) => !a.is_empty() && a == b,
            _ => false,
        };
        same(&self.name, &other.name) && same(&self.kernel, &other.kernel)
    }
}

/// Fills the route table's direct-dial slots from this host's Docker daemon.
pub struct DirectDialWatcher {
    docker: Arc<Docker>,
    registry: Arc<DirectDialRegistry>,
}

impl DirectDialWatcher {
    pub fn new(docker: Arc<Docker>, registry: Arc<DirectDialRegistry>) -> Self {
        Self { docker, registry }
    }

    /// Run the watcher until the runtime shuts down.
    pub fn start(self, runtime: &tokio::runtime::Handle) -> tokio::task::JoinHandle<()> {
        info!("Dialing local containers on their Docker network when this host can reach it");
        runtime.spawn(self.run())
    }

    async fn run(self) {
        if !self.daemon_runs_here().await {
            return;
        }
        loop {
            self.watch().await;
            // Docker may have stopped a container and reused its address while
            // nobody was listening: go through published ports until the
            // stream is back and every slot is verified again.
            self.registry.clear_all();
            tokio::time::sleep(EVENTS_RECONNECT_BACKOFF).await;
        }
    }

    /// Whether the daemon runs its containers in this host's kernel, so their
    /// network addresses are this host's. A local socket is not enough:
    /// Docker Desktop and Colima expose one but run containers in a VM, whose
    /// addresses can overlap a host or VPN address with a listener on the
    /// same port. Waits while the daemon cannot be asked; `false` leaves
    /// every request on the published ports for the life of the process.
    async fn daemon_runs_here(&self) -> bool {
        let info = loop {
            match self.docker.info().await {
                Ok(info) => break info,
                Err(e) => {
                    debug!(error = %e, "Docker did not answer; asking again before dialing containers directly");
                    tokio::time::sleep(EVENTS_RECONNECT_BACKOFF).await;
                }
            }
        };
        let daemon = HostIdentity {
            name: info.name,
            kernel: info.kernel_version,
        };
        let local = HostIdentity {
            name: sysinfo::System::host_name().ok(),
            kernel: sysinfo::System::kernel_version().ok(),
        };
        let runs_here = cfg!(target_os = "linux") && daemon.is_same_host(&local);
        if !runs_here {
            info!(
                daemon_host = daemon.name.as_deref().unwrap_or("unknown"),
                daemon_kernel = daemon.kernel.as_deref().unwrap_or("unknown"),
                "Reaching containers through their published ports: Docker runs them outside this host's kernel (in a VM or on another machine)"
            );
        }
        runs_here
    }

    /// Follow Docker's events, verifying slots as they change, until the
    /// events stream fails.
    async fn watch(&self) {
        // The subscription is only sent when the stream is first polled, which
        // can be after the first pass lists containers. Asking Docker to replay
        // events from just before now covers that gap: a container that stops
        // while the first listing runs is still seen. Events keep being applied
        // while a pass lists containers and probes: a stop clears its slots at
        // once, and the slot's new version keeps the pass from publishing over
        // it.
        let mut events = self
            .docker
            .events(Some(events_options(std::time::SystemTime::now())));
        let mut next_pass = tokio::time::Instant::now();
        let mut pass: Option<Pin<Box<dyn Future<Output = Duration> + Send + '_>>> = None;
        let mut pass_again = false;
        loop {
            tokio::select! {
                event = events.next() => match event {
                    Some(Ok(event)) => match event_effect(&event) {
                        EventEffect::Clear(container_id) => {
                            self.registry.clear_container(&container_id);
                            pass_again = true;
                        }
                        EventEffect::Resync => pass_again = true,
                        EventEffect::Ignore => {}
                    },
                    Some(Err(e)) => {
                        warn!(error = %e, "Docker events stream failed; dialing containers through published ports until it is back");
                        return;
                    }
                    None => {
                        warn!("Docker events stream ended; dialing containers through published ports until it is back");
                        return;
                    }
                },
                _ = self.registry.slot_added() => pass_again = true,
                _ = tokio::time::sleep_until(next_pass), if pass.is_none() => {
                    pass = Some(Box::pin(self.pass()));
                }
                next = async {
                    match pass.as_mut() {
                        Some(running) => running.await,
                        None => std::future::pending().await,
                    }
                }, if pass.is_some() => {
                    pass = None;
                    next_pass = tokio::time::Instant::now() + next;
                }
            }
            if pass_again && pass.is_none() {
                pass_again = false;
                next_pass = tokio::time::Instant::now();
            }
        }
    }

    /// One pass over every slot. A failed listing clears them all: without it
    /// the watcher cannot tell which addresses are still valid.
    async fn pass(&self) -> Duration {
        let wanted = self.registry.wanted();
        if wanted.is_empty() {
            return RESYNC_INTERVAL;
        }
        let filters = HashMap::from([("status".to_string(), vec!["running".to_string()])]);
        let summaries = match self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: false,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
        {
            Ok(summaries) => summaries,
            Err(e) => {
                warn!(error = %e, "Listing running containers failed; dialing containers through published ports until the next check");
                self.registry.clear_all();
                return EVENTS_RECONNECT_BACKOFF;
            }
        };
        let running: HashMap<String, Vec<Ipv4Addr>> = summaries
            .iter()
            .filter_map(|summary| {
                let id = summary.id.as_deref()?;
                Some((short_container_id(id).to_string(), container_ipv4s(summary)))
            })
            .collect();
        let next = verify(wanted, &running, accepts).await;
        self.registry
            .prune(&running.keys().cloned().collect::<HashSet<String>>());
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::{ContainerSummaryNetworkSettings, EndpointSettings, EventActor};

    fn event(
        typ: EventMessageTypeEnum,
        action: &str,
        id: &str,
        container: Option<&str>,
    ) -> EventMessage {
        EventMessage {
            typ: Some(typ),
            action: Some(action.to_string()),
            actor: Some(EventActor {
                id: Some(id.to_string()),
                attributes: container
                    .map(|c| HashMap::from([("container".to_string(), c.to_string())])),
            }),
            ..Default::default()
        }
    }

    fn host(name: Option<&str>, kernel: Option<&str>) -> HostIdentity {
        HostIdentity {
            name: name.map(str::to_string),
            kernel: kernel.map(str::to_string),
        }
    }

    #[test]
    fn only_a_daemon_in_this_hosts_kernel_counts_as_local() {
        let local = host(Some("node-1"), Some("6.8.0-48-generic"));
        assert!(host(Some("node-1"), Some("6.8.0-48-generic")).is_same_host(&local));
        // A VM behind a local socket: its own hostname and kernel.
        assert!(!host(Some("docker-desktop"), Some("6.10.14-linuxkit")).is_same_host(&local));
        assert!(!host(Some("colima"), Some("6.8.0-48-generic")).is_same_host(&local));
        assert!(!host(Some("node-1"), Some("6.1.0-13-amd64")).is_same_host(&local));
        // Unknown is not the same.
        assert!(!host(None, Some("6.8.0-48-generic")).is_same_host(&local));
        assert!(!host(Some("node-1"), None).is_same_host(&local));
        assert!(!host(Some(""), Some("")).is_same_host(&host(Some(""), Some(""))));
    }

    #[test]
    fn the_events_subscription_replays_from_before_it_was_requested() {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let options = events_options(now);
        // A container stopping while the first listing runs, before Docker
        // accepted the subscription, is replayed rather than missed.
        assert_eq!(options.since.as_deref(), Some("1699999998"));
        assert_eq!(options.until, None);
        let filters = options.filters.expect("events are filtered");
        assert!(filters["event"].iter().any(|e| e == STOP_ACTIONS[0]));
    }

    #[test]
    fn a_stopped_container_is_cleared_and_a_started_one_rechecked() {
        for action in STOP_ACTIONS {
            assert_eq!(
                event_effect(&event(EventMessageTypeEnum::CONTAINER, action, "abc", None)),
                EventEffect::Clear("abc".to_string()),
                "{action}"
            );
        }
        for action in START_ACTIONS {
            assert_eq!(
                event_effect(&event(EventMessageTypeEnum::CONTAINER, action, "abc", None)),
                EventEffect::Resync
            );
        }
        assert_eq!(
            event_effect(&event(
                EventMessageTypeEnum::CONTAINER,
                "exec_start: ls",
                "abc",
                None
            )),
            EventEffect::Ignore
        );
    }

    #[test]
    fn network_events_name_the_container_in_their_attributes() {
        assert_eq!(
            event_effect(&event(
                EventMessageTypeEnum::NETWORK,
                "disconnect",
                "net1",
                Some("abc")
            )),
            EventEffect::Clear("abc".to_string())
        );
        assert_eq!(
            event_effect(&event(
                EventMessageTypeEnum::NETWORK,
                "connect",
                "net1",
                Some("abc")
            )),
            EventEffect::Resync
        );
        assert_eq!(
            event_effect(&event(
                EventMessageTypeEnum::NETWORK,
                "disconnect",
                "net1",
                None
            )),
            EventEffect::Ignore
        );
        assert_eq!(
            event_effect(&event(EventMessageTypeEnum::IMAGE, "delete", "img", None)),
            EventEffect::Ignore
        );
    }

    fn summary(networks: &[(&str, &str)]) -> ContainerSummary {
        ContainerSummary {
            network_settings: Some(ContainerSummaryNetworkSettings {
                networks: Some(
                    networks
                        .iter()
                        .map(|(name, ip)| {
                            (
                                name.to_string(),
                                EndpointSettings {
                                    ip_address: Some(ip.to_string()),
                                    ..Default::default()
                                },
                            )
                        })
                        .collect(),
                ),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn ipv4s_are_ordered_by_network_and_skip_empty_or_ipv6() {
        let s = summary(&[
            ("zeta", "172.20.0.4"),
            ("alpha", "172.19.0.2"),
            ("host", ""),
            ("v6", "fd00::2"),
            ("none", "0.0.0.0"),
        ]);
        assert_eq!(
            container_ipv4s(&s),
            vec![Ipv4Addr::new(172, 19, 0, 2), Ipv4Addr::new(172, 20, 0, 4)]
        );
        assert!(container_ipv4s(&ContainerSummary::default()).is_empty());
    }

    #[tokio::test]
    async fn verify_sets_the_first_address_that_accepts() {
        let registry = DirectDialRegistry::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let slot = registry.slot("aaaaaaaaaaaa", port);
        // 127.0.0.2 is not listening on the port; 127.0.0.1 is.
        let running = HashMap::from([(
            "aaaaaaaaaaaa".to_string(),
            vec![Ipv4Addr::new(127, 0, 0, 2), Ipv4Addr::LOCALHOST],
        )]);
        let next = verify(registry.wanted(), &running, |a| async move {
            a.ip() == &Ipv4Addr::LOCALHOST && accepts(a).await
        })
        .await;
        assert_eq!(
            slot.get(),
            Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
        );
        assert_eq!(next, RESYNC_INTERVAL);
    }

    /// Docker reports the container stopped (or left the network) after the
    /// pass listed it: what the pass found must not be published over that.
    #[tokio::test]
    async fn a_probe_result_is_dropped_when_the_container_stopped_meanwhile() {
        let registry = DirectDialRegistry::new();
        let slot = registry.slot("aaaaaaaaaaaa", 3000);
        let wanted = registry.wanted();
        registry.clear_container("aaaaaaaaaaaa");
        let running = HashMap::from([(
            "aaaaaaaaaaaa".to_string(),
            vec![Ipv4Addr::new(172, 17, 0, 2)],
        )]);
        verify(wanted, &running, |_| async { true }).await;
        assert_eq!(slot.get(), None);

        // The next pass, started after the event, publishes.
        verify(registry.wanted(), &running, |_| async { true }).await;
        assert_eq!(slot.get(), Some("172.17.0.2:3000".parse().expect("addr")));
    }

    #[tokio::test]
    async fn no_more_than_the_limit_of_probes_run_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let registry = DirectDialRegistry::new();
        let mut running = HashMap::new();
        for i in 0..40u8 {
            let id = format!("{i:012}");
            let _ = registry.slot(&id, 3000);
            running.insert(id, vec![Ipv4Addr::new(172, 17, 0, i)]);
        }
        let in_flight = AtomicUsize::new(0);
        let most = AtomicUsize::new(0);
        verify(registry.wanted(), &running, |_| async {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            in_flight.fetch_sub(1, Ordering::SeqCst);
            false
        })
        .await;
        assert_eq!(most.load(Ordering::SeqCst), PROBE_CONCURRENCY);
    }

    #[tokio::test]
    async fn a_new_slot_nothing_accepts_is_retried_soon_and_stays_empty() {
        let registry = DirectDialRegistry::new();
        let slot = registry.slot("aaaaaaaaaaaa", 3000);
        let running = HashMap::from([(
            "aaaaaaaaaaaa".to_string(),
            vec![Ipv4Addr::new(172, 17, 0, 2)],
        )]);
        let next = verify(registry.wanted(), &running, |_| async { false }).await;
        assert_eq!(slot.get(), None);
        assert_eq!(next, NEW_SLOT_RETRY_INTERVAL);
    }

    #[tokio::test]
    async fn a_slot_whose_container_stopped_or_moved_is_cleared() {
        let registry = DirectDialRegistry::new();
        let stopped = registry.slot("aaaaaaaaaaaa", 3000);
        let moved = registry.slot("bbbbbbbbbbbb", 3000);
        let kept = registry.slot("cccccccccccc", 3000);
        stopped.set("172.17.0.2:3000".parse().expect("addr"));
        moved.set("172.17.0.3:3000".parse().expect("addr"));
        kept.set("172.17.0.4:3000".parse().expect("addr"));
        let running = HashMap::from([
            (
                "bbbbbbbbbbbb".to_string(),
                vec![Ipv4Addr::new(172, 18, 0, 3)],
            ),
            (
                "cccccccccccc".to_string(),
                vec![Ipv4Addr::new(172, 17, 0, 4)],
            ),
        ]);
        // Nothing accepts, and a verified address is not probed again.
        verify(registry.wanted(), &running, |a| async move {
            assert_ne!(
                a.ip(),
                &Ipv4Addr::new(172, 17, 0, 4),
                "a kept address is not probed"
            );
            false
        })
        .await;
        assert_eq!(stopped.get(), None);
        assert_eq!(moved.get(), None);
        assert_eq!(kept.get(), Some("172.17.0.4:3000".parse().expect("addr")));
    }
}
