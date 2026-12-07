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
//! it listed its containers, never by when they arrived: a report no newer
//! than the newest one already taken for its node (an HTTP retry of it, or
//! one that lost a race to the lock) is dropped, and a newer one replaces
//! the one waiting. So an older report never runs after a newer one. A
//! report from an agent that does not stamp its reports is ordered by
//! arrival, and handed on with its receipt time
//! ([`ObservationOrder::Received`]), which never outranks a stamp. Memory is bounded by the number of nodes times one
//! report, itself bounded by
//! [`super::node_service::MAX_REPORTED_OVERLAY_ADDRESSES`], plus one stamp
//! per node.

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

/// The queue's state, under one lock.
#[derive(Default)]
struct State {
    /// Per node with a follow running: the newest report waiting after it.
    running: HashMap<i32, Option<Received>>,
    /// Per node: the stamp of the newest report taken (followed, or left
    /// waiting). One per node that ever sent a stamped report.
    newest: HashMap<i32, ObservationStamp>,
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
    /// the newest report taken for the node; otherwise starts the node's
    /// task when none runs, else leaves it as the report followed next, in
    /// place of the older one waiting. An empty report still replaces a
    /// waiting one (the containers it named were stopped since), and starts
    /// nothing on its own.
    pub fn submit(&self, node_id: i32, observed: Report, stamp: Option<ObservationStamp>) {
        {
            let mut state = lock(&self.state);
            if let Some(stamp) = &stamp {
                if let Some(newest) = state.newest.get(&node_id) {
                    if !stamp.is_newer_than(newest) {
                        debug!(
                            node_id,
                            boot = %stamp.boot,
                            seq = stamp.seq,
                            newest_seq = newest.seq,
                            "dropping an overlay address report no newer than one already taken \
                             for the node (a resent heartbeat)"
                        );
                        return;
                    }
                }
                state.newest.insert(node_id, stamp.clone());
            }
            let observed = (observed, ObservationOrder::of(stamp, chrono::Utc::now()));
            if let Some(waiting) = state.running.get_mut(&node_id) {
                *waiting = Some(observed);
                return;
            }
            if observed.0.is_empty() {
                return;
            }
            state.running.insert(node_id, None);
            drop(state);
            self.start(node_id, observed);
        }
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
                follow(follower.as_ref(), node_id, &observed.0, &observed.1).await;
                match slot.next_report() {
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
    /// The report waiting for this node, or `None` after releasing the
    /// node: both under the lock, so a report submitted meanwhile is
    /// either taken here or starts a new task, never lost.
    fn next_report(&mut self) -> Option<Received> {
        let mut state = lock(&self.state);
        if let Some(next) = state.running.get_mut(&self.node_id).and_then(Option::take) {
            return Some(next);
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

async fn follow(
    follower: &dyn ServiceAddressFollower,
    node_id: i32,
    observed: &[(String, IpAddr)],
    order: &ObservationOrder,
) {
    match tokio::time::timeout(
        FOLLOW_DEADLINE,
        follower.follow_service_addresses(node_id, observed, order),
    )
    .await
    {
        Ok(Ok(_)) => {}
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
