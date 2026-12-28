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
//! Only network answers are kept, keyed by the environment that asked and
//! what it asked: the verdict is still worked out from current settings on
//! every read. A host never asked is probed inline, so a new domain is
//! checked at once. A run changes what its environment's addresses answer
//! (tunnels, DNS records), so once it has run, or been undone, that
//! environment's answers are forgotten; other environments keep theirs.
//! Checks that must observe the present (after a deployment goes live, one
//! domain's own check) use [`ProbeMode::Fresh`], which always asks and
//! refreshes the cache for the next read.
//!
//! Answers land in the order their probes started, not the order they
//! finish: a slow probe never overwrites what a later one already found.

use super::forward_check::ForwardProbe;
use super::gate_check::GateProbe;
use super::http_check::PlainHttp;
use super::internal_check::{InternalProbe, Question};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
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

/// One question one environment asked: a host, or a host and its gate.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProbeKey {
    pub environment_id: i32,
    pub question: String,
}

impl ProbeKey {
    pub fn new(environment_id: i32, question: impl Into<String>) -> Self {
        Self {
            environment_id,
            question: question.into(),
        }
    }
}

struct Entry<V> {
    at: Instant,
    /// When its probe started, in [`Inner::started`] order.
    started: u64,
    value: V,
}

struct Inner<V> {
    entries: HashMap<ProbeKey, Entry<V>>,
    /// Keys a background probe is already refreshing.
    refreshing: HashSet<ProbeKey>,
    /// Probes started so far: each probe's place in the order.
    started: u64,
    /// The places of the probes still running.
    in_flight: BTreeSet<u64>,
    /// Per environment, the place in the order when its answers were last
    /// forgotten. A probe started at or before it is not kept: what answers
    /// may have changed while it was asked. Kept only while such a probe is
    /// still running, so environments no longer probed leave nothing behind.
    forgotten_at: HashMap<i32, u64>,
}

impl<V> Inner<V> {
    /// Start a probe: its place in the order.
    fn start(&mut self) -> u64 {
        self.started += 1;
        self.in_flight.insert(self.started);
        self.started
    }

    /// Whether a probe of `environment_id` started at `started` began before
    /// its environment's answers were last forgotten.
    fn outdated(&self, environment_id: i32, started: u64) -> bool {
        self.forgotten_at
            .get(&environment_id)
            .is_some_and(|forgotten| started <= *forgotten)
    }

    /// A probe ended (answered, was cancelled or panicked): drop what only it
    /// needed.
    fn finish(&mut self, started: u64, refreshing: Option<&ProbeKey>) {
        self.in_flight.remove(&started);
        if let Some(key) = refreshing {
            self.refreshing.remove(key);
        }
        self.prune_forgotten();
    }

    /// Keep a forget mark only while a probe started before it still runs.
    fn prune_forgotten(&mut self) {
        match self.in_flight.first().copied() {
            Some(oldest) => self.forgotten_at.retain(|_, at| oldest <= *at),
            None => self.forgotten_at.clear(),
        }
    }
}

/// A running probe's place in the order. Dropping it, however the probe
/// ends (answered, cancelled with its read, or panicked), releases the place
/// and the key's background-refresh marker.
struct InFlight<V> {
    inner: Arc<Mutex<Inner<V>>>,
    started: u64,
    refreshing: Option<ProbeKey>,
}

impl<V> Drop for InFlight<V> {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.finish(self.started, self.refreshing.as_ref());
        }
    }
}

/// The answers of one kind of probe (see the module documentation).
pub struct ProbeCache<V> {
    inner: Arc<Mutex<Inner<V>>>,
    /// Whether an answer says nothing about the address: it is not kept, and
    /// the last one that did stands.
    says_nothing: fn(&V) -> bool,
}

impl<V> ProbeCache<V> {
    fn leaving_out(says_nothing: fn(&V) -> bool) -> Self {
        Self {
            says_nothing,
            ..Self::default()
        }
    }
}

impl<V> Default for ProbeCache<V> {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                entries: HashMap::new(),
                refreshing: HashSet::new(),
                started: 0,
                in_flight: BTreeSet::new(),
                forgotten_at: HashMap::new(),
            })),
            says_nothing: |_| false,
        }
    }
}

impl<V> ProbeCache<V>
where
    V: Clone + Send + 'static,
{
    /// The answer to `key`: from the cache when `mode` allows it, otherwise
    /// from `probe`, which the cache then keeps.
    pub async fn get<F, Fut>(&self, key: ProbeKey, mode: ProbeMode, probe: F) -> V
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
        let Some(running) = self.start(None) else {
            return probe().await;
        };
        let value = probe().await;
        if (self.says_nothing)(&value) {
            // The last answer now, not when the probe began.
            return self.last(&key).unwrap_or(value);
        }
        self.store(key, value.clone(), running.started);
        value
    }

    /// Forget what `environment_id` was answered: what answers there may
    /// have changed.
    pub fn forget_environment(&self, environment_id: i32) {
        if let Ok(mut inner) = self.inner.lock() {
            inner
                .entries
                .retain(|key, _| key.environment_id != environment_id);
            let now = inner.started;
            inner.forgotten_at.insert(environment_id, now);
            inner.prune_forgotten();
        }
    }

    /// The last answer to `key`, however old, without asking.
    pub fn last(&self, key: &ProbeKey) -> Option<V> {
        self.cached(key).map(|(_, value)| value)
    }

    fn cached(&self, key: &ProbeKey) -> Option<(Duration, V)> {
        let inner = self.inner.lock().ok()?;
        inner
            .entries
            .get(key)
            .map(|entry| (entry.at.elapsed(), entry.value.clone()))
    }

    fn start(&self, refreshing: Option<ProbeKey>) -> Option<InFlight<V>> {
        let started = self.inner.lock().ok()?.start();
        Some(InFlight {
            inner: Arc::clone(&self.inner),
            started,
            refreshing,
        })
    }

    /// Replace `key`'s answer in the background, unless that is under way.
    fn refresh<F, Fut>(&self, key: ProbeKey, probe: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = V> + Send + 'static,
    {
        {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            if !inner.refreshing.insert(key.clone()) {
                return;
            }
        }
        // The guard is the task's: it releases the marker however the task
        // ends, a panicking probe included.
        let Some(running) = self.start(Some(key.clone())) else {
            if let Ok(mut inner) = self.inner.lock() {
                inner.refreshing.remove(&key);
            }
            return;
        };
        let cache = Self {
            inner: Arc::clone(&self.inner),
            says_nothing: self.says_nothing,
        };
        tokio::spawn(async move {
            let value = probe().await;
            if !(cache.says_nothing)(&value) {
                cache.store(key, value, running.started);
            }
            drop(running);
        });
    }

    /// Keep `value` as `key`'s answer, unless its environment's answers were
    /// forgotten since the probe started, or a probe started later already
    /// stored one.
    fn store(&self, key: ProbeKey, value: V, started: u64) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.outdated(key.environment_id, started) {
            return;
        }
        if let Some(existing) = inner.entries.get(&key) {
            if existing.started > started {
                return;
            }
        } else if inner.entries.len() >= MAX_ENTRIES {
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
                started,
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
pub struct Probes {
    lookups: ProbeCache<Result<Vec<IpAddr>, String>>,
    forwards: ProbeCache<ForwardProbe>,
    gates: ProbeCache<GateProbe>,
    plain_http: ProbeCache<PlainHttp>,
    internal: ProbeCache<InternalProbe>,
}

impl Default for Probes {
    fn default() -> Self {
        Self {
            lookups: ProbeCache::default(),
            forwards: ProbeCache::default(),
            gates: ProbeCache::default(),
            plain_http: ProbeCache::default(),
            // It fell asleep since it was last looked at.
            internal: ProbeCache::leaving_out(|found| matches!(found, InternalProbe::Asleep)),
        }
    }
}

impl Probes {
    /// What `host` resolves to.
    pub async fn lookup(
        &self,
        environment_id: i32,
        host: &str,
        mode: ProbeMode,
    ) -> Result<Vec<IpAddr>, String> {
        let host = host.to_string();
        self.lookups
            .get(
                ProbeKey::new(environment_id, host.clone()),
                mode,
                move || async move { super::service::resolve(&host).await },
            )
            .await
    }

    /// What `https://<host>/` answers (see [`super::forward_check`]).
    pub async fn forward(
        &self,
        environment_id: i32,
        host: &str,
        key: &str,
        mode: ProbeMode,
    ) -> ForwardProbe {
        let (host, key) = (host.to_string(), key.to_string());
        self.forwards
            .get(
                ProbeKey::new(environment_id, host.clone()),
                mode,
                move || async move { super::forward_check::probe(&host, &key).await },
            )
            .await
    }

    /// Whether what answers at `host` is its gate (see [`super::gate_check`]).
    pub async fn gate(
        &self,
        environment_id: i32,
        host: &str,
        gate: GateKind,
        team_domain: Option<String>,
        key: &str,
        mode: ProbeMode,
    ) -> GateProbe {
        // The same host checked for another gate is another question.
        let question = format!("{host}\n{gate:?}\n{team_domain:?}");
        let (host, key) = (host.to_string(), key.to_string());
        self.gates
            .get(
                ProbeKey::new(environment_id, question),
                mode,
                move || async move {
                    super::gate_check::probe(&host, gate, team_domain.as_deref(), &key).await
                },
            )
            .await
    }

    /// What `http://<host>/` answers (see [`super::http_check`]).
    pub async fn plain_http(&self, environment_id: i32, host: &str, mode: ProbeMode) -> PlainHttp {
        let host = host.to_string();
        self.plain_http
            .get(
                ProbeKey::new(environment_id, host.clone()),
                mode,
                move || async move { super::http_check::probe(&host).await },
            )
            .await
    }

    /// Whether the app opens from this server (see [`super::internal_check`]).
    /// An environment that is asleep is not asked, because that would wake
    /// it: its last answer stands.
    pub async fn internal(
        &self,
        environment_id: i32,
        question: &Question,
        key: &str,
        mode: ProbeMode,
        asleep: bool,
    ) -> InternalProbe {
        let cache_key = ProbeKey::new(environment_id, question.key());
        if asleep {
            return self
                .internal
                .last(&cache_key)
                .unwrap_or(InternalProbe::Asleep);
        }
        let (question, key) = (question.clone(), key.to_string());
        self.internal
            .get(cache_key, mode, move || async move {
                super::internal_check::probe(&question, &key, mode).await
            })
            .await
    }

    /// Forget what `environment_id`'s addresses answered (see
    /// [`ProbeCache::forget_environment`]).
    pub fn forget_environment(&self, environment_id: i32) {
        self.lookups.forget_environment(environment_id);
        self.forwards.forget_environment(environment_id);
        self.gates.forget_environment(environment_id);
        self.plain_http.forget_environment(environment_id);
        self.internal.forget_environment(environment_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    const ENV: i32 = 7;

    fn key(question: &str) -> ProbeKey {
        ProbeKey::new(ENV, question)
    }

    /// A probe that counts its calls and answers with the count.
    fn counting(calls: &Arc<AtomicU32>) -> impl FnOnce() -> std::future::Ready<u32> {
        let calls = Arc::clone(calls);
        move || std::future::ready(calls.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// A probe that answers `value` after `delay`.
    fn answering_after(
        delay: Duration,
        value: u32,
    ) -> impl FnOnce() -> std::pin::Pin<Box<dyn Future<Output = u32> + Send>> {
        move || {
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                value
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_fresh_answer_is_served_without_asking_again() {
        let cache = ProbeCache::<u32>::default();
        let calls = Arc::new(AtomicU32::new(0));

        let first = cache
            .get(key("a.test"), ProbeMode::Cached, counting(&calls))
            .await;
        tokio::time::advance(FRESH_FOR - Duration::from_secs(1)).await;
        let second = cache
            .get(key("a.test"), ProbeMode::Cached, counting(&calls))
            .await;

        assert_eq!((first, second), (1, 1));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_answer_is_served_at_once_and_replaced_in_the_background() {
        let cache = ProbeCache::<u32>::default();
        cache
            .get(key("a.test"), ProbeMode::Cached, || std::future::ready(1))
            .await;
        tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;

        // A probe that would take the whole timeout is not waited for.
        let served = tokio::time::timeout(
            Duration::from_millis(1),
            cache.get(
                key("a.test"),
                ProbeMode::Cached,
                answering_after(Duration::from_secs(5), 2),
            ),
        )
        .await
        .expect("the stale answer is served without waiting for the probe");
        assert_eq!(served, 1);

        tokio::time::sleep(Duration::from_secs(6)).await;
        let refreshed = cache
            .get(key("a.test"), ProbeMode::Cached, || std::future::ready(99))
            .await;
        assert_eq!(refreshed, 2, "the background probe replaced the answer");
    }

    #[tokio::test(start_paused = true)]
    async fn one_background_probe_refreshes_a_key_however_often_it_is_read() {
        let cache = ProbeCache::<u32>::default();
        let calls = Arc::new(AtomicU32::new(0));
        cache
            .get(key("a.test"), ProbeMode::Cached, counting(&calls))
            .await;
        tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;

        for _ in 0..5 {
            let calls = Arc::clone(&calls);
            cache
                .get(key("a.test"), ProbeMode::Cached, move || async move {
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
        let cache = ProbeCache::<u32>::default();
        let calls = Arc::new(AtomicU32::new(0));
        cache
            .get(key("a.test"), ProbeMode::Cached, counting(&calls))
            .await;
        tokio::time::advance(STALE_FOR + Duration::from_secs(1)).await;

        let answer = cache
            .get(key("a.test"), ProbeMode::Cached, counting(&calls))
            .await;

        assert_eq!(answer, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fresh_read_always_asks_and_updates_the_cache() {
        let cache = ProbeCache::<u32>::default();
        let calls = Arc::new(AtomicU32::new(0));
        cache
            .get(key("a.test"), ProbeMode::Cached, counting(&calls))
            .await;

        let fresh = cache
            .get(key("a.test"), ProbeMode::Fresh, counting(&calls))
            .await;
        let next = cache
            .get(key("a.test"), ProbeMode::Cached, counting(&calls))
            .await;

        assert_eq!((fresh, next), (2, 2));
    }

    // A background refresh started before a fresh check, and answering after
    // it, must not put its older answer back over the fresh one.
    #[tokio::test(start_paused = true)]
    async fn a_slow_older_probe_never_overwrites_a_newer_answer() {
        let cache = ProbeCache::<u32>::default();
        cache
            .get(key("a.test"), ProbeMode::Cached, || std::future::ready(1))
            .await;
        tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;
        // The background refresh starts first and answers last.
        cache
            .get(
                key("a.test"),
                ProbeMode::Cached,
                answering_after(Duration::from_secs(5), 2),
            )
            .await;

        let fresh = cache
            .get(key("a.test"), ProbeMode::Fresh, || std::future::ready(3))
            .await;
        tokio::time::sleep(Duration::from_secs(6)).await;
        let served = cache
            .get(key("a.test"), ProbeMode::Cached, || std::future::ready(99))
            .await;

        assert_eq!((fresh, served), (3, 3));
    }

    // A newer probe that was dropped before it answered stored nothing, so
    // the older one's answer is still kept.
    #[tokio::test(start_paused = true)]
    async fn an_older_answer_is_kept_when_the_newer_probe_never_finished() {
        let cache = ProbeCache::<u32>::default();
        cache
            .get(key("a.test"), ProbeMode::Cached, || std::future::ready(1))
            .await;
        tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;
        cache
            .get(
                key("a.test"),
                ProbeMode::Cached,
                answering_after(Duration::from_secs(5), 2),
            )
            .await;

        // A fresh check started after it, then abandoned (its request ended).
        let abandoned = tokio::time::timeout(
            Duration::from_secs(1),
            cache.get(
                key("a.test"),
                ProbeMode::Fresh,
                answering_after(Duration::from_secs(60), 3),
            ),
        )
        .await;
        assert!(abandoned.is_err());
        tokio::time::sleep(Duration::from_secs(6)).await;

        let served = cache
            .get(key("a.test"), ProbeMode::Cached, || std::future::ready(99))
            .await;
        assert_eq!(served, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn forgetting_an_environment_makes_its_next_read_ask_again() {
        let cache = ProbeCache::<u32>::default();
        let calls = Arc::new(AtomicU32::new(0));
        cache
            .get(key("a.test"), ProbeMode::Cached, counting(&calls))
            .await;

        cache.forget_environment(ENV);
        let answer = cache
            .get(key("a.test"), ProbeMode::Cached, counting(&calls))
            .await;

        assert_eq!(answer, 2);
    }

    // A run on one environment leaves the answers of the others alone.
    #[tokio::test(start_paused = true)]
    async fn forgetting_an_environment_keeps_the_others_answers() {
        let cache = ProbeCache::<u32>::default();
        let other = ProbeKey::new(ENV + 1, "b.test");
        cache
            .get(other.clone(), ProbeMode::Cached, || std::future::ready(1))
            .await;

        cache.forget_environment(ENV);
        let answer = cache
            .get(other, ProbeMode::Cached, || std::future::ready(2))
            .await;

        assert_eq!(answer, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_asked_before_its_environment_was_forgotten_is_not_kept() {
        let cache = ProbeCache::<u32>::default();
        cache
            .get(key("a.test"), ProbeMode::Cached, || std::future::ready(1))
            .await;
        tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;
        // A background refresh is under way when a run ends.
        cache
            .get(
                key("a.test"),
                ProbeMode::Cached,
                answering_after(Duration::from_secs(5), 2),
            )
            .await;
        cache.forget_environment(ENV);
        tokio::time::sleep(Duration::from_secs(6)).await;

        let answer = cache
            .get(key("a.test"), ProbeMode::Cached, || std::future::ready(3))
            .await;
        assert_eq!(answer, 3, "the refresh from before the run was dropped");
    }

    fn forget_marks(cache: &ProbeCache<u32>) -> usize {
        cache
            .inner
            .lock()
            .map(|i| i.forgotten_at.len())
            .unwrap_or(0)
    }

    /// Forgetting environments nobody is probing leaves nothing behind, and
    /// a mark kept for a running probe goes once that probe ends.
    #[tokio::test(start_paused = true)]
    async fn forget_marks_last_only_while_an_older_probe_runs() {
        let cache = Arc::new(ProbeCache::<u32>::default());
        for environment in 0..100 {
            cache.forget_environment(environment);
        }
        assert_eq!(forget_marks(&cache), 0);

        let slow = tokio::spawn({
            let cache = Arc::clone(&cache);
            async move {
                cache
                    .get(
                        key("a.test"),
                        ProbeMode::Fresh,
                        answering_after(Duration::from_secs(5), 1),
                    )
                    .await
            }
        });
        tokio::task::yield_now().await;
        cache.forget_environment(ENV);
        assert_eq!(forget_marks(&cache), 1, "the running probe still needs it");

        slow.await.unwrap();
        assert_eq!(forget_marks(&cache), 0);
        assert_eq!(cache.len(), 0, "the probe began before the forget");
    }

    /// A read cancelled while its probe runs releases its place.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_read_releases_its_place() {
        let cache = ProbeCache::<u32>::default();
        let cancelled = tokio::time::timeout(
            Duration::from_millis(1),
            cache.get(
                key("a.test"),
                ProbeMode::Fresh,
                answering_after(Duration::from_secs(5), 1),
            ),
        )
        .await;
        assert!(cancelled.is_err());
        assert!(cache.inner.lock().unwrap().in_flight.is_empty());
    }

    async fn panicking() -> u32 {
        panic!("probe failed")
    }

    /// A background probe that panics releases its key, so a later stale
    /// read can refresh it again.
    #[tokio::test(start_paused = true)]
    async fn a_background_probe_that_panics_releases_its_key() {
        let cache = ProbeCache::<u32>::default();
        cache
            .get(key("a.test"), ProbeMode::Cached, || std::future::ready(1))
            .await;
        tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;
        cache.get(key("a.test"), ProbeMode::Cached, panicking).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        {
            let inner = cache.inner.lock().unwrap();
            assert!(inner.refreshing.is_empty(), "the marker was released");
            assert!(inner.in_flight.is_empty());
        }

        cache
            .get(key("a.test"), ProbeMode::Cached, || std::future::ready(2))
            .await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(
            cache
                .get(key("a.test"), ProbeMode::Cached, || std::future::ready(99))
                .await,
            2,
            "a later stale read refreshed the key"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_cache_keeps_a_bounded_number_of_answers() {
        let cache = ProbeCache::<u32>::default();
        for n in 0..(MAX_ENTRIES as u32 + 10) {
            cache
                .get(key(&n.to_string()), ProbeMode::Cached, move || {
                    std::future::ready(n)
                })
                .await;
            tokio::time::advance(Duration::from_millis(1)).await;
        }

        assert_eq!(cache.len(), MAX_ENTRIES);
        let oldest = cache
            .get(key("0"), ProbeMode::Cached, || std::future::ready(u32::MAX))
            .await;
        assert_eq!(oldest, u32::MAX, "the oldest answer was the one dropped");
    }

    /// A probe that learns nothing writes nothing: a newer answer that came
    /// in while it ran is the one that stands, not the one it started from.
    #[tokio::test(start_paused = true)]
    async fn a_probe_that_learns_nothing_keeps_the_newest_answer() {
        const NOTHING: u32 = 0;
        let cache = ProbeCache::<u32>::leaving_out(|value| *value == NOTHING);
        cache
            .get(key("a.test"), ProbeMode::Fresh, || std::future::ready(1))
            .await;
        let slow = cache.get(
            key("a.test"),
            ProbeMode::Fresh,
            answering_after(Duration::from_secs(5), NOTHING),
        );
        let newer = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            // Started later, and answered while the slow one still runs.
            cache
                .get(key("a.test"), ProbeMode::Fresh, || std::future::ready(2))
                .await
        };
        assert_eq!(tokio::join!(slow, newer), (2, 2));
        assert_eq!(cache.last(&key("a.test")), Some(2));

        // Nor does one in the background.
        tokio::time::advance(FRESH_FOR + Duration::from_secs(1)).await;
        cache
            .get(key("a.test"), ProbeMode::Cached, || {
                std::future::ready(NOTHING)
            })
            .await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(cache.last(&key("a.test")), Some(2));
    }

    /// An environment that falls asleep while it is being asked keeps the
    /// answer it had, like one that was known to be asleep.
    #[tokio::test]
    async fn an_environment_that_falls_asleep_keeps_its_last_answer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = [0_u8; 2048];
                let _ = stream.read(&mut head).await;
                let source = temps_core::probe_auth::RESPONSE_SOURCE_HEADER;
                let _ = stream
                    .write_all(
                        format!(
                            "HTTP/1.1 503 Service Unavailable\r\n{source}: asleep\r\n\
                             Content-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        let url = format!("http://app.example.test:{port}/");
        let question = Question {
            host: "app.example.test".to_string(),
            ips: vec![IpAddr::from([127, 0, 0, 1])],
            elsewhere: false,
            loopback_left_out: false,
            urls: vec![url.clone()],
            signed_in: false,
        };
        let probes = Probes::default();
        let ask = || probes.internal(ENV, &question, "key", ProbeMode::Fresh, false);
        assert_eq!(ask().await, InternalProbe::Asleep);

        let opened = InternalProbe::Opens { url };
        let kept = opened.clone();
        probes
            .internal
            .get(key(&question.key()), ProbeMode::Fresh, || {
                std::future::ready(kept)
            })
            .await;
        assert_eq!(ask().await, opened);
    }
}
