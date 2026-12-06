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
//! At most one task per node, so a node's reports are followed in the order
//! they arrived, and at most one report waiting per node: a report that
//! arrives while one is followed replaces any older one still waiting, so
//! an older report never runs after a newer one. Memory is bounded by the
//! number of nodes times one report, itself bounded by
//! [`super::node_service::MAX_REPORTED_OVERLAY_ADDRESSES`].

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use temps_dns::ServiceAddressFollower;
use tracing::warn;

/// Longest one report is followed before it is given up and the node's
/// next report taken. The follow is database work only (it publishes the
/// reported address without asking the agent); this bounds a stuck
/// database call, so one cannot hold a node's following forever.
const FOLLOW_DEADLINE: Duration = Duration::from_secs(60);

/// One report: `(container name, overlay address)` pairs.
type Report = Vec<(String, IpAddr)>;

/// A report and when it was submitted (received from the node): the
/// follower never stores it over an address observed after that.
type Received = (Report, DateTime<Utc>);

/// Per node with a follow running: the latest report waiting after it.
type Running = HashMap<i32, Option<Received>>;

/// See the [module documentation](self).
pub struct StandaloneAddressQueue {
    follower: Arc<dyn ServiceAddressFollower>,
    running: Arc<Mutex<Running>>,
}

impl StandaloneAddressQueue {
    pub fn new(follower: Arc<dyn ServiceAddressFollower>) -> Self {
        Self {
            follower,
            running: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Follow `observed` for `node_id` in the background. Returns at once:
    /// starts the node's task when none runs, else leaves `observed` as the
    /// report it follows next, in place of any older one waiting. An empty
    /// report still replaces a waiting one (the containers it named were
    /// stopped since), and starts nothing on its own. The report is dated
    /// now, when it was received, however long it then waits.
    pub fn submit(&self, node_id: i32, observed: Report) {
        let observed = (observed, Utc::now());
        {
            let mut running = lock(&self.running);
            if let Some(waiting) = running.get_mut(&node_id) {
                *waiting = Some(observed);
                return;
            }
            if observed.0.is_empty() {
                return;
            }
            running.insert(node_id, None);
        }
        let follower = Arc::clone(&self.follower);
        let mut slot = NodeSlot {
            running: Arc::clone(&self.running),
            node_id,
            released: false,
        };
        tokio::spawn(async move {
            let mut observed = observed;
            loop {
                follow(follower.as_ref(), node_id, &observed.0, observed.1).await;
                match slot.next_report() {
                    Some(next) => observed = next,
                    None => break,
                }
            }
        });
    }
}

/// A node's place in [`StandaloneAddressQueue::running`], released when
/// its task has nothing left to follow, or when the task ends any other way
/// (a panic), so the node's next report starts a new one.
struct NodeSlot {
    running: Arc<Mutex<Running>>,
    node_id: i32,
    released: bool,
}

impl NodeSlot {
    /// The report waiting for this node, or `None` after releasing the
    /// node: both under the lock, so a report submitted meanwhile is
    /// either taken here or starts a new task, never lost.
    fn next_report(&mut self) -> Option<Received> {
        let mut running = lock(&self.running);
        if let Some(next) = running.get_mut(&self.node_id).and_then(Option::take) {
            return Some(next);
        }
        running.remove(&self.node_id);
        self.released = true;
        None
    }
}

impl Drop for NodeSlot {
    fn drop(&mut self) {
        if !self.released {
            lock(&self.running).remove(&self.node_id);
        }
    }
}

/// The map is only ever left consistent (each critical section is a single
/// insert, take or remove), so a poisoned lock is still safe to use.
fn lock(running: &Mutex<Running>) -> MutexGuard<'_, Running> {
    running.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn follow(
    follower: &dyn ServiceAddressFollower,
    node_id: i32,
    observed: &[(String, IpAddr)],
    observed_at: DateTime<Utc>,
) {
    match tokio::time::timeout(
        FOLLOW_DEADLINE,
        follower.follow_service_addresses(node_id, observed, observed_at),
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

    /// Records every report it is asked to follow; the first one waits for
    /// `release`, and each takes `takes`.
    struct Recording {
        calls: Mutex<Vec<Report>>,
        /// `(observed_at, when it was followed)` of each call.
        dated: Mutex<Vec<(DateTime<Utc>, DateTime<Utc>)>>,
        release: Notify,
        takes: Duration,
    }

    impl Recording {
        fn new(takes: Duration) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                dated: Mutex::new(Vec::new()),
                release: Notify::new(),
                takes,
            })
        }
        fn calls(&self) -> Vec<Report> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl ServiceAddressFollower for Recording {
        async fn follow_service_addresses(
            &self,
            _node_id: i32,
            observed: &[(String, IpAddr)],
            observed_at: DateTime<Utc>,
        ) -> Result<Vec<ServiceAddressDrift>, ServiceAddressFollowError> {
            self.dated.lock().unwrap().push((observed_at, Utc::now()));
            let first = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(observed.to_vec());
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

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    /// Reports that arrive while one is followed collapse to the latest,
    /// followed after it; an older one never runs after a newer one.
    #[tokio::test(start_paused = true)]
    async fn reports_arriving_while_one_is_followed_collapse_to_the_latest() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"));
        settle().await;
        queue.submit(4, report("10.0.4.2"));
        let before = Utc::now();
        queue.submit(4, report("10.0.4.3"));
        let after = Utc::now();
        // The waiting report is followed later than it was received.
        std::thread::sleep(std::time::Duration::from_millis(20));
        follower.release.notify_one();
        settle().await;
        assert_eq!(
            follower.calls(),
            vec![report("10.0.4.1"), report("10.0.4.3")]
        );
        // It carries when it was received, not when it was followed.
        let (observed_at, followed_at) = follower.dated.lock().unwrap()[1];
        assert!(
            before <= observed_at && observed_at <= after,
            "{observed_at}"
        );
        assert!(observed_at < followed_at, "{observed_at} < {followed_at}");

        // Once idle, the node's next report starts a new task.
        queue.submit(4, report("10.0.4.4"));
        settle().await;
        assert_eq!(follower.calls().last(), Some(&report("10.0.4.4")));
        assert!(lock(&queue.running).is_empty());
    }

    /// An empty report replaces one still waiting, so the older report
    /// (naming containers stopped since) is never followed; on an idle node
    /// it starts nothing.
    #[tokio::test(start_paused = true)]
    async fn an_empty_report_replaces_a_waiting_one_and_starts_nothing_alone() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"));
        settle().await;
        queue.submit(4, report("10.0.4.2"));
        queue.submit(4, Vec::new());
        follower.release.notify_one();
        settle().await;
        assert_eq!(follower.calls(), vec![report("10.0.4.1"), Vec::new()]);

        queue.submit(5, Vec::new());
        settle().await;
        assert_eq!(follower.calls().len(), 2, "nothing started for node 5");
        assert!(lock(&queue.running).is_empty());
    }

    /// A follow that takes longer than a heartbeat may wait (the agent gives
    /// up after 10 s) still runs to its end: nothing cancels it halfway, so
    /// a record it moved is followed by its alarm.
    #[tokio::test(start_paused = true)]
    async fn a_slow_follow_is_not_cut_short() {
        let follower = Recording::new(Duration::from_secs(15));
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"));
        settle().await;
        follower.release.notify_one();
        settle().await;
        assert!(lock(&queue.running).contains_key(&4), "still following");
        tokio::time::sleep(Duration::from_secs(16)).await;
        settle().await;
        assert!(lock(&queue.running).is_empty(), "finished and released");
    }

    /// Each node is followed on its own: one stuck node does not hold
    /// another's reports.
    #[tokio::test(start_paused = true)]
    async fn a_stuck_node_does_not_hold_another_nodes_reports() {
        let follower = Recording::new(Duration::ZERO);
        let queue = StandaloneAddressQueue::new(follower.clone());
        queue.submit(4, report("10.0.4.1"));
        settle().await;
        queue.submit(5, report("10.0.5.1"));
        settle().await;
        assert_eq!(
            follower.calls(),
            vec![report("10.0.4.1"), report("10.0.5.1")]
        );
    }
}
