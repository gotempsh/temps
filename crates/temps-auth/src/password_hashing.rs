// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Argon2 password hashing and verification, kept off the async workers.
//!
//! One Argon2 hash with the default parameters costs tens of milliseconds
//! of CPU and 19 MiB of memory. Run inline in a handler it occupies an async
//! worker for that long, and a worker that is hashing serves nothing else:
//! with as many sign-ins in flight as the runtime has workers, every other
//! request waits behind them. So every hash and verification goes through
//! [`hash_password`], [`verify_password`] or [`run`], which move the work to
//! Tokio's blocking pool behind one process-wide set of slots.
//!
//! # The bounds
//!
//! * **Concurrency and memory**: at most [`slot_count`] hashes run at once,
//!   the number of worker threads of the runtime. That is how many could run
//!   at once when they ran inline (one per worker), so hashing throughput and
//!   the memory ceiling (slots x 19 MiB) are what they were.
//! * **Blocking pool**: a slot is taken *before* the work is handed to the
//!   pool, so password work never occupies more than [`slot_count`] of the
//!   pool's threads however many requests are waiting.
//! * **Waiting**: a request waits at most [`MAX_SLOT_WAIT`] for a slot and is
//!   then refused with [`PasswordHashingError::Busy`], which handlers answer
//!   with `503` ([`busy_problem`]). Waiting holds no thread, no hashing
//!   memory and no database connection: the two password resets, which hash
//!   inside the transaction that locks the account's row, take their slot
//!   before they open it ([`hold_slot`]). Slots are granted in arrival
//!   order.
//!
//! # A slot is never leaked
//!
//! The slot moves into the blocking task and is released when the task
//! ends, whichever way it ends: normally, by a panic (the slot is dropped
//! while unwinding), or after the request that asked for it was cancelled
//! (the hash cannot be interrupted, so it keeps its slot until it has
//! actually finished and only then frees it). A request cancelled while
//! still waiting simply leaves the queue.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::http::StatusCode;
use temps_core::problemdetails::Problem;
use thiserror::Error;
use tokio::sync::Semaphore;
use tracing::warn;

/// Longest a request waits for a hashing slot before it is refused.
///
/// Far above what a burst of real sign-ins needs (a hundred of them drain in
/// a couple of seconds on two cores), and short enough that a request never
/// hangs behind a flood.
pub const MAX_SLOT_WAIT: Duration = Duration::from_secs(10);

/// What a refused client is told to wait before trying again.
const BUSY_RETRY_AFTER_SECONDS: u64 = 5;

/// Why a password could not be hashed or verified.
#[derive(Debug, Error)]
pub enum PasswordHashingError {
    /// Every slot stayed taken for the whole wait. Nothing was hashed.
    #[error(
        "Password hashing is saturated: none of the {slots} slots became free within {waited_ms} ms"
    )]
    Busy { slots: usize, waited_ms: u64 },
    #[error("Argon2 could not hash the password: {reason}")]
    Hash { reason: String },
    #[error("The stored password hash is not a readable Argon2 hash: {reason}")]
    UnreadableHash { reason: String },
    #[error("The password hashing task did not finish: {reason}")]
    Task { reason: String },
}

impl PasswordHashingError {
    /// Whether the work was refused for lack of a slot (retryable), as
    /// opposed to having failed.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy { .. })
    }
}

/// The `503` a handler answers when password work was refused as
/// [`PasswordHashingError::Busy`]. It says nothing about the account or the
/// password: neither was looked at.
pub fn busy_problem() -> Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
        .type_("https://temps.sh/probs/password-hashing-busy")
        .title("Server Busy")
        .detail(format!(
            "The server is handling too many password operations right now. Try again in {BUSY_RETRY_AFTER_SECONDS} seconds."
        ))
        .value("error_code", "PASSWORD_HASHING_BUSY")
        .value("retry_after_seconds", BUSY_RETRY_AFTER_SECONDS)
        .build()
        .with_retry_after(BUSY_RETRY_AFTER_SECONDS)
}

/// A hashing slot taken ahead of the work it is for.
///
/// For a caller that must not wait for a slot later on, because by then it
/// holds something others wait for: the password resets hash inside the
/// transaction that locks the account's row, so they take their slot first
/// ([`hold_slot`]) and open the transaction only once they have it. Work
/// started with a held slot never waits.
///
/// The slot is free again once the holder is dropped and the work started
/// with it has finished, whichever comes last, so a request that goes away
/// mid-hash still cannot free it early. Run one piece of work at a time: the
/// slot stands for one hash in flight.
pub struct HeldSlot {
    slot: Arc<tokio::sync::OwnedSemaphorePermit>,
    admissions: Admissions,
}

impl HeldSlot {
    /// Run `work` on the blocking pool, in this slot.
    pub async fn run<T, F>(&self, work: F) -> Result<T, PasswordHashingError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.admissions.count();
        let slot = Arc::clone(&self.slot);
        tokio::task::spawn_blocking(move || {
            // Kept until the work has really finished, even if the request
            // that asked for it is gone by then.
            let _slot = slot;
            work()
        })
        .await
        .map_err(|error| PasswordHashingError::Task {
            reason: error.to_string(),
        })
    }

    /// [`hash_password`], in this slot.
    pub async fn hash_password(&self, password: &str) -> Result<String, PasswordHashingError> {
        let password = password.to_owned();
        self.run(move || hash_blocking(password.as_bytes())).await?
    }

    /// [`verify_password`], in this slot.
    pub async fn verify_password(
        &self,
        password: &str,
        stored_hash: &str,
    ) -> Result<bool, PasswordHashingError> {
        let password = password.to_owned();
        let stored_hash = stored_hash.to_owned();
        self.run(move || verify_blocking(password.as_bytes(), &stored_hash))
            .await?
    }
}

/// What the tests read from and impose on the slots: how many pieces of
/// work ran in one, and a number after which work is refused as busy, so a
/// test can let one step through and saturate the next. Outside tests it is
/// empty and does nothing.
#[cfg(not(test))]
#[derive(Clone)]
struct Admissions;

#[cfg(not(test))]
impl Admissions {
    fn unlimited() -> Self {
        Self
    }

    fn count(&self) {}

    fn used_up(&self) -> bool {
        false
    }
}

#[cfg(test)]
#[derive(Clone, Default)]
struct Admissions {
    admitted: Arc<std::sync::atomic::AtomicUsize>,
    limit: Option<usize>,
}

#[cfg(test)]
impl Admissions {
    fn unlimited() -> Self {
        Self::default()
    }

    fn count(&self) {
        self.admitted
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn used_up(&self) -> bool {
        self.limit.is_some_and(|limit| self.admitted() >= limit)
    }

    fn admitted(&self) -> usize {
        self.admitted.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// A bounded number of slots for CPU- and memory-heavy password work.
pub(crate) struct HashingSlots {
    slots: Arc<Semaphore>,
    slot_count: usize,
    max_wait: Duration,
    admissions: Admissions,
}

impl HashingSlots {
    pub(crate) fn new(slot_count: usize, max_wait: Duration) -> Self {
        let slot_count = slot_count.max(1);
        Self {
            slots: Arc::new(Semaphore::new(slot_count)),
            slot_count,
            max_wait,
            admissions: Admissions::unlimited(),
        }
    }

    /// Slots that admit `limit` pieces of work and refuse the rest as busy,
    /// as if they had filled up in between.
    #[cfg(test)]
    pub(crate) fn admitting_only(slot_count: usize, max_wait: Duration, limit: usize) -> Self {
        Self {
            admissions: Admissions {
                limit: Some(limit),
                ..Admissions::unlimited()
            },
            ..Self::new(slot_count, max_wait)
        }
    }

    /// Run `work` on the blocking pool once a slot is free, waiting at most
    /// `max_wait` for one.
    pub(crate) async fn run<T, F>(&self, work: F) -> Result<T, PasswordHashingError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.hold().await?.run(work).await
    }

    /// Take a slot now, waiting at most `max_wait` for one, for work that
    /// starts later ([`HeldSlot`]).
    pub(crate) async fn hold(&self) -> Result<HeldSlot, PasswordHashingError> {
        if self.admissions.used_up() {
            return Err(PasswordHashingError::Busy {
                slots: self.slot_count,
                waited_ms: u64::try_from(self.max_wait.as_millis()).unwrap_or(u64::MAX),
            });
        }
        let acquire = Arc::clone(&self.slots).acquire_owned();
        let slot = match tokio::time::timeout(self.max_wait, acquire).await {
            Ok(Ok(slot)) => slot,
            Ok(Err(closed)) => {
                return Err(PasswordHashingError::Task {
                    reason: format!("the hashing slots are closed: {closed}"),
                })
            }
            Err(_elapsed) => {
                let waited_ms = u64::try_from(self.max_wait.as_millis()).unwrap_or(u64::MAX);
                warn!(
                    slots = self.slot_count,
                    waited_ms, "Refused password work: every hashing slot stayed busy"
                );
                return Err(PasswordHashingError::Busy {
                    slots: self.slot_count,
                    waited_ms,
                });
            }
        };
        Ok(HeldSlot {
            slot: Arc::new(slot),
            admissions: self.admissions.clone(),
        })
    }

    #[cfg(test)]
    pub(crate) fn free_slots(&self) -> usize {
        self.slots.available_permits()
    }

    /// How many pieces of work were given a slot so far.
    #[cfg(test)]
    pub(crate) fn admitted(&self) -> usize {
        self.admissions.admitted()
    }

    /// Take every free slot, as work that never finishes would, until the
    /// returned guards are dropped.
    #[cfg(test)]
    pub(crate) fn occupy(&self) -> Vec<tokio::sync::OwnedSemaphorePermit> {
        std::iter::from_fn(|| Arc::clone(&self.slots).try_acquire_owned().ok()).collect()
    }
}

fn core_count() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
}

/// How many hashes may run at once: one per worker thread of the runtime
/// that first needs one, which is what running them inline allowed. A
/// runtime without a worker pool (a current-thread one) gets one per core.
fn runtime_slot_count() -> usize {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            runtime.metrics().num_workers().max(1)
        }
        _ => core_count(),
    }
}

#[cfg(not(test))]
fn shared_slot_count() -> usize {
    runtime_slot_count()
}

/// Unit tests run side by side in one process, each on its own small
/// runtime, and share these slots: whichever test hashed first must not
/// size them for all the others.
#[cfg(test)]
fn shared_slot_count() -> usize {
    core_count()
}

static SHARED_SLOTS: LazyLock<HashingSlots> =
    LazyLock::new(|| HashingSlots::new(shared_slot_count(), MAX_SLOT_WAIT));

/// Number of password hashes the process runs at once.
pub fn slot_count() -> usize {
    SHARED_SLOTS.slot_count
}

/// Run heavy password work (one or more Argon2 computations) on the blocking
/// pool, in one of the process-wide slots.
///
/// Prefer [`hash_password`] and [`verify_password`]; this is for work that is
/// not exactly one of those, such as hashing a batch of recovery codes.
pub async fn run<T, F>(work: F) -> Result<T, PasswordHashingError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    #[cfg(test)]
    if let Some(slots) = test_support::slots_of_this_thread() {
        return slots.run(work).await;
    }
    SHARED_SLOTS.run(work).await
}

/// Take one of the process-wide slots now, waiting at most
/// [`MAX_SLOT_WAIT`], for work that starts later. See [`HeldSlot`].
pub async fn hold_slot() -> Result<HeldSlot, PasswordHashingError> {
    #[cfg(test)]
    if let Some(slots) = test_support::slots_of_this_thread() {
        return slots.hold().await;
    }
    SHARED_SLOTS.hold().await
}

/// Lets a test give the password work of its own thread its own slots, to
/// count what passes through them or to saturate them, without touching
/// the slots every other test in the process shares.
#[cfg(test)]
pub(crate) mod test_support {
    use super::HashingSlots;
    use std::cell::RefCell;
    use std::sync::Arc;

    thread_local! {
        static SLOTS: RefCell<Option<Arc<HashingSlots>>> = const { RefCell::new(None) };
    }

    /// Restores the shared slots when dropped.
    pub(crate) struct OwnSlots;

    impl Drop for OwnSlots {
        fn drop(&mut self) {
            SLOTS.with(|slots| slots.borrow_mut().take());
        }
    }

    /// Route password work started on this thread (a `#[tokio::test]` runs
    /// on one) through `slots` until the guard is dropped.
    pub(crate) fn use_slots(slots: Arc<HashingSlots>) -> OwnSlots {
        SLOTS.with(|current| *current.borrow_mut() = Some(slots));
        OwnSlots
    }

    pub(super) fn slots_of_this_thread() -> Option<Arc<HashingSlots>> {
        SLOTS.with(|slots| slots.borrow().clone())
    }
}

/// Hash `password` with Argon2 (default parameters, fresh salt) and return
/// the PHC string to store.
pub async fn hash_password(password: &str) -> Result<String, PasswordHashingError> {
    let password = password.to_owned();
    run(move || hash_blocking(password.as_bytes())).await?
}

/// Whether `password` matches `stored_hash`, an Argon2 PHC string.
///
/// `Ok(false)` is a wrong password. A `stored_hash` that cannot be parsed is
/// [`PasswordHashingError::UnreadableHash`], never a match.
pub async fn verify_password(
    password: &str,
    stored_hash: &str,
) -> Result<bool, PasswordHashingError> {
    let password = password.to_owned();
    let stored_hash = stored_hash.to_owned();
    run(move || verify_blocking(password.as_bytes(), &stored_hash)).await?
}

/// Hash on the calling thread. Only for code already on the blocking pool
/// inside [`run`].
pub(crate) fn hash_blocking(password: &[u8]) -> Result<String, PasswordHashingError> {
    Argon2::default()
        .hash_password(password)
        .map(|hash| hash.to_string())
        .map_err(|error| PasswordHashingError::Hash {
            reason: error.to_string(),
        })
}

/// Verify on the calling thread. Only for code already on the blocking pool
/// inside [`run`].
pub(crate) fn verify_blocking(
    password: &[u8],
    stored_hash: &str,
) -> Result<bool, PasswordHashingError> {
    let parsed =
        PasswordHash::new(stored_hash).map_err(|error| PasswordHashingError::UnreadableHash {
            reason: error.to_string(),
        })?;
    Ok(Argon2::default().verify_password(password, &parsed).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    /// Counts how many closures are inside the slots at once.
    #[derive(Default)]
    struct Gauge {
        now: AtomicUsize,
        peak: AtomicUsize,
    }

    impl Gauge {
        fn enter(&self) {
            let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
        }
        fn leave(&self) {
            self.now.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_hash_verifies_its_own_password_and_no_other() {
        let hash = hash_password("Correct-Horse-9!").await.unwrap();
        assert!(hash.starts_with("$argon2id$"), "{hash}");
        assert!(verify_password("Correct-Horse-9!", &hash).await.unwrap());
        assert!(!verify_password("correct-horse-9!", &hash).await.unwrap());
        assert!(!verify_password("", &hash).await.unwrap());
    }

    #[tokio::test]
    async fn hashing_the_same_password_twice_gives_different_salts() {
        let first = hash_password("Correct-Horse-9!").await.unwrap();
        let second = hash_password("Correct-Horse-9!").await.unwrap();
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn an_unreadable_stored_hash_is_an_error_not_a_match() {
        for stored in ["", "not-a-phc-string", "$2b$12$abcdefghijklmnopqrstuv"] {
            let result = verify_password("anything", stored).await;
            assert!(
                matches!(result, Err(PasswordHashingError::UnreadableHash { .. })),
                "{stored:?} gave {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_hash_uses_the_default_argon2_parameters() {
        let hash = hash_password("Correct-Horse-9!").await.unwrap();
        let parsed = PasswordHash::new(&hash).unwrap();
        let params = argon2::Params::try_from(&parsed).unwrap();
        let default = argon2::Params::default();
        assert_eq!(
            (params.m_cost(), params.t_cost(), params.p_cost()),
            (default.m_cost(), default.t_cost(), default.p_cost())
        );
    }

    /// On a runtime with two workers and two slots (a two-core host),
    /// sixteen clients verifying passwords must not keep a trivial task
    /// from being picked up: the workers only wait, the hashing happens on
    /// the blocking pool.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_trivial_task_stays_fast_while_sixteen_verifications_run() {
        let slots = Arc::new(HashingSlots::new(2, Duration::from_secs(120)));
        let hash = hash_blocking(b"Correct-Horse-9!").unwrap();

        const ROUNDS: usize = 4;
        let logins: Vec<_> = (0..16)
            .map(|_| {
                let slots = Arc::clone(&slots);
                let hash = hash.clone();
                tokio::spawn(async move {
                    for _ in 0..ROUNDS {
                        let hash = hash.clone();
                        let matched = slots
                            .run(move || verify_blocking(b"Wrong-Password-1!", &hash))
                            .await
                            .unwrap()
                            .unwrap();
                        assert!(!matched);
                    }
                })
            })
            .collect();

        // A trivial request, repeated for as long as the verifications run:
        // each one is a fresh task that has to be picked up by a worker.
        let burst_started = Instant::now();
        let mut waited = Duration::ZERO;
        let mut slowest = Duration::ZERO;
        let mut probes = 0_u32;
        while logins.iter().any(|login| !login.is_finished()) {
            let asked = Instant::now();
            tokio::spawn(async {}).await.unwrap();
            let took = asked.elapsed();
            waited += took;
            slowest = slowest.max(took);
            probes += 1;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let burst = burst_started.elapsed();
        for login in logins {
            login.await.unwrap();
        }

        assert!(probes > 0, "the verifications ended before any probe ran");
        // Run on the workers instead, both workers are inside a verification
        // nearly all the time, so a probe can only be picked up between two
        // of them: the probes then spend almost the whole burst waiting. Off
        // the workers a probe is picked up at once and the time goes to the
        // pauses between probes. Half the burst is far from both, so a
        // single slow probe on a busy machine does not decide the test.
        assert!(
            waited * 2 < burst,
            "trivial tasks waited {waited:?} of a {burst:?} burst of verifications for a worker \
             ({probes} probes, the slowest {slowest:?})"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_more_work_runs_at_once_than_there_are_slots() {
        let slots = Arc::new(HashingSlots::new(3, Duration::from_secs(120)));
        let gauge = Arc::new(Gauge::default());
        let tasks: Vec<_> = (0..24)
            .map(|_| {
                let slots = Arc::clone(&slots);
                let gauge = Arc::clone(&gauge);
                tokio::spawn(async move {
                    slots
                        .run(move || {
                            gauge.enter();
                            std::thread::sleep(Duration::from_millis(15));
                            gauge.leave();
                        })
                        .await
                        .unwrap();
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(
            gauge.peak.load(Ordering::SeqCst),
            3,
            "24 requests over 3 slots must use all 3 and never a 4th"
        );
        assert_eq!(slots.free_slots(), 3);
    }

    #[tokio::test]
    async fn a_request_that_cannot_get_a_slot_in_time_is_refused_as_busy() {
        let slots = Arc::new(HashingSlots::new(1, Duration::from_millis(40)));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move { slots.run(move || released.recv().ok()).await })
        };
        while slots.free_slots() != 0 {
            tokio::task::yield_now().await;
        }

        let started = Instant::now();
        let refused = slots.run(|| ()).await;
        assert!(
            matches!(
                refused,
                Err(PasswordHashingError::Busy {
                    slots: 1,
                    waited_ms: 40
                })
            ),
            "{refused:?}"
        );
        assert!(refused.unwrap_err().is_busy());
        assert!(started.elapsed() >= Duration::from_millis(40));

        // The refusal took nothing with it: once the holder is done the slot
        // serves the next request.
        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        assert_eq!(slots.free_slots(), 1);
        slots.run(|| ()).await.unwrap();
    }

    #[tokio::test]
    async fn a_waiting_request_gets_the_slot_when_it_frees_within_the_wait() {
        let slots = Arc::new(HashingSlots::new(1, Duration::from_secs(120)));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move { slots.run(move || released.recv().ok()).await })
        };
        while slots.free_slots() != 0 {
            tokio::task::yield_now().await;
        }
        let waiter = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move { slots.run(|| 7).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "the only slot is still held");
        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        assert_eq!(waiter.await.unwrap().unwrap(), 7);
    }

    #[tokio::test]
    async fn a_panic_inside_the_work_frees_its_slot() {
        let slots = HashingSlots::new(1, Duration::from_secs(120));
        let failed = slots
            .run(|| -> u8 { panic!("argon2 blew up") })
            .await
            .unwrap_err();
        assert!(
            matches!(failed, PasswordHashingError::Task { .. }),
            "{failed:?}"
        );
        assert!(!failed.is_busy());
        assert_eq!(slots.free_slots(), 1, "the panic must not leak the slot");
        assert_eq!(slots.run(|| 3).await.unwrap(), 3);
    }

    /// The request goes away while its hash is running. The hash cannot be
    /// interrupted, so the slot stays taken until it has really finished,
    /// and is free again afterwards.
    #[tokio::test]
    async fn cancelling_the_request_keeps_the_slot_until_the_work_ends_then_frees_it() {
        let slots = Arc::new(HashingSlots::new(1, Duration::from_secs(120)));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let request = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move {
                slots
                    .run(move || {
                        started_tx.send(()).ok();
                        released.recv().ok();
                    })
                    .await
            })
        };
        started_rx.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());

        assert_eq!(
            slots.free_slots(),
            0,
            "the work is still running, so its memory is still in use"
        );
        release.send(()).unwrap();
        // Freed when the blocking task ends; the next request gets it.
        assert_eq!(slots.run(|| 9).await.unwrap(), 9);
        assert_eq!(slots.free_slots(), 1);
    }

    /// The request goes away while it is still waiting for a slot: it leaves
    /// the queue and takes nothing.
    #[tokio::test]
    async fn cancelling_a_waiting_request_takes_no_slot() {
        let slots = Arc::new(HashingSlots::new(1, Duration::from_secs(120)));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move { slots.run(move || released.recv().ok()).await })
        };
        while slots.free_slots() != 0 {
            tokio::task::yield_now().await;
        }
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

        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        assert_eq!(slots.free_slots(), 1);
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "cancelled work must never run"
        );
    }

    #[tokio::test]
    async fn zero_slots_is_raised_to_one() {
        let slots = HashingSlots::new(0, Duration::from_secs(120));
        assert_eq!(slots.free_slots(), 1);
        assert_eq!(slots.run(|| 1).await.unwrap(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_worker_pool_gets_one_slot_per_worker() {
        assert_eq!(runtime_slot_count(), 3);
    }

    #[tokio::test]
    async fn a_current_thread_runtime_gets_one_slot_per_core() {
        assert_eq!(runtime_slot_count(), core_count());
    }

    /// A slot taken ahead is the only one its work needs: both pieces run
    /// while every other slot is taken, and it is free again afterwards.
    #[tokio::test]
    async fn work_in_a_held_slot_does_not_wait_for_another_one() {
        let slots = HashingSlots::new(2, Duration::from_millis(40));
        let held = slots.hold().await.unwrap();
        let _others = slots.occupy();
        assert_eq!(slots.free_slots(), 0);

        let hash = held.hash_password("held-slot-password").await.unwrap();
        assert!(held
            .verify_password("held-slot-password", &hash)
            .await
            .unwrap());
        assert!(!held.verify_password("another", &hash).await.unwrap());
        assert_eq!(slots.admitted(), 3);
        assert_eq!(slots.free_slots(), 0, "the held slot is still taken");

        drop(held);
        assert_eq!(slots.free_slots(), 1);
    }

    #[tokio::test]
    async fn a_slot_cannot_be_held_when_none_frees_in_time() {
        let slots = HashingSlots::new(1, Duration::from_millis(40));
        let _others = slots.occupy();
        let refused = slots.hold().await;
        assert!(
            matches!(
                refused,
                Err(PasswordHashingError::Busy {
                    slots: 1,
                    waited_ms: 40
                })
            ),
            "{:?}",
            refused.err()
        );
    }

    /// The holder going away mid-hash does not free the slot: the work
    /// still running keeps it until it ends.
    #[tokio::test]
    async fn a_held_slot_dropped_mid_work_is_freed_when_the_work_ends() {
        let slots = Arc::new(HashingSlots::new(1, Duration::from_secs(60)));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let request = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move {
                let held = slots.hold().await?;
                held.run(move || {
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

        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert_eq!(slots.free_slots(), 0, "the work still holds the slot");

        release_tx.send(()).unwrap();
        for _ in 0..200 {
            if slots.free_slots() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(slots.free_slots(), 1);
    }

    #[test]
    fn the_busy_answer_is_a_503_that_says_when_to_retry() {
        let problem = busy_problem();
        assert_eq!(problem.status_code, StatusCode::SERVICE_UNAVAILABLE);
        let body = serde_json::to_value(&problem.body).unwrap();
        assert_eq!(body["error_code"], "PASSWORD_HASHING_BUSY");
        assert_eq!(body["retry_after_seconds"], BUSY_RETRY_AFTER_SECONDS);
        assert_eq!(
            problem.retry_after_secs(),
            Some(BUSY_RETRY_AFTER_SECONDS),
            "the same wait is sent as the Retry-After header"
        );
        let text = body.to_string();
        assert!(
            !text.contains("slots") && !text.contains("Argon2"),
            "the answer must not describe the limiter: {text}"
        );
    }
}
