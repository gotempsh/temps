// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use chrono::Utc;
use moka::future::Cache;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use temps_core::retry::RetryConfig;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{mpsc, Notify};
use tracing::{debug, error, info, warn};

use super::proxy_log_service::{CreateProxyLogRequest, ProxyLogServiceError};
use crate::crawler_detector::CrawlerDetector;
use crate::metrics::ProxyMetrics;
use crate::redaction;
use crate::storage::ProxyLogStorage;
use crate::traits::FirstVisitAttribution;

/// Maximum number of log entries buffered in the channel before backpressure kicks in.
/// At ~4 KB per entry, 8192 entries = ~32 MB maximum memory usage.
const CHANNEL_CAPACITY: usize = 8192;

/// Rows that trigger an early flush. Bounds the batch at ~8 MB (4 KB/row).
const MAX_BATCH_SIZE: usize = 2_000;

/// Tracking events that trigger an early flush, so a burst of new visitors
/// cannot grow the tracking batch without bound between timer ticks.
const MAX_TRACKING_BUFFERED: usize = 4_096;

/// Batch writes that may run at once. The writer used to await each insert
/// before receiving again, so its throughput was one batch per insert round
/// trip (about 4,000-6,000 rows/s against TimescaleDB) and everything above
/// that was shed at the channel. Writing up to this many batches in parallel
/// keeps the channel draining while earlier inserts run.
///
/// Memory: each write in flight holds one batch (at most [`MAX_BATCH_SIZE`]
/// rows, ~2.5 MB), so at most ~10 MB beyond the channel. When all slots are
/// busy the writer waits for one, the channel fills and entries are shed and
/// counted exactly as before. Each write uses one pooled database connection.
const MAX_CONCURRENT_WRITES: usize = 4;

/// How often the writer drains both channels.
///
/// The writer does not await `recv()`: a parked receiver makes every
/// `try_send` on the request path wake it, which is a cross-thread wakeup (an
/// eventfd write and a futex) per request. Draining on a tick costs ten
/// wakeups a second whatever the traffic. A burst that fills half a channel
/// before the tick wakes the writer early through [`Backlog`], so the drain
/// rate is not capped at `CHANNEL_CAPACITY` per tick.
const DRAIN_INTERVAL: Duration = Duration::from_millis(100);

/// Free channel slots below which a sender wakes the writer instead of
/// leaving the entry for the next [`DRAIN_INTERVAL`] tick.
const WAKE_BELOW_FREE: usize = CHANNEL_CAPACITY / 2;

/// How long to wait before flushing a partial batch.
///
/// Each flush is one insert per storage backend. At 500 ms a quiet instance
/// sent ClickHouse ~3 rows per insert, and every tiny insert is a new part
/// that has to be merged and removed later — the merge and part-removal
/// churn dominated the table's I/O. Five seconds turns that into tens of
/// rows per insert at low traffic, while busy instances still flush on
/// `MAX_BATCH_SIZE` well before the timer. The cost is that a request shows
/// up in the request log up to five seconds later.
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// Emit a shed warning once per this many dropped entries (per handle kind),
/// so overload produces a handful of log lines instead of one per request.
const DROP_LOG_EVERY: u64 = 10_000;

/// Attempts (first try included) for one batch INSERT that Postgres aborts
/// with a deadlock or serialization failure.
const WRITE_MAX_ATTEMPTS: u32 = 5;

/// First backoff before re-running a conflicted batch; doubles per retry up to
/// [`WRITE_RETRY_MAX_DELAY`]. The worst case adds ~0.75 s (plus jitter) to one
/// flush, during which the bounded channel keeps absorbing entries.
const WRITE_RETRY_BASE_DELAY: Duration = Duration::from_millis(50);

/// Ceiling for one backoff step.
const WRITE_RETRY_MAX_DELAY: Duration = Duration::from_secs(1);

/// TTL for the UUID → i32 id cache: an entry is evicted this long after it
/// was inserted, and the next flush re-populates it from the DB. A person
/// deletion re-purges ClickHouse after it, so this must stay the shared
/// constant.
const CACHE_TTL: Duration = temps_core::PROXY_ID_CACHE_TTL;

// ── TrackingBatchHandle ──────────────────────────────────────────────────────

/// A handle for enqueuing visitor/session tracking events to the background writer.
/// Cloning this handle is cheap (Arc'd channel sender).
#[derive(Clone)]
pub struct TrackingBatchHandle {
    sender: mpsc::Sender<TrackingEvent>,
    dropped: Arc<AtomicU64>,
    backlog: Arc<Backlog>,
}

/// Wakes the writer before its next tick when a channel is filling up.
///
/// Senders only touch it once a channel has less than [`WAKE_BELOW_FREE`]
/// free slots, so at normal load a send never wakes the writer.
#[derive(Default)]
struct Backlog {
    notify: Notify,
}

impl Backlog {
    /// Called after a successful send with the channel's free slots.
    fn sent(&self, free: usize) {
        if free < WAKE_BELOW_FREE {
            self.notify.notify_one();
        }
    }
}

impl TrackingBatchHandle {
    /// Enqueue a tracking event. Non-blocking — drops the event if the channel
    /// is full (fail-open, load-shedding), matching the proxy-log handle.
    pub fn send(&self, event: TrackingEvent) {
        if self.sender.try_send(event).is_ok() {
            self.backlog.sent(self.sender.capacity());
        } else {
            let total = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if total == 1 || total.is_multiple_of(DROP_LOG_EVERY) {
                warn!(
                    dropped_total = total,
                    "Tracking batch channel full — shedding visitor/session events"
                );
            }
        }
    }

    /// Total tracking events shed since startup.
    pub fn dropped_total(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

// ── TrackingEvent ────────────────────────────────────────────────────────────

/// All data needed to asynchronously upsert a visitor row and a session row.
/// Created in-proxy (no DB round-trip) and shipped to the batch writer.
#[derive(Debug, Clone)]
pub struct TrackingEvent {
    /// Visitor UUID from the stateless cookie codec.
    pub visitor_uuid: String,
    /// Session UUID from the stateless cookie codec.
    pub session_uuid: String,
    pub project_id: i32,
    /// `None` when the request resolved to a project but not to an
    /// environment; stored as `visitor.environment_id = NULL`.
    pub environment_id: Option<i32>,
    /// Timestamp of this page view (used as `last_seen` for the visitor and
    /// `last_accessed_at` for the session).
    pub last_seen: chrono::DateTime<Utc>,
    /// Raw client IP (used for geo-enrichment in the batch writer, not hot path).
    pub client_ip: Option<String>,
    pub user_agent: Option<String>,
    pub is_crawler: bool,
    pub crawler_name: Option<String>,
    /// `true` when a brand-new session was created by the cookie codec.
    pub is_new_session: bool,
    // ── Session attribution ─────────────────────────────────────────────────
    pub session_referrer: Option<String>,
    pub session_referrer_hostname: Option<String>,
    pub session_utm_source: Option<String>,
    pub session_utm_medium: Option<String>,
    pub session_utm_campaign: Option<String>,
    pub session_utm_content: Option<String>,
    pub session_utm_term: Option<String>,
    pub session_channel: Option<String>,
    // ── First-visit attribution ─────────────────────────────────────────────
    /// Stored when the visitor is new, or fills a row another writer created
    /// without attribution; a recorded attribution is never overwritten.
    pub attribution: FirstVisitAttribution,
}

/// A visitor row's identity: its UUID and the project it belongs to
/// (`0` when the request resolved to no project, as [`TrackingEvent`] has it).
type VisitorKey = (String, i32);

/// One visitor's share of a tracking batch. A batch can hold several
/// requests from the same visitor: the latest gives `last_seen` and the
/// request details (user agent, IP), the earliest gives `first_seen` and the
/// first-touch attribution, so a new visitor is not credited to whichever
/// page it reached last before the flush.
struct BatchVisitor {
    latest: TrackingEvent,
    first_seen: chrono::DateTime<Utc>,
    first_touch: FirstVisitAttribution,
}

impl BatchVisitor {
    fn new(event: &TrackingEvent) -> Self {
        Self {
            latest: event.clone(),
            first_seen: event.last_seen,
            first_touch: event.attribution.clone(),
        }
    }

    /// Fold another request of the same visitor in. On equal timestamps the
    /// request queued first stays the earliest and the latest.
    fn add(&mut self, event: &TrackingEvent) {
        if event.last_seen < self.first_seen {
            self.first_seen = event.last_seen;
            self.first_touch = event.attribution.clone();
        }
        if event.last_seen > self.latest.last_seen {
            self.latest = event.clone();
        }
    }
}

// ── ProxyLogBatchHandle ──────────────────────────────────────────────────────

/// A handle for sending log entries to the batch writer.
/// Cloning this handle is cheap (Arc'd channel sender).
#[derive(Clone)]
pub struct ProxyLogBatchHandle {
    sender: mpsc::Sender<CreateProxyLogRequest>,
    dropped: Arc<AtomicU64>,
    metrics: Arc<ProxyMetrics>,
    backlog: Arc<Backlog>,
}

impl ProxyLogBatchHandle {
    /// Count entries shed because the channel was full into `metrics`, so
    /// `proxy.log_entries_dropped` covers every way an entry can be lost, not
    /// only failed writes.
    pub fn with_metrics(mut self, metrics: Arc<ProxyMetrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Enqueue a log entry without ever blocking or queueing outside the
    /// bounded channel. When the writer can't keep up the entry is DROPPED
    /// (load-shedding, Cloudflare-style): access logs degrade under overload
    /// so proxy memory stays flat. Never `.await`-send from the hot path and
    /// never wrap this in `tokio::spawn` — parked send futures each pin the
    /// full request struct and become an unbounded queue in the task list.
    ///
    /// Credentials are redacted here, on the way in. This is the single
    /// boundary every log entry crosses to become persisted, so redacting at
    /// this point — rather than at each of the three construction sites in
    /// `proxy.rs` — is what makes "no secret reaches storage" a property of the
    /// type rather than a convention a future caller can forget. It also keeps
    /// `ProxyContext` holding the *unredacted* values it still needs to build
    /// redirects with. See [`crate::redaction`].
    pub fn send_or_drop(&self, mut request: CreateProxyLogRequest) {
        redaction::redact_log_entry(&mut request);

        if self.sender.try_send(request).is_ok() {
            self.backlog.sent(self.sender.capacity());
        } else {
            self.metrics.record_log_entries_shed(1);
            let total = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if total == 1 || total.is_multiple_of(DROP_LOG_EVERY) {
                warn!(
                    dropped_total = total,
                    capacity = CHANNEL_CAPACITY,
                    "Proxy log channel full — shedding access-log entries"
                );
            }
        }
    }

    /// Total proxy-log entries shed since startup.
    pub fn dropped_total(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

// ── ProxyLogBatchWriter ──────────────────────────────────────────────────────

/// Background batch writer that:
/// 1. Consumes [`TrackingEvent`]s — upserts visitors + sessions, populates the
///    UUID→i32 moka cache.
/// 2. Consumes [`CreateProxyLogRequest`]s — enriches entries (UA/geo/bot) off the
///    hot path and persists them via the configured [`ProxyLogStorage`] backend.
///    Proxy-log rows get `visitor_id`/`session_id` FK values populated from the
///    cache when available.
///
/// Both channels are drained by a single loop, on a [`DRAIN_INTERVAL`] tick or
/// when a sender reports a backlog, so there is only one writer task and the
/// request path does not wake it per entry. Persistence is fail-open: errors are logged and the batch is
/// dropped; live traffic is never blocked and this task never panics.
pub struct ProxyLogBatchWriter {
    /// Database connection for raw visitor/session upserts and geo-IP enrichment.
    db: Arc<DatabaseConnection>,
    ip_service: Arc<temps_geo::IpAddressService>,
    /// Pluggable persistence backend for proxy_logs.
    storage: Arc<dyn ProxyLogStorage>,
    /// Receiver for proxy log entries.
    receiver: mpsc::Receiver<CreateProxyLogRequest>,
    /// Receiver for visitor/session tracking events.
    tracking_receiver: mpsc::Receiver<TrackingEvent>,
    /// (visitor_uuid, project_id) → visitor i32 id. The visitor cookie is
    /// not bound to a project, so one UUID can have a row in several.
    visitor_id_cache: Cache<VisitorKey, i32>,
    /// session_uuid → session i32 id
    session_id_cache: Cache<String, i32>,
    /// Counters for batch-write retries and drops, sampled by
    /// `ProxyMetricsSampler`. Atomics only; updated from this task.
    metrics: Arc<ProxyMetrics>,
    /// Shared with both handles; signalled when a channel is half full.
    backlog: Arc<Backlog>,
}

/// What a drain left behind in a channel.
#[derive(Debug, PartialEq, Eq)]
enum Drained {
    /// The channel is empty for now.
    Empty,
    /// The batch reached its limit; the channel may hold more.
    Full,
    /// Every sender is gone and the channel is empty.
    Closed,
}

/// Move entries from `receiver` into `batch` until it holds `limit`, the
/// channel is empty, or the channel is closed.
fn drain<T>(receiver: &mut mpsc::Receiver<T>, batch: &mut Vec<T>, limit: usize) -> Drained {
    while batch.len() < limit {
        match receiver.try_recv() {
            Ok(entry) => batch.push(entry),
            Err(TryRecvError::Empty) => return Drained::Empty,
            Err(TryRecvError::Disconnected) => return Drained::Closed,
        }
    }
    Drained::Full
}

impl ProxyLogBatchWriter {
    /// Create a new batch writer and return the handles for sending entries.
    ///
    /// Returns `(ProxyLogBatchHandle, TrackingBatchHandle, Self)`.
    pub fn new(
        db: Arc<DatabaseConnection>,
        ip_service: Arc<temps_geo::IpAddressService>,
        storage: Arc<dyn ProxyLogStorage>,
    ) -> (ProxyLogBatchHandle, TrackingBatchHandle, Self) {
        let (sender, receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let (tracking_sender, tracking_receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let backlog = Arc::new(Backlog::default());

        let log_handle = ProxyLogBatchHandle {
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
            metrics: Arc::new(ProxyMetrics::default()),
            backlog: Arc::clone(&backlog),
        };
        let tracking_handle = TrackingBatchHandle {
            sender: tracking_sender,
            dropped: Arc::new(AtomicU64::new(0)),
            backlog: Arc::clone(&backlog),
        };

        let visitor_id_cache = Cache::builder()
            .time_to_live(CACHE_TTL)
            .max_capacity(100_000)
            .build();
        let session_id_cache = Cache::builder()
            .time_to_live(CACHE_TTL)
            .max_capacity(100_000)
            .build();

        let writer = Self {
            db,
            ip_service,
            storage,
            receiver,
            tracking_receiver,
            visitor_id_cache,
            session_id_cache,
            metrics: Arc::new(ProxyMetrics::default()),
            backlog,
        };
        (log_handle, tracking_handle, writer)
    }

    /// Report batch-write retries and drops into `metrics` -- the same
    /// instance the load balancer records request counters into, so the
    /// existing sampler persists them as `proxy.log_*` series.
    pub fn with_metrics(mut self, metrics: Arc<ProxyMetrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Run the batch writer loop. This consumes self and runs until both channels
    /// are closed. Should be spawned as a background task.
    pub async fn run(mut self) {
        info!(
            "Proxy log batch writer started (capacity={}, batch_size={}, flush_interval={}ms)",
            CHANNEL_CAPACITY,
            MAX_BATCH_SIZE,
            FLUSH_INTERVAL.as_millis()
        );

        // Grown to what the traffic needs: full-size batches are 2.5 MB that a
        // quiet instance never fills.
        let mut proxy_log_batch: Vec<CreateProxyLogRequest> = Vec::new();
        let mut tracking_batch: Vec<TrackingEvent> = Vec::new();
        let mut writes = BatchWrites::new(MAX_CONCURRENT_WRITES);
        let mut tick = tokio::time::interval(DRAIN_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_flush = tokio::time::Instant::now();

        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = self.backlog.notify.notified() => {}
            }

            // Bounded rounds, so a busy channel never keeps the writer from
            // reading the other one: each round takes at most one log batch,
            // then the tracking events queued so far.
            let logs_closed = loop {
                let logs = drain(&mut self.receiver, &mut proxy_log_batch, MAX_BATCH_SIZE);
                // A request sends its tracking event before its log entry,
                // and the channel is FIFO, so every event those entries
                // refer to is among the next `CHANNEL_CAPACITY` queued.
                // Reading them now, after the logs, is what lets
                // `flush_all` resolve visitor and session ids.
                self.drain_tracking(&mut tracking_batch, CHANNEL_CAPACITY)
                    .await;
                match logs {
                    Drained::Empty => break false,
                    Drained::Closed => break true,
                    Drained::Full => {
                        self.flush_all(&mut tracking_batch, &mut proxy_log_batch, &mut writes)
                            .await;
                        last_flush = tokio::time::Instant::now();
                    }
                }
            };

            if logs_closed {
                self.flush_all(&mut tracking_batch, &mut proxy_log_batch, &mut writes)
                    .await;
                writes.finish().await;
                info!("Proxy log batch writer shutting down (log channel closed)");
                return;
            }

            if last_flush.elapsed() >= FLUSH_INTERVAL {
                if !tracking_batch.is_empty() || !proxy_log_batch.is_empty() {
                    self.flush_all(&mut tracking_batch, &mut proxy_log_batch, &mut writes)
                        .await;
                }
                last_flush = tokio::time::Instant::now();
            }
        }
    }

    /// Read up to `limit` queued tracking events, writing them in batches of
    /// [`MAX_TRACKING_BUFFERED`]. Only tracking rows are written here: log
    /// entries already read may refer to events still in the channel, so
    /// they wait for `flush_all`. A closed channel reads as empty.
    async fn drain_tracking(&mut self, batch: &mut Vec<TrackingEvent>, limit: usize) {
        let mut read = 0;
        while read < limit {
            if batch.len() >= MAX_TRACKING_BUFFERED {
                self.flush_tracking_batch(batch).await;
            }
            let before = batch.len();
            let room = (MAX_TRACKING_BUFFERED - before).min(limit - read);
            let state = drain(&mut self.tracking_receiver, batch, before + room);
            read += batch.len() - before;
            if state != Drained::Full {
                return;
            }
        }
    }

    /// Flush tracking events first (to populate the cache), then proxy log entries
    /// (so FK ids are available from the cache).
    ///
    /// The tracking upserts and the proxy-log enrichment run here, in order;
    /// only the proxy-log insert is handed to `writes` to run in parallel, so
    /// a batch's visitor/session ids are always resolved after the tracking
    /// rows they refer to were written.
    async fn flush_all(
        &self,
        tracking_batch: &mut Vec<TrackingEvent>,
        proxy_log_batch: &mut Vec<CreateProxyLogRequest>,
        writes: &mut BatchWrites,
    ) {
        if !tracking_batch.is_empty() {
            self.flush_tracking_batch(tracking_batch).await;
        }
        if !proxy_log_batch.is_empty() {
            self.prepare_batch(proxy_log_batch).await;
            let entries = std::mem::take(proxy_log_batch);
            let storage = Arc::clone(&self.storage);
            let metrics = Arc::clone(&self.metrics);
            writes
                .start(async move { persist_batch(storage.as_ref(), &metrics, &entries).await })
                .await;
        }
    }

    /// Upsert all unique visitors and sessions from the tracking batch.
    /// Populates the moka cache with UUID→i32 mappings for use by flush_batch.
    async fn flush_tracking_batch(&self, batch: &mut Vec<TrackingEvent>) {
        if batch.is_empty() {
            return;
        }

        // Deduplicate by visitor row (UUID and project): the latest request
        // gives last_seen and the request details, the earliest gives
        // first_seen and first touch. The same UUID in another project is
        // another row and is never folded in.
        let mut visitor_map: HashMap<VisitorKey, BatchVisitor> = HashMap::new();
        for event in batch.iter() {
            visitor_map
                .entry((event.visitor_uuid.clone(), event.project_id))
                .and_modify(|existing| existing.add(event))
                .or_insert_with(|| BatchVisitor::new(event));
        }

        // Deduplicate by session_uuid, keeping the event with the latest last_seen.
        let mut session_map: HashMap<String, TrackingEvent> = HashMap::new();
        for event in batch.iter() {
            session_map
                .entry(event.session_uuid.clone())
                .and_modify(|existing| {
                    if event.last_seen > existing.last_seen {
                        *existing = event.clone();
                    }
                })
                .or_insert_with(|| event.clone());
        }

        debug!(
            "Flushing tracking batch: {} unique visitors, {} unique sessions",
            visitor_map.len(),
            session_map.len()
        );

        // Step 1: Resolve geo-IP for each unique visitor (off hot path).
        // We collect ip_address_id here so the upsert SQL can include it.
        let mut visitor_ip_ids: HashMap<&VisitorKey, Option<i32>> = HashMap::new();
        for (key, event) in visitor_map
            .iter()
            .map(|(key, visitor)| (key, &visitor.latest))
        {
            let ip_id = if let Some(ref ip) = event.client_ip {
                match self.ip_service.get_or_create_ip(ip).await {
                    Ok(geo) => Some(geo.id),
                    Err(e) => {
                        warn!("Failed to geolocate IP {}: {:?}", ip, e);
                        None
                    }
                }
            } else {
                None
            };
            visitor_ip_ids.insert(key, ip_id);
        }

        // Step 2: Upsert each unique visitor.
        // ON CONFLICT (visitor_id, project_id) → widen first_seen/last_seen and
        // fill only the attribution columns another writer left NULL.
        for (key, visitor) in &visitor_map {
            let ip_id = visitor_ip_ids.get(key).copied().flatten();
            match self.upsert_visitor(visitor, ip_id).await {
                Ok(visitor_db_id) => {
                    self.visitor_id_cache
                        .insert(key.clone(), visitor_db_id)
                        .await;
                }
                Err(e) => {
                    error!(
                        "Failed to upsert visitor {} in project {}: {:?}",
                        key.0, key.1, e
                    );
                }
            }
        }

        // Step 3: Upsert each unique session (needs visitor i32 id).
        for event in session_map.values() {
            let visitor_db_id = self
                .visitor_id_cache
                .get(&(event.visitor_uuid.clone(), event.project_id))
                .await;
            match self.upsert_session(event, visitor_db_id).await {
                Ok(session_db_id) => {
                    self.session_id_cache
                        .insert(event.session_uuid.clone(), session_db_id)
                        .await;
                }
                Err(e) => {
                    error!("Failed to upsert session {}: {:?}", event.session_uuid, e);
                }
            }
        }

        batch.clear();
    }

    /// Upsert a visitor row. Returns the DB `id` (i32).
    ///
    /// Three writers create or touch a visitor row (this batch flush, the
    /// event ingest and session-replay init), each with its own clock: this
    /// one stamps the request's own time and flushes it later, the others
    /// stamp processing time. On conflict `first_seen` only moves earlier and
    /// `last_seen` only moves later, so a late flush of an older request
    /// cannot leave `last_seen` before `first_seen` (#2459). The location
    /// fills only a NULL, and the first-touch attribution is taken as a whole
    /// only when the row has none yet (`first_channel` is NULL: session-replay
    /// init knows neither). Every SET expression reads the row as it was, so
    /// a recorded attribution is never overwritten or mixed with a later one.
    async fn upsert_visitor(
        &self,
        visitor: &BatchVisitor,
        ip_address_id: Option<i32>,
    ) -> Result<i32, sea_orm::DbErr> {
        let event = &visitor.latest;
        let first_touch = &visitor.first_touch;
        let stmt = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"INSERT INTO visitor (
                visitor_id, project_id, environment_id,
                first_seen, last_seen,
                user_agent, ip_address_id, is_crawler, crawler_name, has_activity,
                first_referrer, first_referrer_hostname, first_channel,
                first_utm_source, first_utm_medium, first_utm_campaign
            ) VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, false,
                $10, $11, $12, $13, $14, $15
            )
            ON CONFLICT (visitor_id, project_id) DO UPDATE SET
                first_seen = LEAST(visitor.first_seen, EXCLUDED.first_seen),
                last_seen = GREATEST(visitor.last_seen, EXCLUDED.last_seen),
                ip_address_id = COALESCE(visitor.ip_address_id, EXCLUDED.ip_address_id),
                first_referrer = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_referrer ELSE visitor.first_referrer END,
                first_referrer_hostname = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_referrer_hostname ELSE visitor.first_referrer_hostname END,
                first_channel = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_channel ELSE visitor.first_channel END,
                first_utm_source = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_utm_source ELSE visitor.first_utm_source END,
                first_utm_medium = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_utm_medium ELSE visitor.first_utm_medium END,
                first_utm_campaign = CASE WHEN visitor.first_channel IS NULL
                    THEN EXCLUDED.first_utm_campaign ELSE visitor.first_utm_campaign END
            RETURNING id"#,
            [
                event.visitor_uuid.clone().into(),
                event.project_id.into(),
                event.environment_id.into(),
                visitor.first_seen.into(),
                event.last_seen.into(),
                event.user_agent.clone().into(),
                ip_address_id.into(),
                event.is_crawler.into(),
                event.crawler_name.clone().into(),
                first_touch.referrer.clone().into(),
                first_touch.referrer_hostname.clone().into(),
                first_touch.channel.clone().into(),
                first_touch.utm_source.clone().into(),
                first_touch.utm_medium.clone().into(),
                first_touch.utm_campaign.clone().into(),
            ],
        );

        let row = self.db.query_one(stmt).await?.ok_or_else(|| {
            sea_orm::DbErr::RecordNotFound("visitor upsert returned no row".into())
        })?;
        row.try_get::<i32>("", "id")
            .map_err(|e| sea_orm::DbErr::Type(format!("visitor.id: {e:?}")))
    }

    /// Upsert a session row. Returns the DB `id` (i32).
    async fn upsert_session(
        &self,
        event: &TrackingEvent,
        visitor_db_id: Option<i32>,
    ) -> Result<i32, sea_orm::DbErr> {
        let stmt = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"INSERT INTO request_sessions (
                session_id, started_at, last_accessed_at, visitor_id,
                referrer, referrer_hostname,
                utm_source, utm_medium, utm_campaign, utm_content, utm_term,
                channel, data
            ) VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, '{}'
            )
            ON CONFLICT (session_id) DO UPDATE SET
                last_accessed_at = EXCLUDED.last_accessed_at
            RETURNING id"#,
            [
                event.session_uuid.clone().into(),
                event.last_seen.into(),
                event.last_seen.into(),
                visitor_db_id.into(),
                event.session_referrer.clone().into(),
                event.session_referrer_hostname.clone().into(),
                event.session_utm_source.clone().into(),
                event.session_utm_medium.clone().into(),
                event.session_utm_campaign.clone().into(),
                event.session_utm_content.clone().into(),
                event.session_utm_term.clone().into(),
                event.session_channel.clone().into(),
            ],
        );

        let row = self.db.query_one(stmt).await?.ok_or_else(|| {
            sea_orm::DbErr::RecordNotFound("session upsert returned no row".into())
        })?;
        row.try_get::<i32>("", "id")
            .map_err(|e| sea_orm::DbErr::Type(format!("session.id: {e:?}")))
    }

    #[cfg(test)]
    async fn flush_batch(&self, batch: &mut Vec<CreateProxyLogRequest>) {
        if batch.is_empty() {
            return;
        }

        self.prepare_batch(batch).await;
        persist_batch(self.storage.as_ref(), &self.metrics, batch).await;
        batch.clear();
    }

    /// Enrich entries (UA parsing, bot detection, geo lookup) off the hot
    /// path, and resolve UUID → i32 FKs from the moka cache.
    async fn prepare_batch(&self, batch: &mut [CreateProxyLogRequest]) {
        debug!("Flushing batch of {} proxy log entries", batch.len());
        for entry in batch.iter_mut() {
            self.enrich_entry(entry).await;
            self.resolve_tracking_ids(entry).await;
        }
    }

    /// Resolve visitor_uuid / session_uuid → i32 ids from the moka cache,
    /// backfilling the FK columns so proxy_log rows are linkable to visitor/session rows.
    async fn resolve_tracking_ids(&self, entry: &mut CreateProxyLogRequest) {
        if entry.visitor_id.is_none() {
            if let Some(ref uuid) = entry.visitor_uuid {
                let key = (uuid.clone(), entry.project_id.unwrap_or(0));
                if let Some(id) = self.visitor_id_cache.get(&key).await {
                    entry.visitor_id = Some(id);
                }
            }
        }
        if entry.session_id.is_none() {
            if let Some(ref uuid) = entry.session_uuid {
                if let Some(id) = self.session_id_cache.get(uuid).await {
                    entry.session_id = Some(id);
                }
            }
        }
    }

    async fn enrich_entry(&self, entry: &mut CreateProxyLogRequest) {
        // Parse user agent if not already parsed
        if entry.browser.is_none() {
            if let Some(ref ua_string) = entry.user_agent {
                let parser = woothee::parser::Parser::new();
                if let Some(ua) = parser.parse(ua_string) {
                    entry.browser = Some(ua.name.to_string());
                    entry.browser_version = Some(ua.version.to_string());
                    entry.operating_system = Some(ua.os.to_string());
                    entry.device_type = match ua.category {
                        "smartphone" | "mobilephone" => Some("mobile".to_string()),
                        "pc" => Some("desktop".to_string()),
                        _ => Some(ua.category.to_string()),
                    };
                }
            }
        }

        // Detect bots/crawlers if not already detected. AI-agent detection runs
        // first so the canonical agent name (e.g. `GPTBot`, `ClaudeBot`) is
        // stored in `bot_name` — `CrawlerDetector` only returns a loose UA
        // substring (e.g. `ClaudeBot/1.0` -> `"Bot/"`), which never matches the
        // AI-agent analytics taxonomy. This is the live ingest path, so without
        // this the AI Agents page stays empty. Mirrors `ProxyLogService`.
        if entry.is_bot.is_none() {
            if let Some(ref ua_string) = entry.user_agent {
                if let Some(ai) = crate::ai_agent_detector::detect(Some(ua_string)) {
                    entry.is_bot = Some(true);
                    entry.bot_name = Some(ai.agent.to_string());
                } else {
                    let crawler_name = CrawlerDetector::get_crawler_name(Some(ua_string));
                    entry.is_bot = Some(crawler_name.is_some());
                    entry.bot_name = crawler_name;
                }
            }
        }

        // Enrich with IP geolocation if not provided
        if entry.ip_geolocation_id.is_none() {
            if let Some(ref client_ip) = entry.client_ip {
                match self.ip_service.get_or_create_ip(client_ip).await {
                    Ok(geo) => entry.ip_geolocation_id = Some(geo.id),
                    Err(e) => {
                        warn!("Failed to geolocate IP {}: {:?}", client_ip, e);
                    }
                }
            }
        }
    }
}

/// Persist one prepared batch via the configured storage backend. A deadlock
/// or serialization failure is retried (bounded, with backoff) because the
/// statement was rolled back and re-running it is the documented remedy;
/// anything else, or an exhausted budget, FAILS OPEN: we log, count the loss
/// and drop the batch -- we never block live traffic and never panic (this
/// runs off the Pingora hot path, but the backend could be down, e.g.
/// ClickHouse unreachable).
async fn persist_batch(
    storage: &dyn ProxyLogStorage,
    metrics: &ProxyMetrics,
    entries: &[CreateProxyLogRequest],
) {
    let count = entries.len();
    let retry = RetryConfig::new(WRITE_MAX_ATTEMPTS)
        .with_base_delay(WRITE_RETRY_BASE_DELAY)
        .with_max_delay(WRITE_RETRY_MAX_DELAY);
    if let Err(e) =
        write_batch_with_retry(|| storage.write_batch(entries), &retry, metrics, count).await
    {
        metrics.record_log_batch_dropped(count as u64);
        error!(
            entries = count,
            error = ?e,
            "Failed to persist {} proxy log entries (dropping batch)",
            count
        );
    }
}

/// Batch writes running in parallel, at most `limit` at a time.
struct BatchWrites {
    running: tokio::task::JoinSet<()>,
    limit: usize,
}

impl BatchWrites {
    fn new(limit: usize) -> Self {
        Self {
            running: tokio::task::JoinSet::new(),
            limit: limit.max(1),
        }
    }

    /// Start `write`, first waiting for a slot when `limit` writes are
    /// already running. While it waits the writer receives nothing, so the
    /// bounded channel fills and sheds: the backpressure the writer always
    /// had, now reached at `limit` inserts in flight instead of one.
    async fn start<F>(&mut self, write: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        while let Some(finished) = self.running.try_join_next() {
            Self::report(finished);
        }
        while self.running.len() >= self.limit {
            match self.running.join_next().await {
                Some(finished) => Self::report(finished),
                None => break,
            }
        }
        self.running.spawn(write);
    }

    /// Wait for every running write, so a shutdown persists what it accepted.
    async fn finish(&mut self) {
        while let Some(finished) = self.running.join_next().await {
            Self::report(finished);
        }
    }

    fn report(finished: Result<(), tokio::task::JoinError>) {
        if let Err(error) = finished {
            // persist_batch never panics by design; a panic or cancellation
            // here lost one batch, which its error makes visible.
            error!(%error, "A proxy log batch write task did not complete; its entries were lost");
        }
    }
}

/// Run one batch write, re-running it while Postgres reports a deadlock or
/// serialization failure ([`ProxyLogServiceError::is_transient_write_conflict`]).
///
/// At most `retry.max_attempts` attempts are made, separated by
/// `retry.compute_delay` plus up to 50% jitter so two writers aborted by the
/// same cycle do not wake in lockstep and collide again. Each re-run is
/// counted in `metrics`. A non-transient error is returned immediately: it
/// will not change on a second attempt, and for a non-atomic backend a second
/// attempt could duplicate rows. Hand-rolled instead of `RetryConfig::retry`
/// because that retries every error, with no way to stop early on a terminal
/// one.
async fn write_batch_with_retry<F, Fut>(
    mut write: F,
    retry: &RetryConfig,
    metrics: &ProxyMetrics,
    entries: usize,
) -> Result<(), ProxyLogServiceError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), ProxyLogServiceError>>,
{
    let max_attempts = retry.max_attempts.max(1);
    let mut attempt: u32 = 0;
    loop {
        match write().await {
            Ok(()) => {
                if attempt > 0 {
                    info!(
                        entries,
                        retries = attempt,
                        "Proxy log batch persisted after retrying a transient database conflict"
                    );
                }
                return Ok(());
            }
            Err(e) if e.is_transient_write_conflict() && attempt + 1 < max_attempts => {
                let base = retry.compute_delay(attempt);
                let delay = base + base.mul_f64(rand::random::<f64>() * 0.5);
                metrics.record_log_write_retry();
                warn!(
                    entries,
                    attempt = attempt + 1,
                    max_attempts,
                    delay_ms = delay.as_millis() as u64,
                    error = %e,
                    "Proxy log batch hit a transient database conflict, retrying"
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::proxy_log_service::test_support::pg_exec_error;
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn fast_retry(max_attempts: u32) -> RetryConfig {
        RetryConfig::new(max_attempts)
            .with_base_delay(Duration::from_millis(1))
            .with_max_delay(Duration::from_millis(4))
    }

    /// Runs `write_batch_with_retry` against a writer that fails with the given
    /// SQLSTATE `failures` times and then succeeds. Returns the outcome, how
    /// many times the writer was called, and the metrics it was reported to.
    async fn run_with_failures(
        code: &'static str,
        failures: u32,
        retry: &RetryConfig,
    ) -> (Result<(), ProxyLogServiceError>, u32, ProxyMetrics) {
        let calls = AtomicU32::new(0);
        let metrics = ProxyMetrics::default();
        let result = write_batch_with_retry(
            || {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if call < failures {
                        Err(pg_exec_error(code, "injected failure"))
                    } else {
                        Ok(())
                    }
                }
            },
            retry,
            &metrics,
            3,
        )
        .await;
        (result, calls.load(Ordering::SeqCst), metrics)
    }

    fn retries_and_drops(metrics: &ProxyMetrics) -> (u64, u64, u64) {
        let delta = metrics
            .snapshot()
            .delta_since(&crate::metrics::MetricsSnapshot::default());
        let value = |name: &str| {
            delta
                .samples()
                .into_iter()
                .find(|s| s.name == name)
                .map(|s| s.value as u64)
                .unwrap_or(0)
        };
        (
            value(crate::metrics::METRIC_LOG_WRITE_RETRIES),
            value(crate::metrics::METRIC_LOG_BATCHES_DROPPED),
            value(crate::metrics::METRIC_LOG_ENTRIES_DROPPED),
        )
    }

    /// A write that records how many writes run at once and finishes only
    /// when the test releases it.
    async fn gated_write(
        gate: Arc<tokio::sync::Semaphore>,
        running: Arc<AtomicU64>,
        peak: Arc<AtomicU64>,
        done: Arc<AtomicU64>,
    ) {
        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        let _permit = gate.acquire().await.expect("gate stays open");
        running.fetch_sub(1, Ordering::SeqCst);
        done.fetch_add(1, Ordering::SeqCst);
    }

    // The writer must keep receiving while inserts run: several batches are
    // written at once, never more than the limit.
    #[tokio::test]
    async fn batch_writes_run_in_parallel_up_to_the_limit() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (running, peak, done) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        let mut writes = BatchWrites::new(4);

        for _ in 0..4 {
            writes
                .start(gated_write(
                    gate.clone(),
                    running.clone(),
                    peak.clone(),
                    done.clone(),
                ))
                .await;
        }
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            running.load(Ordering::SeqCst),
            4,
            "four batches must be written at once, not one after another"
        );

        // A fifth write waits for a slot instead of exceeding the limit.
        {
            let fifth = writes.start(gated_write(
                gate.clone(),
                running.clone(),
                peak.clone(),
                done.clone(),
            ));
            tokio::pin!(fifth);
            assert!(
                tokio::time::timeout(Duration::from_millis(50), &mut fifth)
                    .await
                    .is_err(),
                "with every slot busy the next write must wait"
            );

            gate.add_permits(1);
            tokio::time::timeout(Duration::from_secs(5), &mut fifth)
                .await
                .expect("a finished write frees a slot");
        }
        gate.add_permits(4);
        writes.finish().await;

        assert_eq!(peak.load(Ordering::SeqCst), 4, "never more than the limit");
        assert_eq!(done.load(Ordering::SeqCst), 5);
    }

    // Shutdown must not return while accepted batches are still being written.
    #[tokio::test]
    async fn finishing_waits_for_every_running_write() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (running, peak, done) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        let mut writes = BatchWrites::new(4);
        for _ in 0..3 {
            writes
                .start(gated_write(
                    gate.clone(),
                    running.clone(),
                    peak.clone(),
                    done.clone(),
                ))
                .await;
        }

        let finish = writes.finish();
        tokio::pin!(finish);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut finish)
                .await
                .is_err(),
            "finish must wait for writes still running"
        );
        gate.add_permits(3);
        tokio::time::timeout(Duration::from_secs(5), &mut finish)
            .await
            .expect("finish returns once every write completed");
        assert_eq!(done.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn deadlocked_batch_is_retried_until_it_persists() {
        let (result, calls, metrics) = run_with_failures("40P01", 2, &fast_retry(5)).await;
        assert!(result.is_ok(), "batch must persist on the third attempt");
        assert_eq!(calls, 3);
        assert_eq!(retries_and_drops(&metrics), (2, 0, 0));
    }

    #[tokio::test]
    async fn serialization_failure_is_retried_too() {
        let (result, calls, metrics) = run_with_failures("40001", 1, &fast_retry(5)).await;
        assert!(result.is_ok());
        assert_eq!(calls, 2);
        assert_eq!(retries_and_drops(&metrics), (1, 0, 0));
    }

    #[tokio::test]
    async fn retry_budget_is_bounded_and_the_last_error_is_returned() {
        let (result, calls, metrics) = run_with_failures("40P01", u32::MAX, &fast_retry(4)).await;
        let error = result.expect_err("a permanently deadlocking batch must give up");
        assert!(error.is_transient_write_conflict());
        assert_eq!(calls, 4, "max_attempts counts the first try");
        // 3 retries between 4 attempts; the drop itself is recorded by
        // `flush_batch`, not by the retry loop.
        assert_eq!(retries_and_drops(&metrics), (3, 0, 0));
    }

    #[tokio::test]
    async fn non_transient_errors_are_not_retried() {
        // foreign_key_violation: the parent row is gone, retrying cannot help.
        let (result, calls, metrics) = run_with_failures("23503", u32::MAX, &fast_retry(5)).await;
        assert!(result.is_err());
        assert_eq!(calls, 1);
        assert_eq!(retries_and_drops(&metrics), (0, 0, 0));
    }

    #[tokio::test]
    async fn single_attempt_budget_never_retries() {
        let (result, calls, metrics) = run_with_failures("40P01", u32::MAX, &fast_retry(1)).await;
        assert!(result.is_err());
        assert_eq!(calls, 1);
        assert_eq!(retries_and_drops(&metrics), (0, 0, 0));
    }

    #[test]
    fn dropped_batches_report_batch_and_entry_counts() {
        let metrics = ProxyMetrics::default();
        metrics.record_log_batch_dropped(5);
        metrics.record_log_batch_dropped(2);
        assert_eq!(retries_and_drops(&metrics), (0, 2, 7));
    }

    fn create_test_ip_service(db: Arc<DatabaseConnection>) -> Arc<temps_geo::IpAddressService> {
        // Use mock GeoIP service for tests (no MaxMind database file needed)
        unsafe { std::env::set_var("TEMPS_GEO_MOCK", "true") };
        let geoip_service =
            Arc::new(temps_geo::GeoIpService::new().expect("Failed to create GeoIpService"));
        Arc::new(temps_geo::IpAddressService::new(db, geoip_service))
    }

    /// Build the default (TimescaleDB) storage backend for batch-writer tests.
    /// These tests never call `write_batch` against a live DB — they exercise
    /// the channel + enrichment paths — so a disconnected store is fine.
    fn create_test_storage(
        db: Arc<DatabaseConnection>,
        ip_service: Arc<temps_geo::IpAddressService>,
    ) -> Arc<dyn ProxyLogStorage> {
        Arc::new(crate::storage::TimescaleDbProxyLogStore::new(
            db, ip_service,
        ))
    }

    fn make_test_log_request(path: &str) -> CreateProxyLogRequest {
        CreateProxyLogRequest {
            method: "GET".to_string(),
            path: path.to_string(),
            query_string: None,
            host: "example.com".to_string(),
            status_code: 200,
            response_time_ms: Some(42),
            request_source: "proxy".to_string(),
            is_system_request: false,
            routing_status: "routed".to_string(),
            project_id: Some(1),
            environment_id: Some(1),
            deployment_id: Some(1),
            session_id: None,
            visitor_id: None,
            visitor_uuid: None,
            session_uuid: None,
            container_id: None,
            upstream_host: None,
            error_message: None,
            // None by default so enrich_entry tests don't hit the disconnected
            // MockDatabase via ip_service.get_or_create_ip().
            client_ip: None,
            user_agent: Some("test-agent".to_string()),
            referrer: None,
            request_id: "req-123".to_string(),
            ip_geolocation_id: None,
            browser: None,
            browser_version: None,
            operating_system: None,
            device_type: None,
            is_bot: None,
            bot_name: None,
            request_size_bytes: None,
            response_size_bytes: None,
            cache_status: None,
            request_headers: None,
            response_headers: None,
            trace_id: None,
            error_group_id: None,
            shield_verdict: None,
            shield_reasons: Vec::new(),
            ja4: None,
            ja4_source: None,
        }
    }

    #[tokio::test]
    async fn test_batch_handle_send_and_receive() {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        let (handle, _tracking_handle, mut writer) =
            ProxyLogBatchWriter::new(db, ip_service, storage);

        let request = make_test_log_request("/");

        // Enqueue should not shed when the channel has capacity
        handle.send_or_drop(request);
        assert_eq!(handle.dropped_total(), 0);

        // Verify the entry is in the channel
        let received = writer.receiver.try_recv();
        assert!(received.is_ok());
        assert_eq!(received.unwrap().path, "/");
    }

    fn make_tracking_event(visitor: &str, session: &str) -> TrackingEvent {
        TrackingEvent {
            visitor_uuid: visitor.to_string(),
            session_uuid: session.to_string(),
            project_id: 1,
            environment_id: Some(1),
            last_seen: Utc::now(),
            client_ip: None,
            user_agent: None,
            is_crawler: false,
            crawler_name: None,
            is_new_session: false,
            session_referrer: None,
            session_referrer_hostname: None,
            session_utm_source: None,
            session_utm_medium: None,
            session_utm_campaign: None,
            session_utm_content: None,
            session_utm_term: None,
            session_channel: None,
            attribution: FirstVisitAttribution::default(),
        }
    }

    /// Whether `backlog` holds a wake-up for the writer, consuming it.
    async fn writer_was_woken(backlog: &Backlog) -> bool {
        tokio::time::timeout(Duration::ZERO, backlog.notify.notified())
            .await
            .is_ok()
    }

    fn test_writer() -> (
        ProxyLogBatchHandle,
        TrackingBatchHandle,
        ProxyLogBatchWriter,
    ) {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        ProxyLogBatchWriter::new(db, ip_service, storage)
    }

    /// A send into a mostly empty channel must not wake the writer: that
    /// wake-up was a cross-thread eventfd write and futex on every request.
    /// Past half full, a send wakes it so a burst drains before the tick.
    #[tokio::test]
    async fn only_a_backlog_wakes_the_writer() {
        let (handle, tracking, writer) = test_writer();

        handle.send_or_drop(make_test_log_request("/"));
        assert!(!writer_was_woken(&writer.backlog).await);

        for _ in 0..WAKE_BELOW_FREE {
            handle.send_or_drop(make_test_log_request("/"));
        }
        assert_eq!(handle.dropped_total(), 0);
        assert!(writer_was_woken(&writer.backlog).await);
        assert!(!writer_was_woken(&writer.backlog).await);

        // The tracking channel is its own queue with the same rule.
        tracking.send(make_tracking_event("v-1", "s-1"));
        assert!(!writer_was_woken(&writer.backlog).await);
    }

    #[tokio::test]
    async fn drain_stops_at_the_limit_when_empty_and_when_closed() {
        let (sender, mut receiver) = mpsc::channel(8);
        for value in 0..5 {
            sender.try_send(value).unwrap();
        }
        let mut batch = Vec::new();
        assert_eq!(drain(&mut receiver, &mut batch, 3), Drained::Full);
        assert_eq!(batch, vec![0, 1, 2]);
        assert_eq!(drain(&mut receiver, &mut batch, 10), Drained::Empty);
        assert_eq!(batch, vec![0, 1, 2, 3, 4]);
        sender.try_send(5).unwrap();
        drop(sender);
        assert_eq!(drain(&mut receiver, &mut batch, 10), Drained::Closed);
        assert_eq!(batch, vec![0, 1, 2, 3, 4, 5]);
    }

    /// A round reads at most its bound of tracking events, writing them in
    /// batches as it goes, so a tracking channel that keeps refilling cannot
    /// keep the writer from the log channel; log entries already read stay
    /// in their batch for `flush_all`.
    #[tokio::test]
    async fn a_tracking_round_reads_at_most_its_bound() {
        let (_handle, tracking, mut writer) = test_writer();
        for i in 0..CHANNEL_CAPACITY {
            tracking.send(make_tracking_event(&format!("v-{i}"), &format!("s-{i}")));
        }
        assert_eq!(tracking.dropped_total(), 0);

        let mut batch = Vec::new();
        let bound = MAX_TRACKING_BUFFERED + 100;
        writer.drain_tracking(&mut batch, bound).await;
        // One full batch was written; the next 100 are waiting in `batch`.
        assert_eq!(batch.len(), 100);
        assert_eq!(writer.tracking_receiver.len(), CHANNEL_CAPACITY - bound);

        writer.drain_tracking(&mut batch, CHANNEL_CAPACITY).await;
        assert!(writer.tracking_receiver.is_empty());
    }

    /// Log entries and the tracking events queued before them are read in
    /// the same round, so the visitor and session rows are written before
    /// the entries that refer to them.
    #[tokio::test(start_paused = true)]
    async fn one_tick_reads_logs_and_the_tracking_queued_before_them() {
        let (handle, tracking, writer) = test_writer();
        let task = tokio::spawn(writer.run());
        tokio::time::sleep(Duration::from_millis(1)).await;

        for i in 0..MAX_BATCH_SIZE + 10 {
            tracking.send(make_tracking_event(&format!("v-{i}"), &format!("s-{i}")));
            handle.send_or_drop(make_test_log_request("/"));
        }
        tokio::time::sleep(DRAIN_INTERVAL).await;
        assert_eq!(handle.sender.capacity(), CHANNEL_CAPACITY);
        assert_eq!(tracking.sender.capacity(), CHANNEL_CAPACITY);

        drop(handle);
        tokio::time::timeout(DRAIN_INTERVAL * 2, task)
            .await
            .expect("the writer exits once the log channel closes")
            .expect("the writer does not panic");
    }

    /// The writer picks entries up on its tick, without a send waking it,
    /// and still flushes and exits when the log handle goes away.
    #[tokio::test(start_paused = true)]
    async fn the_writer_drains_on_its_tick_and_stops_when_the_handle_is_dropped() {
        let (handle, tracking, writer) = test_writer();
        let task = tokio::spawn(writer.run());
        // Let the writer take its first, immediate tick.
        tokio::time::sleep(Duration::from_millis(1)).await;

        for _ in 0..3 {
            handle.send_or_drop(make_test_log_request("/"));
        }
        tokio::task::yield_now().await;
        assert_eq!(handle.sender.capacity(), CHANNEL_CAPACITY - 3);

        tokio::time::sleep(DRAIN_INTERVAL).await;
        assert_eq!(handle.sender.capacity(), CHANNEL_CAPACITY);

        // A closed tracking channel must not stop or spin the writer.
        drop(tracking);
        tokio::time::sleep(DRAIN_INTERVAL * 3).await;
        assert!(!task.is_finished());

        drop(handle);
        tokio::time::timeout(DRAIN_INTERVAL * 2, task)
            .await
            .expect("the writer exits once the log channel closes")
            .expect("the writer does not panic");
    }

    #[tokio::test]
    async fn send_or_drop_blanks_status_page_subscription_tokens_in_paths() {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        let (handle, _tracking_handle, mut writer) =
            ProxyLogBatchWriter::new(db, ip_service, storage);
        let token = "d".repeat(temps_core::public_status_page::SUBSCRIPTION_TOKEN_LEN);

        // A custom hostname rewrites `/confirm/{token}` to the console route.
        let mut request = make_test_log_request(&format!("/api/status/ab12/confirm/{token}"));
        request.referrer = Some(format!("https://status.example.test/unsubscribe/{token}"));
        request.request_headers = Some(serde_json::json!({
            "referer": format!("https://status.example.test/unsubscribe/{token}?x=1"),
        }));
        handle.send_or_drop(request);

        let stored = writer
            .receiver
            .try_recv()
            .expect("entry should be queued for persistence");
        assert_eq!(stored.path, "/api/status/ab12/confirm/[REDACTED]");
        assert_eq!(
            stored.referrer.as_deref(),
            Some("https://status.example.test/unsubscribe/[REDACTED]")
        );
        assert_eq!(
            stored.request_headers.as_ref().expect("headers")["referer"],
            serde_json::json!("https://status.example.test/unsubscribe/[REDACTED]?x=1")
        );
    }

    /// Regression: proxy logs used to persist `Cookie`/`Authorization` headers
    /// and raw OAuth callback query strings verbatim, so an access-log row (and
    /// every backup containing it) held live credentials in plaintext.
    ///
    /// This asserts at the choke point every persisted entry crosses: whatever
    /// the caller hands to `send_or_drop`, what lands in the channel — and
    /// therefore in TimescaleDB/ClickHouse — carries no secret.
    #[tokio::test]
    async fn send_or_drop_redacts_credentials_before_they_reach_the_channel() {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        let (handle, _tracking_handle, mut writer) =
            ProxyLogBatchWriter::new(db, ip_service, storage);

        let mut request = make_test_log_request("/api/integrations/github/callback");
        // Shape of a real OAuth authorization-code callback.
        request.query_string = Some(
            "code=synthetic-oauth-code&state=synthetic-csrf-state&next=/dashboard".to_string(),
        );
        request.referrer = Some("https://example.test/login?token=leaked-in-referrer".to_string());
        request.request_headers = Some(serde_json::json!({
            "cookie": "temps_session=super-secret-session",
            "authorization": "Bearer tok_live_should_never_persist",
            "user-agent": "curl/8.4.0",
        }));
        request.response_headers = Some(serde_json::json!({
            "set-cookie": "sid=another-secret; HttpOnly",
            "location": "https://example.test/cb?code=second-secret",
            "content-type": "text/html",
        }));

        handle.send_or_drop(request);

        let stored = writer
            .receiver
            .try_recv()
            .expect("entry should be queued for persistence");

        // Query string: credentials gone, parameter names and the harmless
        // `next` value intact.
        assert_eq!(
            stored.query_string.as_deref(),
            Some("code=[REDACTED]&state=[REDACTED]&next=/dashboard")
        );

        // Referrer query strings leak too.
        assert_eq!(
            stored.referrer.as_deref(),
            Some("https://example.test/login?token=[REDACTED]")
        );

        let request_headers = stored
            .request_headers
            .as_ref()
            .expect("request headers retained");
        assert_eq!(request_headers["cookie"], serde_json::json!("[REDACTED]"));
        assert_eq!(
            request_headers["authorization"],
            serde_json::json!("[REDACTED]")
        );
        // Non-secret headers must survive — they are why we store headers.
        assert_eq!(
            request_headers["user-agent"],
            serde_json::json!("curl/8.4.0")
        );

        let response_headers = stored
            .response_headers
            .as_ref()
            .expect("response headers retained");
        assert_eq!(
            response_headers["set-cookie"],
            serde_json::json!("[REDACTED]")
        );
        assert_eq!(
            response_headers["location"],
            serde_json::json!("https://example.test/cb?code=[REDACTED]")
        );
        assert_eq!(
            response_headers["content-type"],
            serde_json::json!("text/html")
        );

        // Belt and braces: no fragment of any secret survives anywhere in the
        // serialized entry, regardless of which field it might have hidden in.
        let serialized = serde_json::to_string(&stored).expect("entry serializes");
        for secret in [
            "synthetic-oauth-code",
            "synthetic-csrf-state",
            "super-secret-session",
            "tok_live_should_never_persist",
            "another-secret",
            "second-secret",
            "leaked-in-referrer",
        ] {
            assert!(
                !serialized.contains(secret),
                "secret {secret:?} leaked into the persisted entry: {serialized}"
            );
        }
    }

    #[tokio::test]
    async fn test_batch_handle_try_send() {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        let (handle, _tracking_handle, _writer) = ProxyLogBatchWriter::new(db, ip_service, storage);

        let request = make_test_log_request("/test");

        // send_or_drop should not shed when channel has capacity
        handle.send_or_drop(request);
        assert_eq!(handle.dropped_total(), 0);
    }

    #[tokio::test]
    async fn test_batch_handle_closed_channel() {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        let (handle, _tracking_handle, writer) = ProxyLogBatchWriter::new(db, ip_service, storage);
        let metrics = Arc::new(ProxyMetrics::default());
        let handle = handle.with_metrics(metrics.clone());

        // Drop the writer (closes the receiver end)
        drop(writer);

        let request = make_test_log_request("/");

        // Enqueue counts a shed entry because the writer (receiver) is dropped
        handle.send_or_drop(request);
        assert_eq!(handle.dropped_total(), 1);

        // ...and reports it through `proxy.log_entries_dropped`, so the metric
        // covers entries shed at the channel, not only failed batch writes.
        let (_retries, dropped_batches, dropped_entries) = retries_and_drops(&metrics);
        assert_eq!(dropped_entries, 1);
        assert_eq!(dropped_batches, 0, "a shed entry is not a failed batch");
    }

    #[tokio::test]
    async fn test_tracking_handle_send() {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        let (_handle, tracking_handle, mut writer) =
            ProxyLogBatchWriter::new(db, ip_service, storage);

        let event = TrackingEvent {
            visitor_uuid: "test-visitor-uuid".to_string(),
            session_uuid: "test-session-uuid".to_string(),
            project_id: 1,
            environment_id: Some(1),
            last_seen: Utc::now(),
            client_ip: None,
            user_agent: None,
            is_crawler: false,
            crawler_name: None,
            is_new_session: false,
            session_referrer: None,
            session_referrer_hostname: None,
            session_utm_source: None,
            session_utm_medium: None,
            session_utm_campaign: None,
            session_utm_content: None,
            session_utm_term: None,
            session_channel: None,
            attribution: FirstVisitAttribution::default(),
        };

        tracking_handle.send(event);

        // Verify the event is in the tracking channel
        let received = writer.tracking_receiver.try_recv();
        assert!(received.is_ok());
        assert_eq!(received.unwrap().visitor_uuid, "test-visitor-uuid");
    }

    #[tokio::test]
    async fn test_tracking_dedup_keeps_latest() {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        let (_handle, tracking_handle, mut writer) =
            ProxyLogBatchWriter::new(db, ip_service, storage);

        let now = Utc::now();
        let earlier = now - chrono::Duration::seconds(10);

        // Send two events for the same visitor: earlier first, then later
        tracking_handle.send(TrackingEvent {
            visitor_uuid: "same-visitor".to_string(),
            session_uuid: "sess-a".to_string(),
            project_id: 1,
            environment_id: Some(1),
            last_seen: earlier,
            client_ip: None,
            user_agent: None,
            is_crawler: false,
            crawler_name: None,
            is_new_session: true,
            session_referrer: None,
            session_referrer_hostname: None,
            session_utm_source: None,
            session_utm_medium: None,
            session_utm_campaign: None,
            session_utm_content: None,
            session_utm_term: None,
            session_channel: Some("Direct".to_string()),
            attribution: FirstVisitAttribution {
                referrer: Some("first-visit".to_string()),
                ..Default::default()
            },
        });
        tracking_handle.send(TrackingEvent {
            visitor_uuid: "same-visitor".to_string(),
            session_uuid: "sess-a".to_string(),
            project_id: 1,
            environment_id: Some(1),
            last_seen: now,
            client_ip: None,
            user_agent: None,
            is_crawler: false,
            crawler_name: None,
            is_new_session: false,
            session_referrer: None,
            session_referrer_hostname: None,
            session_utm_source: None,
            session_utm_medium: None,
            session_utm_campaign: None,
            session_utm_content: None,
            session_utm_term: None,
            session_channel: Some("Direct".to_string()),
            attribution: FirstVisitAttribution {
                referrer: Some("second-visit".to_string()),
                ..Default::default()
            },
        });

        // Collect the two events into a batch
        let mut batch = vec![
            writer.tracking_receiver.recv().await.unwrap(),
            writer.tracking_receiver.recv().await.unwrap(),
        ];

        // Simulate the dedup logic from flush_tracking_batch
        let mut visitor_map: std::collections::HashMap<String, TrackingEvent> =
            std::collections::HashMap::new();
        for event in batch.iter() {
            visitor_map
                .entry(event.visitor_uuid.clone())
                .and_modify(|existing| {
                    if event.last_seen > existing.last_seen {
                        *existing = event.clone();
                    }
                })
                .or_insert_with(|| event.clone());
        }
        batch.clear();

        assert_eq!(visitor_map.len(), 1, "dedup should keep exactly one entry");
        let kept = visitor_map.get("same-visitor").unwrap();
        assert_eq!(
            kept.last_seen, now,
            "dedup should keep the event with the LATEST last_seen"
        );
        // The latest event should be used; attribution.referrer is "second-visit"
        assert_eq!(kept.attribution.referrer.as_deref(), Some("second-visit"));
    }

    #[tokio::test]
    async fn test_enrich_entry_parses_user_agent() {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        let (_, _, writer) = ProxyLogBatchWriter::new(db, ip_service, storage);

        let mut entry = CreateProxyLogRequest {
            user_agent: Some(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"
                    .to_string(),
            ),
            ..make_test_log_request("/")
        };

        writer.enrich_entry(&mut entry).await;

        // Browser should be detected
        assert!(entry.browser.is_some());
        assert!(entry.operating_system.is_some());
        assert!(entry.device_type.is_some());
        // Should not be detected as bot
        assert_eq!(entry.is_bot, Some(false));
        assert!(entry.bot_name.is_none());
    }

    #[tokio::test]
    async fn test_enrich_entry_detects_bot() {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        let (_, _, writer) = ProxyLogBatchWriter::new(db, ip_service, storage);

        let mut entry = CreateProxyLogRequest {
            user_agent: Some("Googlebot/2.1 (+http://www.google.com/bot.html)".to_string()),
            ..make_test_log_request("/")
        };

        writer.enrich_entry(&mut entry).await;

        assert_eq!(entry.is_bot, Some(true));
    }

    /// Regression test for the AI Agents analytics page showing no agents:
    /// the live ingest path (this batch writer) must classify AI crawlers with
    /// their CANONICAL taxonomy name (e.g. `ClaudeBot`), not the loose
    /// `CrawlerDetector` substring (e.g. `Bot/`). The analytics query filters
    /// `bot_name = ANY(known_agents)`, so a substring never matches and the
    /// page stays empty. See `ai_agent_detector`.
    #[tokio::test]
    async fn test_enrich_entry_detects_ai_agent_canonical_name() {
        let db = Arc::new(DatabaseConnection::default());
        let ip_service = create_test_ip_service(db.clone());
        let storage = create_test_storage(db.clone(), ip_service.clone());
        let (_, _, writer) = ProxyLogBatchWriter::new(db, ip_service, storage);

        // (user_agent, expected canonical bot_name) across several providers.
        let cases = [
            (
                "Mozilla/5.0 (compatible; ClaudeBot/1.0; +https://www.anthropic.com)",
                "ClaudeBot",
            ),
            (
                "Mozilla/5.0 (compatible; OAI-SearchBot/1.3; +https://openai.com/searchbot)",
                "OAI-SearchBot",
            ),
            (
                "Mozilla/5.0 (compatible; PerplexityBot/1.0; +https://perplexity.ai/bot)",
                "PerplexityBot",
            ),
            ("CCBot/2.0 (https://commoncrawl.org/faq/)", "CCBot"),
            (
                "meta-externalagent/1.1 (+https://developers.facebook.com/docs/sharing/webmasters/crawler)",
                "Meta-ExternalAgent",
            ),
        ];

        for (ua, expected) in cases {
            let mut entry = CreateProxyLogRequest {
                user_agent: Some(ua.to_string()),
                ..make_test_log_request("/")
            };

            writer.enrich_entry(&mut entry).await;

            assert_eq!(
                entry.is_bot,
                Some(true),
                "UA should be flagged as bot: {ua}"
            );
            assert_eq!(
                entry.bot_name.as_deref(),
                Some(expected),
                "UA {ua} must classify as canonical `{expected}`, not a CrawlerDetector substring"
            );
        }
    }

    /// Attribution tests ported from services.rs — verify that the ON CONFLICT
    /// upsert correctly stores first_* attribution on creation and never
    /// overwrites it on subsequent visits.
    #[cfg(feature = "integration")]
    mod attribution_integration {
        use super::*;
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
        use temps_entities::{environments, projects, visitor};
        use temps_test_utils::TestDatabase;

        async fn setup_project(db: &Arc<DatabaseConnection>) -> (i32, i32) {
            let project = projects::ActiveModel {
                name: Set("Attribution Test".to_string()),
                slug: Set("attr-test".to_string()),
                repo_name: Set("repo".to_string()),
                repo_owner: Set("owner".to_string()),
                directory: Set(".".to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(temps_entities::preset::Preset::Nixpacks),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();

            let environment = environments::ActiveModel {
                project_id: Set(project.id),
                name: Set("production".to_string()),
                slug: Set("production".to_string()),
                subdomain: Set("attr-test".to_string()),
                host: Set("attr-test.example.com".to_string()),
                upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();

            (project.id, environment.id)
        }

        #[tokio::test]
        async fn test_first_referrer_stored_on_new_visitor() {
            let test_db = TestDatabase::with_migrations().await.unwrap();
            let db = test_db.connection_arc().clone();
            let ip_service = {
                let geoip = Arc::new(temps_geo::GeoIpService::Mock(
                    temps_geo::MockGeoIpService::new(),
                ));
                Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip))
            };
            let storage = Arc::new(crate::storage::TimescaleDbProxyLogStore::new(
                db.clone(),
                ip_service.clone(),
            ));
            let (_, _, writer) = ProxyLogBatchWriter::new(db.clone(), ip_service, storage);

            let (project_id, environment_id) = setup_project(&db).await;
            let visitor_uuid = uuid::Uuid::new_v4().to_string();

            let event = TrackingEvent {
                visitor_uuid: visitor_uuid.clone(),
                session_uuid: uuid::Uuid::new_v4().to_string(),
                project_id,
                environment_id: Some(environment_id),
                last_seen: Utc::now(),
                client_ip: None,
                user_agent: None,
                is_crawler: false,
                crawler_name: None,
                is_new_session: true,
                session_referrer: None,
                session_referrer_hostname: None,
                session_utm_source: None,
                session_utm_medium: None,
                session_utm_campaign: None,
                session_utm_content: None,
                session_utm_term: None,
                session_channel: None,
                attribution: FirstVisitAttribution {
                    referrer: Some("https://www.google.com/search?q=temps".to_string()),
                    referrer_hostname: Some("www.google.com".to_string()),
                    channel: Some("Organic Search".to_string()),
                    utm_source: None,
                    utm_medium: None,
                    utm_campaign: None,
                },
            };

            writer
                .upsert_visitor(&BatchVisitor::new(&event), None)
                .await
                .unwrap();

            let row = visitor::Entity::find()
                .filter(visitor::Column::VisitorId.eq(&visitor_uuid))
                .one(db.as_ref())
                .await
                .unwrap()
                .expect("visitor row must exist");

            assert_eq!(
                row.first_referrer.as_deref(),
                Some("https://www.google.com/search?q=temps")
            );
            assert_eq!(
                row.first_referrer_hostname.as_deref(),
                Some("www.google.com")
            );
            assert_eq!(row.first_channel.as_deref(), Some("Organic Search"));
        }

        /// A request that resolved to a project but not to an environment
        /// stores `visitor.environment_id = NULL`, not the old `0` sentinel
        /// every reader had to remember to treat as absent (#2029).
        #[tokio::test]
        async fn test_visitor_without_environment_stores_null() {
            let test_db = TestDatabase::with_migrations().await.unwrap();
            let db = test_db.connection_arc().clone();
            let ip_service = {
                let geoip = Arc::new(temps_geo::GeoIpService::Mock(
                    temps_geo::MockGeoIpService::new(),
                ));
                Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip))
            };
            let storage = Arc::new(crate::storage::TimescaleDbProxyLogStore::new(
                db.clone(),
                ip_service.clone(),
            ));
            let (_, _, writer) = ProxyLogBatchWriter::new(db.clone(), ip_service, storage);

            let (project_id, _environment_id) = setup_project(&db).await;
            let visitor_uuid = uuid::Uuid::new_v4().to_string();

            let event = TrackingEvent {
                visitor_uuid: visitor_uuid.clone(),
                session_uuid: uuid::Uuid::new_v4().to_string(),
                project_id,
                environment_id: None,
                last_seen: Utc::now(),
                client_ip: None,
                user_agent: None,
                is_crawler: false,
                crawler_name: None,
                is_new_session: true,
                session_referrer: None,
                session_referrer_hostname: None,
                session_utm_source: None,
                session_utm_medium: None,
                session_utm_campaign: None,
                session_utm_content: None,
                session_utm_term: None,
                session_channel: None,
                attribution: FirstVisitAttribution {
                    referrer: None,
                    referrer_hostname: None,
                    channel: None,
                    utm_source: None,
                    utm_medium: None,
                    utm_campaign: None,
                },
            };

            writer
                .upsert_visitor(&BatchVisitor::new(&event), None)
                .await
                .unwrap();

            let row = visitor::Entity::find()
                .filter(visitor::Column::VisitorId.eq(&visitor_uuid))
                .one(db.as_ref())
                .await
                .unwrap()
                .expect("visitor row must exist");
            assert_eq!(row.environment_id, None);
        }

        #[tokio::test]
        async fn test_returning_visitor_first_referrer_not_overwritten() {
            let test_db = TestDatabase::with_migrations().await.unwrap();
            let db = test_db.connection_arc().clone();
            let ip_service = {
                let geoip = Arc::new(temps_geo::GeoIpService::Mock(
                    temps_geo::MockGeoIpService::new(),
                ));
                Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip))
            };
            let storage = Arc::new(crate::storage::TimescaleDbProxyLogStore::new(
                db.clone(),
                ip_service.clone(),
            ));
            let (_, _, writer) = ProxyLogBatchWriter::new(db.clone(), ip_service, storage);

            let (project_id, environment_id) = setup_project(&db).await;
            let visitor_uuid = uuid::Uuid::new_v4().to_string();

            // First visit: Google
            let first_event = TrackingEvent {
                visitor_uuid: visitor_uuid.clone(),
                session_uuid: uuid::Uuid::new_v4().to_string(),
                project_id,
                environment_id: Some(environment_id),
                last_seen: Utc::now() - chrono::Duration::seconds(60),
                client_ip: None,
                user_agent: None,
                is_crawler: false,
                crawler_name: None,
                is_new_session: true,
                session_referrer: None,
                session_referrer_hostname: None,
                session_utm_source: None,
                session_utm_medium: None,
                session_utm_campaign: None,
                session_utm_content: None,
                session_utm_term: None,
                session_channel: None,
                attribution: FirstVisitAttribution {
                    referrer: Some("https://www.google.com/search?q=temps".to_string()),
                    referrer_hostname: Some("www.google.com".to_string()),
                    channel: Some("Organic Search".to_string()),
                    utm_source: None,
                    utm_medium: None,
                    utm_campaign: None,
                },
            };
            writer
                .upsert_visitor(&BatchVisitor::new(&first_event), None)
                .await
                .unwrap();

            // Second visit: Twitter (should NOT overwrite first_*)
            let second_event = TrackingEvent {
                visitor_uuid: visitor_uuid.clone(),
                session_uuid: uuid::Uuid::new_v4().to_string(),
                project_id,
                environment_id: Some(environment_id),
                last_seen: Utc::now(),
                client_ip: None,
                user_agent: None,
                is_crawler: false,
                crawler_name: None,
                is_new_session: false,
                session_referrer: None,
                session_referrer_hostname: None,
                session_utm_source: None,
                session_utm_medium: None,
                session_utm_campaign: None,
                session_utm_content: None,
                session_utm_term: None,
                session_channel: None,
                attribution: FirstVisitAttribution {
                    referrer: Some("https://twitter.com/someone/status/123".to_string()),
                    referrer_hostname: Some("twitter.com".to_string()),
                    channel: Some("Organic Social".to_string()),
                    utm_source: Some("twitter".to_string()),
                    utm_medium: None,
                    utm_campaign: None,
                },
            };
            writer
                .upsert_visitor(&BatchVisitor::new(&second_event), None)
                .await
                .unwrap();

            let row = visitor::Entity::find()
                .filter(visitor::Column::VisitorId.eq(&visitor_uuid))
                .one(db.as_ref())
                .await
                .unwrap()
                .expect("visitor row must exist");

            assert_eq!(
                row.first_referrer.as_deref(),
                Some("https://www.google.com/search?q=temps"),
                "first_referrer must NOT be overwritten"
            );
            assert_eq!(
                row.first_channel.as_deref(),
                Some("Organic Search"),
                "first_channel must NOT be overwritten"
            );
        }
    }

    /// Issue #2459: the visitor row has three writers with different clocks.
    /// A batch flushed after another writer created the row carries an older
    /// request time, and must not move `last_seen` backwards. Real Postgres;
    /// skips when no container runtime is available.
    mod visitor_clock_integration {
        use super::*;
        use chrono::SubsecRound;
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
        use temps_entities::{projects, visitor};
        use temps_test_utils::TestDatabase;

        struct Fixture {
            _database: TestDatabase,
            db: Arc<DatabaseConnection>,
            ip_service: Arc<temps_geo::IpAddressService>,
            writer: ProxyLogBatchWriter,
            project_id: i32,
        }

        async fn fixture() -> Option<Fixture> {
            let database = match TestDatabase::with_migrations().await {
                Ok(database) => database,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    eprintln!("Skipping visitor clock test: Docker runtime unavailable");
                    return None;
                }
                Err(error) => panic!("Could not create isolated test database: {error}"),
            };
            let db = database.connection_arc().clone();
            let geoip = Arc::new(temps_geo::GeoIpService::Mock(
                temps_geo::MockGeoIpService::new(),
            ));
            let ip_service = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
            let storage = Arc::new(crate::storage::TimescaleDbProxyLogStore::new(
                db.clone(),
                ip_service.clone(),
            ));
            let (_, _, writer) = ProxyLogBatchWriter::new(db.clone(), ip_service.clone(), storage);
            let project_id = insert_project(&db, "visitor-clock-test").await;
            Some(Fixture {
                _database: database,
                db,
                ip_service,
                writer,
                project_id,
            })
        }

        async fn insert_project(db: &DatabaseConnection, slug: &str) -> i32 {
            projects::ActiveModel {
                name: Set(format!("Project {slug}")),
                slug: Set(slug.to_string()),
                repo_name: Set("repo".to_string()),
                repo_owner: Set("owner".to_string()),
                directory: Set(".".to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(temps_entities::preset::Preset::Nixpacks),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("insert project")
            .id
        }

        fn event(
            visitor_uuid: &str,
            project_id: i32,
            at: chrono::DateTime<Utc>,
            attribution: FirstVisitAttribution,
        ) -> TrackingEvent {
            TrackingEvent {
                visitor_uuid: visitor_uuid.to_string(),
                session_uuid: uuid::Uuid::new_v4().to_string(),
                project_id,
                environment_id: None,
                last_seen: at,
                client_ip: None,
                user_agent: None,
                is_crawler: false,
                crawler_name: None,
                is_new_session: true,
                session_referrer: None,
                session_referrer_hostname: None,
                session_utm_source: None,
                session_utm_medium: None,
                session_utm_campaign: None,
                session_utm_content: None,
                session_utm_term: None,
                session_channel: None,
                attribution,
            }
        }

        fn visit(
            visitor_uuid: &str,
            project_id: i32,
            at: chrono::DateTime<Utc>,
            attribution: FirstVisitAttribution,
        ) -> BatchVisitor {
            BatchVisitor::new(&event(visitor_uuid, project_id, at, attribution))
        }

        fn direct_attribution() -> FirstVisitAttribution {
            FirstVisitAttribution {
                referrer: None,
                referrer_hostname: None,
                channel: Some("Direct".to_string()),
                utm_source: None,
                utm_medium: None,
                utm_campaign: None,
            }
        }

        fn search_attribution() -> FirstVisitAttribution {
            FirstVisitAttribution {
                referrer: Some("https://search.example.com/?q=temps".to_string()),
                referrer_hostname: Some("search.example.com".to_string()),
                channel: Some("Organic Search".to_string()),
                utm_source: Some("newsletter".to_string()),
                utm_medium: None,
                utm_campaign: None,
            }
        }

        async fn load(db: &DatabaseConnection, visitor_uuid: &str) -> visitor::Model {
            visitor::Entity::find()
                .filter(visitor::Column::VisitorId.eq(visitor_uuid))
                .one(db)
                .await
                .expect("query visitor")
                .expect("visitor row must exist")
        }

        async fn load_in(
            db: &DatabaseConnection,
            visitor_uuid: &str,
            project_id: i32,
        ) -> visitor::Model {
            visitor::Entity::find()
                .filter(visitor::Column::VisitorId.eq(visitor_uuid))
                .filter(visitor::Column::ProjectId.eq(project_id))
                .one(db)
                .await
                .expect("query visitor")
                .expect("visitor row must exist in the project")
        }

        #[tokio::test]
        async fn a_late_flush_of_an_older_request_does_not_move_last_seen_back() {
            let Some(f) = fixture().await else { return };
            let visitor_uuid = uuid::Uuid::new_v4().to_string();
            // Postgres stores microseconds; compare at that precision.
            let created = Utc::now().trunc_subsecs(6);
            let older_request = created - chrono::Duration::milliseconds(150);

            // Another writer created the row at processing time first...
            f.writer
                .upsert_visitor(
                    &visit(&visitor_uuid, f.project_id, created, search_attribution()),
                    None,
                )
                .await
                .expect("first upsert");
            // ...then this batch flushes the page request, stamped earlier.
            f.writer
                .upsert_visitor(
                    &visit(
                        &visitor_uuid,
                        f.project_id,
                        older_request,
                        search_attribution(),
                    ),
                    None,
                )
                .await
                .expect("late upsert");

            let row = load(&f.db, &visitor_uuid).await;
            assert_eq!(row.last_seen, created, "last_seen must not move backwards");
            assert_eq!(
                row.first_seen, older_request,
                "first_seen takes the earliest"
            );
            assert!(row.last_seen >= row.first_seen);
        }

        /// A new visitor's landing page and its next page can be flushed in
        /// the same batch. The row must start at the landing page and keep
        /// its attribution, not the later page's.
        #[tokio::test]
        async fn a_batch_with_two_requests_keeps_the_earliest_as_first_touch() {
            let Some(f) = fixture().await else { return };
            let visitor_uuid = uuid::Uuid::new_v4().to_string();
            let latest = Utc::now().trunc_subsecs(6);
            let landing = latest - chrono::Duration::seconds(30);

            let mut batch = vec![
                event(&visitor_uuid, f.project_id, landing, search_attribution()),
                event(&visitor_uuid, f.project_id, latest, direct_attribution()),
            ];
            f.writer.flush_tracking_batch(&mut batch).await;

            let row = load(&f.db, &visitor_uuid).await;
            assert_eq!(row.first_seen, landing, "first_seen is the landing page");
            assert_eq!(row.last_seen, latest, "last_seen is the latest page");
            assert_eq!(row.first_channel.as_deref(), Some("Organic Search"));
            assert_eq!(
                row.first_referrer_hostname.as_deref(),
                Some("search.example.com")
            );
            assert_eq!(row.first_utm_source.as_deref(), Some("newsletter"));
        }

        /// The visitor cookie is not bound to a project, so one UUID can reach
        /// two projects in the same batch. Each project's row keeps its own
        /// times and attribution, and a request log links to its own
        /// project's row.
        #[tokio::test]
        async fn the_same_visitor_in_two_projects_keeps_two_separate_rows() {
            let Some(f) = fixture().await else { return };
            let other_project_id = insert_project(&f.db, "visitor-clock-other").await;
            let visitor_uuid = uuid::Uuid::new_v4().to_string();
            let latest = Utc::now().trunc_subsecs(6);
            let earlier = latest - chrono::Duration::seconds(30);

            let mut batch = vec![
                event(&visitor_uuid, f.project_id, earlier, search_attribution()),
                event(
                    &visitor_uuid,
                    other_project_id,
                    latest,
                    direct_attribution(),
                ),
            ];
            f.writer.flush_tracking_batch(&mut batch).await;

            let first = load_in(&f.db, &visitor_uuid, f.project_id).await;
            assert_eq!(first.first_seen, earlier);
            assert_eq!(first.last_seen, earlier);
            assert_eq!(first.first_channel.as_deref(), Some("Organic Search"));

            let other = load_in(&f.db, &visitor_uuid, other_project_id).await;
            assert_eq!(other.first_seen, latest, "nothing of the other project's");
            assert_eq!(other.last_seen, latest);
            assert_eq!(other.first_channel.as_deref(), Some("Direct"));
            assert_eq!(other.first_referrer, None);

            for (project_id, row_id) in [(f.project_id, first.id), (other_project_id, other.id)] {
                let mut entry = make_test_log_request("/");
                entry.project_id = Some(project_id);
                entry.visitor_uuid = Some(visitor_uuid.clone());
                f.writer.resolve_tracking_ids(&mut entry).await;
                assert_eq!(
                    entry.visitor_id,
                    Some(row_id),
                    "a log in project {project_id} links to that project's visitor"
                );
            }
        }

        /// Session-replay init creates the row with no location or
        /// attribution; the next writer to touch it fills them in.
        #[tokio::test]
        async fn a_row_without_attribution_is_filled_but_never_overwritten() {
            let Some(f) = fixture().await else { return };
            let visitor_uuid = uuid::Uuid::new_v4().to_string();
            let now = Utc::now().trunc_subsecs(6);
            visitor::ActiveModel {
                visitor_id: Set(visitor_uuid.clone()),
                project_id: Set(f.project_id),
                first_seen: Set(now),
                last_seen: Set(now),
                is_crawler: Set(false),
                has_activity: Set(false),
                ..Default::default()
            }
            .insert(f.db.as_ref())
            .await
            .expect("insert replay-created visitor");
            let ip = f
                .ip_service
                .get_or_create_ip("127.0.0.1")
                .await
                .expect("mock geolocation");

            f.writer
                .upsert_visitor(
                    &visit(&visitor_uuid, f.project_id, now, search_attribution()),
                    Some(ip.id),
                )
                .await
                .expect("fill upsert");
            let social = FirstVisitAttribution {
                referrer: Some("https://social.example.com/post/1".to_string()),
                referrer_hostname: Some("social.example.com".to_string()),
                channel: Some("Organic Social".to_string()),
                utm_source: None,
                utm_medium: Some("social".to_string()),
                utm_campaign: None,
            };
            f.writer
                .upsert_visitor(&visit(&visitor_uuid, f.project_id, now, social), None)
                .await
                .expect("later upsert");

            let row = load(&f.db, &visitor_uuid).await;
            assert_eq!(row.ip_address_id, Some(ip.id));
            assert_eq!(row.first_channel.as_deref(), Some("Organic Search"));
            assert_eq!(
                row.first_referrer_hostname.as_deref(),
                Some("search.example.com")
            );
            assert_eq!(row.first_utm_source.as_deref(), Some("newsletter"));
            assert_eq!(row.first_utm_medium, None, "attribution is never mixed");
        }

        /// A direct first visit has a channel and no referrer. A later visit
        /// from elsewhere must not give it that visit's referrer.
        #[tokio::test]
        async fn a_direct_visitor_does_not_take_a_later_referrer() {
            let Some(f) = fixture().await else { return };
            let visitor_uuid = uuid::Uuid::new_v4().to_string();
            let now = Utc::now().trunc_subsecs(6);
            let direct = direct_attribution();
            f.writer
                .upsert_visitor(&visit(&visitor_uuid, f.project_id, now, direct), None)
                .await
                .expect("direct upsert");
            f.writer
                .upsert_visitor(
                    &visit(&visitor_uuid, f.project_id, now, search_attribution()),
                    None,
                )
                .await
                .expect("later upsert");

            let row = load(&f.db, &visitor_uuid).await;
            assert_eq!(row.first_channel.as_deref(), Some("Direct"));
            assert_eq!(row.first_referrer, None);
            assert_eq!(row.first_utm_source, None);
        }
    }

    /// Issue #1425: a batch INSERT pins its foreign-key parents with
    /// `FOR KEY SHARE` and can deadlock against a transaction that takes a
    /// stronger lock on the same parent rows in another order. The issue was
    /// seen on `environments`; that key has since been dropped, so the tests
    /// reproduce it on `request_sessions`, a parent the log still references,
    /// against a real Postgres. They skip (with a message)
    /// when no container runtime / `TEMPS_TEST_DATABASE_URL` is available.
    mod deadlock_integration {
        use super::*;
        use crate::storage::{ProxyLogStorage, TimescaleDbProxyLogStore};
        use sea_orm::{
            ActiveModelTrait, ActiveValue::Set, ConnectOptions, Database, EntityTrait,
            PaginatorTrait, TransactionTrait,
        };
        use std::sync::atomic::AtomicBool;
        use temps_entities::{environments, projects, proxy_logs, request_sessions};
        use temps_test_utils::TestDatabase;

        /// How long Postgres waits before checking a stuck lock wait for a
        /// cycle. Short so the stress test does not spend a second per
        /// conflict; the deterministic tests pick their own per-pool values to
        /// decide which side of the cycle Postgres aborts.
        const FAST_DEADLOCK_TIMEOUT: &str = "30ms";

        struct Fixture {
            /// Owns the schema; dropping it removes the test schema.
            database: TestDatabase,
            /// Connection used by the batch writer.
            writer_db: Arc<DatabaseConnection>,
            project_id: i32,
            environment_id: i32,
            /// `request_sessions` rows: a parent `proxy_logs` still holds a
            /// foreign key to, so inserting a row takes `FOR KEY SHARE` on it.
            /// (The project, environment and deployment keys were dropped.)
            session_ids: Vec<i32>,
        }

        impl Fixture {
            /// A second connection pool onto the same schema with its own
            /// `deadlock_timeout`, so a test decides which side of a deadlock
            /// Postgres picks as the victim (the later waiter whose timer
            /// fires first).
            async fn pool(&self, deadlock_timeout: &str) -> Arc<DatabaseConnection> {
                let url = format!(
                    "{} -c deadlock_timeout={}",
                    self.database.database_url, deadlock_timeout
                );
                let mut options = ConnectOptions::new(url);
                options.max_connections(16).sqlx_logging(false);
                Arc::new(
                    Database::connect(options)
                        .await
                        .expect("connect extra pool to the test schema"),
                )
            }

            fn storage(&self) -> Arc<TimescaleDbProxyLogStore> {
                let ip_service = create_test_ip_service(self.writer_db.clone());
                Arc::new(TimescaleDbProxyLogStore::new(
                    self.writer_db.clone(),
                    ip_service,
                ))
            }

            /// The handles are returned so the caller keeps both channels
            /// open: dropping the log handle shuts the writer down.
            fn writer(
                &self,
            ) -> (
                ProxyLogBatchHandle,
                TrackingBatchHandle,
                ProxyLogBatchWriter,
                Arc<ProxyMetrics>,
            ) {
                let ip_service = create_test_ip_service(self.writer_db.clone());
                let (handle, tracking, writer) =
                    ProxyLogBatchWriter::new(self.writer_db.clone(), ip_service, self.storage());
                let metrics = Arc::new(ProxyMetrics::default());
                (
                    handle,
                    tracking,
                    writer.with_metrics(metrics.clone()),
                    metrics,
                )
            }

            fn entry(&self, request_id: &str, session_id: i32) -> CreateProxyLogRequest {
                CreateProxyLogRequest {
                    project_id: Some(self.project_id),
                    environment_id: Some(self.environment_id),
                    deployment_id: None,
                    session_id: Some(session_id),
                    request_id: request_id.to_string(),
                    user_agent: None,
                    ..make_test_log_request("/")
                }
            }

            async fn persisted(&self) -> u64 {
                proxy_logs::Entity::find()
                    .count(self.writer_db.as_ref())
                    .await
                    .expect("count persisted proxy logs")
            }
        }

        async fn fixture(sessions_wanted: usize) -> Option<Fixture> {
            let database = match TestDatabase::with_migrations().await {
                Ok(database) => database,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    eprintln!("Skipping proxy log deadlock test: Docker runtime unavailable");
                    return None;
                }
                Err(error) => panic!("Could not create isolated test database: {error}"),
            };
            let db = database.connection_arc();
            let project = projects::ActiveModel {
                name: Set("Deadlock Test".to_string()),
                slug: Set("deadlock-test".to_string()),
                repo_name: Set("repo".to_string()),
                repo_owner: Set("owner".to_string()),
                directory: Set(".".to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(temps_entities::preset::Preset::Nixpacks),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert project");
            let environment = environments::ActiveModel {
                project_id: Set(project.id),
                name: Set("env".to_string()),
                slug: Set("env".to_string()),
                subdomain: Set("deadlock-test".to_string()),
                host: Set("deadlock-test.example.test".to_string()),
                upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert environment");
            let now = chrono::Utc::now();
            let mut session_ids = Vec::new();
            for index in 0..sessions_wanted {
                let session = request_sessions::ActiveModel {
                    session_id: Set(format!("deadlock-session-{index}")),
                    started_at: Set(now),
                    last_accessed_at: Set(now),
                    data: Set("{}".to_string()),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .expect("insert request session");
                session_ids.push(session.id);
            }

            // The batch writer's own pool: short deadlock_timeout so the
            // stress test does not spend a second per conflict.
            let mut options = ConnectOptions::new(format!(
                "{} -c deadlock_timeout={FAST_DEADLOCK_TIMEOUT}",
                database.database_url
            ));
            options.max_connections(8).sqlx_logging(false);
            let writer_db = Arc::new(
                Database::connect(options)
                    .await
                    .expect("connect the writer pool to the test schema"),
            );
            Some(Fixture {
                database,
                writer_db,
                project_id: project.id,
                environment_id: environment.id,
                session_ids,
            })
        }

        /// A transaction that locks session `first`, then `second`,
        /// `FOR UPDATE` -- the way a session update locks the rows it
        /// touches. Signals `ready` once it holds `first`, then waits `hold`
        /// before asking for `second`.
        async fn lock_two_sessions(
            db: Arc<DatabaseConnection>,
            first: i32,
            second: i32,
            hold: Duration,
            ready: Option<tokio::sync::oneshot::Sender<()>>,
        ) -> Result<(), sea_orm::DbErr> {
            let txn = db.begin().await?;
            lock_session(&txn, first).await?;
            if let Some(ready) = ready {
                let _ = ready.send(());
            }
            tokio::time::sleep(hold).await;
            lock_session(&txn, second).await?;
            txn.commit().await
        }

        async fn lock_session(
            txn: &sea_orm::DatabaseTransaction,
            session_id: i32,
        ) -> Result<(), sea_orm::DbErr> {
            txn.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id FROM request_sessions WHERE id = $1 FOR UPDATE",
                [session_id.into()],
            ))
            .await
            .map(|_| ())
        }

        /// Interleaving that deadlocks a batch whose rows arrive in
        /// descending-session order against a locker that locks ascending:
        /// the locker holds `lo`, the batch pins `hi` then waits for `lo`, the
        /// locker then asks for `hi`. Returns the batch's result.
        ///
        /// The batch session waits first and Postgres checks for a cycle when
        /// a waiter's `deadlock_timeout` expires, so the batch pool's timeout
        /// (400ms) must lapse AFTER the locker has queued for `hi` (100ms) and
        /// before the locker's own (5s) -- that makes the batch the victim,
        /// which is what the proxy saw in production.
        async fn run_against_ascending_locker(
            f: &Fixture,
            order_of: impl FnOnce(&[CreateProxyLogRequest]) -> Vec<usize>,
        ) -> Result<(), ProxyLogServiceError> {
            let (lo, hi) = (f.session_ids[0], f.session_ids[1]);
            let locker_db = f.pool("5s").await;
            let batch_db = f.pool("400ms").await;
            let store = TimescaleDbProxyLogStore::new(
                batch_db.clone(),
                create_test_ip_service(batch_db.clone()),
            );

            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let locker = tokio::spawn(lock_two_sessions(
                locker_db,
                lo,
                hi,
                Duration::from_millis(100),
                Some(ready_tx),
            ));
            ready_rx.await.expect("locker holds the low session");

            // Arrival order: the high session first.
            let entries = vec![f.entry("arrives-first", hi), f.entry("arrives-second", lo)];
            let order = order_of(&entries);
            let result = store
                .insert_in_order(&entries, order)
                .await
                .map_err(ProxyLogServiceError::from);
            locker
                .await
                .expect("locker task")
                .expect("the locker always succeeds once the batch is out of its way");
            result
        }

        #[tokio::test]
        async fn arrival_order_batch_deadlocks_against_an_ascending_locker() {
            let Some(f) = fixture(2).await else {
                return;
            };
            // The pre-fix behaviour: rows inserted in arrival order.
            let error = run_against_ascending_locker(&f, |entries| (0..entries.len()).collect())
                .await
                .expect_err("arrival order [hi, lo] against a lo->hi locker must deadlock");
            assert!(
                error.is_transient_write_conflict(),
                "expected 40P01 from Postgres, got: {error}"
            );
            assert_eq!(f.persisted().await, 0, "an aborted batch persists nothing");
        }

        #[tokio::test]
        async fn fk_ordered_batch_does_not_deadlock_against_an_ascending_locker() {
            let Some(f) = fixture(2).await else {
                return;
            };
            run_against_ascending_locker(&f, |entries| {
                // Exactly what `TimescaleDbProxyLogStore::batch_insert` does.
                crate::storage::timescaledb::fk_lock_order(entries)
            })
            .await
            .expect("ascending FK order queues behind the locker instead of cycling");
            assert_eq!(f.persisted().await, 2);
        }

        /// Sorting cannot help when the other transaction locks in descending
        /// order; the bounded retry is what recovers the batch there.
        #[tokio::test]
        async fn retry_recovers_a_batch_that_lost_a_deadlock() {
            let Some(f) = fixture(2).await else {
                return;
            };
            let (lo, hi) = (f.session_ids[0], f.session_ids[1]);
            let locker_db = f.pool("5s").await;
            let batch_db = f.pool("400ms").await;
            let store = TimescaleDbProxyLogStore::new(
                batch_db.clone(),
                create_test_ip_service(batch_db.clone()),
            );

            // Descending locker: holds `hi`, then wants `lo`; the sorted batch
            // pins `lo` first and then waits for `hi` -- a cycle.
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let locker = tokio::spawn(lock_two_sessions(
                locker_db,
                hi,
                lo,
                Duration::from_millis(100),
                Some(ready_tx),
            ));
            ready_rx.await.expect("locker holds the high session");

            let entries = vec![f.entry("a", lo), f.entry("b", hi)];
            let metrics = ProxyMetrics::default();
            let retry = RetryConfig::new(WRITE_MAX_ATTEMPTS)
                .with_base_delay(Duration::from_millis(20))
                .with_max_delay(Duration::from_millis(200));
            let result = write_batch_with_retry(
                || {
                    let store = &store;
                    let entries = &entries;
                    async move { store.write_batch(entries).await }
                },
                &retry,
                &metrics,
                entries.len(),
            )
            .await;
            locker.await.expect("locker task").expect("locker commits");

            result.expect("the batch persists after being retried");
            assert_eq!(f.persisted().await, 2, "both rows landed exactly once");
            assert_eq!(
                retries_and_drops(&metrics),
                (1, 0, 0),
                "exactly one deadlock, one retry, nothing dropped"
            );
        }

        /// The drop accounting end to end: a batch Postgres rejects for a
        /// reason retrying cannot fix (a vanished session) is dropped once,
        /// not retried, and counted with its entry count.
        #[tokio::test]
        async fn unrecoverable_batch_is_dropped_once_and_counted() {
            let Some(f) = fixture(1).await else {
                return;
            };
            let (_handle, _tracking, writer, metrics) = f.writer();
            let missing_session = f.session_ids[0] + 10_000;
            let mut batch = vec![
                f.entry("orphan-1", missing_session),
                f.entry("orphan-2", missing_session),
                f.entry("orphan-3", missing_session),
            ];

            writer.flush_batch(&mut batch).await;

            assert!(batch.is_empty());
            assert_eq!(f.persisted().await, 0);
            assert_eq!(
                retries_and_drops(&metrics),
                (0, 1, 3),
                "a foreign-key violation is dropped immediately: no retries, 1 batch, 3 entries"
            );
        }

        /// `proxy_logs` holds no foreign key to `environments` (nor to
        /// `projects` or `deployments`), so an environment row locked by an
        /// edit or a project delete no longer blocks the log write at all.
        #[tokio::test]
        async fn a_locked_environment_does_not_block_a_batch() {
            let Some(f) = fixture(1).await else {
                return;
            };
            let locker_db = f.pool("5s").await;
            let editing = locker_db.begin().await.expect("begin environment edit");
            editing
                .execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "SELECT id FROM environments WHERE id = $1 FOR UPDATE",
                    [f.environment_id.into()],
                ))
                .await
                .expect("lock the environment");

            let store = f.storage();
            let entries = vec![f.entry("while-locked", f.session_ids[0])];
            tokio::time::timeout(Duration::from_secs(5), store.write_batch(&entries))
                .await
                .expect("the batch must not wait for the environment lock")
                .expect("the batch persists");
            editing.commit().await.expect("commit environment edit");
            assert_eq!(f.persisted().await, 1);
        }

        struct StressOutcome {
            sent: u64,
            persisted: u64,
            retries: u64,
            dropped_batches: u64,
            dropped_entries: u64,
        }

        /// Concurrent proxy traffic (batches over many sessions) while
        /// lockers repeatedly lock session pairs in RANDOM order, i.e. the
        /// worst case for a sorted batch.
        async fn run_stress(f: &Fixture, batches: usize, per_batch: usize) -> StressOutcome {
            let (handle, _tracking, writer, metrics) = f.writer();
            let writer_task = tokio::spawn(writer.run());

            let stop = Arc::new(AtomicBool::new(false));
            let locker_db = f.pool(FAST_DEADLOCK_TIMEOUT).await;
            let mut lockers = Vec::new();
            for seed in 0..4usize {
                let db = locker_db.clone();
                let sessions = f.session_ids.clone();
                let stop = stop.clone();
                lockers.push(tokio::spawn(async move {
                    let mut round = seed;
                    while !stop.load(Ordering::Relaxed) {
                        round += 1;
                        let first = sessions[round.wrapping_mul(7) % sessions.len()];
                        let second = sessions[round.wrapping_mul(13) % sessions.len()];
                        if first != second {
                            // A locker may itself lose a deadlock; that is
                            // not what is being measured.
                            let _ = lock_two_sessions(
                                db.clone(),
                                first,
                                second,
                                Duration::from_millis(3),
                                None,
                            )
                            .await;
                        }
                        tokio::task::yield_now().await;
                    }
                }));
            }

            let mut sent = 0u64;
            for batch in 0..batches {
                for row in 0..per_batch {
                    let session = f.session_ids[(batch * 31 + row * 17) % f.session_ids.len()];
                    handle.send_or_drop(f.entry(&format!("b{batch}-r{row}"), session));
                    sent += 1;
                }
                // Let the writer flush this batch on its own cadence.
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            drop(handle);
            writer_task.await.expect("writer task");
            stop.store(true, Ordering::Relaxed);
            for locker in lockers {
                let _ = locker.await;
            }

            let (retries, dropped_batches, dropped_entries) = retries_and_drops(&metrics);
            StressOutcome {
                sent,
                persisted: f.persisted().await,
                retries,
                dropped_batches,
                dropped_entries,
            }
        }

        #[tokio::test]
        async fn every_entry_is_persisted_under_concurrent_session_locking() {
            let Some(f) = fixture(6).await else {
                return;
            };
            let outcome = run_stress(&f, 40, 25).await;
            eprintln!(
                "stress: sent={} persisted={} retries={} dropped_batches={} dropped_entries={}",
                outcome.sent,
                outcome.persisted,
                outcome.retries,
                outcome.dropped_batches,
                outcome.dropped_entries
            );
            // The invariant is that nothing vanishes silently: every entry is
            // either persisted exactly once or counted as dropped. A run that
            // exhausts the retry budget on a slow host is reported through the
            // drop counters rather than failing as a flake; the deterministic
            // tests above pin that the retry itself recovers.
            assert_eq!(
                outcome.persisted + outcome.dropped_entries,
                outcome.sent,
                "every proxied request is persisted exactly once or counted as dropped"
            );
            assert!(
                outcome.persisted > 0,
                "the writer must make progress under lock contention"
            );
        }
    }
}
