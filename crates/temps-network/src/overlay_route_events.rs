// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Give a container its overlay peer routes the moment it starts, instead
//! of at the next periodic sweep.
//!
//! A container that is started again (a stopped service started, a crash
//! restart, a re-created database member) gets a new network namespace.
//! The per-peer routes [`crate::overlay_routes`] installs in the old one
//! are gone, so until they are back the container answers a client on
//! another node through its default route on the primary network, where
//! the reply is dropped: the client sees a connect timeout, no RST.
//! Clients on the same node share the container's subnet and are not
//! affected. The periodic sweep repairs it, but only on its next tick (up
//! to 30 s later).
//!
//! This module listens to Docker's event stream for the two events after
//! which a container on the overlay needs its routes, `container start`
//! and `network connect`, and installs them for that one container.
//!
//! Load and bounds:
//!
//! - Work is O(changes): one inspect and a few `nsenter ip route replace`
//!   per started container, never a listing.
//! - Events go through a bounded queue ([`EVENT_QUEUE_CAPACITY`]) fed with
//!   `try_send`. When it is full the event is dropped, counted in
//!   [`RouteEventStats`], and a full pass is requested instead, so a
//!   dropped event costs latency, never a container without routes.
//! - A burst is coalesced: the first event opens a [`DEBOUNCE`] window,
//!   every container started in it is reconciled once. More distinct
//!   containers than [`MAX_BATCH`] in one window become one full pass.
//! - The full pass also runs every time the owner publishes a target (the
//!   sync loop does so on each tick), so the periodic repair keeps running
//!   in this one task, ahead of queued events, and route work for a
//!   container is never done by two tasks at once.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bollard::models::{EventMessage, EventMessageTypeEnum};
use futures::StreamExt;
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::overlay_routes::{ContainerRoutes, OverlayRouteError, RouteSweep};

/// Events waiting for the reconciler. A boot that starts every container at
/// once fits; beyond it events are dropped and a full pass runs instead.
pub const EVENT_QUEUE_CAPACITY: usize = 256;

/// How long the first event of a burst waits for the rest. Short next to
/// the TCP connect retry of a client (1 s), long enough to coalesce a
/// restart's `connect` and `start` and a deploy's replicas.
pub const DEBOUNCE: Duration = Duration::from_millis(250);

/// The most distinct containers reconciled one by one after a window; more
/// are cheaper as one full pass (one listing instead of one inspect each).
pub const MAX_BATCH: usize = 64;

/// First and longest wait before the event stream is opened again.
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// Counters for the event path, readable while it runs.
#[derive(Debug, Default)]
pub struct RouteEventStats {
    /// Container events taken from Docker's stream.
    pub received: AtomicU64,
    /// Events dropped because the queue was full.
    pub dropped: AtomicU64,
    /// Containers given their routes by the event path.
    pub targeted: AtomicU64,
    /// Full passes run (periodic, after drops, after a stream gap).
    pub full_passes: AtomicU64,
}

/// Installs routes; implemented by Docker, and by a recorder in tests.
#[async_trait]
pub trait RouteInstaller: Send + Sync {
    /// Install the peer routes in one container.
    async fn install_one(
        &self,
        container_id: &str,
        target: &RouteSweep,
    ) -> Result<ContainerRoutes, OverlayRouteError>;
    /// Install the peer routes in every running container on the overlay.
    async fn install_all(&self, target: &RouteSweep) -> Result<(), OverlayRouteError>;
}

#[async_trait]
impl RouteInstaller for bollard::Docker {
    async fn install_one(
        &self,
        container_id: &str,
        target: &RouteSweep,
    ) -> Result<ContainerRoutes, OverlayRouteError> {
        crate::overlay_routes::install_container_routes(self, container_id, target).await
    }

    async fn install_all(&self, target: &RouteSweep) -> Result<(), OverlayRouteError> {
        crate::overlay_routes::sweep_container_routes(
            self,
            &target.overlay_network,
            &target.bridge_gateway,
            &target.peers,
            // A full pass: a restarted container keeps its id.
            &mut HashSet::new(),
        )
        .await
    }
}

/// The running event path; dropping it stops both of its tasks.
pub struct RouteEvents {
    stats: Arc<RouteEventStats>,
    tasks: [JoinHandle<()>; 2],
}

impl RouteEvents {
    pub fn stats(&self) -> Arc<RouteEventStats> {
        self.stats.clone()
    }
}

impl Drop for RouteEvents {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Start the event path on this host's Docker daemon. `targets` carries
/// what to install (`None` until the overlay is up: events before that are
/// left to the first full pass); every value published on it also runs a
/// full pass, which is how the owner schedules the periodic fallback.
pub fn spawn(docker: bollard::Docker, targets: watch::Receiver<Option<RouteSweep>>) -> RouteEvents {
    let stats = Arc::new(RouteEventStats::default());
    let missed = Arc::new(Notify::new());
    let (tx, rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
    let forward = tokio::spawn(forward_events(
        docker.clone(),
        tx,
        missed.clone(),
        stats.clone(),
    ));
    let reconcile = tokio::spawn(reconcile(
        Arc::new(docker),
        rx,
        targets,
        missed,
        stats.clone(),
    ));
    RouteEvents {
        stats,
        tasks: [forward, reconcile],
    }
}

/// The container an event says needs its routes: a container that started,
/// or one connected to a network (the overlay is checked when installing,
/// since its name can change while this runs).
pub fn container_needing_routes(event: &EventMessage) -> Option<String> {
    let actor = event.actor.as_ref()?;
    let id = match (event.typ, event.action.as_deref()) {
        (Some(EventMessageTypeEnum::CONTAINER), Some("start")) => actor.id.clone(),
        (Some(EventMessageTypeEnum::NETWORK), Some("connect")) => {
            actor.attributes.as_ref()?.get("container").cloned()
        }
        _ => None,
    }?;
    (!id.is_empty()).then_some(id)
}

/// Queue a container for the reconciler without waiting. A full queue
/// drops the event and asks for a full pass. Returns false once the
/// reconciler is gone.
pub fn enqueue(
    tx: &mpsc::Sender<String>,
    container_id: String,
    missed: &Notify,
    stats: &RouteEventStats,
) -> bool {
    match tx.try_send(container_id) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(container_id)) => {
            let dropped = stats.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            // Logged on the first drop and every 100th: a boot storm must
            // not turn into a log storm.
            if dropped == 1 || dropped.is_multiple_of(100) {
                warn!(
                    container = %container_id,
                    dropped_total = dropped,
                    capacity = EVENT_QUEUE_CAPACITY,
                    "overlay route event queue full; dropping the event and running a full route pass instead"
                );
            }
            missed.notify_one();
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Read Docker's event stream for the events that need routes, reopening it
/// with capped backoff. A reopened stream may have missed events, so every
/// reopen asks for a full pass.
async fn forward_events(
    docker: bollard::Docker,
    tx: mpsc::Sender<String>,
    missed: Arc<Notify>,
    stats: Arc<RouteEventStats>,
) {
    use bollard::query_parameters::EventsOptionsBuilder;
    use std::collections::HashMap;

    let filters = HashMap::from([
        ("type", vec!["container", "network"]),
        ("event", vec!["start", "connect"]),
    ]);
    let mut backoff = RECONNECT_MIN;
    let mut opened_before = false;
    loop {
        let mut stream = docker.events(Some(EventsOptionsBuilder::new().filters(&filters).build()));
        if opened_before {
            missed.notify_one();
        }
        opened_before = true;
        let ended = loop {
            match stream.next().await {
                Some(Ok(event)) => {
                    backoff = RECONNECT_MIN;
                    let Some(container_id) = container_needing_routes(&event) else {
                        continue;
                    };
                    stats.received.fetch_add(1, Ordering::Relaxed);
                    if !enqueue(&tx, container_id, &missed, &stats) {
                        return;
                    }
                }
                Some(Err(error)) => break error.to_string(),
                None => break "the stream ended".to_string(),
            }
        };
        debug!(
            reason = %ended,
            retry_in_ms = backoff.as_millis() as u64,
            "Docker event stream for overlay routes closed; reopening it"
        );
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

/// The reconciler: a full pass for each published target and each missed
/// event, a targeted install for each container in a debounced batch.
/// Ends when the target's owner or every event sender is gone.
pub async fn reconcile(
    installer: Arc<dyn RouteInstaller>,
    mut events: mpsc::Receiver<String>,
    mut targets: watch::Receiver<Option<RouteSweep>>,
    missed: Arc<Notify>,
    stats: Arc<RouteEventStats>,
) {
    loop {
        // Biased: the periodic pass and a missed-events pass go first, so a
        // steady stream of events can never starve the fallback.
        let batch = tokio::select! {
            biased;
            changed = targets.changed() => {
                if changed.is_err() {
                    return;
                }
                let target = targets.borrow_and_update().clone();
                full_pass(installer.as_ref(), target.as_ref(), "periodic", &stats).await;
                continue;
            }
            () = missed.notified() => {
                let target = targets.borrow().clone();
                full_pass(installer.as_ref(), target.as_ref(), "missed events", &stats).await;
                continue;
            }
            first = events.recv() => match first {
                Some(id) => collect_batch(id, &mut events).await,
                None => return,
            },
        };
        let target = targets.borrow().clone();
        let Some(target) = target else {
            debug!(
                containers = batch.ids.len(),
                "overlay not up yet; started containers get their routes from the first full pass"
            );
            continue;
        };
        if batch.overflowed {
            full_pass(installer.as_ref(), Some(&target), "event burst", &stats).await;
            continue;
        }
        for id in &batch.ids {
            match installer.install_one(id, &target).await {
                Ok(ContainerRoutes::Installed) => {
                    stats.targeted.fetch_add(1, Ordering::Relaxed);
                    debug!(
                        container = %id,
                        peers = target.peers.len(),
                        "installed overlay peer routes in a container that just started"
                    );
                }
                Ok(outcome) => debug!(container = %id, ?outcome, "no overlay routes to install"),
                Err(error) => warn!(
                    container = %id,
                    %error,
                    "could not install overlay peer routes in a container that just started; \
                     the next periodic pass retries"
                ),
            }
        }
    }
}

/// Distinct containers from one debounce window.
struct Batch {
    ids: Vec<String>,
    /// More than [`MAX_BATCH`] distinct containers: run a full pass.
    overflowed: bool,
}

/// Collect every event for [`DEBOUNCE`] after the first, each container
/// once. The window does not extend, so the first container waits at most
/// [`DEBOUNCE`].
async fn collect_batch(first: String, events: &mut mpsc::Receiver<String>) -> Batch {
    let mut seen = HashSet::from([first.clone()]);
    let mut batch = Batch {
        ids: vec![first],
        overflowed: false,
    };
    let deadline = tokio::time::Instant::now() + DEBOUNCE;
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => break,
            next = events.recv() => match next {
                Some(id) => {
                    if batch.overflowed || seen.contains(&id) {
                        continue;
                    }
                    if batch.ids.len() == MAX_BATCH {
                        // Stop holding ids: the full pass covers them all.
                        batch.overflowed = true;
                        batch.ids.clear();
                        seen.clear();
                        continue;
                    }
                    seen.insert(id.clone());
                    batch.ids.push(id);
                }
                None => break,
            },
        }
    }
    batch
}

async fn full_pass(
    installer: &dyn RouteInstaller,
    target: Option<&RouteSweep>,
    reason: &'static str,
    stats: &RouteEventStats,
) {
    let Some(target) = target else {
        return;
    };
    stats.full_passes.fetch_add(1, Ordering::Relaxed);
    match installer.install_all(target).await {
        Ok(()) => {
            if reason != "periodic" {
                info!(
                    reason,
                    overlay = %target.overlay_network,
                    "ran a full overlay route pass instead of per-container installs"
                );
            }
        }
        Err(error) => debug!(
            reason,
            %error,
            "overlay route pass failed; retrying on the next tick"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Peer;
    use std::sync::Mutex;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        One(String),
        All,
    }

    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<Call>>,
    }

    impl Recorder {
        fn calls(&self) -> Vec<Call> {
            self.calls.lock().expect("recorder lock").clone()
        }
    }

    #[async_trait]
    impl RouteInstaller for Recorder {
        async fn install_one(
            &self,
            container_id: &str,
            _target: &RouteSweep,
        ) -> Result<ContainerRoutes, OverlayRouteError> {
            self.calls
                .lock()
                .expect("recorder lock")
                .push(Call::One(container_id.to_string()));
            Ok(ContainerRoutes::Installed)
        }

        async fn install_all(&self, _target: &RouteSweep) -> Result<(), OverlayRouteError> {
            self.calls.lock().expect("recorder lock").push(Call::All);
            Ok(())
        }
    }

    fn target() -> RouteSweep {
        RouteSweep {
            overlay_network: "overlay-test".into(),
            bridge_gateway: "10.0.1.1".into(),
            peers: vec![Peer {
                node_id: uuid::Uuid::nil(),
                compute_cidr: "10.0.2.0/24".parse().expect("cidr"),
                underlay_address: "192.0.2.2".parse().expect("ip"),
            }],
        }
    }

    struct Harness {
        recorder: Arc<Recorder>,
        tx: mpsc::Sender<String>,
        targets: watch::Sender<Option<RouteSweep>>,
        missed: Arc<Notify>,
        stats: Arc<RouteEventStats>,
        task: JoinHandle<()>,
    }

    /// A reconciler whose overlay is already up (its first target seen).
    async fn harness() -> Harness {
        let recorder = Arc::new(Recorder::default());
        let (tx, rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let (targets, targets_rx) = watch::channel(Some(target()));
        let missed = Arc::new(Notify::new());
        let stats = Arc::new(RouteEventStats::default());
        let task = tokio::spawn(reconcile(
            recorder.clone(),
            rx,
            targets_rx,
            missed.clone(),
            stats.clone(),
        ));
        settle().await;
        Harness {
            recorder,
            tx,
            targets,
            missed,
            stats,
            task,
        }
    }

    /// Let every runnable task run, then move past a debounce window.
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    async fn past_window() {
        settle().await;
        tokio::time::sleep(DEBOUNCE + Duration::from_millis(10)).await;
        settle().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_started_container_gets_its_routes_alone_without_waiting_for_the_tick() {
        let h = harness().await;
        h.tx.send("c1".into()).await.expect("send");
        past_window().await;
        assert_eq!(h.recorder.calls(), vec![Call::One("c1".into())]);
        assert_eq!(h.stats.targeted.load(Ordering::Relaxed), 1);
        assert_eq!(h.stats.full_passes.load(Ordering::Relaxed), 0);
        h.task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_install_waits_for_the_debounce_window_and_no_longer() {
        let h = harness().await;
        h.tx.send("c1".into()).await.expect("send");
        settle().await;
        tokio::time::sleep(DEBOUNCE - Duration::from_millis(50)).await;
        settle().await;
        assert!(h.recorder.calls().is_empty(), "still inside the window");
        tokio::time::sleep(Duration::from_millis(60)).await;
        settle().await;
        assert_eq!(h.recorder.calls(), vec![Call::One("c1".into())]);
        h.task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_events_reconciles_each_container_once() {
        let h = harness().await;
        // A restart loop of one container plus a connect and start for two
        // others, all inside one window.
        for _ in 0..50 {
            h.tx.send("c1".into()).await.expect("send");
        }
        for id in ["c2", "c3", "c2", "c3", "c1"] {
            h.tx.send(id.into()).await.expect("send");
        }
        past_window().await;
        assert_eq!(
            h.recorder.calls(),
            vec![
                Call::One("c1".into()),
                Call::One("c2".into()),
                Call::One("c3".into())
            ]
        );
        // The next event opens a new window.
        h.tx.send("c1".into()).await.expect("send");
        past_window().await;
        assert_eq!(h.recorder.calls().len(), 4);
        h.task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn more_containers_than_a_batch_holds_become_one_full_pass() {
        let h = harness().await;
        for n in 0..=MAX_BATCH {
            h.tx.send(format!("c{n}")).await.expect("send");
        }
        past_window().await;
        assert_eq!(h.recorder.calls(), vec![Call::All]);
        h.task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_periodic_full_pass_still_runs_on_every_published_target() {
        let h = harness().await;
        h.targets.send_replace(Some(target()));
        settle().await;
        h.targets.send_replace(Some(target()));
        settle().await;
        assert_eq!(h.recorder.calls(), vec![Call::All, Call::All]);
        assert_eq!(h.stats.full_passes.load(Ordering::Relaxed), 2);
        h.task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_steady_event_stream_does_not_starve_the_periodic_pass() {
        let h = harness().await;
        // Events keep coming; the tick publishes in between.
        for round in 0..3 {
            h.tx.send(format!("c{round}")).await.expect("send");
            h.targets.send_replace(Some(target()));
            past_window().await;
        }
        let calls = h.recorder.calls();
        assert_eq!(calls.iter().filter(|c| **c == Call::All).count(), 3);
        assert_eq!(calls.len(), 6, "{calls:?}");
        h.task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn events_before_the_overlay_is_up_are_left_to_the_first_pass() {
        let recorder = Arc::new(Recorder::default());
        let (tx, rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let (targets, targets_rx) = watch::channel(None);
        let task = tokio::spawn(reconcile(
            recorder.clone(),
            rx,
            targets_rx,
            Arc::new(Notify::new()),
            Arc::new(RouteEventStats::default()),
        ));
        tx.send("c1".into()).await.expect("send");
        past_window().await;
        assert!(recorder.calls().is_empty());
        // The overlay comes up: its first target runs the full pass.
        targets.send_replace(Some(target()));
        settle().await;
        assert_eq!(recorder.calls(), vec![Call::All]);
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_drops_the_event_and_asks_for_a_full_pass() {
        let (tx, mut rx) = mpsc::channel(1);
        let missed = Notify::new();
        let stats = RouteEventStats::default();
        assert!(enqueue(&tx, "c1".into(), &missed, &stats));
        assert!(enqueue(&tx, "c2".into(), &missed, &stats));
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 1);
        assert_eq!(rx.recv().await.as_deref(), Some("c1"));
        // The permit is stored: the reconciler's next wait sees it.
        tokio::time::timeout(Duration::from_secs(1), missed.notified())
            .await
            .expect("a full pass was requested");
        drop(rx);
        assert!(
            !enqueue(&tx, "c3".into(), &missed, &stats),
            "reconciler gone"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn missed_events_run_a_full_pass() {
        let h = harness().await;
        h.missed.notify_one();
        settle().await;
        assert_eq!(h.recorder.calls(), vec![Call::All]);
        h.task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_reconciler_ends_with_its_owner() {
        let h = harness().await;
        drop(h.targets);
        settle().await;
        assert!(h.task.is_finished());
    }

    fn event(
        typ: EventMessageTypeEnum,
        action: &str,
        id: &str,
        container: Option<&str>,
    ) -> EventMessage {
        EventMessage {
            typ: Some(typ),
            action: Some(action.into()),
            actor: Some(bollard::models::EventActor {
                id: Some(id.into()),
                attributes: container.map(|c| {
                    std::collections::HashMap::from([("container".to_string(), c.to_string())])
                }),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn only_starts_and_network_connects_need_routes() {
        use EventMessageTypeEnum::{CONTAINER, NETWORK};
        assert_eq!(
            container_needing_routes(&event(CONTAINER, "start", "c1", None)).as_deref(),
            Some("c1")
        );
        assert_eq!(
            container_needing_routes(&event(NETWORK, "connect", "net1", Some("c2"))).as_deref(),
            Some("c2")
        );
        // A stopped or dead container has no netns to fix; the next start
        // brings it back through the start event.
        for action in ["stop", "die", "kill", "create"] {
            assert_eq!(
                container_needing_routes(&event(CONTAINER, action, "c1", None)),
                None
            );
        }
        assert_eq!(
            container_needing_routes(&event(NETWORK, "disconnect", "n", Some("c"))),
            None
        );
        assert_eq!(
            container_needing_routes(&event(NETWORK, "connect", "n", None)),
            None
        );
        assert_eq!(
            container_needing_routes(&event(CONTAINER, "start", "", None)),
            None
        );
    }

    async fn docker() -> Option<bollard::Docker> {
        let docker = match bollard::Docker::connect_with_local_defaults() {
            Ok(docker) => docker,
            Err(e) => {
                println!("Docker not available, skipping: {e}");
                return None;
            }
        };
        if docker.ping().await.is_err() {
            println!("Docker daemon not responding, skipping");
            return None;
        }
        Some(docker)
    }

    /// Against a real daemon: starting a container reaches the reconciler
    /// as that container's id, and a container off the overlay is left
    /// alone rather than failing.
    #[tokio::test]
    async fn a_real_container_start_reaches_the_reconciler() {
        use bollard::models::ContainerCreateBody;
        use bollard::query_parameters::{
            CreateContainerOptionsBuilder, CreateImageOptionsBuilder, RemoveContainerOptionsBuilder,
        };

        let Some(docker) = docker().await else {
            return;
        };
        let image = "busybox:1.36";
        if docker.inspect_image(image).await.is_err() {
            let mut pull = docker.create_image(
                Some(CreateImageOptionsBuilder::new().from_image(image).build()),
                None,
                None,
            );
            while let Some(step) = pull.next().await {
                if let Err(e) = step {
                    println!("cannot pull {image}, skipping: {e}");
                    return;
                }
            }
        }
        let name = format!(
            "temps-route-events-it-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let created = docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(&name).build()),
                ContainerCreateBody {
                    image: Some(image.into()),
                    cmd: Some(vec!["sleep".into(), "30".into()]),
                    ..Default::default()
                },
            )
            .await
            .expect("create the test container");

        let (tx, mut rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let stats = Arc::new(RouteEventStats::default());
        let forward = tokio::spawn(forward_events(
            docker.clone(),
            tx,
            Arc::new(Notify::new()),
            stats.clone(),
        ));
        // Let the stream open before the start.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let started = docker
            .start_container(
                &created.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await;
        // Other containers may start on this host meanwhile: wait for ours.
        let seen = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(id) = rx.recv().await {
                if id == created.id {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        let outcome = docker
            .install_one(
                &created.id,
                &RouteSweep {
                    // No container is on this network, so nothing is installed.
                    overlay_network: format!("{name}-overlay"),
                    ..target()
                },
            )
            .await;
        forward.abort();
        let _ = docker
            .remove_container(
                &created.id,
                Some(RemoveContainerOptionsBuilder::new().force(true).build()),
            )
            .await;
        started.expect("start the test container");
        assert!(seen, "the start event of {} reached the queue", created.id);
        assert_eq!(
            outcome.expect("inspect works"),
            ContainerRoutes::NotOnOverlay
        );
    }
}
