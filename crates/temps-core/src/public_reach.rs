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
//! [`REACH_CHALLENGE_PREFIX`]. While no measurement runs the store is empty
//! and the check is one atomic load, with no lock. The lock is taken only
//! while challenges are pending, which is for a few seconds per measurement,
//! and the store never holds more than [`MAX_PENDING_CHALLENGES`].

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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
    /// Mirrors `entries.len()`, so an empty store is told without the lock.
    pending: AtomicUsize,
    entries: Mutex<Vec<Pending>>,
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

/// Whether `token` could be one this store issued. Checked before taking
/// the lock, so while a measurement is pending only paths shaped like a
/// real token contend for it; everything else is rejected lock-free.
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

    fn lock(&self) -> MutexGuard<'_, Vec<Pending>> {
        // The guarded data is a plain list; a panic elsewhere cannot leave it
        // in a state worse than "some challenges are pending".
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn prune(entries: &mut Vec<Pending>, now: Instant) {
        entries.retain(|entry| entry.expires_at > now);
    }

    /// Issue a challenge with a fresh random token and nonce.
    pub fn issue(self: &Arc<Self>) -> Result<IssuedChallenge, ReachChallengeError> {
        self.issue_at(Instant::now())
    }

    fn issue_at(self: &Arc<Self>, now: Instant) -> Result<IssuedChallenge, ReachChallengeError> {
        let token = random_value();
        let nonce = random_value();
        let mut entries = self.lock();
        Self::prune(&mut entries, now);
        if entries.len() >= MAX_PENDING_CHALLENGES {
            let pending = entries.len();
            self.pending.store(pending, Ordering::Release);
            return Err(ReachChallengeError::Full {
                pending,
                max: MAX_PENDING_CHALLENGES,
            });
        }
        entries.push(Pending {
            token: token.clone(),
            nonce: nonce.clone(),
            expires_at: now + CHALLENGE_TTL,
        });
        self.pending.store(entries.len(), Ordering::Release);
        drop(entries);
        Ok(IssuedChallenge {
            store: Arc::clone(self),
            token,
            nonce,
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
        let mut entries = self.lock();
        Self::prune(&mut entries, now);
        let position = entries.iter().position(|entry| {
            crate::crypto::constant_time_eq(entry.token.as_bytes(), token.as_bytes())
        });
        let answer = position.map(|index| entries.swap_remove(index).nonce);
        self.pending.store(entries.len(), Ordering::Release);
        answer
    }

    fn withdraw(&self, token: &str) {
        let mut entries = self.lock();
        entries.retain(|entry| entry.token != token);
        self.pending.store(entries.len(), Ordering::Release);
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
}
