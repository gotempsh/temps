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
//! - A full pass that fails (Docker could not list the containers) stays
//!   owed and is retried with a backoff of up to 30 s.
//! - When the owner publishes a different target (a peer left, the overlay
//!   was retired), route work still running with the old one is dropped and
//!   a full pass with the new one runs, removing departed peers' routes.
//! - The full pass also runs every time the owner publishes a target (the
//!   sync loop does so on each tick), so the periodic repair keeps running
//!   in this one task, ahead of queued events, and route work for a
//!   container is never done by two tasks at once.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bollard::models::{EventMessage, EventMessageTypeEnum};
use futures::StreamExt;
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::overlay_routes::{ContainerRoutes, OverlayRouteError, RouteSweep, SweepReport};
use ipnet::Ipv4Net;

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
    /// Install the peer routes in every running container on the overlay,
    /// removing the routes of `withdrawn` subnets (no longer peers).
    async fn install_all(
        &self,
        target: &RouteSweep,
        withdrawn: &[Ipv4Net],
    ) -> Result<SweepReport, OverlayRouteError>;
}

#[async_trait]
impl RouteInstaller for bollard::Docker {
    async fn install_one(
        &self,
        container_id: &str,
        target: &RouteSweep,
    ) -> Result<ContainerRoutes, OverlayRouteError> {
        // A container that just started has a new netns: no departed
        // peer's route to remove.
        crate::overlay_routes::install_container_routes(self, container_id, target, &[]).await
    }

    async fn install_all(
        &self,
        target: &RouteSweep,
        withdrawn: &[Ipv4Net],
    ) -> Result<SweepReport, OverlayRouteError> {
        crate::overlay_routes::sweep_container_routes(
            self,
            &target.overlay_network,
            &target.bridge_gateway,
            &target.peers,
            withdrawn,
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
    let mut failures = FailureStreak::default();
    loop {
        let opened_at = tokio::time::Instant::now();
        let mut stream = docker.events(Some(EventsOptionsBuilder::new().filters(&filters).build()));
        if opened_before {
            missed.notify_one();
        }
        opened_before = true;
        let ended = loop {
            match stream.next().await {
                Some(Ok(event)) => {
                    backoff = RECONNECT_MIN;
                    failures.succeeded();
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
        // A stream that stayed open past the longest backoff was healthy:
        // its end starts a new streak, so it is reported.
        if opened_at.elapsed() >= RECONNECT_MAX {
            failures.succeeded();
        }
        let consecutive = failures.failed();
        if FailureStreak::reports(consecutive) {
            warn!(
                reason = %ended,
                consecutive_failures = consecutive,
                retry_in_ms = backoff.as_millis() as u64,
                "Docker event stream for overlay routes closed; a started container waits for \
                 the periodic route pass (up to 30 s) until it reopens"
            );
        } else {
            debug!(
                reason = %ended,
                consecutive_failures = consecutive,
                retry_in_ms = backoff.as_millis() as u64,
                "Docker event stream for overlay routes closed again; reopening it"
            );
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

/// The reconciler: a full pass for each published target and each missed
/// event, a targeted install for each container in a debounced batch.
/// Ends when the target's owner or every event sender is gone.
///
/// A full pass that fails stays owed and is retried after
/// [`RETRY_MIN`]..[`RETRY_MAX`] with the latest target, also when nothing
/// else would publish one (a worker running from its offline snapshot).
/// Route work in flight when the owner publishes another target (a peer
/// removed, the overlay retired) is abandoned, and a full pass with the new
/// target runs next; that pass also removes the departed peers' routes.
pub async fn reconcile(
    installer: Arc<dyn RouteInstaller>,
    mut events: mpsc::Receiver<String>,
    mut targets: watch::Receiver<Option<RouteSweep>>,
    missed: Arc<Notify>,
    stats: Arc<RouteEventStats>,
) {
    let mut state = Reconciler::new(stats, targets.borrow().as_ref());
    let mut next: Option<Work> = None;
    loop {
        let work = match next.take() {
            Some(work) => work,
            None => {
                let retry_at = state.retry_at;
                // Biased: the periodic pass and a missed-events pass go
                // first, so a steady stream of events can never starve the
                // fallback.
                tokio::select! {
                    biased;
                    changed = targets.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        Work::Pass("periodic")
                    }
                    () = missed.notified() => Work::Pass("missed events"),
                    () = tokio::time::sleep_until(retry_at.unwrap_or_else(tokio::time::Instant::now)),
                        if retry_at.is_some() => Work::Pass("retry"),
                    first = events.recv() => match first {
                        Some(id) => Work::Batch(collect_batch(id, &mut events).await),
                        None => return,
                    },
                }
            }
        };
        let (target, fresh) = {
            let current = targets.borrow_and_update();
            (current.clone(), current.has_changed())
        };
        state.follow(target.as_ref());
        let work = match work {
            Work::Batch(batch) if batch.overflowed => Work::Pass("event burst"),
            work => work,
        };
        let batch_ran = matches!(work, Work::Batch(_));
        // The work runs with the target read above. If the owner publishes
        // a different one meanwhile, the work is dropped at its next await:
        // it would keep installing routes the new target no longer has (a
        // departed peer's, or through a retired overlay). The same target
        // published again (a worker does so every tick) lets it finish.
        let mut republished = false;
        let finished = tokio::select! {
            biased;
            changed = other_target(&mut targets, target.as_ref(), &mut republished) => {
                if changed.is_err() {
                    return;
                }
                false
            }
            () = state.run(installer.as_ref(), work, target.as_ref(), &mut events) => true,
        };
        if !finished {
            debug!("the overlay route target changed during route work; running a full pass with the new one");
            next = Some(Work::Pass("target changed"));
        } else if batch_ran && (fresh || republished) {
            // A target was published while the batch was collected or
            // installed: its periodic pass is still owed.
            next = Some(Work::Pass("periodic"));
        }
    }
}

/// Wait until the owner publishes a target other than `current`. The same
/// target published again only sets `republished`; `Err` once the owner is
/// gone.
async fn other_target(
    targets: &mut watch::Receiver<Option<RouteSweep>>,
    current: Option<&RouteSweep>,
    republished: &mut bool,
) -> Result<(), watch::error::RecvError> {
    loop {
        targets.changed().await?;
        if targets.borrow_and_update().as_ref() != current {
            return Ok(());
        }
        *republished = true;
    }
}

/// What the reconciler does next.
enum Work {
    /// A full pass over every container on the overlay, for this reason.
    Pass(&'static str),
    /// A targeted install for each container in a debounce window.
    Batch(Batch),
}

/// Retry delays of a failed full pass.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// The reconciler's state between work items.
struct Reconciler {
    stats: Arc<RouteEventStats>,
    failures: FailureStreak,
    /// When the owed full pass is retried, after one failed.
    retry_at: Option<tokio::time::Instant>,
    retry_delay: Duration,
    /// The peer subnets of the last target followed.
    peers: HashSet<Ipv4Net>,
    /// Subnets that stopped being peers and whose routes a successful full
    /// pass has not removed yet.
    withdrawn: BTreeSet<Ipv4Net>,
}

impl Reconciler {
    fn new(stats: Arc<RouteEventStats>, initial: Option<&RouteSweep>) -> Self {
        let mut state = Self {
            stats,
            failures: FailureStreak::default(),
            retry_at: None,
            retry_delay: RETRY_MIN,
            peers: HashSet::new(),
            withdrawn: BTreeSet::new(),
        };
        state.follow(initial);
        state
    }

    /// Track the peers of `target`: a subnet that stopped being a peer is
    /// owed a withdrawal, one that came back is not. `None` (no overlay)
    /// keeps the last peers, so a later target can still withdraw them.
    fn follow(&mut self, target: Option<&RouteSweep>) {
        let Some(target) = target else {
            return;
        };
        let peers: HashSet<Ipv4Net> = target.peers.iter().map(|peer| peer.compute_cidr).collect();
        self.withdrawn
            .extend(self.peers.difference(&peers).copied());
        self.withdrawn.retain(|cidr| !peers.contains(cidr));
        self.peers = peers;
    }

    async fn run(
        &mut self,
        installer: &dyn RouteInstaller,
        work: Work,
        target: Option<&RouteSweep>,
        events: &mut mpsc::Receiver<String>,
    ) {
        match work {
            Work::Pass(reason) => self.full_pass(reason, installer, target, events).await,
            Work::Batch(batch) => self.install_batch(installer, batch, target).await,
        }
    }

    async fn install_batch(
        &self,
        installer: &dyn RouteInstaller,
        batch: Batch,
        target: Option<&RouteSweep>,
    ) {
        let Some(target) = target else {
            debug!(
                containers = batch.ids.len(),
                "overlay not up yet; started containers get their routes from the first full pass"
            );
            return;
        };
        for id in &batch.ids {
            match installer.install_one(id, target).await {
                Ok(ContainerRoutes::Installed) => {
                    self.stats.targeted.fetch_add(1, Ordering::Relaxed);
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

    /// Install the routes in every container on the overlay, and remove the
    /// departed peers' routes. The events queued so far are dropped first:
    /// their containers have started, so the listing that follows includes
    /// them, and installing them again one by one (or, for a still-full
    /// queue, passing again for each) would only repeat the work.
    async fn full_pass(
        &mut self,
        reason: &'static str,
        installer: &dyn RouteInstaller,
        target: Option<&RouteSweep>,
        events: &mut mpsc::Receiver<String>,
    ) {
        let Some(target) = target else {
            // No overlay: nothing to pass over. The next target published
            // runs its own pass.
            self.retry_at = None;
            return;
        };
        let mut covered = 0usize;
        while events.try_recv().is_ok() {
            covered += 1;
        }
        self.stats.full_passes.fetch_add(1, Ordering::Relaxed);
        let withdrawn: Vec<Ipv4Net> = self.withdrawn.iter().copied().collect();
        // A container left out keeps a departed peer's route until a pass
        // reaches it, and no later target names that peer again: the
        // withdrawals stay owed, and the pass is retried, until every
        // container on the overlay was done.
        let outcome = match installer.install_all(target, &withdrawn).await {
            Ok(report) if report.failed > 0 && !withdrawn.is_empty() => {
                Err(OverlayRouteError::Withdrawal {
                    network: target.overlay_network.clone(),
                    failed: report.failed,
                    subnets: withdrawn
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                })
            }
            other => other.map(|_| ()),
        };
        match outcome {
            Ok(()) => {
                for cidr in &withdrawn {
                    self.withdrawn.remove(cidr);
                }
                self.retry_at = None;
                self.retry_delay = RETRY_MIN;
                let after = self.failures.succeeded();
                if after > 0 {
                    info!(
                        reason,
                        failed_passes = after,
                        overlay = %target.overlay_network,
                        "overlay route pass works again"
                    );
                } else if reason != "periodic" {
                    info!(
                        reason,
                        queued_events_covered = covered,
                        withdrawn_subnets = withdrawn.len(),
                        overlay = %target.overlay_network,
                        "ran a full overlay route pass instead of per-container installs"
                    );
                }
            }
            Err(error) => {
                // The queued events were dropped for this pass: it stays
                // owed until one succeeds.
                let delay = self.retry_delay;
                self.retry_at = Some(tokio::time::Instant::now() + delay);
                self.retry_delay = (delay * 2).min(RETRY_MAX);
                let consecutive = self.failures.failed();
                if FailureStreak::reports(consecutive) {
                    warn!(
                        reason,
                        consecutive_failures = consecutive,
                        retry_in_ms = delay.as_millis() as u64,
                        overlay = %target.overlay_network,
                        %error,
                        "overlay route pass failed; containers started meanwhile may not reach \
                         other nodes until a later pass succeeds"
                    );
                } else {
                    debug!(
                        reason,
                        consecutive_failures = consecutive,
                        retry_in_ms = delay.as_millis() as u64,
                        %error,
                        "overlay route pass failed again"
                    );
                }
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

/// Consecutive failures of something retried in a loop, so the first one
/// and every [`FailureStreak::EVERY`]th after it are reported at `warn`
/// while the rest stay at `debug`: an outage is visible at normal log
/// levels without a line per retry.
#[derive(Debug, Default)]
struct FailureStreak {
    consecutive: u32,
}

impl FailureStreak {
    const EVERY: u32 = 10;

    /// Count a failure; returns how many in a row, this one included.
    fn failed(&mut self) -> u32 {
        self.consecutive = self.consecutive.saturating_add(1);
        self.consecutive
    }

    /// End the streak; returns how many failures it had.
    fn succeeded(&mut self) -> u32 {
        std::mem::take(&mut self.consecutive)
    }

    /// Whether the `consecutive`th failure is reported at `warn`.
    fn reports(consecutive: u32) -> bool {
        consecutive == 1 || consecutive.is_multiple_of(Self::EVERY)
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
        /// Each full pass's peers and withdrawn subnets, in order.
        passes: Mutex<Vec<(Vec<Ipv4Net>, Vec<Ipv4Net>)>>,
        /// Full passes that ran to their end.
        finished_passes: AtomicU64,
        /// How long a full pass takes.
        pass_takes: Duration,
        /// How long one container's install takes.
        install_takes: Duration,
        /// How many full passes fail (listing fails) before they work.
        failing_passes: AtomicU64,
        /// How many full passes leave one container undone.
        incomplete_passes: AtomicU64,
    }

    impl Recorder {
        fn calls(&self) -> Vec<Call> {
            self.calls.lock().expect("recorder lock").clone()
        }

        fn passes(&self) -> Vec<(Vec<Ipv4Net>, Vec<Ipv4Net>)> {
            self.passes.lock().expect("recorder lock").clone()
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
            tokio::time::sleep(self.install_takes).await;
            Ok(ContainerRoutes::Installed)
        }

        async fn install_all(
            &self,
            target: &RouteSweep,
            withdrawn: &[Ipv4Net],
        ) -> Result<SweepReport, OverlayRouteError> {
            self.calls.lock().expect("recorder lock").push(Call::All);
            self.passes.lock().expect("recorder lock").push((
                target.peers.iter().map(|peer| peer.compute_cidr).collect(),
                withdrawn.to_vec(),
            ));
            tokio::time::sleep(self.pass_takes).await;
            self.finished_passes.fetch_add(1, Ordering::Relaxed);
            let failing = self.failing_passes.load(Ordering::Relaxed);
            if failing > 0 {
                self.failing_passes.store(failing - 1, Ordering::Relaxed);
                return Err(OverlayRouteError::List {
                    network: target.overlay_network.clone(),
                    reason: "the Docker daemon is restarting".into(),
                });
            }
            let incomplete = self.incomplete_passes.load(Ordering::Relaxed);
            if incomplete > 0 {
                self.incomplete_passes
                    .store(incomplete - 1, Ordering::Relaxed);
                return Ok(SweepReport { failed: 1 });
            }
            Ok(SweepReport::default())
        }
    }

    fn cidr(text: &str) -> Ipv4Net {
        text.parse().expect("cidr")
    }

    /// The test target with these peer subnets.
    fn target_with(peers: &[&str]) -> RouteSweep {
        RouteSweep {
            peers: peers
                .iter()
                .enumerate()
                .map(|(n, subnet)| Peer {
                    node_id: uuid::Uuid::from_u128(n as u128 + 1),
                    compute_cidr: cidr(subnet),
                    underlay_address: "192.0.2.2".parse().expect("ip"),
                })
                .collect(),
            ..target()
        }
    }

    /// A reconciler on `recorder`, its overlay up with `initial`.
    fn spawn_on(recorder: Arc<Recorder>, initial: Option<RouteSweep>) -> Harness {
        let (tx, rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let (targets, targets_rx) = watch::channel(initial);
        let missed = Arc::new(Notify::new());
        let stats = Arc::new(RouteEventStats::default());
        let task = tokio::spawn(reconcile(
            recorder.clone(),
            rx,
            targets_rx,
            missed.clone(),
            stats.clone(),
        ));
        Harness {
            recorder,
            tx,
            targets,
            missed,
            stats,
            task,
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
        let h = spawn_on(Arc::new(Recorder::default()), Some(target()));
        settle().await;
        h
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
        // Events keep coming; each tick publishes while an event's window
        // is open, and runs right after that batch.
        for round in 0..3 {
            h.tx.send(format!("c{round}")).await.expect("send");
            settle().await;
            h.targets.send_replace(Some(target()));
            past_window().await;
        }
        let mut expected = Vec::new();
        for round in 0..3 {
            expected.push(Call::One(format!("c{round}")));
            expected.push(Call::All);
        }
        assert_eq!(h.recorder.calls(), expected);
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

    /// A full queue during a slow pass: the events it holds are covered by
    /// the next pass instead of each forcing one more, and none of them is
    /// installed again one by one.
    #[tokio::test(start_paused = true)]
    async fn events_queued_during_a_slow_pass_are_covered_by_one_more_pass() {
        let recorder = Arc::new(Recorder {
            pass_takes: Duration::from_secs(5),
            ..Default::default()
        });
        let (tx, rx) = mpsc::channel(4);
        let (_targets, targets_rx) = watch::channel(Some(target()));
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
        missed.notify_one();
        settle().await;
        assert_eq!(
            recorder.calls(),
            vec![Call::All],
            "the first pass is running"
        );
        // The forwarder keeps going while it runs: 4 queued, 16 dropped.
        for n in 0..20 {
            assert!(enqueue(&tx, format!("c{n}"), &missed, &stats));
        }
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 16);
        // Both passes finish, then nothing is left to do.
        tokio::time::sleep(Duration::from_secs(11)).await;
        settle().await;
        past_window().await;
        assert_eq!(recorder.calls(), vec![Call::All, Call::All]);
        assert_eq!(tx.capacity(), 4, "the second pass drained the queue");
        task.abort();
    }

    /// Docker listing fails once while a full queue's pass runs: the
    /// queued events are gone, so the pass stays owed and is retried with
    /// backoff until it works, even though no target is published again
    /// (a worker on its offline snapshot publishes none).
    #[tokio::test(start_paused = true)]
    async fn a_failed_full_pass_is_retried_until_it_works() {
        let recorder = Arc::new(Recorder {
            failing_passes: AtomicU64::new(2),
            ..Default::default()
        });
        let h = spawn_on(recorder.clone(), Some(target()));
        settle().await;
        h.tx.send("c1".into()).await.expect("send");
        h.missed.notify_one();
        settle().await;
        assert_eq!(recorder.calls(), vec![Call::All], "the pass drained c1");
        tokio::time::sleep(RETRY_MIN / 2).await;
        settle().await;
        assert_eq!(recorder.calls().len(), 1, "no retry before the delay");
        tokio::time::sleep(RETRY_MIN).await;
        settle().await;
        assert_eq!(recorder.calls().len(), 2, "first retry, which fails too");
        // The delay doubles.
        tokio::time::sleep(RETRY_MIN * 2 + Duration::from_millis(10)).await;
        settle().await;
        assert_eq!(recorder.calls().len(), 3, "second retry works");
        tokio::time::sleep(RETRY_MAX * 3).await;
        settle().await;
        assert_eq!(recorder.calls().len(), 3, "nothing is owed after it worked");
        h.task.abort();
    }

    /// A peer leaves: the next full pass removes its routes from every
    /// container, keeps owing that until a pass works, and a peer that comes
    /// back before then is not withdrawn.
    #[tokio::test(start_paused = true)]
    async fn a_departed_peer_is_withdrawn_by_the_next_full_pass_that_works() {
        let recorder = Arc::new(Recorder {
            failing_passes: AtomicU64::new(1),
            ..Default::default()
        });
        let h = spawn_on(
            recorder.clone(),
            Some(target_with(&["10.0.2.0/24", "10.0.3.0/24", "10.0.4.0/24"])),
        );
        settle().await;
        h.targets.send_replace(Some(target_with(&["10.0.2.0/24"])));
        settle().await;
        // That pass failed, so both are still owed; 10.0.4.0/24 is a peer
        // again before the retry, so only 10.0.3.0/24 is withdrawn.
        h.targets
            .send_replace(Some(target_with(&["10.0.2.0/24", "10.0.4.0/24"])));
        settle().await;
        // That pass worked: nothing is owed any more, and no retry runs.
        h.targets
            .send_replace(Some(target_with(&["10.0.2.0/24", "10.0.4.0/24"])));
        settle().await;
        tokio::time::sleep(RETRY_MAX * 2).await;
        settle().await;
        let withdrawn: Vec<Vec<Ipv4Net>> = recorder
            .passes()
            .into_iter()
            .map(|(_, withdrawn)| withdrawn)
            .collect();
        assert_eq!(
            withdrawn,
            vec![
                vec![cidr("10.0.3.0/24"), cidr("10.0.4.0/24")],
                vec![cidr("10.0.3.0/24")],
                vec![],
            ]
        );
        h.task.abort();
    }

    /// A pass that lists the containers but cannot finish one keeps the
    /// departed peer's withdrawal owed and is retried; without withdrawals
    /// such a container is left to the next periodic pass, as before.
    #[tokio::test(start_paused = true)]
    async fn a_withdrawal_stays_owed_until_every_container_was_reached() {
        let recorder = Arc::new(Recorder {
            incomplete_passes: AtomicU64::new(2),
            ..Default::default()
        });
        let h = spawn_on(
            recorder.clone(),
            Some(target_with(&["10.0.2.0/24", "10.0.3.0/24"])),
        );
        settle().await;
        // No withdrawal owed: an incomplete pass schedules no retry.
        h.missed.notify_one();
        settle().await;
        tokio::time::sleep(RETRY_MAX).await;
        settle().await;
        assert_eq!(recorder.calls().len(), 1);
        // A peer leaves; the pass misses one container, then a retry works.
        h.targets.send_replace(Some(target_with(&["10.0.2.0/24"])));
        settle().await;
        tokio::time::sleep(RETRY_MIN + Duration::from_millis(10)).await;
        settle().await;
        h.targets.send_replace(Some(target_with(&["10.0.2.0/24"])));
        settle().await;
        let withdrawn: Vec<Vec<Ipv4Net>> = recorder
            .passes()
            .into_iter()
            .map(|(_, withdrawn)| withdrawn)
            .collect();
        assert_eq!(
            withdrawn,
            vec![
                vec![],
                vec![cidr("10.0.3.0/24")],
                vec![cidr("10.0.3.0/24")],
                vec![],
            ]
        );
        h.task.abort();
    }

    /// A pass still running with the old peers when a peer is removed is
    /// abandoned, and the next pass runs with the new peers and withdraws
    /// the departed one: the old pass cannot finish installing it in a
    /// container that restarted meanwhile.
    #[tokio::test(start_paused = true)]
    async fn a_pass_in_flight_is_abandoned_when_the_target_changes() {
        let recorder = Arc::new(Recorder {
            pass_takes: Duration::from_secs(5),
            ..Default::default()
        });
        let h = spawn_on(
            recorder.clone(),
            Some(target_with(&["10.0.2.0/24", "10.0.3.0/24"])),
        );
        settle().await;
        h.missed.notify_one();
        settle().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        h.targets.send_replace(Some(target_with(&["10.0.2.0/24"])));
        settle().await;
        // Long enough for both passes to end, had the first not been dropped.
        tokio::time::sleep(Duration::from_secs(20)).await;
        settle().await;
        assert_eq!(
            recorder.passes(),
            vec![
                (vec![cidr("10.0.2.0/24"), cidr("10.0.3.0/24")], vec![]),
                (vec![cidr("10.0.2.0/24")], vec![cidr("10.0.3.0/24")]),
            ]
        );
        assert_eq!(
            recorder.finished_passes.load(Ordering::Relaxed),
            1,
            "the pass with the old peers never finished"
        );
        h.task.abort();
    }

    /// A worker publishes its unchanged target every tick: that lets the
    /// batch being installed finish, and its periodic pass runs after it.
    #[tokio::test(start_paused = true)]
    async fn the_same_target_published_again_lets_the_work_finish() {
        let recorder = Arc::new(Recorder {
            install_takes: Duration::from_secs(1),
            ..Default::default()
        });
        let h = spawn_on(recorder.clone(), Some(target()));
        settle().await;
        for id in ["c1", "c2"] {
            h.tx.send(id.into()).await.expect("send");
        }
        past_window().await;
        h.targets.send_replace(Some(target()));
        settle().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        settle().await;
        assert_eq!(
            recorder.calls(),
            vec![Call::One("c1".into()), Call::One("c2".into()), Call::All]
        );
        assert_eq!(h.stats.targeted.load(Ordering::Relaxed), 2);
        h.task.abort();
    }

    /// The owner retires the overlay (its name changed) while a batch is
    /// being installed: the rest of the batch is dropped, and a container
    /// starting before the replacement is published gets no routes through
    /// the retired overlay.
    #[tokio::test(start_paused = true)]
    async fn a_withdrawn_target_stops_installs_through_the_retired_overlay() {
        let recorder = Arc::new(Recorder {
            install_takes: Duration::from_secs(1),
            ..Default::default()
        });
        let h = spawn_on(recorder.clone(), Some(target()));
        settle().await;
        for id in ["c1", "c2", "c3"] {
            h.tx.send(id.into()).await.expect("send");
        }
        past_window().await;
        assert_eq!(recorder.calls(), vec![Call::One("c1".into())]);
        h.targets.send_replace(None);
        settle().await;
        h.tx.send("c4".into()).await.expect("send");
        past_window().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        settle().await;
        assert_eq!(recorder.calls(), vec![Call::One("c1".into())]);
        assert_eq!(h.stats.targeted.load(Ordering::Relaxed), 0);
        h.task.abort();
    }

    #[test]
    fn a_failure_streak_warns_on_the_first_failure_and_every_tenth() {
        let mut streak = FailureStreak::default();
        let warned: Vec<u32> = (0..25)
            .map(|_| streak.failed())
            .filter(|n| FailureStreak::reports(*n))
            .collect();
        assert_eq!(warned, vec![1, 10, 20]);
        assert_eq!(streak.succeeded(), 25);
        // A new streak warns again at once.
        assert!(FailureStreak::reports(streak.failed()));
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

    /// Against a real daemon: starting a container reaches the reconciler,
    /// which installs that container's routes, and a container off the
    /// overlay is left alone rather than failing.
    ///
    /// The container shares another container's network namespace, so
    /// Docker emits only `container start` for it (no `network connect`,
    /// which also carries its id): the install can only come from the start.
    #[tokio::test]
    async fn a_real_container_start_reaches_the_reconciler() {
        use bollard::models::{ContainerCreateBody, HostConfig};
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
        let create = |name: String, network_mode: String| {
            let docker = docker.clone();
            async move {
                docker
                    .create_container(
                        Some(CreateContainerOptionsBuilder::new().name(&name).build()),
                        ContainerCreateBody {
                            image: Some(image.into()),
                            cmd: Some(vec!["sleep".into(), "30".into()]),
                            host_config: Some(HostConfig {
                                network_mode: Some(network_mode),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    )
                    .await
            }
        };
        let holder = create(format!("{name}-netns"), "none".into())
            .await
            .expect("create the netns holder");
        let created = match create(name.clone(), format!("container:{}", holder.id)).await {
            Ok(created) => created,
            Err(e) => {
                let _ = docker
                    .remove_container(
                        &holder.id,
                        Some(RemoveContainerOptionsBuilder::new().force(true).build()),
                    )
                    .await;
                panic!("create the test container: {e}");
            }
        };
        let holder_started = docker
            .start_container(
                &holder.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await;

        let recorder = Arc::new(Recorder::default());
        let (tx, rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let (_targets, targets_rx) = watch::channel(Some(target()));
        let missed = Arc::new(Notify::new());
        let stats = Arc::new(RouteEventStats::default());
        let forward = tokio::spawn(forward_events(
            docker.clone(),
            tx,
            missed.clone(),
            stats.clone(),
        ));
        let reconciler = tokio::spawn(reconcile(
            recorder.clone(),
            rx,
            targets_rx,
            missed,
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
        let ours = Call::One(created.id.clone());
        let reached = tokio::time::timeout(Duration::from_secs(10), async {
            while !recorder.calls().contains(&ours) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok();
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
        reconciler.abort();
        for id in [&created.id, &holder.id] {
            let _ = docker
                .remove_container(
                    id,
                    Some(RemoveContainerOptionsBuilder::new().force(true).build()),
                )
                .await;
        }
        holder_started.expect("start the netns holder");
        started.expect("start the test container");
        assert!(
            reached,
            "the start of {} reached the reconciler, which installed its routes",
            created.id
        );
        assert_eq!(
            outcome.expect("inspect works"),
            ContainerRoutes::NotOnOverlay
        );
    }
}
