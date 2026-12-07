// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Follows each node's standalone service addresses off the heartbeat.
//!
//! A heartbeat that reports its containers' overlay addresses hands them to
//! [`StandaloneAddressQueue::submit`], which returns at once. The follow
//! (storing a moved address, republishing the service's DNS record, raising
//! its drift alarm) runs in a background task, so the heartbeat's own
//! deadline never cancels it halfway: a record moved is always followed by
//! its alarm.
//!
//! At most one task per node, and at most one report waiting per node.
//! Reports are ordered by the [`ObservationStamp`] the agent gave them when
//! it listed its containers, never by when they arrived. A report no newer
//! than the newest one followed to the end for its node (an HTTP retry of
//! it) is dropped. One that arrives while the node is followed waits, in
//! place of the report waiting, only when its order may replace that one's
//! ([`ObservationOrder::may_replace`]): a stamp replaces a stamp no newer
//! and any receipt time, a receipt time replaces only an earlier receipt
//! time. So an older report never runs after a newer one, and an unstamped
//! heartbeat delayed through an agent upgrade never displaces a stamped
//! report. A report whose follow failed is not done: the agent's resend of
//! it is followed again, and one resent while it is still being followed
//! waits, dropped if that follow succeeds. A report from an agent that does
//! not stamp its reports is ordered by arrival, and handed on with its
//! receipt time ([`ObservationOrder::Received`]), which never outranks a
//! stamp. Memory is bounded by the number of nodes times one report, itself
//! bounded by [`super::node_service::MAX_REPORTED_OVERLAY_ADDRESSES`], plus
//! two orders per node.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use temps_dns::ServiceAddressFollower;
use temps_service_protocol::{ObservationOrder, ObservationStamp};
use tracing::{debug, warn};

/// Longest one report is followed before it is given up and the node's
/// next report taken. The follow is database work only (it publishes the
/// reported address without asking the agent); this bounds a stuck
/// database call, so one cannot hold a node's following forever.
const FOLLOW_DEADLINE: Duration = Duration::from_secs(60);

/// One report: `(container name, overlay address)` pairs.
type Report = Vec<(String, IpAddr)>;

/// A report and its order: the stamp its agent gave it, or when it was
/// submitted.
type Received = (Report, ObservationOrder);

/// A node whose reports are being followed.
struct Running {
    /// The order of the report being followed now.
    current: ObservationOrder,
    /// The newest report waiting after it.
    waiting: Option<Received>,
}

/// The queue's state, under one lock.
#[derive(Default)]
struct State {
    /// Per node with a follow running.
    running: HashMap<i32, Running>,
    /// Per node: the stamp of the newest report followed to the end without
    /// error. One per node that ever had a stamped report followed.
    done: HashMap<i32, ObservationStamp>,
}

/// See the [module documentation](self).
pub struct StandaloneAddressQueue {
    follower: Arc<dyn ServiceAddressFollower>,
    state: Arc<Mutex<State>>,
}

impl StandaloneAddressQueue {
    pub fn new(follower: Arc<dyn ServiceAddressFollower>) -> Self {
        Self {
            follower,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// Follow `observed`, which the agent stamped `stamp`, for `node_id` in
    /// the background. Returns at once: drops it when it is no newer than
    /// the newest report followed to the end for the node; otherwise starts
    /// the node's task when none runs, else leaves it as the report followed
    /// next, in place of the one waiting, when its order may replace that
    /// one's (see the [module documentation](self)). An empty report still
    /// replaces a waiting one (the containers it named were stopped since),
    /// and starts nothing on its own.
    pub fn submit(&self, node_id: i32, observed: Report, stamp: Option<ObservationStamp>) {
        let order = ObservationOrder::of(stamp, chrono::Utc::now());
        let mut state = lock(&self.state);
        if let (Some(stamp), Some(done)) = (order.stamp(), state.done.get(&node_id)) {
            if !stamp.is_newer_than(done) {
                debug!(
                    node_id,
                    boot = %stamp.boot,
                    seq = stamp.seq,
                    done_seq = done.seq,
                    "dropping an overlay address report no newer than one already followed for \
                     the node (a resent heartbeat)"
                );
                return;
            }
        }
        if let Some(running) = state.running.get_mut(&node_id) {
            // What may wait is bounded by the report waiting, or, with none,
            // by the one being followed: never an older observation.
            let ahead = running
                .waiting
                .as_ref()
                .map_or(&running.current, |(_, waiting)| waiting);
            if order.may_replace(Some(ahead)) {
                running.waiting = Some((observed, order));
            } else {
                debug!(
                    node_id,
                    "dropping an overlay address report older than the one waiting or being \
                     followed for the node"
                );
            }
            return;
        }
        if observed.is_empty() {
            // Nothing to follow, but it is the newest observation: an older
            // report arriving after it must not be followed.
            if let Some(stamp) = order.stamp() {
                if state
                    .done
                    .get(&node_id)
                    .is_none_or(|done| stamp.is_newer_than(done))
                {
                    state.done.insert(node_id, stamp.clone());
                }
            }
            return;
        }
        state.running.insert(
            node_id,
            Running {
                current: order.clone(),
                waiting: None,
            },
        );
        drop(state);
        self.start(node_id, (observed, order));
    }

    fn start(&self, node_id: i32, observed: Received) {
        let follower = Arc::clone(&self.follower);
        let mut slot = NodeSlot {
            state: Arc::clone(&self.state),
            node_id,
            released: false,
        };
        tokio::spawn(async move {
            let mut observed = observed;
            loop {
                let succeeded = follow(follower.as_ref(), node_id, &observed.0, &observed.1).await;
                match slot.next_report(&observed.1, succeeded) {
                    Some(next) => observed = next,
                    None => break,
                }
            }
        });
    }
}

/// A node's place in [`State::running`], released when its task has
/// nothing left to follow, or when the task ends any other way (a panic),
/// so the node's next report starts a new one.
struct NodeSlot {
    state: Arc<Mutex<State>>,
    node_id: i32,
    released: bool,
}

impl NodeSlot {
    /// After the report ordered `finished` was followed (`succeeded`, or
    /// not): records it as done when it succeeded, then returns the report
    /// waiting for this node, or `None` after releasing the node. All under
    /// the lock, so a report submitted meanwhile is either taken here or
    /// starts a new task, never lost. A waiting report no newer than what is
    /// now done (a resend of the one just followed) is dropped.
    fn next_report(&mut self, finished: &ObservationOrder, succeeded: bool) -> Option<Received> {
        let mut state = lock(&self.state);
        if let (true, Some(stamp)) = (succeeded, finished.stamp()) {
            let newer = state
                .done
                .get(&self.node_id)
                .is_none_or(|done| stamp.is_newer_than(done));
            if newer {
                state.done.insert(self.node_id, stamp.clone());
            }
        }
        let done = state.done.get(&self.node_id).cloned();
        if let Some(running) = state.running.get_mut(&self.node_id) {
            if let Some(next) = running.waiting.take() {
                let superseded = match (next.1.stamp(), &done) {
                    (Some(stamp), Some(done)) => !stamp.is_newer_than(done),
                    _ => false,
                };
                if !superseded {
                    running.current = next.1.clone();
                    return Some(next);
                }
                debug!(
                    node_id = self.node_id,
                    "dropping a resent overlay address report already followed for the node"
                );
            }
        }
        state.running.remove(&self.node_id);
        self.released = true;
        None
    }
}

impl Drop for NodeSlot {
    fn drop(&mut self) {
        if !self.released {
            lock(&self.state).running.remove(&self.node_id);
        }
    }
}

/// The maps are only ever left consistent (each critical section is a
/// check followed by single inserts, takes or removes), so a poisoned lock
/// is still safe to use.
fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Follow one report; whether it was followed to the end without error.
async fn follow(
    follower: &dyn ServiceAddressFollower,
    node_id: i32,
    observed: &[(String, IpAddr)],
    order: &ObservationOrder,
) -> bool {
    match tokio::time::timeout(
        FOLLOW_DEADLINE,
        follower.follow_service_addresses(node_id, observed, order),
    )
    .await
    {
        Ok(Ok(_)) => return true,
        Ok(Err(error)) => warn!(
            node_id,
            %error,
            "could not follow the node's standalone service overlay addresses; its next report \
             is followed again"
        ),
        Err(_) => warn!(
            node_id,
            deadline_secs = FOLLOW_DEADLINE.as_secs(),
            "following the node's standalone service overlay addresses did not finish in time; \
             its next report is followed again"
        ),
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_dns::{ServiceAddressDrift, ServiceAddressFollowError};
    use tokio::sync::Notify;

    /// Records every report it is asked to follow, with its stamp; the
    /// first one waits for `release`, and each takes `takes`.
    struct Recording {
        calls: Mutex<Vec<(Report, ObservationOrder)>>,
        release: Notify,
        takes: Duration,
    }

    impl Recording {
        fn new(takes: Duration) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                release: Notify::new(),
                takes,
            })
        }
        fn calls(&self) -> Vec<Report> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(report, _)| report.clone())
                .collect()
        }
        fn stamps(&self) -> Vec<Option<ObservationStamp>> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(_, order)| order.stamp().cloned())
                .collect()
        }
        fn orders(&self) -> Vec<ObservationOrder> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(_, order)| order.clone())
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl ServiceAddressFollower for Recording {
        async fn follow_service_addresses(
            &self,
            _node_id: i32,
            observed: &[(String, IpAddr)],
            order: &ObservationOrder,
        ) -> Result<Vec<ServiceAddressDrift>, ServiceAddressFollowError> {
            let first = {
                let mut calls = self.calls.lock().unwrap();
                calls.push((observed.to_vec(), order.clone()));
                calls.len() == 1
            };
            if first {
                self.release.notified().await;
            }
            tokio::time::sleep(self.takes).await;
            Ok(Vec::new())
        }
    }

    fn report(ip: &str) -> Report {
        vec![("postgres-appdb".to_string(), ip.parse().unwrap())]
    }

    fn seq(seq: u64) -> Option<ObservationStamp> {
        Some(ObservationStamp {
            boot: "agent-boot-1".to_string(),
            seq,
        })
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    /// Reports that arrive while one is followed collapse to the newest,
    /// followed after it with its own stamp; an older one never runs after
    /// a newer one.
    #[tokio::test(start_paused = true)]
    async fn reports_arriving_while_one_is_followed_collapse_to_the_newest() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"), seq(1));
        settle().await;
        queue.submit(4, report("10.0.4.2"), seq(2));
        queue.submit(4, report("10.0.4.3"), seq(3));
        follower.release.notify_one();
        settle().await;
        assert_eq!(
            follower.calls(),
            vec![report("10.0.4.1"), report("10.0.4.3")]
        );
        assert_eq!(follower.stamps(), vec![seq(1), seq(3)]);

        // Once idle, the node's next report starts a new task.
        queue.submit(4, report("10.0.4.4"), seq(4));
        settle().await;
        assert_eq!(follower.calls().last(), Some(&report("10.0.4.4")));
        assert!(lock(&queue.state).running.is_empty());
    }

    /// Two reports that race for the lock: the older one, taking it last,
    /// does not replace the newer one waiting. The newest is followed.
    #[tokio::test(start_paused = true)]
    async fn an_older_report_that_takes_the_lock_last_does_not_replace_a_newer_one() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"), seq(1));
        settle().await;
        queue.submit(4, report("10.0.4.3"), seq(3));
        queue.submit(4, report("10.0.4.2"), seq(2));
        follower.release.notify_one();
        settle().await;
        assert_eq!(
            follower.calls(),
            vec![report("10.0.4.1"), report("10.0.4.3")]
        );
    }

    /// A heartbeat the agent resent after a failed send carries the stamp it
    /// was first sent with: once a newer report was taken it is dropped,
    /// even after that report's follow has finished.
    #[tokio::test(start_paused = true)]
    async fn a_resent_report_is_dropped_after_a_newer_one() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.2"), seq(5));
        settle().await;
        follower.release.notify_one();
        settle().await;
        queue.submit(4, report("10.0.4.1"), seq(6));
        settle().await;
        assert!(lock(&queue.state).running.is_empty(), "both followed");

        queue.submit(4, report("10.0.4.2"), seq(5));
        queue.submit(4, report("10.0.4.1"), seq(6));
        settle().await;
        assert_eq!(
            follower.calls(),
            vec![report("10.0.4.2"), report("10.0.4.1")],
            "neither resent report is followed again"
        );

        // A restarted agent counts again from 1: its report is taken.
        let restarted = Some(ObservationStamp {
            boot: "agent-boot-2".to_string(),
            seq: 1,
        });
        queue.submit(4, report("10.0.4.7"), restarted.clone());
        settle().await;
        assert_eq!(follower.stamps().last(), Some(&restarted));
    }

    /// An empty report replaces an older one still waiting, so the older
    /// report (naming containers stopped since) is never followed; on an
    /// idle node it starts nothing.
    #[tokio::test(start_paused = true)]
    async fn an_empty_report_replaces_a_waiting_one_and_starts_nothing_alone() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"), seq(1));
        settle().await;
        queue.submit(4, report("10.0.4.2"), seq(2));
        queue.submit(4, Vec::new(), seq(3));
        follower.release.notify_one();
        settle().await;
        assert_eq!(follower.calls(), vec![report("10.0.4.1"), Vec::new()]);

        queue.submit(5, Vec::new(), seq(1));
        settle().await;
        assert_eq!(follower.calls().len(), 2, "nothing started for node 5");
        assert!(lock(&queue.state).running.is_empty());
    }

    /// An empty report on an idle node starts nothing, but it is the newest
    /// observation: a delayed older report (naming a container stopped
    /// since) is not followed after it.
    #[tokio::test(start_paused = true)]
    async fn a_delayed_report_older_than_an_idle_empty_one_is_not_followed() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"), seq(1));
        settle().await;
        follower.release.notify_one();
        settle().await;
        assert!(lock(&queue.state).running.is_empty(), "seq 1 followed");

        queue.submit(4, Vec::new(), seq(3));
        queue.submit(4, report("10.0.4.2"), seq(2));
        settle().await;
        assert_eq!(follower.calls(), vec![report("10.0.4.1")]);
    }

    /// An agent that does not stamp its reports is followed in arrival
    /// order, each handed on with when it was submitted, so an address
    /// stored after that time is not replaced by it.
    #[tokio::test(start_paused = true)]
    async fn unstamped_reports_are_followed_in_arrival_order() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        let before = chrono::Utc::now();
        queue.submit(4, report("10.0.4.1"), None);
        settle().await;
        queue.submit(4, report("10.0.4.3"), None);
        queue.submit(4, report("10.0.4.2"), None);
        let after = chrono::Utc::now();
        follower.release.notify_one();
        settle().await;
        assert_eq!(
            follower.calls(),
            vec![report("10.0.4.1"), report("10.0.4.2")]
        );
        let received: Vec<_> = follower
            .orders()
            .into_iter()
            .map(|order| match order {
                ObservationOrder::Received(at) => at,
                stamped => panic!("an unstamped report was handed on as {stamped:?}"),
            })
            .collect();
        assert!(
            received.windows(2).all(|pair| pair[0] <= pair[1])
                && received.iter().all(|at| (before..=after).contains(at)),
            "{received:?} not within {before}..={after} in order"
        );
    }

    /// During an agent upgrade a delayed unstamped heartbeat can arrive
    /// after a stamped report is waiting: it does not replace it, as the
    /// stamped one is the newer observation. Among unstamped reports the
    /// later arrival still replaces the earlier.
    #[tokio::test(start_paused = true)]
    async fn an_unstamped_report_does_not_replace_a_waiting_stamped_one() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"), None);
        settle().await;
        queue.submit(4, report("10.0.4.2"), seq(2));
        queue.submit(4, report("10.0.4.9"), None);
        follower.release.notify_one();
        settle().await;
        assert_eq!(
            follower.calls(),
            vec![report("10.0.4.1"), report("10.0.4.2")]
        );
        assert_eq!(follower.stamps(), vec![None, seq(2)]);
    }

    /// Fails its first follow, then succeeds; records every report.
    struct FailsFirst {
        calls: Mutex<Vec<Report>>,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl ServiceAddressFollower for FailsFirst {
        async fn follow_service_addresses(
            &self,
            node_id: i32,
            observed: &[(String, IpAddr)],
            _order: &ObservationOrder,
        ) -> Result<Vec<ServiceAddressDrift>, ServiceAddressFollowError> {
            let first = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(observed.to_vec());
                calls.len() == 1
            };
            if first {
                self.release.notified().await;
                return Err(ServiceAddressFollowError::List {
                    node_id,
                    reason: "injected".to_string(),
                });
            }
            Ok(Vec::new())
        }
    }

    /// A report whose follow failed is not taken as done: the agent's resend
    /// of it (its acknowledgement was lost) is followed again. A resend that
    /// arrives while the report is still being followed waits, and is
    /// dropped once that follow succeeds.
    #[tokio::test(start_paused = true)]
    async fn a_report_whose_follow_failed_is_followed_again_when_resent() {
        let follower = Arc::new(FailsFirst {
            calls: Mutex::new(Vec::new()),
            release: Notify::new(),
        });
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.2"), seq(5));
        settle().await;
        follower.release.notify_one();
        settle().await;
        assert!(lock(&queue.state).running.is_empty(), "the follow failed");

        queue.submit(4, report("10.0.4.2"), seq(5));
        settle().await;
        assert_eq!(
            follower.calls.lock().unwrap().clone(),
            vec![report("10.0.4.2"), report("10.0.4.2")],
            "the resent report is followed again"
        );

        // Now done: a further resend is dropped.
        queue.submit(4, report("10.0.4.2"), seq(5));
        settle().await;
        assert_eq!(follower.calls.lock().unwrap().len(), 2);
    }

    /// A resend that arrives while its report is still being followed is
    /// not followed again when that follow succeeds.
    #[tokio::test(start_paused = true)]
    async fn a_resend_during_a_successful_follow_is_not_followed_twice() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.2"), seq(5));
        settle().await;
        queue.submit(4, report("10.0.4.2"), seq(5));
        follower.release.notify_one();
        settle().await;
        assert_eq!(follower.calls(), vec![report("10.0.4.2")]);
        assert!(lock(&queue.state).running.is_empty());
    }

    /// A follow that takes longer than a heartbeat may wait (the agent gives
    /// up after 10 s) still runs to its end: nothing cancels it halfway, so
    /// a record it moved is followed by its alarm.
    #[tokio::test(start_paused = true)]
    async fn a_slow_follow_is_not_cut_short() {
        let follower = Recording::new(Duration::from_secs(15));
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"), seq(1));
        settle().await;
        follower.release.notify_one();
        settle().await;
        assert!(
            lock(&queue.state).running.contains_key(&4),
            "still following"
        );
        tokio::time::sleep(Duration::from_secs(16)).await;
        settle().await;
        assert!(
            lock(&queue.state).running.is_empty(),
            "finished and released"
        );
    }

    /// Each node is followed on its own: one stuck node does not hold
    /// another's reports, and their stamps are not compared.
    #[tokio::test(start_paused = true)]
    async fn a_stuck_node_does_not_hold_another_nodes_reports() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"), seq(9));
        settle().await;
        queue.submit(5, report("10.0.5.1"), seq(1));
        settle().await;
        assert_eq!(
            follower.calls(),
            vec![report("10.0.4.1"), report("10.0.5.1")]
        );
    }
}
