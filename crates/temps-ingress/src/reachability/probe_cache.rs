// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an address answered when Temps last asked it, kept briefly so that
//! reading an environment's reachability does not wait on the network each
//! time.
//!
//! A probe of an address that does not answer waits out its whole timeout
//! (five seconds for the HTTP checks), and the console reads reachability
//! every minute from every page of a project. A read made with
//! [`ProbeMode::Cached`] gets the last answer at once: fresh for
//! [`FRESH_FOR`], then served while one background probe replaces it, and
//! asked again inline once it is older than [`STALE_FOR`].
//!
//! Only network answers are kept, keyed by what was asked: the verdict is
//! still worked out from current settings on every read. A host never asked
//! is probed inline, so a new domain is checked at once. Runs change what
//! answers (tunnels, DNS records), so the cache is cleared whenever one
//! ends. Checks that must observe the present (after a deployment goes live,
//! one domain's own check) use [`ProbeMode::Fresh`], which always asks and
//! refreshes the cache for the next read.

use super::forward_check::ForwardProbe;
use super::gate_check::GateProbe;
use super::http_check::PlainHttp;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use temps_core::gate::GateKind;
use tokio::time::Instant;

/// How long an answer is served without asking again.
pub const FRESH_FOR: Duration = Duration::from_secs(30);
/// How long an answer is served at all; older, a read asks inline.
pub const STALE_FOR: Duration = Duration::from_secs(300);
/// Answers kept per kind of probe. Hosts are an instance's own addresses, so
/// this is far above what one instance has; past it the oldest answer goes.
const MAX_ENTRIES: usize = 1024;

/// Whether a read may use an answer from an earlier read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeMode {
    /// Serve a recent answer, refreshing it in the background once stale.
    Cached,
    /// Always ask now; the answer replaces the cached one.
    Fresh,
}

struct Entry<V> {
    at: Instant,
    value: V,
}

struct Inner<K, V> {
    entries: HashMap<K, Entry<V>>,
    /// Keys a background probe is already refreshing.
    refreshing: HashSet<K>,
    /// Advanced by [`ProbeCache::clear`]: an answer asked before it is not
    /// kept, since what answers may have changed while it was asked.
    generation: u64,
}

/// The answers of one kind of probe (see the module documentation).
pub struct ProbeCache<K, V> {
    inner: Arc<Mutex<Inner<K, V>>>,
}

impl<K, V> Default for ProbeCache<K, V> {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                entries: HashMap::new(),
                refreshing: HashSet::new(),
                generation: 0,
            })),
        }
    }
}

impl<K, V> ProbeCache<K, V>
where
    K: Eq + Hash + Clone + Send + 'static,
    V: Clone + Send + 'static,
{
    /// The answer to `key`: from the cache when `mode` allows it, otherwise
    /// from `probe`, which the cache then keeps.
    pub async fn get<F, Fut>(&self, key: K, mode: ProbeMode, probe: F) -> V
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = V> + Send + 'static,
    {
        if mode == ProbeMode::Cached {
            match self.cached(&key) {
                Some((age, value)) if age < FRESH_FOR => return value,
                Some((age, value)) if age < STALE_FOR => {
                    self.refresh(key, probe);
                    return value;
                }
                _ => {}
            }
        }
        let generation = self.generation();
        let value = probe().await;
        self.store(key, value.clone(), generation);
        value
    }

    /// Forget every answer: what answers may have changed.
    pub fn clear(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.entries.clear();
            inner.generation = inner.generation.wrapping_add(1);
        }
    }

    fn generation(&self) -> u64 {
        self.inner.lock().map(|i| i.generation).unwrap_or(0)
    }

    fn cached(&self, key: &K) -> Option<(Duration, V)> {
        let inner = self.inner.lock().ok()?;
        inner
            .entries
            .get(key)
            .map(|entry| (entry.at.elapsed(), entry.value.clone()))
    }

    /// Replace `key`'s answer in the background, unless that is under way.
    fn refresh<F, Fut>(&self, key: K, probe: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = V> + Send + 'static,
    {
        let generation = {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            if !inner.refreshing.insert(key.clone()) {
                return;
            }
            inner.generation
        };
        let cache = Self {
            inner: Arc::clone(&self.inner),
        };
        tokio::spawn(async move {
            let value = probe().await;
            cache.store(key.clone(), value, generation);
            if let Ok(mut inner) = cache.inner.lock() {
                inner.refreshing.remove(&key);
            }
        });
    }

    /// Keep `value` as `key`'s answer, unless the cache was cleared since
    /// it was asked for (`generation`).
    fn store(&self, key: K, value: V, generation: u64) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.generation != generation {
            return;
        }
        if !inner.entries.contains_key(&key) && inner.entries.len() >= MAX_ENTRIES {
            let oldest = inner
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.at)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                inner.entries.remove(&oldest);
            }
        }
        inner.entries.insert(
            key,
            Entry {
                at: Instant::now(),
                value,
            },
        );
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().map(|i| i.entries.len()).unwrap_or(0)
    }
}

/// The network checks reachability makes of an address, one cache each.
#[derive(Default)]
pub struct Probes {
    lookups: ProbeCache<String, Result<Vec<IpAddr>, String>>,
    forwards: ProbeCache<String, ForwardProbe>,
    gates: ProbeCache<String, GateProbe>,
    plain_http: ProbeCache<String, PlainHttp>,
}

impl Probes {
    /// What `host` resolves to.
    pub async fn lookup(&self, host: &str, mode: ProbeMode) -> Result<Vec<IpAddr>, String> {
        let host = host.to_string();
        self.lookups
            .get(host.clone(), mode, move || async move {
                super::service::resolve(&host).await
            })
            .await
    }

    /// What `https://<host>/` answers (see [`super::forward_check`]).
    pub async fn forward(&self, host: &str, key: &str, mode: ProbeMode) -> ForwardProbe {
        let (host, key) = (host.to_string(), key.to_string());
        self.forwards
            .get(host.clone(), mode, move || async move {
                super::forward_check::probe(&host, &key).await
            })
            .await
    }

    /// Whether what answers at `host` is its gate (see [`super::gate_check`]).
    pub async fn gate(
        &self,
        host: &str,
        gate: GateKind,
        team_domain: Option<String>,
        key: &str,
        mode: ProbeMode,
    ) -> GateProbe {
        // The same host checked for another gate is another question.
        let cache_key = format!("{host}\n{gate:?}\n{team_domain:?}");
        let (host, key) = (host.to_string(), key.to_string());
        self.gates
            .get(cache_key, mode, move || async move {
                super::gate_check::probe(&host, gate, team_domain.as_deref(), &key).await
            })
            .await
    }

    /// What `http://<host>/` answers (see [`super::http_check`]).
    pub async fn plain_http(&self, host: &str, mode: ProbeMode) -> PlainHttp {
        let host = host.to_string();
        self.plain_http
            .get(host.clone(), mode, move || async move {
                super::http_check::probe(&host).await
            })
            .await
    }

    /// Forget every answer (see [`ProbeCache::clear`]).
    pub fn clear(&self) {
        self.lookups.clear();
        self.forwards.clear();
        self.gates.clear();
        self.plain_http.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A probe that counts its calls and answers with the count.
    fn counting(calls: &Arc<AtomicU32>) -> impl FnOnce() -> std::future::Ready<u32> {
        let calls = Arc::clone(calls);
        move || std::future::ready(calls.fetch_add(1, Ordering::SeqCst) + 1)
    }

    #[tokio::test(start_paused = true)]
    async fn a_fresh_answer_is_served_without_asking_again() {
        let cache = ProbeCache::<String, u32>::default();
        let calls = Arc::new(AtomicU32::new(0));

        let first = cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;
        tokio::time::advance(FRESH_FOR - Duration::from_secs(1)).await;
        let second = cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;

        assert_eq!((first, second), (1, 1));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_answer_is_served_at_once_and_replaced_in_the_background() {
        let cache = ProbeCache::<String, u32>::default();
        let calls = Arc::new(AtomicU32::new(0));
        cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;
        tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;

        // A probe that would take the whole timeout is not waited for.
        let slow_calls = Arc::clone(&calls);
        let served = tokio::time::timeout(
            Duration::from_millis(1),
            cache.get("a.test".into(), ProbeMode::Cached, move || async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                slow_calls.fetch_add(1, Ordering::SeqCst) + 1
            }),
        )
        .await
        .expect("the stale answer is served without waiting for the probe");
        assert_eq!(served, 1);

        tokio::time::sleep(Duration::from_secs(6)).await;
        let refreshed = cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;
        assert_eq!(refreshed, 2, "the background probe replaced the answer");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn one_background_probe_refreshes_a_key_however_often_it_is_read() {
        let cache = ProbeCache::<String, u32>::default();
        let calls = Arc::new(AtomicU32::new(0));
        cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;
        tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;

        for _ in 0..5 {
            let calls = Arc::clone(&calls);
            cache
                .get("a.test".into(), ProbeMode::Cached, move || async move {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    calls.fetch_add(1, Ordering::SeqCst) + 1
                })
                .await;
        }
        tokio::time::sleep(Duration::from_secs(6)).await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_too_old_to_serve_is_asked_for_inline() {
        let cache = ProbeCache::<String, u32>::default();
        let calls = Arc::new(AtomicU32::new(0));
        cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;
        tokio::time::advance(STALE_FOR + Duration::from_secs(1)).await;

        let answer = cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;

        assert_eq!(answer, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fresh_read_always_asks_and_updates_the_cache() {
        let cache = ProbeCache::<String, u32>::default();
        let calls = Arc::new(AtomicU32::new(0));
        cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;

        let fresh = cache
            .get("a.test".into(), ProbeMode::Fresh, counting(&calls))
            .await;
        let next = cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;

        assert_eq!((fresh, next), (2, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn clearing_makes_the_next_read_ask_again() {
        let cache = ProbeCache::<String, u32>::default();
        let calls = Arc::new(AtomicU32::new(0));
        cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;

        cache.clear();
        let answer = cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;

        assert_eq!(answer, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_cache_keeps_a_bounded_number_of_answers() {
        let cache = ProbeCache::<u32, u32>::default();
        for key in 0..(MAX_ENTRIES as u32 + 10) {
            cache
                .get(key, ProbeMode::Cached, move || std::future::ready(key))
                .await;
            tokio::time::advance(Duration::from_millis(1)).await;
        }

        assert_eq!(cache.len(), MAX_ENTRIES);
        let calls = Arc::new(AtomicU32::new(0));
        let oldest = cache.get(0, ProbeMode::Cached, counting(&calls)).await;
        assert_eq!(oldest, 1, "the oldest answer was the one dropped");
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_asked_before_a_clear_is_not_kept() {
        let cache = ProbeCache::<String, u32>::default();
        let calls = Arc::new(AtomicU32::new(0));
        cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;
        tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;
        // A background refresh is under way when a run ends.
        let slow = Arc::clone(&calls);
        cache
            .get("a.test".into(), ProbeMode::Cached, move || async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                slow.fetch_add(1, Ordering::SeqCst) + 1
            })
            .await;
        cache.clear();
        tokio::time::sleep(Duration::from_secs(6)).await;

        let answer = cache
            .get("a.test".into(), ProbeMode::Cached, counting(&calls))
            .await;
        assert_eq!(answer, 3, "the refresh from before the clear was dropped");
    }
}
