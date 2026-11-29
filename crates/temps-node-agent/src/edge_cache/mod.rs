// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The shared HTTP cache of an edge's public ingress (ADR-119 D3).
//!
//! It stores what an app declares cacheable for a shared cache
//! ([`policy`]), keyed by scheme, host, deployment, path and encoding
//! class. The
//! deployment in the key is the purge: when a deployment goes live its host
//! gets a new deployment id, and nothing stored for the old one can be
//! reached again.
//!
//! ## Hot path
//!
//! A lookup is one read of a concurrent map and an `Arc` clone; counters
//! are atomics. Storing, refreshing a stale entry and pre-warming a
//! deployment all happen off the request path: a store runs when the
//! response body the client is already receiving ends, and refreshes go
//! through a bounded queue with `try_send`, dropped and counted when it is
//! full.
//!
//! ## Memory
//!
//! Three limits, each enforced in bytes:
//!
//! - the stored bodies, by weight: `capacity_bytes`;
//! - bodies that are no longer stored (evicted, replaced, retired) while a
//!   response that was answered from them is still being sent, or a refresh
//!   of them is running: [`SENDING_BUDGET_BYTES`]. A slow client keeps such
//!   a body alive, so while they hold that much nothing new is stored;
//! - the copies being taken of responses on their way to a client:
//!   [`COPY_BUDGET_BYTES`], charged for what is allocated, not for what has
//!   arrived. A response that does not fit is passed on uncopied.
//!
//! Each case is counted. Refreshes and pre-warm fetches add at most
//! [`MAX_OBJECT_BYTES`] for each of the [`FILL_CONCURRENCY`] in flight per
//! worker.

pub mod policy;
pub mod prewarm;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures::StreamExt;
use serde::Serialize;
use tokio::sync::mpsc;
use tracing::debug;

pub use policy::{EncodingClass, Lifetime, NotStored};

/// Bodies kept in memory, in bytes, least recently used evicted first.
/// Sized for an edge on the 1 vCPU / 2 GB target, next to the agent.
pub const DEFAULT_MEMORY_BYTES: u64 = 64 * 1024 * 1024;
/// Largest body stored. A larger response is streamed through uncached.
pub const MAX_OBJECT_BYTES: usize = 8 * 1024 * 1024;
/// Bytes held by copies of responses that are still on their way to a
/// client, across every connection. A copy lives outside the stored bodies
/// until its response ends, and a slow client keeps it there, so without a
/// limit many concurrent first requests could each hold [`MAX_OBJECT_BYTES`].
/// A response that does not fit is passed on uncopied; a later request for
/// it fills the cache instead.
pub const COPY_BUDGET_BYTES: usize = 32 * 1024 * 1024;
/// Bytes of bodies that are no longer stored but not yet freed: a hit
/// hands its client the stored body itself, so an entry evicted while a
/// slow client is still reading stays in memory until that response ends.
/// Together with the stored bodies they never exceed the capacity plus
/// this; while they would, a new response is not stored.
pub const SENDING_BUDGET_BYTES: usize = 32 * 1024 * 1024;
/// Stale entries waiting for a background refresh. A refresh that does not
/// fit is dropped and counted; the next request for that entry asks again.
const REFRESH_QUEUE: usize = 256;
/// Refreshes and pre-warm fetches in flight at once, per worker.
pub const FILL_CONCURRENCY: usize = 4;
/// One fetch of one object from a backend, start to end.
const FILL_TIMEOUT: Duration = Duration::from_secs(30);

/// Response header that says what the cache did with a request.
pub const CACHE_STATUS_HEADER: HeaderName = HeaderName::from_static("x-temps-cache");

/// When the backend attempt that produced a response began. The proxy puts
/// it in the response's extensions; the time the app took to answer is
/// part of the response's age (RFC 9111 §4.2.3), so a slow answer that
/// reports `Age: 45` is not taken for 45 seconds old.
#[derive(Debug, Clone, Copy)]
pub struct Requested(pub Instant);

/// When a response was asked for and when its headers arrived.
#[derive(Debug, Clone, Copy)]
struct Arrival {
    /// What its age is counted from.
    requested: Instant,
    /// What orders it among other answers for the same key.
    received: Instant,
}

impl Arrival {
    fn now() -> Self {
        let now = Instant::now();
        Self {
            requested: now,
            received: now,
        }
    }

    /// Of a response that has just arrived, asked for when its extensions
    /// say, or now when they say nothing.
    fn of(response: &Response) -> Self {
        let received = Instant::now();
        let requested = response
            .extensions()
            .get::<Requested>()
            .map_or(received, |requested| requested.0.min(received));
        Self {
            requested,
            received,
        }
    }
}

/// The lifetime of a response, or why it is not stored: as
/// [`policy::response_lifetime`], with the time the app took to answer added
/// to the age the response reports.
fn lifetime_on_arrival(
    status: StatusCode,
    headers: &HeaderMap,
    class: EncodingClass,
    arrival: Arrival,
) -> Result<Lifetime, NotStored> {
    let lifetime = policy::response_lifetime(status, headers, class)?;
    let age = lifetime.age.saturating_add(arrival.requested.elapsed());
    match lifetime.freshness_at(age) {
        Some(Freshness::Fresh | Freshness::StaleWhileRevalidate) => Ok(lifetime),
        // Nothing a visitor could be served without asking the backend.
        _ => Err(NotStored::Expired),
    }
}

/// The scheme a visitor reached the listener with. Part of the key: the
/// app is told the scheme (`X-Forwarded-Proto`) and may answer differently
/// for each, with absolute links or a redirect, so what it said to one is
/// never served to the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    /// The scheme of a listener, from the `X-Forwarded-Proto` it sends.
    pub fn of_listener(forwarded_proto: &str) -> Self {
        if forwarded_proto.eq_ignore_ascii_case("https") {
            Scheme::Https
        } else {
            Scheme::Http
        }
    }

    /// The value of `X-Forwarded-Proto` for this scheme.
    pub fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }

    fn key_char(self) -> char {
        match self {
            Scheme::Http => 'p',
            Scheme::Https => 's',
        }
    }
}

/// The key of one stored response.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey(String);

impl CacheKey {
    /// `host` must be the lower-cased host the route was matched on, and
    /// `path_and_query` the request target as received. A route without a
    /// deployment (`None`) shares key space `0`.
    pub fn new(
        scheme: Scheme,
        host: &str,
        deployment_id: Option<i32>,
        path_and_query: &str,
        class: EncodingClass,
    ) -> Self {
        let mut key = String::with_capacity(host.len() + path_and_query.len() + 16);
        key.push(scheme.key_char());
        key.push(class.key_char());
        key.push_str(&deployment_id.unwrap_or(0).to_string());
        key.push('\n');
        key.push_str(host);
        key.push('\n');
        key.push_str(path_and_query);
        CacheKey(key)
    }
}

/// One stored response: the headers the client gets and the whole body.
#[derive(Debug)]
pub struct StoredResponse {
    headers: HeaderMap,
    body: Bytes,
    etag: Option<String>,
    /// When the app was asked and when its answer's headers arrived. The
    /// age counts from the request, so neither the time the app took to
    /// answer nor the time the body took is left out of it.
    arrival: Arrival,
    lifetime: Lifetime,
    /// Set while a background refresh of this entry is queued or running,
    /// so a stale entry under load asks for one refresh, not one per hit.
    refreshing: AtomicBool,
}

impl StoredResponse {
    fn weight(&self, key: &str) -> u32 {
        let headers: usize = self
            .headers
            .iter()
            .map(|(name, value)| name.as_str().len() + value.len() + 32)
            .sum();
        u32::try_from(self.body.len() + headers + key.len() + 128).unwrap_or(u32::MAX)
    }

    /// How old the response is (RFC 9111 §4.2.3): the age it arrived with
    /// plus the time since the app was asked for it. Freshness is decided
    /// on it and the `Age` header carries it, so a cache further down never
    /// takes the response for younger than the app's own caches said it
    /// was.
    pub fn age(&self) -> Duration {
        self.lifetime
            .age
            .saturating_add(self.arrival.requested.elapsed())
    }

    fn freshness(&self) -> Option<Freshness> {
        self.lifetime.freshness_at(self.age())
    }

    /// Whether the response may still answer a request in some way, now.
    /// [`Found::freshness`] says where it was when it was looked up; after
    /// waiting on a backend, ask again.
    pub fn still_usable(&self) -> bool {
        self.freshness().is_some()
    }

    /// The response a client gets from this entry: `304` with no body when
    /// its `If-None-Match` names the stored `ETag`, the stored response
    /// otherwise. `Age` says how old the response is.
    pub fn respond(&self, request_headers: &HeaderMap, status: CacheStatus) -> Response {
        let not_modified = policy::if_none_match_satisfied(request_headers, self.etag.as_deref());
        let mut response = Response::new(if not_modified {
            Body::empty()
        } else {
            Body::from(self.body.clone())
        });
        *response.status_mut() = if not_modified {
            StatusCode::NOT_MODIFIED
        } else {
            StatusCode::OK
        };
        let headers = response.headers_mut();
        for (name, value) in &self.headers {
            // A 304 carries no body, so nothing that describes one.
            if not_modified
                && (name == header::CONTENT_LENGTH
                    || name == header::CONTENT_ENCODING
                    || name == header::CONTENT_TYPE)
            {
                continue;
            }
            headers.append(name.clone(), value.clone());
        }
        headers.insert(header::AGE, HeaderValue::from(self.age().as_secs()));
        headers.insert(CACHE_STATUS_HEADER, status.header_value());
        response
    }
}

/// The bytes of a stored body, counted in the cache's `held` until the last
/// response that was handed them lets go.
struct HeldBody {
    bytes: Bytes,
    held: Arc<AtomicUsize>,
}

impl AsRef<[u8]> for HeldBody {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for HeldBody {
    fn drop(&mut self) {
        self.held.fetch_sub(self.bytes.len(), Ordering::AcqRel);
    }
}

/// Where a stored response is in its lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    Fresh,
    /// Past its lifetime; may be served while one refresh runs.
    StaleWhileRevalidate,
    /// Past that too; may be served only when the backend cannot answer.
    StaleIfError,
}

/// What the cache did with a request, as the `x-temps-cache` header says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheStatus {
    Hit,
    /// Served stale while a refresh runs.
    Stale,
    /// Served stale because the backend could not answer.
    StaleError,
    Miss,
}

impl CacheStatus {
    fn header_value(self) -> HeaderValue {
        HeaderValue::from_static(match self {
            CacheStatus::Hit => "HIT",
            CacheStatus::Stale => "STALE",
            CacheStatus::StaleError => "STALE-ERROR",
            CacheStatus::Miss => "MISS",
        })
    }
}

/// A stored response found for a request.
pub struct Found {
    pub response: Arc<StoredResponse>,
    pub freshness: Freshness,
}

/// One object to fetch from a backend and store: a stale entry to refresh,
/// or a deployment's asset to pre-warm.
#[derive(Debug, Clone)]
pub struct FillJob {
    /// The scheme the app is told, and the key the result is stored under.
    pub scheme: Scheme,
    pub host: String,
    pub deployment_id: Option<i32>,
    pub path_and_query: String,
    pub class: EncodingClass,
    /// `ip:port` of each backend, tried in order.
    pub backends: Vec<String>,
    /// The stale entry this refreshes: what the result may replace, and
    /// whose flag is cleared so a later request can ask again. Weak, so a
    /// queued refresh does not keep the body of an entry that was evicted
    /// while it waited; such a refresh is skipped.
    refreshes: Option<Weak<StoredResponse>>,
}

impl FillJob {
    pub fn new(
        scheme: Scheme,
        host: &str,
        deployment_id: Option<i32>,
        path_and_query: &str,
        class: EncodingClass,
        backends: Vec<String>,
    ) -> Self {
        Self {
            scheme,
            host: host.to_string(),
            deployment_id,
            path_and_query: path_and_query.to_string(),
            class,
            backends,
            refreshes: None,
        }
    }

    fn key(&self) -> CacheKey {
        CacheKey::new(
            self.scheme,
            &self.host,
            self.deployment_id,
            &self.path_and_query,
            self.class,
        )
    }
}

/// How a fill ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillOutcome {
    Stored,
    /// The app's response is not for a shared cache.
    NotStored(NotStored),
    /// Larger than [`MAX_OBJECT_BYTES`].
    TooLarge,
    /// No backend answered.
    Unreachable,
    /// Bodies still being sent held the memory ([`SENDING_BUDGET_BYTES`]).
    NoRoom,
    /// The entry this was to refresh is no longer the one stored: evicted,
    /// retired or replaced by a newer answer. What was fetched, if anything
    /// was, is dropped.
    Superseded,
}

/// How storing one response ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Commit {
    Stored,
    TooLarge,
    NoRoom,
    Superseded,
}

#[derive(Default)]
struct Counters {
    hits: AtomicU64,
    stale_hits: AtomicU64,
    stale_error_hits: AtomicU64,
    misses: AtomicU64,
    stored: AtomicU64,
    not_stored: AtomicU64,
    too_large: AtomicU64,
    copies_skipped: AtomicU64,
    stores_skipped: AtomicU64,
    refresh_dropped: AtomicU64,
    prewarmed: AtomicU64,
    prewarm_failed: AtomicU64,
}

/// Counters since the listener started, for the heartbeat and the console.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CacheStats {
    /// Served from the cache, fresh.
    pub hits: u64,
    /// Served stale while a refresh ran.
    pub stale_hits: u64,
    /// Served stale because the backend could not answer.
    pub stale_error_hits: u64,
    /// Cacheable requests that went to the backend.
    pub misses: u64,
    pub stored: u64,
    /// Responses the app did not mark for a shared cache.
    pub not_stored: u64,
    /// Responses larger than the object limit.
    pub too_large: u64,
    /// Cacheable responses passed on without a copy because the copies
    /// already being taken used the whole copy budget.
    pub copies_skipped: u64,
    /// Cacheable responses not stored because bodies that are no longer
    /// stored, but still being sent to clients, held the memory.
    pub stores_skipped: u64,
    /// Refreshes dropped because the refresh queue was full.
    pub refresh_dropped: u64,
    /// Assets stored by deploy-time pre-warming.
    pub prewarmed: u64,
    /// Pre-warm fetches that failed or were not cacheable.
    pub prewarm_failed: u64,
    pub entries: u64,
    pub bytes: u64,
    pub capacity_bytes: u64,
    /// Bytes of every body in memory: the stored ones and those still
    /// being sent after they stopped being stored.
    pub held_bytes: u64,
}

/// The cache. One per public ingress, shared by its listeners.
pub struct EdgeCache {
    entries: moka::future::Cache<String, Arc<StoredResponse>>,
    capacity_bytes: u64,
    counters: Counters,
    refresh: mpsc::Sender<FillJob>,
    /// Bytes reserved by copies in flight, never above `copy_budget`.
    copying: AtomicUsize,
    copy_budget: usize,
    /// Bytes of every body alive, stored or not, never above `held_budget`.
    held: Arc<AtomicUsize>,
    held_budget: usize,
}

impl EdgeCache {
    /// A cache holding at most `capacity_bytes` of responses, and the
    /// receiving end of its refresh queue for [`run_refresh_worker`].
    pub fn new(capacity_bytes: u64) -> (Arc<Self>, mpsc::Receiver<FillJob>) {
        Self::with_copy_budget(capacity_bytes, COPY_BUDGET_BYTES)
    }

    /// [`EdgeCache::new`] with another limit on the copies in flight.
    pub fn with_copy_budget(
        capacity_bytes: u64,
        copy_budget: usize,
    ) -> (Arc<Self>, mpsc::Receiver<FillJob>) {
        Self::with_budgets(capacity_bytes, copy_budget, SENDING_BUDGET_BYTES)
    }

    /// [`EdgeCache::new`] with other limits on the copies in flight and on
    /// the bodies still being sent after they stopped being stored.
    pub fn with_budgets(
        capacity_bytes: u64,
        copy_budget: usize,
        sending_budget: usize,
    ) -> (Arc<Self>, mpsc::Receiver<FillJob>) {
        let (refresh, jobs) = mpsc::channel(REFRESH_QUEUE);
        let entries = moka::future::Cache::builder()
            .max_capacity(capacity_bytes)
            .weigher(|key: &String, value: &Arc<StoredResponse>| value.weight(key))
            .build();
        (
            Arc::new(Self {
                entries,
                capacity_bytes,
                counters: Counters::default(),
                refresh,
                copying: AtomicUsize::new(0),
                copy_budget,
                held: Arc::new(AtomicUsize::new(0)),
                held_budget: usize::try_from(capacity_bytes)
                    .unwrap_or(usize::MAX)
                    .saturating_add(sending_budget),
            }),
            jobs,
        )
    }

    /// The stored response for `key`, if one is still usable in some way.
    /// Counts nothing: the caller knows what it did with the answer.
    pub async fn find(&self, key: &CacheKey) -> Option<Found> {
        let response = self.entries.get(&key.0).await?;
        let freshness = response.freshness()?;
        Some(Found {
            response,
            freshness,
        })
    }

    /// Record how a cacheable request was answered.
    pub fn count(&self, status: CacheStatus) {
        let counter = match status {
            CacheStatus::Hit => &self.counters.hits,
            CacheStatus::Stale => &self.counters.stale_hits,
            CacheStatus::StaleError => &self.counters.stale_error_hits,
            CacheStatus::Miss => &self.counters.misses,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Store a whole response, received now. `headers` are the ones the
    /// client gets.
    pub async fn store(&self, key: CacheKey, headers: HeaderMap, body: Bytes, lifetime: Lifetime) {
        self.commit(key, headers, body, lifetime, Arrival::now(), None)
            .await;
    }

    /// Count `bytes` more of body in memory. `false` when the stored bodies
    /// and those still being sent leave no room for them.
    fn hold(&self, bytes: usize) -> bool {
        self.held
            .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                held.checked_add(bytes)
                    .filter(|total| *total <= self.held_budget)
            })
            .is_ok()
    }

    /// Store a response. With `replaces`, only in place of that entry: when
    /// the key holds something else by now, or nothing, the response is
    /// dropped. Without, in place of anything but an answer that arrived
    /// after this one: two requests may be answered in one order and finish
    /// their bodies in the other, and the later answer is the one to keep.
    async fn commit(
        &self,
        key: CacheKey,
        headers: HeaderMap,
        body: Bytes,
        lifetime: Lifetime,
        arrival: Arrival,
        replaces: Option<&Arc<StoredResponse>>,
    ) -> Commit {
        use moka::ops::compute::{CompResult, Op};
        if body.len() > MAX_OBJECT_BYTES {
            self.counters.too_large.fetch_add(1, Ordering::Relaxed);
            return Commit::TooLarge;
        }
        if !self.hold(body.len()) {
            // Entries the cache has evicted are freed when it next tidies
            // up; only what a client still holds is left after that.
            self.entries.run_pending_tasks().await;
            if !self.hold(body.len()) {
                self.counters.stores_skipped.fetch_add(1, Ordering::Relaxed);
                return Commit::NoRoom;
            }
        }
        let body = Bytes::from_owner(HeldBody {
            bytes: body,
            held: Arc::clone(&self.held),
        });
        let etag = headers
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let mut headers = headers;
        // Set per response when it is served.
        headers.remove(header::AGE);
        headers.remove(CACHE_STATUS_HEADER);
        // The body is stored whole, whatever framing it arrived in.
        headers.remove(header::TRANSFER_ENCODING);
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
        let stored = Arc::new(StoredResponse {
            headers,
            body,
            etag,
            arrival,
            lifetime,
            refreshing: AtomicBool::new(false),
        });
        let result = self
            .entries
            .entry(key.0)
            .and_compute_with(|current| {
                let put = match (&current, replaces) {
                    (Some(entry), Some(stale)) => Arc::ptr_eq(entry.value(), stale),
                    (None, Some(_)) => false,
                    (Some(entry), None) => entry.value().arrival.received <= arrival.received,
                    (None, None) => true,
                };
                std::future::ready(if put { Op::Put(stored) } else { Op::Nop })
            })
            .await;
        if !matches!(
            result,
            CompResult::Inserted(_) | CompResult::ReplacedWith(_)
        ) {
            return Commit::Superseded;
        }
        self.counters.stored.fetch_add(1, Ordering::Relaxed);
        Commit::Stored
    }

    /// Remove `stale` from the cache, unless `key` holds something else by
    /// now: a copy another request stored in the meantime stays.
    pub async fn retire(&self, key: &CacheKey, stale: &Arc<StoredResponse>) {
        use moka::ops::compute::Op;
        self.entries
            .entry_by_ref(key.0.as_str())
            .and_compute_with(|current| {
                let op = match current {
                    Some(entry) if Arc::ptr_eq(entry.value(), stale) => Op::Remove,
                    _ => Op::Nop,
                };
                std::future::ready(op)
            })
            .await;
    }

    /// Take `bytes` more of the copy budget. `false` when they do not fit.
    fn reserve_copy(&self, bytes: usize) -> bool {
        self.copying
            .try_update(Ordering::AcqRel, Ordering::Acquire, |in_use| {
                in_use
                    .checked_add(bytes)
                    .filter(|total| *total <= self.copy_budget)
            })
            .is_ok()
    }

    /// Ask for one background refresh of a stale entry. Returns whether it
    /// was queued; an entry already being refreshed, or a full queue, is not.
    pub fn request_refresh(&self, mut job: FillJob, stale: &Arc<StoredResponse>) -> bool {
        if stale.refreshing.swap(true, Ordering::AcqRel) {
            return false;
        }
        job.refreshes = Some(Arc::downgrade(stale));
        if self.refresh.try_send(job).is_err() {
            stale.refreshing.store(false, Ordering::Release);
            self.counters
                .refresh_dropped
                .fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// [`EdgeCache::observe`] for a request that found `stale` stored and
    /// asked the app anyway. An answer this cache may not keep (`private`
    /// now, another status, too large) means the app no longer offers the
    /// stored copy, so it is retired rather than left to answer for a later
    /// failure. `304` says the copy is still right and leaves it alone. A
    /// body that turns out too large only while it streams retires the copy
    /// then; one that breaks midway leaves it.
    pub async fn observe_replacing(
        self: &Arc<Self>,
        key: CacheKey,
        class: EncodingClass,
        response: Response,
        stale: Option<&Arc<StoredResponse>>,
    ) -> Response {
        let arrival = Arrival::of(&response);
        if let Some(stale) = stale {
            let too_large = response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<usize>().ok())
                .is_some_and(|length| length > MAX_OBJECT_BYTES);
            let kept = response.status() == StatusCode::NOT_MODIFIED
                || (!too_large
                    && lifetime_on_arrival(response.status(), response.headers(), class, arrival)
                        .is_ok());
            if !kept {
                self.retire(&key, stale).await;
            }
        }
        self.copy_out(key, class, response, arrival, stale.map(Arc::downgrade))
    }

    /// Pass a backend's response on to the client, storing a copy when the
    /// app marked it for a shared cache. The client receives the body as it
    /// arrives; the copy is stored when the body ends cleanly.
    pub fn observe(
        self: &Arc<Self>,
        key: CacheKey,
        class: EncodingClass,
        response: Response,
    ) -> Response {
        let arrival = Arrival::of(&response);
        self.copy_out(key, class, response, arrival, None)
    }

    fn copy_out(
        self: &Arc<Self>,
        key: CacheKey,
        class: EncodingClass,
        response: Response,
        arrival: Arrival,
        replaces: Option<Weak<StoredResponse>>,
    ) -> Response {
        let (mut parts, body) = response.into_parts();
        parts
            .headers
            .insert(CACHE_STATUS_HEADER, CacheStatus::Miss.header_value());
        let lifetime = match lifetime_on_arrival(parts.status, &parts.headers, class, arrival) {
            Ok(lifetime) => lifetime,
            Err(_) => {
                self.counters.not_stored.fetch_add(1, Ordering::Relaxed);
                return Response::from_parts(parts, body);
            }
        };
        let declared = parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok());
        if declared.is_some_and(|length| length > MAX_OBJECT_BYTES) {
            self.counters.too_large.fetch_add(1, Ordering::Relaxed);
            return Response::from_parts(parts, body);
        }
        // A declared length is reserved whole before anything is
        // allocated; an undeclared one as the body arrives.
        let mut reserved = Reservation {
            cache: Arc::clone(self),
            bytes: 0,
        };
        if !reserved.grow(declared.unwrap_or(0)) {
            self.counters.copies_skipped.fetch_add(1, Ordering::Relaxed);
            return Response::from_parts(parts, body);
        }
        let copy = Copy {
            cache: Arc::clone(self),
            key,
            headers: parts.headers.clone(),
            lifetime,
            arrival,
            replaces,
            declared,
            collected: Vec::with_capacity(declared.unwrap_or(0)),
            seen: 0,
            reserved,
            abandoned: false,
            overran: false,
        };
        let stream = futures::stream::unfold(
            (body.into_data_stream(), Some(copy)),
            |(mut body, mut copy)| async move {
                match body.next().await {
                    Some(Ok(chunk)) => {
                        if let Some(copy) = copy.as_mut() {
                            if copy.push(&chunk) == Pushed::Overran {
                                copy.retire_replaced().await;
                            }
                        }
                        // A server that knows the length stops reading the
                        // body once it has sent that much, so the end of
                        // the stream may never be asked for.
                        if copy.as_ref().is_some_and(Copy::is_complete) {
                            if let Some(copy) = copy.take() {
                                copy.finish().await;
                            }
                        }
                        Some((Ok(chunk), (body, copy)))
                    }
                    Some(Err(error)) => {
                        // A broken body is passed on as broken, never stored.
                        Some((Err(error), (body, None)))
                    }
                    None => {
                        if let Some(copy) = copy.take() {
                            copy.finish().await;
                        }
                        None
                    }
                }
            },
        );
        Response::from_parts(parts, Body::from_stream(stream))
    }

    /// Counters and current size.
    pub fn stats(&self) -> CacheStats {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        CacheStats {
            hits: load(&self.counters.hits),
            stale_hits: load(&self.counters.stale_hits),
            stale_error_hits: load(&self.counters.stale_error_hits),
            misses: load(&self.counters.misses),
            stored: load(&self.counters.stored),
            not_stored: load(&self.counters.not_stored),
            too_large: load(&self.counters.too_large),
            copies_skipped: load(&self.counters.copies_skipped),
            stores_skipped: load(&self.counters.stores_skipped),
            refresh_dropped: load(&self.counters.refresh_dropped),
            prewarmed: load(&self.counters.prewarmed),
            prewarm_failed: load(&self.counters.prewarm_failed),
            entries: self.entries.entry_count(),
            bytes: self.entries.weighted_size(),
            capacity_bytes: self.capacity_bytes,
            held_bytes: self.held.load(Ordering::Relaxed) as u64,
        }
    }

    /// Apply pending evictions and size accounting. For tests and the
    /// report interval; lookups never wait for it.
    pub async fn settle(&self) {
        self.entries.run_pending_tasks().await;
    }

    /// Fetch one object from a backend and store it when the app allows.
    /// Used by refreshes and by pre-warming; never on the request path.
    pub async fn fill(&self, client: &reqwest::Client, job: &FillJob) -> FillOutcome {
        let Some(refreshes) = &job.refreshes else {
            return self.fetch_and_store(client, job, None).await;
        };
        // Evicted while the refresh waited, and no longer held by anything:
        // nothing to refresh, and nothing to fetch for.
        let Some(stale) = refreshes.upgrade() else {
            return FillOutcome::Superseded;
        };
        let outcome = self.fetch_and_store(client, job, Some(&stale)).await;
        // The app answered with something this cache may not keep: it no
        // longer offers the stale copy, which must not go on being served
        // while "refreshing". An app that could not answer (`Unreachable`)
        // leaves it for its stale windows.
        if matches!(outcome, FillOutcome::NotStored(_) | FillOutcome::TooLarge) {
            self.retire(&job.key(), &stale).await;
        }
        // On success the entry was replaced; on failure this lets a later
        // request ask for the refresh again.
        stale.refreshing.store(false, Ordering::Release);
        outcome
    }

    /// Fetch `job` and store the answer; with `replaces`, only in place of
    /// that entry, so a refresh never brings back what a request retired
    /// or overwrites a newer answer.
    async fn fetch_and_store(
        &self,
        client: &reqwest::Client,
        job: &FillJob,
        replaces: Option<&Arc<StoredResponse>>,
    ) -> FillOutcome {
        for backend in &job.backends {
            let url = format!("http://{backend}{}", job.path_and_query);
            let mut request = client
                .get(&url)
                .timeout(FILL_TIMEOUT)
                .header(header::HOST, &job.host)
                .header("x-forwarded-host", &job.host)
                .header("x-forwarded-proto", job.scheme.as_str())
                .header(header::USER_AGENT, "temps-edge-cache");
            if let Some(accept) = job.class.upstream_accept_encoding() {
                request = request.header(header::ACCEPT_ENCODING, accept);
            } else {
                request = request.header(header::ACCEPT_ENCODING, "identity");
            }
            if let Some(deployment_id) = job.deployment_id {
                request = request.header("x-temps-deployment-id", deployment_id.to_string());
            }
            // Of this attempt alone: a backend that did not answer adds
            // nothing to the age of what the next one says.
            let requested = Instant::now();
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    debug!(%url, %error, "edge cache fill could not reach a backend");
                    continue;
                }
            };
            let arrival = Arrival {
                requested,
                received: Instant::now(),
            };
            let status = response.status();
            // The statuses a stored response may stand in for (RFC 5861
            // §4), as on the request path: a failing backend, not an
            // answer.
            if matches!(status.as_u16(), 500 | 502 | 503 | 504) {
                continue;
            }
            let mut headers = HeaderMap::new();
            crate::internal_proxy::relay_response_headers(response.headers(), &mut headers, false);
            let lifetime = match lifetime_on_arrival(status, &headers, job.class, arrival) {
                Ok(lifetime) => lifetime,
                Err(reason) => {
                    self.counters.not_stored.fetch_add(1, Ordering::Relaxed);
                    return FillOutcome::NotStored(reason);
                }
            };
            if response
                .content_length()
                .is_some_and(|length| length > MAX_OBJECT_BYTES as u64)
            {
                self.counters.too_large.fetch_add(1, Ordering::Relaxed);
                return FillOutcome::TooLarge;
            }
            let mut body = Vec::new();
            let mut chunks = response.bytes_stream();
            let mut broken = false;
            while let Some(chunk) = chunks.next().await {
                match chunk {
                    Ok(chunk) if body.len() + chunk.len() <= MAX_OBJECT_BYTES => {
                        body.extend_from_slice(&chunk);
                    }
                    Ok(_) => {
                        self.counters.too_large.fetch_add(1, Ordering::Relaxed);
                        return FillOutcome::TooLarge;
                    }
                    Err(error) => {
                        debug!(%url, %error, "edge cache fill body ended early");
                        broken = true;
                        break;
                    }
                }
            }
            if broken {
                continue;
            }
            // Exactly as large as the body: the stored bytes are counted
            // by their length.
            let body = Bytes::from(body.into_boxed_slice());
            return match self
                .commit(job.key(), headers, body, lifetime, arrival, replaces)
                .await
            {
                Commit::Stored => FillOutcome::Stored,
                Commit::TooLarge => FillOutcome::TooLarge,
                Commit::NoRoom => FillOutcome::NoRoom,
                Commit::Superseded => FillOutcome::Superseded,
            };
        }
        FillOutcome::Unreachable
    }
}

/// A share of the copy budget, given back when dropped: when the copy is
/// stored (the stored bodies' own limit takes over), abandoned, or its
/// response is dropped unfinished.
struct Reservation {
    cache: Arc<EdgeCache>,
    bytes: usize,
}

impl Reservation {
    /// Reserve `more` bytes on top of what is held. `false`, holding what
    /// it held, when the budget has no room for them.
    fn grow(&mut self, more: usize) -> bool {
        if more == 0 {
            return true;
        }
        if !self.cache.reserve_copy(more) {
            return false;
        }
        self.bytes += more;
        true
    }

    fn release(&mut self) {
        if self.bytes > 0 {
            self.cache.copying.fetch_sub(self.bytes, Ordering::AcqRel);
            self.bytes = 0;
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.release();
    }
}

/// What became of a chunk handed to a [`Copy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pushed {
    /// Collected, or the copy had already been given up.
    Taken,
    /// The copy budget had no room: the copy is given up.
    NoBudget,
    /// The body is past [`MAX_OBJECT_BYTES`]: the copy is given up.
    Overran,
}

/// The copy of a response body taken while the client receives it.
struct Copy {
    cache: Arc<EdgeCache>,
    key: CacheKey,
    headers: HeaderMap,
    lifetime: Lifetime,
    arrival: Arrival,
    /// The stored entry this answer was asked for in place of. Weak: a
    /// copy lives as long as its client takes, and must not keep that
    /// entry's body in memory meanwhile.
    replaces: Option<Weak<StoredResponse>>,
    /// The `Content-Length` the response declared, if it declared one.
    declared: Option<usize>,
    collected: Vec<u8>,
    /// Bytes of body that have gone by, collected or not: a copy that was
    /// given up still has to notice a body that outgrows the object limit.
    seen: usize,
    /// The budget held for `collected`: what it was allocated with, which
    /// is the declared length, or room for what has arrived and as much
    /// again.
    reserved: Reservation,
    abandoned: bool,
    /// The body went past [`MAX_OBJECT_BYTES`]; said once.
    overran: bool,
}

impl Copy {
    /// Whether every byte the response declared has been collected.
    fn is_complete(&self) -> bool {
        !self.abandoned && self.declared == Some(self.collected.len())
    }

    fn push(&mut self, chunk: &Bytes) -> Pushed {
        self.seen = self.seen.saturating_add(chunk.len());
        if self.seen > MAX_OBJECT_BYTES {
            if self.overran {
                return Pushed::Taken;
            }
            // Larger than it declared, or it declared nothing: stop
            // copying and free what was collected. Also for a copy that
            // had been given up for want of budget: the app's answer is
            // too large to keep either way.
            self.overran = true;
            self.abandon();
            self.cache
                .counters
                .too_large
                .fetch_add(1, Ordering::Relaxed);
            return Pushed::Overran;
        }
        if self.abandoned {
            return Pushed::Taken;
        }
        let length = self.collected.len() + chunk.len();
        // Past what is allocated: an undeclared length, or more than was
        // declared.
        if length > self.collected.capacity() && !self.make_room(length) {
            self.abandon();
            self.cache
                .counters
                .copies_skipped
                .fetch_add(1, Ordering::Relaxed);
            return Pushed::NoBudget;
        }
        self.collected.extend_from_slice(chunk);
        Pushed::Taken
    }

    /// Allocate room for `length` bytes, reserving the allocation before
    /// making it. The buffer doubles, up to the object limit, so a body of
    /// unknown length is not moved for every chunk; the budget is charged
    /// for all of it, which is what is in memory. `false`, with nothing
    /// allocated, when the budget has no room.
    fn make_room(&mut self, length: usize) -> bool {
        let capacity = self
            .collected
            .capacity()
            .saturating_mul(2)
            .min(MAX_OBJECT_BYTES)
            .max(length);
        if !self
            .reserved
            .grow(capacity.saturating_sub(self.reserved.bytes))
        {
            return false;
        }
        self.collected
            .reserve_exact(capacity - self.collected.len());
        true
    }

    fn abandon(&mut self) {
        self.abandoned = true;
        self.collected = Vec::new();
        self.reserved.release();
    }

    /// Retire the entry this answer was asked in place of: the app sent a
    /// body this cache cannot keep, so it no longer offers the stored one.
    async fn retire_replaced(&mut self) {
        if let Some(stale) = self.replaces.take().and_then(|stale| stale.upgrade()) {
            self.cache.retire(&self.key, &stale).await;
        }
    }

    async fn finish(self) {
        // Shorter than it declared: the body was cut, never stored.
        if self.abandoned
            || self
                .declared
                .is_some_and(|length| length != self.collected.len())
        {
            return;
        }
        // Exactly as large as the body: the stored bytes are counted by
        // their length. The newest answer on the request path replaces
        // whatever the key holds.
        let body = Bytes::from(self.collected.into_boxed_slice());
        self.cache
            .commit(
                self.key,
                self.headers,
                body,
                self.lifetime,
                self.arrival,
                None,
            )
            .await;
    }
}

/// Drain the refresh queue until `stop` fires, [`FILL_CONCURRENCY`]
/// refreshes at a time. Each refresh is bounded by its own timeout.
pub async fn run_refresh_worker(
    cache: Arc<EdgeCache>,
    client: reqwest::Client,
    mut jobs: mpsc::Receiver<FillJob>,
    stop: Arc<tokio::sync::Notify>,
) {
    let slots = Arc::new(tokio::sync::Semaphore::new(FILL_CONCURRENCY));
    loop {
        let job = tokio::select! {
            _ = stop.notified() => break,
            job = jobs.recv() => match job {
                Some(job) => job,
                None => break,
            },
        };
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            break;
        };
        let cache = Arc::clone(&cache);
        let client = client.clone();
        tokio::spawn(async move {
            cache.fill(&client, &job).await;
            drop(slot);
        });
    }
}

#[cfg(test)]
mod tests;
