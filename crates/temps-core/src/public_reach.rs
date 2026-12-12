// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One-time answers the proxy gives the reachability observer (#2003).
//!
//! To learn whether the internet reaches this server on ports 80 and 443,
//! the control plane asks a reachability observer to connect back to the
//! address its request came from. Before asking, it issues one challenge per
//! port here: a random token and a random nonce. The observer requests
//! `GET /.well-known/temps-reach/<token>` on that port, over one connection,
//! and compares the body with the nonce it was given. The proxy answers that
//! path from this store, once: the first read removes the challenge, so a
//! replayed or cached answer never counts again.
//!
//! The proxy consults the store for every request whose path starts with
//! [`REACH_CHALLENGE_PREFIX`], without any lock. While no measurement runs
//! the check is one atomic load. While challenges are pending it scans at
//! most [`MAX_PENDING_CHALLENGES`] slots, each an atomic pointer, and claims
//! a matching challenge with one compare-and-swap, so of any number of
//! concurrent requests for the same token exactly one gets the nonce.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::{ArcSwapOption, Guard};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngExt;

/// The path the observer requests, followed by the challenge's token.
pub const REACH_CHALLENGE_PREFIX: &str = "/.well-known/temps-reach/";

/// The most challenges pending at once: two ports for each of a few
/// overlapping measurements.
pub const MAX_PENDING_CHALLENGES: usize = 8;

/// How long an unanswered challenge stays valid. The observer's whole
/// measurement is bounded well below this.
pub const CHALLENGE_TTL: Duration = Duration::from_secs(60);

/// Random bytes in a token and in a nonce (43 base64url characters).
const RANDOM_BYTES: usize = 32;

/// Why a challenge could not be issued.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReachChallengeError {
    #[error(
        "{pending} reachability challenges are already pending (at most {max}); \
         wait for the running measurement to finish and measure again"
    )]
    Full { pending: usize, max: usize },
}

struct Pending {
    token: String,
    nonce: String,
    expires_at: Instant,
}

/// The pending challenges, shared by the control plane (which issues them)
/// and the proxy in the same process (which answers them).
#[derive(Default)]
pub struct ReachChallenges {
    /// Occupied slots. Raised before a slot is filled and lowered after one
    /// is emptied, so it never undercounts and an empty store is told by
    /// one load.
    pending: AtomicUsize,
    slots: [ArcSwapOption<Pending>; MAX_PENDING_CHALLENGES],
}

type Loaded = Guard<Option<Arc<Pending>>>;

/// The challenge a loaded slot holds, if any.
fn held(current: &Loaded) -> Option<&Arc<Pending>> {
    Option::as_ref(current)
}

impl std::fmt::Debug for ReachChallenges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print tokens or nonces.
        f.debug_struct("ReachChallenges")
            .field("pending", &self.pending.load(Ordering::Acquire))
            .finish()
    }
}

/// A challenge issued for one port. Dropping it withdraws the challenge if
/// the observer never read it, so a failed or abandoned measurement leaves
/// nothing behind.
pub struct IssuedChallenge {
    store: Arc<ReachChallenges>,
    token: String,
    nonce: String,
}

impl std::fmt::Debug for IssuedChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedChallenge").finish_non_exhaustive()
    }
}

impl IssuedChallenge {
    /// The token the observer puts in the path.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The body the proxy answers with, which the observer compares.
    pub fn nonce(&self) -> &str {
        &self.nonce
    }
}

impl Drop for IssuedChallenge {
    fn drop(&mut self) {
        self.store.withdraw(&self.token);
    }
}

/// Length of a token as issued: `RANDOM_BYTES` in unpadded base64url.
const TOKEN_LEN: usize = (RANDOM_BYTES * 4).div_ceil(3);

/// Whether `token` could be one this store issued. Checked before scanning,
/// so anything else is rejected at once.
fn token_shaped(token: &str) -> bool {
    token.len() == TOKEN_LEN
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn random_value() -> String {
    let bytes: [u8; RANDOM_BYTES] = rand::rng().random();
    URL_SAFE_NO_PAD.encode(bytes)
}

impl ReachChallenges {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Empty `slot` if it still holds `current`. True only for the caller
    /// that emptied it.
    fn take(&self, slot: &ArcSwapOption<Pending>, current: &Loaded) -> bool {
        let Some(expected) = held(current) else {
            return false;
        };
        let previous = slot.compare_and_swap(current, None);
        let taken = held(&previous).is_some_and(|previous| Arc::ptr_eq(previous, expected));
        if taken {
            self.pending.fetch_sub(1, Ordering::AcqRel);
        }
        taken
    }

    /// Issue a challenge with a fresh random token and nonce.
    pub fn issue(self: &Arc<Self>) -> Result<IssuedChallenge, ReachChallengeError> {
        self.issue_at(Instant::now())
    }

    fn issue_at(self: &Arc<Self>, now: Instant) -> Result<IssuedChallenge, ReachChallengeError> {
        let token = random_value();
        let nonce = random_value();
        let entry = Arc::new(Pending {
            token: token.clone(),
            nonce: nonce.clone(),
            expires_at: now + CHALLENGE_TTL,
        });
        // Free the slots of expired challenges first.
        for slot in &self.slots {
            let current = slot.load();
            if held(&current).is_some_and(|entry| entry.expires_at <= now) {
                self.take(slot, &current);
            }
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        for slot in &self.slots {
            let current = slot.load();
            if held(&current).is_none() {
                let previous = slot.compare_and_swap(&current, Some(Arc::clone(&entry)));
                if held(&previous).is_none() {
                    return Ok(IssuedChallenge {
                        store: Arc::clone(self),
                        token,
                        nonce,
                    });
                }
            }
        }
        self.pending.fetch_sub(1, Ordering::AcqRel);
        Err(ReachChallengeError::Full {
            pending: MAX_PENDING_CHALLENGES,
            max: MAX_PENDING_CHALLENGES,
        })
    }

    /// The nonce for a request to `path`, removing the challenge so it is
    /// answered once. `None` for any other path, an unknown or expired token,
    /// or a token already answered.
    pub fn answer(&self, path: &str) -> Option<String> {
        self.answer_at(path, Instant::now())
    }

    fn answer_at(&self, path: &str, now: Instant) -> Option<String> {
        let token = path.strip_prefix(REACH_CHALLENGE_PREFIX)?;
        // The fast path every request takes while nothing is measured.
        if self.pending.load(Ordering::Acquire) == 0 || !token_shaped(token) {
            return None;
        }
        for slot in &self.slots {
            let current = slot.load();
            let Some(entry) = held(&current) else {
                continue;
            };
            if entry.expires_at <= now {
                self.take(slot, &current);
                continue;
            }
            if crate::crypto::constant_time_eq(entry.token.as_bytes(), token.as_bytes()) {
                // Losing the race to a concurrent request means it was
                // answered already.
                return self.take(slot, &current).then(|| entry.nonce.clone());
            }
        }
        None
    }

    fn withdraw(&self, token: &str) {
        for slot in &self.slots {
            let current = slot.load();
            if held(&current).is_some_and(|entry| entry.token == token) {
                self.take(slot, &current);
            }
        }
    }

    /// Challenges pending now, for tests and diagnostics.
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(token: &str) -> String {
        format!("{REACH_CHALLENGE_PREFIX}{token}")
    }

    #[test]
    fn a_challenge_is_answered_once_with_its_own_nonce() {
        let store = ReachChallenges::new();
        let first = store.issue().unwrap();
        let second = store.issue().unwrap();
        assert_ne!(first.token(), second.token());
        assert_ne!(first.nonce(), second.nonce());
        assert_ne!(first.token(), first.nonce());

        assert_eq!(
            store.answer(&path(first.token())).as_deref(),
            Some(first.nonce())
        );
        assert_eq!(store.answer(&path(first.token())), None, "answered once");
        assert_eq!(
            store.answer(&path(second.token())).as_deref(),
            Some(second.nonce())
        );
    }

    #[test]
    fn unknown_tokens_and_other_paths_are_not_answered() {
        let store = ReachChallenges::new();
        let issued = store.issue().unwrap();
        assert_eq!(store.answer(&path("not-a-token")), None);
        assert_eq!(store.answer(REACH_CHALLENGE_PREFIX), None);
        assert_eq!(store.answer(&format!("/other/{}", issued.token())), None);
        assert_eq!(store.pending(), 1, "a miss does not consume the challenge");
    }

    #[test]
    fn an_empty_store_answers_nothing() {
        let store = ReachChallenges::new();
        assert_eq!(store.pending(), 0);
        assert_eq!(store.answer(&path("anything")), None);
    }

    #[test]
    fn dropping_an_unanswered_challenge_withdraws_it() {
        let store = ReachChallenges::new();
        let issued = store.issue().unwrap();
        let token = issued.token().to_string();
        drop(issued);
        assert_eq!(store.pending(), 0);
        assert_eq!(store.answer(&path(&token)), None);
    }

    #[test]
    fn expired_challenges_are_not_answered() {
        let store = ReachChallenges::new();
        let start = Instant::now();
        let issued = store.issue_at(start).unwrap();
        let later = start + CHALLENGE_TTL + Duration::from_secs(1);
        assert_eq!(store.answer_at(&path(issued.token()), later), None);
        assert_eq!(store.pending(), 0);
    }

    #[test]
    fn the_store_is_bounded() {
        let store = ReachChallenges::new();
        let held: Vec<_> = (0..MAX_PENDING_CHALLENGES)
            .map(|_| store.issue().unwrap())
            .collect();
        assert_eq!(
            store.issue().unwrap_err(),
            ReachChallengeError::Full {
                pending: MAX_PENDING_CHALLENGES,
                max: MAX_PENDING_CHALLENGES
            }
        );
        drop(held);
        assert!(store.issue().is_ok());
    }

    #[test]
    fn debug_output_never_contains_secrets() {
        let store = ReachChallenges::new();
        let issued = store.issue().unwrap();
        let printed = format!("{store:?} {issued:?}");
        assert!(!printed.contains(issued.token()));
        assert!(!printed.contains(issued.nonce()));
    }

    #[test]
    fn issued_tokens_have_the_shape_the_fast_path_admits() {
        let store = ReachChallenges::new();
        let issued = store.issue().unwrap();
        assert!(token_shaped(issued.token()), "{}", issued.token());
        for other in [
            "",
            "x",
            "../etc/passwd",
            &"a".repeat(TOKEN_LEN + 1),
            &"%".repeat(TOKEN_LEN),
        ] {
            assert!(!token_shaped(other), "{other}");
        }
        // A wrong-shaped path is not answered even while one is pending.
        assert_eq!(store.answer(&format!("{REACH_CHALLENGE_PREFIX}x")), None);
        assert_eq!(store.pending(), 1);
    }

    #[test]
    fn concurrent_requests_for_one_token_get_one_answer() {
        let store = ReachChallenges::new();
        let issued = store.issue().unwrap();
        let target = path(issued.token());
        let answers: Vec<Option<String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| scope.spawn(|| store.answer(&target)))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let answered: Vec<_> = answers.into_iter().flatten().collect();
        assert_eq!(answered, vec![issued.nonce().to_string()]);
        assert_eq!(store.pending(), 0);
    }

    #[test]
    fn expired_challenges_free_their_slots_for_new_ones() {
        let store = ReachChallenges::new();
        let start = Instant::now();
        let held: Vec<_> = (0..MAX_PENDING_CHALLENGES)
            .map(|_| store.issue_at(start).unwrap())
            .collect();
        let later = start + CHALLENGE_TTL + Duration::from_secs(1);
        assert!(store.issue_at(later).is_ok(), "expired slots are reused");
        drop(held);
    }
}
