// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pull tokens kept until shortly before they expire, so that scans of the
//! same repository do not ask the registry's token service every time.
//!
//! In memory only. A token is found again only by a scan of the same registry
//! host and repository with the same credentials: rotating or removing the
//! credentials in settings stops the old token from being used at once.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::RegistryCredentials;

/// Lifetime of a token whose response names none, from the token
/// specification.
const DEFAULT_LIFETIME: Duration = Duration::from_secs(60);
/// Longest a token is kept, whatever the registry says.
const MAX_LIFETIME: Duration = Duration::from_secs(60 * 60);
/// Taken off every lifetime, so a token does not expire between its lookup
/// and the last request that uses it.
const EXPIRY_MARGIN: Duration = Duration::from_secs(15);
const MAX_ENTRIES: usize = 512;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct TokenKey {
    host: String,
    repository: String,
    /// Digest of the user name and password, so the cache holds neither.
    credentials: Option<[u8; 32]>,
}

impl TokenKey {
    pub(super) fn new(
        host: &str,
        repository: &str,
        credentials: Option<&RegistryCredentials>,
    ) -> Self {
        Self {
            host: host.to_string(),
            repository: repository.to_string(),
            credentials: credentials.map(|credentials| {
                let mut hasher = Sha256::new();
                hasher.update((credentials.username.len() as u64).to_be_bytes());
                hasher.update(credentials.username.as_bytes());
                hasher.update(credentials.password.as_bytes());
                hasher.finalize().into()
            }),
        }
    }
}

struct Entry {
    token: String,
    expires_at: Instant,
}

#[derive(Default)]
pub(super) struct TokenCache {
    entries: Mutex<HashMap<TokenKey, Entry>>,
}

impl std::fmt::Debug for TokenCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenCache")
            .field("entries", &self.entries().len())
            .finish()
    }
}

impl TokenCache {
    pub(super) fn get(&self, key: &TokenKey) -> Option<String> {
        self.entries()
            .get(key)
            .filter(|entry| entry.expires_at > Instant::now())
            .map(|entry| entry.token.clone())
    }

    /// Keep `token` for the lifetime its response named, in seconds.
    pub(super) fn put(&self, key: TokenKey, token: &str, expires_in: Option<u64>) {
        let lifetime = expires_in
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_LIFETIME)
            .min(MAX_LIFETIME)
            .saturating_sub(EXPIRY_MARGIN);
        if lifetime.is_zero() {
            return;
        }
        let now = Instant::now();
        let mut entries = self.entries();
        if entries.len() >= MAX_ENTRIES && !entries.contains_key(&key) {
            entries.retain(|_, entry| entry.expires_at > now);
            // Every entry is still valid: start over rather than grow. A
            // scan without a cached token asks for one.
            if entries.len() >= MAX_ENTRIES {
                entries.clear();
            }
        }
        entries.insert(
            key,
            Entry {
                token: token.to_string(),
                expires_at: now + lifetime,
            },
        );
    }

    /// The registry refused the token.
    pub(super) fn remove(&self, key: &TokenKey) {
        self.entries().remove(key);
    }

    /// Every change is one map operation, so a panic elsewhere cannot leave
    /// the map inconsistent.
    fn entries(&self) -> MutexGuard<'_, HashMap<TokenKey, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials(password: &str) -> RegistryCredentials {
        RegistryCredentials {
            username: "robot".to_string(),
            password: password.to_string(),
        }
    }

    #[test]
    fn a_token_is_only_found_with_the_same_host_repository_and_credentials() {
        let cache = TokenCache::default();
        let key = TokenKey::new("ghcr.io", "org/app", Some(&credentials("one")));
        cache.put(key.clone(), "token", Some(300));

        assert_eq!(cache.get(&key).as_deref(), Some("token"));
        for other in [
            TokenKey::new("ghcr.io", "org/app", Some(&credentials("two"))),
            TokenKey::new("ghcr.io", "org/app", None),
            TokenKey::new("ghcr.io", "org/other", Some(&credentials("one"))),
            TokenKey::new("docker.io", "org/app", Some(&credentials("one"))),
        ] {
            assert_eq!(cache.get(&other), None);
        }

        cache.remove(&key);
        assert_eq!(cache.get(&key), None);
    }

    #[test]
    fn a_token_about_to_expire_is_not_kept() {
        let cache = TokenCache::default();
        let key = TokenKey::new("ghcr.io", "org/app", None);
        cache.put(key.clone(), "token", Some(10));
        assert_eq!(cache.get(&key), None);
        // No lifetime means the specification's 60 seconds.
        cache.put(key.clone(), "token", None);
        assert!(cache.get(&key).is_some());
    }

    #[test]
    fn the_cache_does_not_grow_without_bound_or_print_tokens() {
        let cache = TokenCache::default();
        for index in 0..MAX_ENTRIES + 5 {
            let key = TokenKey::new("ghcr.io", &format!("org/app-{index}"), None);
            cache.put(key, "secret-token", Some(300));
        }
        assert!(cache.entries().len() <= MAX_ENTRIES);
        assert!(!format!("{cache:?}").contains("secret-token"));
    }
}
