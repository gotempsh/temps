// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The per-project budgets for creating `visitor` rows on a lookup miss,
//! shared by every ingest path that creates them (events and Speed samples),
//! so no path is a way around them.
//!
//! There are two ([`VisitorBudget`]): a small one for ids a client can
//! choose freely, and a second one, as large as the ingest rate limit, for
//! the ids the server derives for a cookieless project reached on its own
//! host. Nothing else creates that project's visitors (the proxy sets no
//! cookie and writes no row for it), so the small budget would leave every
//! first visit beyond it out of the visitor counts.
//!
//! The rest of this describes the client budget.
//!
//! A budget slot is charged once per visitor id within the window. A first
//! page view and its Speed sample usually miss the same visitor at the same
//! time; both upserts converge on one row, so the second request must not
//! spend a second slot, and must not be refused for a visitor the first one
//! was admitted to create.
//!
//! Ingest calls this on every visitor lookup miss, so it takes no lock: the
//! project table is an [`ArcSwap`] copied only when a project is first seen,
//! and each project's window is a fixed array of atomic slots claimed with
//! compare-and-swap. Requests for different projects touch disjoint memory.

use arc_swap::ArcSwap;
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::future::Future;
use std::hash::BuildHasher;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use temps_analytics::ingest_keys::IngestBranch;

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

/// Cap on new `visitor` rows created per project per minute from ids the
/// server derived for a request on the project's own host
/// ([`VisitorBudget::DerivedOnOwnHost`]).
///
/// Such an id is a hash of the request's address and user agent, so a client
/// cannot pick it, but one sender can still get a new one per request by
/// changing its user agent. This bounds that at the rate the Host-resolved
/// event ingest already accepts writes for a project
/// (`HOST_RESOLVED_INGEST_RATE_LIMIT_PER_MINUTE`), so no accepted page view of
/// a new visitor is refused its row, and Speed ingest, which has no rate
/// limit of its own on that branch, cannot create rows faster than events
/// can. For comparison, a persistent project's rows come from the proxy, one
/// per visitor it serves, with no cap.
///
/// Counted per creation, not per visitor id: a first page view and its Speed
/// sample that both miss the row are charged twice. With a budget this far
/// above real traffic that only matters under a flood, where it leaves room
/// for at least half as many visitors.
pub const MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE: u32 = 6_000;

/// The budget a `visitor` row created on a lookup miss is charged to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisitorBudget {
    /// [`MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE`]: the visitor id came from
    /// the client (sent, or presented in a cookie), or the request carried
    /// an ingest key. Keyed traffic stays here whatever the project's
    /// identity mode: this is the budget that has always bounded it.
    #[default]
    Client,
    /// [`MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE`]: the server
    /// derived the id from the request (address, user agent and the day's
    /// salt) for a cookieless project reached on its own host, where ingest
    /// is the only creator of visitor rows.
    DerivedOnOwnHost,
}

impl VisitorBudget {
    /// The budget for the id the server derived for a cookieless project's
    /// request on `branch`.
    pub fn for_derived_id(branch: IngestBranch) -> Self {
        if branch.is_keyed() {
            Self::Client
        } else {
            Self::DerivedOnOwnHost
        }
    }
}

const SLOTS: usize = MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE as usize;

/// Window length in whole seconds.
const WINDOW_SECS: u32 = 60;

/// Called when the cap refuses, before the caller re-reads the visitor.
/// Only tests set it, to land another path's row in exactly that gap.
type RefusalHook = Arc<dyn Fn(i32) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// One project's window: each slot is empty (0) or an admission packed as
/// `(second it was admitted, counted from 1) << 32 | 32-bit visitor-id hash`.
/// A slot whose second is a full window old is free again.
///
/// `derived` is the other budget's fixed-window counter, packed as
/// `(minute since start) << 32 | rows admitted in that minute`.
struct Window {
    slots: [AtomicU64; SLOTS],
    derived: AtomicU64,
}

impl Window {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| AtomicU64::new(0)),
            derived: AtomicU64::new(0),
        }
    }
}

fn pack(second: u32, key: u32) -> u64 {
    (u64::from(second) << 32) | u64::from(key)
}

/// The visitor-id hash of a slot admitted within the window, if any.
fn live_key(slot: u64, now: u32) -> Option<u32> {
    let second = (slot >> 32) as u32;
    (second != 0 && now.saturating_sub(second) < WINDOW_SECS).then_some(slot as u32)
}

/// The shared budgets behind [`MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE`] and
/// [`MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE`].
/// Cloning shares them: every clone counts against the same windows.
///
/// Memory: one fixed window of `MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE`
/// 8-byte slots plus one 8-byte counter (968 bytes) per project that has had
/// a visitor lookup miss since start, allocated on its first miss. Admissions
/// beyond a budget are refused, never queued, so it cannot grow with traffic.
///
/// A visitor id is identified by a 32-bit keyed hash. Two ids that collide
/// within one window share a slot; with at most 120 live admissions that
/// admits an unseen visitor free about once in 36 million, and the key is
/// per process, so a client cannot aim for it.
#[derive(Clone)]
pub struct VisitorCreationCap {
    projects: Arc<ArcSwap<HashMap<i32, Arc<Window>>>>,
    hasher: Arc<RandomState>,
    epoch: Instant,
    refusal_hook: Option<RefusalHook>,
    /// Test seam: runs after an admission scanned its window and before it
    /// claims a slot.
    #[cfg(test)]
    claim_pause: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for VisitorCreationCap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VisitorCreationCap").finish_non_exhaustive()
    }
}

impl Default for VisitorCreationCap {
    fn default() -> Self {
        Self {
            projects: Arc::default(),
            hasher: Arc::new(RandomState::new()),
            epoch: Instant::now(),
            refusal_hook: None,
            #[cfg(test)]
            claim_pause: None,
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
        self.allow_within(VisitorBudget::Client, project_id, visitor_id)
            .await
    }

    /// [`Self::allow`] against `budget`. The derived-id budget counts each
    /// creation in a fixed one-minute window; see
    /// [`MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE`].
    pub async fn allow_within(
        &self,
        budget: VisitorBudget,
        project_id: i32,
        visitor_id: &str,
    ) -> bool {
        let allowed = match budget {
            VisitorBudget::Client => self.admit(project_id, visitor_id, self.now()),
            VisitorBudget::DerivedOnOwnHost => self.admit_derived(project_id, self.now()),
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

    /// Seconds since this budget was created, counted from 1 so that 0 marks
    /// an empty slot.
    fn now(&self) -> u32 {
        u32::try_from(self.epoch.elapsed().as_secs())
            .unwrap_or(u32::MAX - 1)
            .saturating_add(1)
    }

    fn window(&self, project_id: i32) -> Arc<Window> {
        if let Some(window) = self.projects.load().get(&project_id) {
            return Arc::clone(window);
        }
        // First miss for this project since start: copy the table once. A
        // concurrent first miss for the same project keeps whichever window
        // landed first.
        let fresh = Arc::new(Window::new());
        let previous = self.projects.rcu(|table| {
            if table.contains_key(&project_id) {
                Arc::clone(table)
            } else {
                let mut next = HashMap::clone(table);
                next.insert(project_id, Arc::clone(&fresh));
                Arc::new(next)
            }
        });
        previous.get(&project_id).map_or(fresh, Arc::clone)
    }

    /// Count one more row against the derived-id budget of the minute `now`
    /// is in, unless that minute is full. Lock-free: a lost compare-and-swap
    /// is another request's admission, so the loop ends within the budget.
    ///
    /// The stored minute only moves forward. A request that read the clock
    /// just before the minute turned and lost the processor is charged to the
    /// minute already running; writing its own, older minute would erase that
    /// minute's count and let the next request start it again from zero.
    fn admit_derived(&self, project_id: i32, now: u32) -> bool {
        let requested = now / WINDOW_SECS;
        let window = self.window(project_id);
        let counter = &window.derived;
        let mut current = counter.load(Ordering::SeqCst);
        loop {
            let stored = (current >> 32) as u32;
            let (minute, admitted) = if stored >= requested {
                (stored, current as u32)
            } else {
                (requested, 0)
            };
            if admitted >= MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE {
                return false;
            }
            match counter.compare_exchange_weak(
                current,
                pack(minute, admitted + 1),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    fn admit(&self, project_id: i32, visitor_id: &str, now: u32) -> bool {
        let key = self.hasher.hash_one(visitor_id) as u32;
        let window = self.window(project_id);
        let slots = &window.slots;
        // Every lost compare-and-swap is another request's admission or
        // release, so this ends; it is bounded anyway, and a request that
        // keeps losing is refused rather than spinning.
        for _ in 0..SLOTS {
            let mut free = None;
            for (index, slot) in slots.iter().enumerate() {
                let value = slot.load(Ordering::SeqCst);
                match live_key(value, now) {
                    Some(admitted) if admitted == key => return true,
                    Some(_) => {}
                    None if free.is_none() => free = Some((index, value)),
                    None => {}
                }
            }
            let Some((index, seen)) = free else {
                return false;
            };
            #[cfg(test)]
            if let Some(pause) = &self.claim_pause {
                pause();
            }
            let mine = pack(now, key);
            if slots[index]
                .compare_exchange(seen, mine, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                continue;
            }
            // Two requests for one visitor can both miss it above and both
            // claim a slot. The lowest claimed slot stands: release this one
            // if a lower one exists, and clear any higher one. Every pair of
            // claimants sees at least one of the other's writes, so exactly
            // one slot remains charged.
            for (other, slot) in slots.iter().enumerate() {
                if other == index {
                    continue;
                }
                let value = slot.load(Ordering::SeqCst);
                if live_key(value, now) != Some(key) {
                    continue;
                }
                if other < index {
                    let _ =
                        slots[index].compare_exchange(mine, 0, Ordering::SeqCst, Ordering::SeqCst);
                    return true;
                }
                let _ = slot.compare_exchange(value, 0, Ordering::SeqCst, Ordering::SeqCst);
            }
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn charged(cap: &VisitorCreationCap, project_id: i32, now: u32) -> usize {
        cap.window(project_id)
            .slots
            .iter()
            .filter(|slot| live_key(slot.load(Ordering::SeqCst), now).is_some())
            .count()
    }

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
        let mut admitted = std::collections::HashMap::new();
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

    #[test]
    fn a_slot_frees_once_its_admission_leaves_the_window() {
        let cap = VisitorCreationCap::new();
        for n in 0..MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE {
            assert!(cap.admit(1, &format!("visitor-{n}"), 1));
        }
        assert!(!cap.admit(1, "over", WINDOW_SECS));
        assert!(
            cap.admit(1, "over", WINDOW_SECS + 1),
            "the first minute's admissions have expired"
        );
        assert!(
            cap.admit(1, "visitor-0", WINDOW_SECS + 1),
            "an expired visitor is a new admission"
        );
        assert_eq!(charged(&cap, 1, WINDOW_SECS + 1), 2);
    }

    /// An admission in progress for one project, stalled at the point where
    /// a lock would be held, must not hold up another project's. A shared
    /// lock around the admission makes the second project wait here.
    #[test]
    fn another_projects_admission_does_not_wait_for_this_one() {
        let (paused_tx, paused_rx) = mpsc::channel::<()>();
        let (resume_tx, resume_rx) = mpsc::channel::<()>();
        let resume_rx = Arc::new(std::sync::Mutex::new(resume_rx));
        let shared = VisitorCreationCap::new();
        let mut stalled = shared.clone();
        stalled.claim_pause = Some(Arc::new(move || {
            let _ = paused_tx.send(());
            let _ = resume_rx
                .lock()
                .map(|rx| rx.recv_timeout(Duration::from_secs(30)));
        }));

        let first = std::thread::spawn(move || stalled.admit(1, "first-project-visitor", 1));
        paused_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the first admission reached its claim");

        let (done_tx, done_rx) = mpsc::channel();
        let other = shared.clone();
        std::thread::spawn(move || {
            let _ = done_tx.send(other.admit(2, "second-project-visitor", 1));
        });
        let result = done_rx.recv_timeout(Duration::from_secs(5));
        let _ = resume_tx.send(());
        assert_eq!(
            result,
            Ok(true),
            "project 2's admission finished while project 1's was in progress"
        );
        assert!(first.join().expect("first admission"));
    }

    /// Two requests for one visitor both miss it and claim different slots:
    /// the first, at a second boundary, sees an old admission as expired and
    /// takes its slot, while the second, still a second earlier, sees that
    /// slot live and takes the next one. Only one stays charged.
    #[test]
    fn simultaneous_claims_for_one_visitor_spend_one_slot() {
        let now = WINDOW_SECS + 1;
        let shared = VisitorCreationCap::new();
        assert!(shared.admit(1, "expiring-visitor", 1), "slot 0");

        let (paused_tx, paused_rx) = mpsc::channel::<()>();
        let (resume_tx, resume_rx) = mpsc::channel::<()>();
        let resume_rx = Arc::new(std::sync::Mutex::new(resume_rx));
        let mut first = shared.clone();
        first.claim_pause = Some(Arc::new(move || {
            let _ = paused_tx.send(());
            let _ = resume_rx
                .lock()
                .map(|rx| rx.recv_timeout(Duration::from_secs(30)));
        }));
        let first = std::thread::spawn(move || first.admit(1, "racing-visitor", now));
        paused_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the first request chose the expired slot");

        assert!(
            shared.admit(1, "racing-visitor", now - 1),
            "the second request claims the next slot"
        );
        let _ = resume_tx.send(());
        assert!(first.join().expect("first request"));

        assert_eq!(charged(&shared, 1, now), 1, "one visitor, one slot");
        for n in 0..MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE - 1 {
            assert!(
                shared.admit(1, &format!("visitor-{n}"), now),
                "slot {n} is still free"
            );
        }
        assert!(!shared.admit(1, "over", now));
    }

    /// Many threads admitting overlapping visitors at once never charge more
    /// than the budget, and every admitted visitor holds exactly one slot.
    #[test]
    fn concurrent_admissions_keep_the_budget_and_one_slot_per_visitor() {
        let cap = VisitorCreationCap::new();
        let handles: Vec<_> = (0..8)
            .map(|thread| {
                let cap = cap.clone();
                std::thread::spawn(move || {
                    let mut admitted = Vec::new();
                    for n in 0..300 {
                        // Every thread asks for the same ids in a different order.
                        let id = format!("visitor-{}", (n * 7 + thread * 37) % 300);
                        if cap.admit(1, &id, 1) {
                            admitted.push(id);
                        }
                    }
                    admitted
                })
            })
            .collect();
        let mut admitted = std::collections::HashSet::new();
        for handle in handles {
            admitted.extend(handle.join().expect("admissions"));
        }
        assert!(
            admitted.len() <= SLOTS,
            "never more visitors than the budget"
        );
        let charged = charged(&cap, 1, 1);
        let keys: std::collections::HashSet<u32> = cap
            .window(1)
            .slots
            .iter()
            .filter_map(|slot| live_key(slot.load(Ordering::SeqCst), 1))
            .collect();
        assert_eq!(keys.len(), charged, "no visitor holds two slots");
        for id in &admitted {
            assert!(
                keys.contains(&(cap.hasher.hash_one(id.as_str()) as u32)),
                "admitted {id} holds a slot"
            );
        }
    }

    const DERIVED: VisitorBudget = VisitorBudget::DerivedOnOwnHost;

    /// A cookieless project's visitors on its own host are created by ingest
    /// alone, so they must not share the small budget for ids a client picks:
    /// a spike of first visits would be left out of the visitor counts.
    #[tokio::test]
    async fn derived_ids_are_not_charged_to_the_client_budget() {
        let cap = VisitorCreationCap::new();
        for n in 0..MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE {
            assert!(cap.allow(1, &format!("client-{n}")).await);
        }
        assert!(!cap.allow(1, "one-more-client").await);
        for n in 0..(MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE * 3) {
            assert!(
                cap.allow_within(DERIVED, 1, &format!("derived-{n}")).await,
                "derived visitor {n} of a minute's spike"
            );
        }
        // And the other way round: derived rows leave the client budget alone.
        let other = VisitorCreationCap::new();
        for n in 0..(MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE * 3) {
            assert!(
                other
                    .allow_within(DERIVED, 1, &format!("derived-{n}"))
                    .await
            );
        }
        assert!(other.allow(1, "client").await);
        assert_eq!(charged(&other, 1, other.now()), 1);
    }

    #[test]
    fn the_derived_budget_is_bounded_per_project_and_minute() {
        let cap = VisitorCreationCap::new();
        for n in 0..MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE {
            assert!(cap.admit_derived(1, 1), "derived row {n}");
        }
        assert!(!cap.admit_derived(1, 1), "the minute is full");
        assert!(
            !cap.admit_derived(1, WINDOW_SECS - 1),
            "still the same minute"
        );
        assert!(
            cap.admit_derived(2, 1),
            "another project has its own budget"
        );
        assert!(cap.admit_derived(1, WINDOW_SECS), "the next minute");
        // A clone is the other ingest path: it sees the same count.
        let speed = cap.clone();
        for _ in 1..MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE {
            assert!(speed.admit_derived(1, WINDOW_SECS));
        }
        assert!(!cap.admit_derived(1, WINDOW_SECS));
    }

    /// A request that read the clock in the minute before, and reaches the
    /// counter after newer requests began the next one, must not reset it:
    /// that would hand the running minute a second budget.
    #[test]
    fn a_request_from_the_minute_before_does_not_erase_the_running_minutes_count() {
        let cap = VisitorCreationCap::new();
        let running = 2 * WINDOW_SECS;
        let stale = running - 1;
        for n in 0..10 {
            assert!(cap.admit_derived(1, running), "derived row {n}");
        }
        assert!(
            cap.admit_derived(1, stale),
            "the late request is charged to the running minute"
        );
        for n in 11..MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE {
            assert!(cap.admit_derived(1, running), "derived row {n}");
        }
        assert!(
            !cap.admit_derived(1, running),
            "the running minute is full, the late request included"
        );
        assert!(
            !cap.admit_derived(1, stale),
            "a late request finds the running minute full"
        );
        assert!(
            !cap.admit_derived(1, running),
            "and leaves it full for the requests after it"
        );
        assert!(
            cap.admit_derived(1, running + WINDOW_SECS),
            "the next minute"
        );
    }

    /// Every page view the Host-resolved ingest accepts can be a new
    /// visitor's first; a smaller budget would refuse rows to accepted events.
    #[test]
    fn the_derived_budget_covers_every_event_host_ingest_accepts_in_a_minute() {
        assert_eq!(
            MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE,
            crate::handlers::HOST_RESOLVED_INGEST_RATE_LIMIT_PER_MINUTE
        );
    }

    /// Keyed traffic keeps the budget that always bounded it, also when the
    /// project is cookieless and the server derives its ids.
    #[test]
    fn a_derived_id_is_charged_by_the_branch_it_arrived_on() {
        assert_eq!(
            VisitorBudget::for_derived_id(IngestBranch::HostResolved),
            VisitorBudget::DerivedOnOwnHost
        );
        for cross_origin in [false, true] {
            assert_eq!(
                VisitorBudget::for_derived_id(IngestBranch::Keyed { cross_origin }),
                VisitorBudget::Client
            );
        }
    }

    #[tokio::test]
    async fn a_refused_derived_id_runs_the_refusal_hook() {
        let (seen, refusals) = mpsc::channel();
        let cap = VisitorCreationCap::new().with_refusal_hook(move |project_id| {
            let seen = seen.clone();
            async move {
                let _ = seen.send(project_id);
            }
        });
        for _ in 0..MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE {
            assert!(cap.allow_within(DERIVED, 4, "derived").await);
        }
        assert!(refusals.try_recv().is_err(), "nothing was refused yet");
        assert!(!cap.allow_within(DERIVED, 4, "derived").await);
        assert_eq!(refusals.try_recv(), Ok(4));
    }

    #[test]
    fn concurrent_derived_admissions_never_exceed_the_budget() {
        let cap = VisitorCreationCap::new();
        let per_thread = MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE / 4;
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let cap = cap.clone();
                std::thread::spawn(move || {
                    (0..per_thread).filter(|_| cap.admit_derived(1, 1)).count()
                })
            })
            .collect();
        let admitted: usize = handles
            .into_iter()
            .map(|handle| handle.join().expect("admissions"))
            .sum();
        assert_eq!(
            admitted, MAX_NEW_DERIVED_VISITORS_PER_PROJECT_PER_MINUTE as usize,
            "eight threads asked for twice the budget"
        );
    }
}
