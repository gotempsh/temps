// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Forward a DSN's envelopes to another Sentry-compatible DSN, so a team can
//! keep its current error tracker running while it tries Temps.
//!
//! The target is a column on the Temps DSN, encrypted at rest, and never
//! returned in full: responses show it with its key masked.
//!
//! **Off the request path.** The envelope is handed over only after ingest
//! has acknowledged it (error events are durable in the spool), and the
//! handover is a `try_send` into a bounded queue: the SDK never waits for
//! the other tracker.
//!
//! **Expected load.** Every envelope of every DSN that forwards; the same
//! rate as ingest for those DSNs.
//!
//! **Memory bound.** Envelopes waiting to be forwarded or being sent hold at
//! most [`FORWARD_INFLIGHT_BUDGET_BYTES`] across the process, in at most
//! [`FORWARD_QUEUE`] queued envelopes.
//!
//! **At saturation.** An envelope that does not fit the byte budget or the
//! queue is not forwarded, and is counted as dropped on its DSN. Ingest into
//! Temps is unaffected. A failed send is not retried: forwarding is best
//! effort, and the last error is shown on the DSN.
//!
//! **Loops.** Forwarded requests carry [`FORWARDED_HEADER`]; an envelope
//! that arrives with it is ingested but never forwarded again, so two
//! instances pointed at each other do not bounce envelopes forever.

mod settings;
mod worker;

pub use settings::{
    DsnForwardingError, DsnForwardingService, ForwardingDsn, ForwardingDsnPage, ForwardingSetting,
};
pub use worker::{ForwardTransport, ForwardWorker, ReqwestForwardTransport};

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use axum::body::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use http::HeaderMap;
use thiserror::Error;
use tokio::sync::mpsc;
use url::Url;

/// Set on every forwarded request; an envelope that arrives with it is never
/// forwarded again.
pub const FORWARDED_HEADER: &str = "x-temps-forwarded";
/// Bytes of envelopes queued or being sent, across the process.
pub const FORWARD_INFLIGHT_BUDGET_BYTES: usize = 8 * 1024 * 1024;
/// Envelopes queued for the forwarding worker.
pub const FORWARD_QUEUE: usize = 1024;
/// Longest forward DSN accepted.
pub const MAX_FORWARD_DSN_CHARS: usize = 500;

/// Where a DSN's envelopes are forwarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardTarget {
    /// The DSN written into each forwarded envelope's header, without a
    /// legacy secret key.
    pub dsn: String,
    /// The target's envelope endpoint.
    pub envelope_url: Url,
    pub public_key: String,
    pub host: String,
}

impl ForwardTarget {
    /// The DSN with its key hidden, for responses and logs.
    pub fn masked(&self) -> String {
        self.dsn
            .replacen(&format!("://{}@", self.public_key), "://***@", 1)
    }

    /// The `X-Sentry-Auth` header the target authenticates with.
    pub fn auth_header(&self) -> String {
        format!(
            "Sentry sentry_version=7, sentry_client=temps-forwarder/1.0, sentry_key={}",
            self.public_key
        )
    }
}

/// Why a forward DSN cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ForwardDsnError {
    #[error("the forward DSN is longer than {max} characters")]
    TooLong { max: usize },
    #[error("the forward DSN is not a URL: {detail}")]
    NotAUrl { detail: String },
    #[error("the forward DSN must use https or http, not '{scheme}'")]
    Scheme { scheme: String },
    #[error("the forward DSN has no public key; it reads https://<key>@<host>/<project id>")]
    MissingKey,
    #[error("the forward DSN must end with a numeric project id, not '{path}'")]
    MissingProject { path: String },
    #[error("the forward DSN's host {host} is not allowed: {reason}")]
    BlockedHost { host: String, reason: String },
}

/// Parse a Sentry DSN (`https://<key>@<host>[:port][/<path>]/<project id>`)
/// into the target it forwards to. The host must be a public address: a
/// loopback, private, link-local or metadata address is refused. A domain is
/// resolved and checked again before every send.
pub fn parse_forward_dsn(dsn: &str) -> Result<ForwardTarget, ForwardDsnError> {
    let dsn = dsn.trim();
    if dsn.chars().count() > MAX_FORWARD_DSN_CHARS {
        return Err(ForwardDsnError::TooLong {
            max: MAX_FORWARD_DSN_CHARS,
        });
    }
    let parsed = Url::parse(dsn).map_err(|error| ForwardDsnError::NotAUrl {
        detail: error.to_string(),
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ForwardDsnError::Scheme {
            scheme: parsed.scheme().to_string(),
        });
    }
    let public_key = parsed.username().to_string();
    if public_key.is_empty() || !public_key.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(ForwardDsnError::MissingKey);
    }
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| ForwardDsnError::NotAUrl {
            detail: "no host".to_string(),
        })?
        .to_string();
    let path = parsed.path().trim_matches('/');
    let (prefix, project) = match path.rsplit_once('/') {
        Some((prefix, project)) => (prefix, project),
        None => ("", path),
    };
    if project.is_empty() || !project.chars().all(|c| c.is_ascii_digit()) {
        return Err(ForwardDsnError::MissingProject {
            path: parsed.path().to_string(),
        });
    }
    let authority = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.clone(),
    };
    let prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };
    let scheme = parsed.scheme();
    let envelope = format!("{scheme}://{authority}/{prefix}api/{project}/envelope/");
    let envelope_url =
        temps_core::url_validation::validate_external_url(&envelope).map_err(|error| {
            ForwardDsnError::BlockedHost {
                host: host.clone(),
                reason: error.to_string(),
            }
        })?;
    Ok(ForwardTarget {
        dsn: format!("{scheme}://{public_key}@{authority}/{prefix}{project}"),
        envelope_url,
        public_key,
        host,
    })
}

/// Why an envelope could not be rewritten for the target.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EnvelopeRewriteError {
    #[error("the envelope header is not a JSON object: {detail}")]
    Header { detail: String },
}

/// The envelope with its header's `dsn` set to `dsn`; the items are kept
/// byte for byte.
pub fn rewrite_envelope_dsn(body: &[u8], dsn: &str) -> Result<Bytes, EnvelopeRewriteError> {
    let (header, rest) = match body.iter().position(|b| *b == b'\n') {
        Some(newline) => (&body[..newline], &body[newline..]),
        None => (body, &[][..]),
    };
    let mut header: serde_json::Map<String, serde_json::Value> = if header.is_empty() {
        serde_json::Map::new()
    } else {
        serde_json::from_slice(header).map_err(|error| EnvelopeRewriteError::Header {
            detail: error.to_string(),
        })?
    };
    header.insert(
        "dsn".to_string(),
        serde_json::Value::String(dsn.to_string()),
    );
    let mut out = serde_json::to_vec(&header).map_err(|error| EnvelopeRewriteError::Header {
        detail: error.to_string(),
    })?;
    out.extend_from_slice(rest);
    Ok(Bytes::from(out))
}

/// Envelope item types that carry a session replay.
pub const REPLAY_ITEM_TYPES: &[&str] = &["replay_event", "replay_recording", "replay_video"];

/// The envelope without its items of the given `types`, byte for byte
/// otherwise; `None` when it has none of them. An item header that does not
/// parse fails the whole envelope rather than risk sending what it hides.
pub fn without_item_types(
    body: &[u8],
    types: &[&str],
) -> Result<Option<Bytes>, EnvelopeRewriteError> {
    let line_end = |from: usize| {
        body[from..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(body.len(), |at| from + at)
    };
    let header_end = line_end(0);
    let mut out = body[..header_end.min(body.len())].to_vec();
    let mut removed = false;
    let mut at = (header_end + 1).min(body.len());
    while at < body.len() {
        let item_header_end = line_end(at);
        let item_header = &body[at..item_header_end];
        if item_header.iter().all(u8::is_ascii_whitespace) {
            at = item_header_end + 1;
            continue;
        }
        let parsed: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(item_header).map_err(|error| EnvelopeRewriteError::Header {
                detail: format!("item header at byte {at}: {error}"),
            })?;
        let payload_start = (item_header_end + 1).min(body.len());
        let payload_end = match parsed.get("length").and_then(serde_json::Value::as_u64) {
            Some(length) => {
                let end = payload_start.saturating_add(length as usize);
                if end > body.len() {
                    return Err(EnvelopeRewriteError::Header {
                        detail: format!("item at byte {at} is longer than the envelope"),
                    });
                }
                end
            }
            None => line_end(payload_start),
        };
        // A length-delimited payload may be followed by its own newline.
        let next = if body.get(payload_end) == Some(&b'\n') {
            payload_end + 1
        } else {
            payload_end
        };
        let item_type = parsed.get("type").and_then(serde_json::Value::as_str);
        if item_type.is_some_and(|kind| types.contains(&kind)) {
            removed = true;
        } else {
            out.push(b'\n');
            out.extend_from_slice(&body[at..payload_end]);
        }
        at = next;
    }
    if !removed {
        return Ok(None);
    }
    out.push(b'\n');
    Ok(Some(Bytes::from(out)))
}

/// Whether an incoming envelope was itself forwarded by an instance.
pub fn was_forwarded(headers: &HeaderMap) -> bool {
    headers.contains_key(FORWARDED_HEADER)
}

/// What forwarding did for one DSN since the server started or its target
/// last changed.
#[derive(Debug)]
pub struct DsnForwardStats {
    /// When these counters began.
    since: DateTime<Utc>,
    forwarded: AtomicU64,
    dropped: AtomicU64,
    failed: AtomicU64,
    /// Unix milliseconds of the last accepted send; 0 before the first.
    last_success_ms: AtomicI64,
    /// Written only by the forwarding worker.
    last_error: Mutex<Option<(DateTime<Utc>, String)>>,
}

impl Default for DsnForwardStats {
    fn default() -> Self {
        Self::starting(Utc::now())
    }
}

impl DsnForwardStats {
    fn starting(since: DateTime<Utc>) -> Self {
        Self {
            since,
            forwarded: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            last_success_ms: AtomicI64::new(0),
            last_error: Mutex::new(None),
        }
    }

    pub(crate) fn record_success(&self, at: DateTime<Utc>) {
        self.forwarded.fetch_add(1, Ordering::Relaxed);
        self.last_success_ms
            .store(at.timestamp_millis(), Ordering::Relaxed);
    }

    pub(crate) fn record_failure(&self, at: DateTime<Utc>, error: String) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut last) = self.last_error.lock() {
            *last = Some((at, error));
        }
    }

    fn snapshot(&self) -> ForwardStatus {
        let last_success_ms = self.last_success_ms.load(Ordering::Relaxed);
        let last_error = self.last_error.lock().ok().and_then(|last| last.clone());
        ForwardStatus {
            since: self.since,
            forwarded: self.forwarded.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            last_success_at: (last_success_ms > 0)
                .then(|| Utc.timestamp_millis_opt(last_success_ms).single())
                .flatten(),
            last_error_at: last_error.as_ref().map(|(at, _)| *at),
            last_error: last_error.map(|(_, error)| error),
        }
    }
}

/// A DSN's forwarding counters, since the server started or its target last
/// changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardStatus {
    /// When the counters began: the server's start, or the last time the
    /// DSN's target was set or changed.
    pub since: DateTime<Utc>,
    /// Envelopes the target accepted.
    pub forwarded: u64,
    /// Envelopes not forwarded because the queue or byte budget was full.
    pub dropped: u64,
    /// Sends that failed or that the target refused.
    pub failed: u64,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_error_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

impl ForwardStatus {
    /// Counters that have seen nothing since `since`.
    pub fn empty(since: DateTime<Utc>) -> Self {
        Self {
            since,
            forwarded: 0,
            dropped: 0,
            failed: 0,
            last_success_at: None,
            last_error_at: None,
            last_error: None,
        }
    }
}

/// One envelope waiting to be forwarded.
pub struct ForwardJob {
    pub dsn_id: i32,
    /// The target as stored: encrypted. The worker decrypts it.
    pub encrypted_target: Arc<str>,
    pub body: Bytes,
    pub(crate) stats: Arc<DsnForwardStats>,
}

/// What happened to an envelope offered for forwarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardOffer {
    Queued,
    /// Over the byte budget or the queue was full; counted on the DSN.
    Dropped,
}

/// The ingest side of forwarding: hands envelopes to the worker without
/// waiting. Cheap to share.
pub struct EnvelopeForwarder {
    tx: mpsc::Sender<ForwardJob>,
    inflight: Arc<AtomicUsize>,
    budget: usize,
    stats: ArcSwap<HashMap<i32, Arc<DsnForwardStats>>>,
    /// When this forwarder, and so every DSN's counters, began.
    started_at: DateTime<Utc>,
}

impl EnvelopeForwarder {
    /// A forwarder with the default budget and queue, and the receiving end
    /// for [`ForwardWorker`].
    pub fn new() -> (Self, mpsc::Receiver<ForwardJob>, Arc<AtomicUsize>) {
        Self::with_limits(FORWARD_INFLIGHT_BUDGET_BYTES, FORWARD_QUEUE)
    }

    pub fn with_limits(
        budget: usize,
        queue: usize,
    ) -> (Self, mpsc::Receiver<ForwardJob>, Arc<AtomicUsize>) {
        let (tx, rx) = mpsc::channel(queue.max(1));
        let inflight = Arc::new(AtomicUsize::new(0));
        (
            Self {
                tx,
                inflight: inflight.clone(),
                budget,
                stats: ArcSwap::from_pointee(HashMap::new()),
                started_at: Utc::now(),
            },
            rx,
            inflight,
        )
    }

    fn stats_for(&self, dsn_id: i32) -> Arc<DsnForwardStats> {
        if let Some(stats) = self.stats.load().get(&dsn_id) {
            return stats.clone();
        }
        // Once per forwarding DSN per process: copy the small map.
        let mut created = None;
        self.stats.rcu(|current| {
            let mut next = HashMap::clone(current);
            let stats = next
                .entry(dsn_id)
                .or_insert_with(|| Arc::new(DsnForwardStats::starting(self.started_at)))
                .clone();
            created = Some(stats);
            next
        });
        created.unwrap_or_else(|| Arc::new(DsnForwardStats::starting(self.started_at)))
    }

    /// Queue `body` for the DSN's target without waiting. Never fails the
    /// caller: what does not fit is counted and dropped.
    pub fn offer(&self, dsn_id: i32, encrypted_target: Arc<str>, body: Bytes) -> ForwardOffer {
        let stats = self.stats_for(dsn_id);
        let size = body.len();
        let reserved = self
            .inflight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current.saturating_add(size) <= self.budget).then_some(current + size)
            })
            .is_ok();
        if !reserved {
            stats.dropped.fetch_add(1, Ordering::Relaxed);
            return ForwardOffer::Dropped;
        }
        let job = ForwardJob {
            dsn_id,
            encrypted_target,
            body,
            stats: stats.clone(),
        };
        match self.tx.try_send(job) {
            Ok(()) => ForwardOffer::Queued,
            Err(_) => {
                self.inflight.fetch_sub(size, Ordering::AcqRel);
                stats.dropped.fetch_add(1, Ordering::Relaxed);
                ForwardOffer::Dropped
            }
        }
    }

    /// The DSN's counters since the server started or its target last
    /// changed.
    pub fn status(&self, dsn_id: i32) -> ForwardStatus {
        self.stats
            .load()
            .get(&dsn_id)
            .map(|stats| stats.snapshot())
            .unwrap_or_else(|| ForwardStatus::empty(self.started_at))
    }

    /// When this forwarder began counting: the server's start.
    pub fn started_at(&self) -> DateTime<Utc> {
        self.started_at
    }

    /// Bytes queued or being sent.
    pub fn inflight_bytes(&self) -> usize {
        self.inflight.load(Ordering::Acquire)
    }

    /// Start the DSN's counters over, for a new target (`forwarding`) or
    /// none: what was forwarded to, dropped for or failed against the
    /// previous target is not the new target's. A new target's counters
    /// begin now; a DSN that stopped forwarding has none. Sends still in
    /// flight to the previous target count against the counters they
    /// started with, which are no longer shown.
    pub fn reset(&self, dsn_id: i32, forwarding: bool) {
        if !forwarding && !self.stats.load().contains_key(&dsn_id) {
            return;
        }
        let fresh = Arc::new(DsnForwardStats::default());
        self.stats.rcu(|current| {
            let mut next = HashMap::clone(current);
            if forwarding {
                next.insert(dsn_id, fresh.clone());
            } else {
                next.remove(&dsn_id);
            }
            next
        });
    }

    /// Every forwarding DSN's counters added up, with the shared queue's
    /// bytes in flight and budget.
    pub fn totals(&self) -> ForwardTotals {
        let stats = self.stats.load();
        let mut totals = ForwardTotals {
            dsns: stats.len() as u64,
            inflight_bytes: self.inflight_bytes() as u64,
            budget_bytes: self.budget as u64,
            ..ForwardTotals::default()
        };
        for dsn in stats.values() {
            totals.forwarded += dsn.forwarded.load(Ordering::Relaxed);
            totals.dropped += dsn.dropped.load(Ordering::Relaxed);
            totals.failed += dsn.failed.load(Ordering::Relaxed);
        }
        totals
    }
}

/// Forwarding across every DSN of the instance, since the server started
/// (a DSN's counters start over when its target changes).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct ForwardTotals {
    /// DSNs whose target was set, or that forwarded or tried to, since the
    /// server started.
    pub dsns: u64,
    /// Envelopes the targets accepted.
    pub forwarded: u64,
    /// Envelopes not forwarded because the queue or byte budget was full.
    pub dropped: u64,
    /// Sends that failed or that the target refused.
    pub failed: u64,
    /// Bytes queued or being sent now.
    pub inflight_bytes: u64,
    /// Bytes the queue may hold before envelopes are dropped.
    pub budget_bytes: u64,
}

/// A transport that accepts every target and every envelope; for tests.
#[cfg(test)]
pub(crate) struct AcceptingTransport;

#[cfg(test)]
#[async_trait::async_trait]
impl ForwardTransport for AcceptingTransport {
    async fn check_target(&self, _target: &ForwardTarget) -> Result<(), String> {
        Ok(())
    }

    async fn send(&self, _url: &Url, _auth: &str, _body: Bytes) -> Result<u16, String> {
        Ok(200)
    }
}

#[cfg(test)]
mod tests;
