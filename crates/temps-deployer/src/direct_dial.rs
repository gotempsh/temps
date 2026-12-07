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
use std::net::{Ipv4Addr, SocketAddrV4};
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
    let mut pending = Vec::new();
    for want in wanted {
        let Some(ips) = running.get(&want.container_id) else {
            want.slot.clear();
            continue;
        };
        match want.slot.get() {
            Some(current) if ips.contains(current.ip()) => {}
            _ => {
                want.slot.clear();
                pending.push((want, ips.clone()));
            }
        }
    }

    let results = futures::future::join_all(pending.iter().map(|(want, ips)| {
        let probe = &probe;
        async move {
            for ip in ips {
                let address = SocketAddrV4::new(*ip, want.container_port);
                if probe(address).await {
                    return Some(address);
                }
            }
            None
        }
    }))
    .await;

    let mut retry_soon = false;
    for ((want, _), found) in pending.iter().zip(results) {
        match found {
            Some(address) => {
                debug!(
                    container_id = %want.container_id,
                    container_port = want.container_port,
                    %address,
                    "Dialing container directly on its Docker network"
                );
                want.slot.set(address);
            }
            None => retry_soon |= want.slot.age() < NEW_SLOT_WINDOW,
        }
    }
    if retry_soon {
        NEW_SLOT_RETRY_INTERVAL
    } else {
        RESYNC_INTERVAL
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
        loop {
            self.watch().await;
            // Docker may have stopped a container and reused its address while
            // nobody was listening: go through published ports until the
            // stream is back and every slot is verified again.
            self.registry.clear_all();
            tokio::time::sleep(EVENTS_RECONNECT_BACKOFF).await;
        }
    }

    /// Follow Docker's events, verifying slots as they change, until the
    /// events stream fails.
    async fn watch(&self) {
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
        let mut events = self.docker.events(Some(EventsOptions {
            filters: Some(filters),
            ..Default::default()
        }));
        // Subscribed before the first pass, so a container stopping during it
        // is still seen.
        let mut next_pass = tokio::time::Instant::now();
        loop {
            tokio::select! {
                event = events.next() => match event {
                    Some(Ok(event)) => match event_effect(&event) {
                        EventEffect::Clear(container_id) => {
                            self.registry.clear_container(&container_id);
                            next_pass = tokio::time::Instant::now();
                        }
                        EventEffect::Resync => next_pass = tokio::time::Instant::now(),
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
                _ = self.registry.slot_added() => next_pass = tokio::time::Instant::now(),
                _ = tokio::time::sleep_until(next_pass) => {
                    next_pass = tokio::time::Instant::now() + self.pass().await;
                }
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
