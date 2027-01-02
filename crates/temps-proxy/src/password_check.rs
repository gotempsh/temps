// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Checks a posted password against its Argon2 hash off the proxy's threads.
//!
//! One check costs tens of milliseconds of CPU and 19 MiB of memory. Run on
//! a proxy thread it holds up every other connection that thread serves, so
//! a burst of posts to a password form slowed every app behind the proxy.
//! Here a check runs on the blocking pool, a few at a time:
//!
//! - **Concurrency, CPU and memory.** At most [`slots_for`] the host's
//!   cores checks run at once in the whole process, whichever proxy thread
//!   asked: half the cores and never more than [`MAX_SLOTS`], so the proxy
//!   threads keep the rest of the CPU and the checks hold at most
//!   `MAX_SLOTS` x 19 MiB.
//! - **Waiting.** A post waits at most [`MAX_SLOT_WAIT`] for a slot and is
//!   then refused with [`NotChecked::Busy`], which the forms answer with
//!   `503` and `Retry-After`. Nothing queues without limit.
//! - **A slot is never lost.** It belongs to the blocking task and is
//!   released when the check ends: normally, by a panic, or after the
//!   request that asked for it was dropped. A request dropped while it still
//!   waits takes no slot.
//! - **A client that disconnects does not leave the queue.** The proxy keeps
//!   running a request's filter after its client went away, so an abandoned
//!   post waits and is checked like any other. It costs what a post from a
//!   client that stays costs, and its attempt was counted before it waited.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use pingora::http::StatusCode;
use pingora_http::ResponseHeader;
use tokio::sync::Semaphore;
use tracing::warn;

/// Longest time a post waits for a slot before it is refused.
pub(crate) const MAX_SLOT_WAIT: Duration = Duration::from_secs(5);

/// `Retry-After` sent with the refusal, in seconds.
pub(crate) const RETRY_AFTER_SECONDS: &str = "5";

/// Most checks that run at once, however many cores the host has.
pub(crate) const MAX_SLOTS: usize = 4;

/// Why a password was not checked. Neither case says anything about the
/// password, so neither is answered as a wrong guess.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum NotChecked {
    #[error(
        "no password check slot became free within {waited_ms} ms: all {slots} slots are in use"
    )]
    Busy { slots: usize, waited_ms: u64 },
    #[error("the password check task ended without a result: {reason}")]
    Task { reason: String },
}

/// A fixed number of slots for password checks.
pub(crate) struct CheckSlots {
    slots: Arc<Semaphore>,
    slot_count: usize,
    max_wait: Duration,
}

impl CheckSlots {
    /// `slot_count` is raised to one: zero slots would refuse every post.
    pub(crate) fn new(slot_count: usize, max_wait: Duration) -> Self {
        let slot_count = slot_count.max(1);
        Self {
            slots: Arc::new(Semaphore::new(slot_count)),
            slot_count,
            max_wait,
        }
    }

    /// Run `work` on the blocking pool once a slot is free.
    pub(crate) async fn run<T, F>(&self, work: F) -> Result<T, NotChecked>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let slot = match tokio::time::timeout(
            self.max_wait,
            Arc::clone(&self.slots).acquire_owned(),
        )
        .await
        {
            Ok(Ok(slot)) => slot,
            // The semaphore is never closed; a closed one is reported
            // like a full one rather than checked without a slot.
            Ok(Err(_)) | Err(_) => {
                // Not logged here: the caller logs the refusal with the
                // environment or sandbox the post was for.
                return Err(NotChecked::Busy {
                    slots: self.slot_count,
                    waited_ms: u64::try_from(self.max_wait.as_millis()).unwrap_or(u64::MAX),
                });
            }
        };
        tokio::task::spawn_blocking(move || {
            // Held by the task, not by the caller: a caller that goes away
            // cannot free the slot while its check still uses CPU and memory.
            let _slot = slot;
            work()
        })
        .await
        .map_err(|error| NotChecked::Task {
            reason: error.to_string(),
        })
    }

    #[cfg(test)]
    fn free_slots(&self) -> usize {
        self.slots.available_permits()
    }

    /// Take every free slot, as checks in flight would.
    #[cfg(test)]
    pub(crate) fn occupy(&self) -> Vec<tokio::sync::OwnedSemaphorePermit> {
        std::iter::from_fn(|| Arc::clone(&self.slots).try_acquire_owned().ok()).collect()
    }
}

/// Slots for a host with `cores` cores: half of them, between one and
/// [`MAX_SLOTS`].
fn slots_for(cores: usize) -> usize {
    (cores / 2).clamp(1, MAX_SLOTS)
}

static SHARED_SLOTS: LazyLock<CheckSlots> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    CheckSlots::new(slots_for(cores), MAX_SLOT_WAIT)
});

/// Run `work` in one of the process's slots.
async fn in_a_slot<T, F>(work: F) -> Result<T, NotChecked>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    #[cfg(test)]
    if let Some(slots) = test_support::slots_of_this_thread() {
        return slots.run(work).await;
    }
    SHARED_SLOTS.run(work).await
}

/// Whose stored hash a check reads, so a hash that cannot be read is
/// reported with the environment or sandbox it belongs to.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Owner<'a> {
    Environment(i32),
    Sandbox(&'a str),
}

/// Whether `password` matches the Argon2 `hash` of `owner`, checked off this
/// thread. A hash that cannot be read matches nothing, and is logged.
pub(crate) async fn check(
    password: &str,
    hash: &str,
    owner: Owner<'_>,
) -> Result<bool, NotChecked> {
    let password = password.to_owned();
    let hash = hash.to_owned();
    let matched = in_a_slot(move || matches_hash(&password, &hash)).await?;
    Ok(matched.unwrap_or_else(|| {
        match owner {
            Owner::Environment(environment_id) => warn!(
                environment_id,
                "the environment's stored password hash cannot be read; no password matches it"
            ),
            Owner::Sandbox(sandbox) => warn!(
                sandbox,
                "the sandbox's stored password hash cannot be read; no password matches it"
            ),
        }
        false
    }))
}

/// What a form answers when its password could not be checked
/// ([`NotChecked`]): `503`, never cached, with the time to wait.
pub(crate) const BUSY_BODY: &[u8] =
    b"Too many passwords are being checked right now. Try again in a few seconds.\n";

/// The header of that answer.
pub(crate) fn busy_response(request_id: &str) -> pingora::Result<ResponseHeader> {
    let mut response = ResponseHeader::build(StatusCode::SERVICE_UNAVAILABLE, None)?;
    response.insert_header("Retry-After", RETRY_AFTER_SECONDS)?;
    response.insert_header("Cache-Control", "no-store")?;
    response.insert_header("X-Request-ID", request_id)?;
    response.insert_header("Content-Type", "text/plain; charset=utf-8")?;
    response.insert_header("Referrer-Policy", "no-referrer")?;
    response.insert_header("X-Frame-Options", "DENY")?;
    Ok(response)
}

/// The check itself: whether `password` matches, or `None` for a hash that
/// cannot be read. It blocks its thread for the whole Argon2 computation:
/// call it through [`check`].
fn matches_hash(password: &str, hash: &str) -> Option<bool> {
    use argon2::{Argon2, PasswordHash, PasswordVerifier};
    let parsed = PasswordHash::new(hash).ok()?;
    Some(
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
    )
}

/// Lets a test give the current thread its own slots, so it can fill them
/// without touching the ones every other test shares.
#[cfg(test)]
pub(crate) mod test_support {
    use super::CheckSlots;
    use std::cell::RefCell;
    use std::sync::Arc;

    thread_local! {
        static OWN_SLOTS: RefCell<Option<Arc<CheckSlots>>> = const { RefCell::new(None) };
    }

    pub(crate) struct OwnSlots;

    impl Drop for OwnSlots {
        fn drop(&mut self) {
            OWN_SLOTS.with(|own| own.borrow_mut().take());
        }
    }

    /// Checks started from this thread use `slots` until the guard drops.
    pub(crate) fn use_slots(slots: Arc<CheckSlots>) -> OwnSlots {
        OWN_SLOTS.with(|own| *own.borrow_mut() = Some(slots));
        OwnSlots
    }

    pub(super) fn slots_of_this_thread() -> Option<Arc<CheckSlots>> {
        OWN_SLOTS.with(|own| own.borrow().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use argon2::{Argon2, PasswordHasher};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn hash_of(password: &str) -> String {
        Argon2::default()
            .hash_password(password.as_bytes())
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn the_right_password_matches_and_a_wrong_one_does_not() {
        let hash = hash_of("open-sesame");
        let owner = Owner::Environment(7);
        assert_eq!(check("open-sesame", &hash, owner).await, Ok(true));
        assert_eq!(check("open-sesame ", &hash, owner).await, Ok(false));
        assert_eq!(check("", &hash, owner).await, Ok(false));
    }

    #[tokio::test]
    async fn an_unreadable_hash_matches_nothing() {
        assert_eq!(matches_hash("anything", "not-a-hash"), None);
        let owner = Owner::Sandbox("7702c56bfb804b49");
        assert_eq!(check("anything", "not-a-hash", owner).await, Ok(false));
        assert_eq!(check("", "", owner).await, Ok(false));
    }

    /// A proxy thread is a single-threaded runtime. While checks are in
    /// flight, anything else that thread serves must still be answered at
    /// once; with the check inline it waited for every one of them.
    #[tokio::test(flavor = "current_thread")]
    async fn another_request_on_the_same_thread_is_not_held_up_by_sixteen_checks() {
        let hash = hash_of("open-sesame");
        let slots = Arc::new(CheckSlots::new(2, Duration::from_secs(60)));
        let mut checks = Vec::new();
        for _ in 0..16 {
            let slots = Arc::clone(&slots);
            let hash = hash.clone();
            checks.push(tokio::spawn(async move {
                slots.run(move || matches_hash("wrong", &hash)).await
            }));
        }

        // The other request: it only needs its thread for an instant, again
        // and again, for as long as the checks run.
        let burst_started = Instant::now();
        let mut waited = Duration::ZERO;
        let mut slowest = Duration::ZERO;
        while !checks.iter().all(tokio::task::JoinHandle::is_finished) {
            let asked = Instant::now();
            tokio::task::yield_now().await;
            let took = asked.elapsed();
            waited += took;
            slowest = slowest.max(took);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let burst = burst_started.elapsed();
        for check in checks {
            assert_eq!(check.await.unwrap(), Ok(Some(false)));
        }
        // With the checks on this thread it is inside one of them for the
        // whole burst, and that is where the other request waits. Off the
        // thread it gets its turn at once and the time goes to the pauses
        // between turns. Half the burst is far from both, so one slow turn
        // on a busy machine does not decide the test.
        assert!(
            waited * 2 < burst,
            "the other request waited {waited:?} of a {burst:?} burst of checks for its thread \
             (the slowest turn took {slowest:?})"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_more_checks_run_at_once_than_there_are_slots() {
        let slots = Arc::new(CheckSlots::new(3, Duration::from_secs(60)));
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..24 {
            let slots = Arc::clone(&slots);
            let running = Arc::clone(&running);
            let peak = Arc::clone(&peak);
            tasks.push(tokio::spawn(async move {
                slots
                    .run(move || {
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(15));
                        running.fetch_sub(1, Ordering::SeqCst);
                    })
                    .await
            }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), Ok(()));
        }
        assert_eq!(peak.load(Ordering::SeqCst), 3);
        assert_eq!(slots.free_slots(), 3);
    }

    #[tokio::test]
    async fn a_post_is_refused_when_no_slot_frees_in_time() {
        let slots = CheckSlots::new(1, Duration::from_millis(40));
        let held = Arc::clone(&slots.slots).acquire_owned().await.unwrap();

        let started = Instant::now();
        let refused = slots.run(|| true).await;
        assert_eq!(
            refused,
            Err(NotChecked::Busy {
                slots: 1,
                waited_ms: 40
            })
        );
        assert!(started.elapsed() >= Duration::from_millis(40));
        assert!(started.elapsed() < Duration::from_secs(5));

        // The refusal took nothing: once the slot is free, the next post runs.
        drop(held);
        assert_eq!(slots.run(|| true).await, Ok(true));
        assert_eq!(slots.free_slots(), 1);
    }

    #[tokio::test]
    async fn a_waiting_post_runs_as_soon_as_a_slot_frees() {
        let slots = Arc::new(CheckSlots::new(1, Duration::from_secs(60)));
        let held = Arc::clone(&slots.slots).acquire_owned().await.unwrap();
        let waiter = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move { slots.run(|| 7).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        drop(held);
        assert_eq!(waiter.await.unwrap(), Ok(7));
    }

    #[tokio::test]
    async fn a_check_that_panics_gives_its_slot_back() {
        let slots = CheckSlots::new(1, Duration::from_millis(200));
        let failed: Result<(), NotChecked> = slots.run(|| panic!("check blew up")).await;
        assert!(matches!(failed, Err(NotChecked::Task { .. })));
        assert_eq!(slots.free_slots(), 1);
        assert_eq!(slots.run(|| 1).await, Ok(1));
    }

    #[tokio::test]
    async fn a_request_dropped_mid_check_frees_the_slot_only_when_the_check_ends() {
        let slots = Arc::new(CheckSlots::new(1, Duration::from_secs(60)));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let request = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move {
                slots
                    .run(move || {
                        entered_tx.send(()).ok();
                        release_rx.recv().ok();
                    })
                    .await
            })
        };
        tokio::task::spawn_blocking(move || entered_rx.recv())
            .await
            .unwrap()
            .unwrap();

        // The request is dropped; the check it started is not.
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert_eq!(slots.free_slots(), 0, "the check still holds its slot");

        release_tx.send(()).unwrap();
        for _ in 0..200 {
            if slots.free_slots() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(slots.free_slots(), 1);
    }

    #[tokio::test]
    async fn a_request_dropped_while_waiting_takes_no_slot() {
        let slots = Arc::new(CheckSlots::new(1, Duration::from_secs(60)));
        let held = Arc::clone(&slots.slots).acquire_owned().await.unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let waiter = {
            let slots = Arc::clone(&slots);
            let ran = Arc::clone(&ran);
            tokio::spawn(async move {
                slots
                    .run(move || {
                        ran.fetch_add(1, Ordering::SeqCst);
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());

        drop(held);
        assert_eq!(slots.free_slots(), 1);
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_busy_answer_is_a_503_that_is_never_cached_and_says_when_to_retry() {
        let response = busy_response("req-1").unwrap();
        assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
        let header = |name: &str| {
            response
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        assert_eq!(header("retry-after").as_deref(), Some(RETRY_AFTER_SECONDS));
        assert_eq!(header("cache-control").as_deref(), Some("no-store"));
        assert_eq!(header("x-request-id").as_deref(), Some("req-1"));
        assert_eq!(header("x-frame-options").as_deref(), Some("DENY"));
    }

    #[test]
    fn slots_are_half_the_cores_between_one_and_the_ceiling() {
        assert_eq!(slots_for(0), 1);
        assert_eq!(slots_for(1), 1);
        assert_eq!(slots_for(2), 1);
        assert_eq!(slots_for(4), 2);
        assert_eq!(slots_for(8), 4);
        assert_eq!(slots_for(64), MAX_SLOTS);
        assert!((1..=MAX_SLOTS).contains(&SHARED_SLOTS.slot_count));
        assert_eq!(CheckSlots::new(0, MAX_SLOT_WAIT).free_slots(), 1);
    }
}
