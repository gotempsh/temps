// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One per-project budget for creating `visitor` rows from client-supplied
//! ids, shared by every ingest path that creates them on a lookup miss
//! (events and Speed samples), so no path is a way around it.
//!
//! A budget slot is charged once per visitor id within the window. A first
//! page view and its Speed sample usually miss the same visitor at the same
//! time; both upserts converge on one row, so the second request must not
//! spend a second slot, and must not be refused for a visitor the first one
//! was admitted to create.

use dashmap::DashMap;
use std::collections::hash_map::RandomState;
use std::future::Future;
use std::hash::BuildHasher;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Cap on new `visitor` rows created per project per minute via a lookup
/// miss. Before ADR-040, `visitor_id` only ever came from a server-issued
/// cookie, so row creation was bounded by real traffic. On the keyed path it
/// is a client-supplied string, so an attacker within their ingest key's own
/// request-rate budget could still mint one new `visitor` row per request
/// forever by varying it; this bounds that growth independent of, and in
/// addition to, the ingest key's rate limit. Keyed by `project_id` (bounded
/// cardinality) rather than by key or IP, so it caps total storage growth per
/// project regardless of how many ingest keys or paths target it.
pub const MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE: i32 = 120;

const WINDOW: Duration = Duration::from_secs(60);

/// Called when the cap refuses, before the caller re-reads the visitor.
/// Only tests set it, to land another path's row in exactly that gap.
type RefusalHook = Arc<dyn Fn(i32) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Per project, the visitor ids admitted within the window: when, and a
/// hash of the id. Sharded, so projects on different shards never wait on
/// each other, and no lock is held across an await.
type Admissions = DashMap<i32, Vec<(Instant, u64)>>;

/// The shared budget behind [`MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE`].
/// Cloning shares the budget: every clone counts against the same window.
///
/// Memory: per project, at most `MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE`
/// admissions (an instant and a 64-bit hash of the visitor id), since an
/// admission is only recorded while the window has room. Consulted only on
/// a visitor lookup miss, never per request, and then only one project's
/// shard, held for a scan of at most that many entries.
#[derive(Clone)]
pub struct VisitorCreationCap {
    admissions: Arc<Admissions>,
    hasher: Arc<RandomState>,
    refusal_hook: Option<RefusalHook>,
}

impl std::fmt::Debug for VisitorCreationCap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VisitorCreationCap").finish_non_exhaustive()
    }
}

impl Default for VisitorCreationCap {
    fn default() -> Self {
        Self {
            admissions: Arc::default(),
            hasher: Arc::new(RandomState::new()),
            refusal_hook: None,
        }
    }
}

impl VisitorCreationCap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a `visitor` row for `visitor_id` may be created in
    /// `project_id` now. The first admission of a visitor id in the window
    /// counts against the project's budget; asking again for the same id
    /// within the window (another ingest path racing the same first visit)
    /// is admitted without spending another slot.
    pub async fn allow(&self, project_id: i32, visitor_id: &str) -> bool {
        let key = self.hasher.hash_one(visitor_id);
        let now = Instant::now();
        let allowed = {
            let mut window = self.admissions.entry(project_id).or_default();
            window.retain(|(at, _)| now.duration_since(*at) < WINDOW);
            if window.iter().any(|(_, admitted)| *admitted == key) {
                true
            } else if window.len() >= MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE as usize {
                false
            } else {
                window.push((now, key));
                true
            }
        };
        if !allowed {
            if let Some(hook) = &self.refusal_hook {
                hook(project_id).await;
            }
        }
        allowed
    }

    /// Test seam: run `hook` each time the cap refuses, before the caller
    /// re-reads the visitor, to simulate another path creating the row in
    /// that gap.
    #[doc(hidden)]
    pub fn with_refusal_hook<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(i32) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.refusal_hook = Some(Arc::new(move |project_id| Box::pin(hook(project_id))));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[tokio::test]
    async fn clones_share_one_budget_per_project() {
        let events = VisitorCreationCap::new();
        let speed = events.clone();
        for n in 0..MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE {
            assert!(events.allow(1, &format!("visitor-{n}")).await);
        }
        assert!(
            !speed.allow(1, "one-more").await,
            "a clone must see the budget the other path used up"
        );
        assert!(
            speed.allow(2, "one-more").await,
            "another project has its own budget"
        );
    }

    /// A first page view and its Speed sample both miss the same visitor.
    /// Whichever asks second is admitted for that visitor without a second
    /// slot, even when the first took the last one.
    #[tokio::test]
    async fn the_same_visitor_is_charged_once_across_paths() {
        let events = VisitorCreationCap::new();
        let speed = events.clone();
        for n in 0..MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE - 1 {
            assert!(events.allow(1, &format!("visitor-{n}")).await);
        }
        assert!(speed.allow(1, "shared").await, "the last slot");
        assert!(
            events.allow(1, "shared").await,
            "the page view of the visitor the Speed sample was admitted for"
        );
        assert!(
            !events.allow(1, "someone-else").await,
            "the budget is spent; the repeat did not free or take a slot"
        );
    }

    /// Callers racing on several projects at once: each project admits
    /// exactly its budget, whichever shard it is on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_callers_admit_exactly_the_budget_per_project() {
        let cap = VisitorCreationCap::new();
        let mut tasks = Vec::new();
        for project_id in 1..=4 {
            for n in 0..MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE * 2 {
                let cap = cap.clone();
                tasks.push(tokio::spawn(async move {
                    (
                        project_id,
                        cap.allow(project_id, &format!("visitor-{n}")).await,
                    )
                }));
            }
        }
        let mut admitted = HashMap::new();
        for task in tasks {
            let (project_id, allowed) = task.await.expect("task");
            if allowed {
                *admitted.entry(project_id).or_insert(0) += 1;
            }
        }
        for project_id in 1..=4 {
            assert_eq!(
                admitted.get(&project_id),
                Some(&MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE),
                "project {project_id}"
            );
        }
    }

    #[tokio::test]
    async fn a_repeat_does_not_spend_a_slot() {
        let cap = VisitorCreationCap::new();
        for _ in 0..3 {
            assert!(cap.allow(1, "same").await);
        }
        for n in 0..MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE - 1 {
            assert!(
                cap.allow(1, &format!("visitor-{n}")).await,
                "slot {n} was not taken by the repeats"
            );
        }
        assert!(!cap.allow(1, "over").await);
    }

    #[tokio::test]
    async fn the_refusal_hook_runs_only_on_refusal() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let cap = VisitorCreationCap::new().with_refusal_hook(move |_| {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        for n in 0..MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE {
            assert!(cap.allow(1, &format!("visitor-{n}")).await);
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!cap.allow(1, "over").await);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
