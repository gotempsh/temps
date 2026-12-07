// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! On-demand HTTP-01 TLS certificate manager (ADR-018).
//!
//! When on-demand TLS is enabled, the proxy's `certificate_callback` finds no
//! cert for an SNI and — instead of silently failing the handshake — asks this
//! manager to provision one in the background. The first request to a brand-new
//! hostname still fails the TLS handshake (Option B, ADR §1: fail-fast, issue in
//! background); within a few seconds the cert is issued and the client's retry
//! succeeds.
//!
//! Structurally this mirrors [`crate::on_demand::OnDemandManager`] (scale-to-
//! zero): a hot-path trigger publishes a job onto a bounded in-process channel, a
//! background task consumes it, and an in-process [`DashMap`] caches per-host
//! state so the hot path never touches the DB.
//!
//! ## The gate (`try_enqueue`)
//!
//! Every enqueue decision is made by a sequence of O(1), I/O-free checks
//! (ADR §2). A hostname is enqueued for issuance only if ALL hold:
//!   1. it is a **direct** subdomain of the configured on-demand zone;
//!   2. it has a route in the proxy's in-memory route table AND that route is
//!      **cert-eligible** (stable env/console host, NOT an ephemeral
//!      per-deployment hostname — see [`temps_routes::RouteInfo::cert_eligible`]);
//!   3. it is not already `pending`/`issuing`, nor just issued and waiting for
//!      the certificate loader to serve it (`issued`): one job per host;
//!   4. it is not inside an active failure backoff window, nor deferred until
//!      the hourly order cap's window rolls over;
//!   5. WHEN a peer IP is supplied, it is under the per-IP novelty cap.
//!
//! The global hourly cap is not a gate check: it limits certificate ORDERS,
//! and only the ACME flow knows whether an attempt sends one (a host whose
//! certificate already exists needs none). The job hands the flow an
//! [`AcmeOrderBudget`] over the cap, which takes a slot right before an order
//! is sent and gives back the ones an attempt ends up not using. (F-tls-1:
//! charging the cap per enqueued job let duplicate jobs for already-issued
//! hosts use it up, and new hosts then got no HTTPS for up to an hour.)
//!
//! NOTE on the per-IP cap: the sole production trigger is the TLS SNI callback,
//! which cannot observe the client IP (OpenSSL does not expose it there), so
//! `try_enqueue` is currently called with `peer_ip = None` and the per-IP check
//! does not engage. The real random-SNI flood defenses are therefore checks 1-2
//! (zone + cert-eligible route), which reject before ANY state mutation, plus
//! the one-job-per-host dedup and the global hourly cap on orders. The per-IP
//! limiter remains implemented and
//! tested so an HTTP-path trigger (where `session.client_addr()` IS available)
//! can activate it without re-adding the logic; it is defense-in-depth, not the
//! primary control. (ADR-018 security review, MEDIUM/LOW.)
//!
//! The actual ACME flow lives in `temps-domains`
//! (`DomainService::provision_on_demand`); this module only triggers it via the
//! injected [`OnDemandCertProvisioner`] trait, so the proxy crate stays
//! decoupled from the ACME client (same anti-coupling pattern as
//! [`crate::on_demand::ContainerLifecycle`]).

use async_trait::async_trait;
use dashmap::DashMap;
use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
pub use temps_core::acme_order_budget::AcmeOrderBudget;
use temps_routes::CachedPeerTable;
use thiserror::Error;
use tokio::sync::{mpsc, Semaphore};
use tracing::{debug, error, info, warn};

/// Provisions a certificate for a single hostname via the full ACME HTTP-01
/// flow. Implemented in the binary by adapting `temps-domains::DomainService`
/// (`provision_on_demand`), so this crate does not depend on the ACME client.
///
/// Mirrors [`crate::on_demand::ContainerLifecycle`]: a narrow trait injected by
/// the wiring layer, keeping the manager unit-testable with a fake.
#[async_trait]
pub trait OnDemandCertProvisioner: Send + Sync {
    /// Run the ACME HTTP-01 flow for `hostname` using `email` as the ACME
    /// account contact. Returns the full error chain (already flattened across
    /// `source()` levels by the implementation) on failure, plus whether the
    /// failure was a Let's Encrypt rate limit and the resulting backoff deadline
    /// (epoch seconds) the implementation persisted, so the in-process negative
    /// cache can mirror the DB without a round-trip.
    ///
    /// `budget` is the hourly cap on certificate orders: the implementation
    /// takes a slot right before it sends an order, gives back one it took
    /// for an attempt that sent none, and attempts nothing when no slot is
    /// left. `Ok` means the host has a certificate, issued now or already in
    /// the store.
    async fn provision(
        &self,
        hostname: &str,
        email: &str,
        budget: &dyn AcmeOrderBudget,
    ) -> Result<(), CertProvisionFailure>;

    /// Of `hostnames`, the ones a serving certificate already covers (an exact
    /// row or a one-level wildcard such as `*.apps.example.com`). Used by
    /// [`OnDemandCertManager::pre_provision`] so a wildcard-covered
    /// environment URL never reaches the gate, where it would spend a
    /// concurrency slot and an hourly-cap token on an order that is not needed.
    ///
    /// The default reports nothing as covered, which keeps implementations
    /// without a certificate store (and test fakes) on the plain gate path.
    /// Implementations must fail open: on a lookup error return an empty set so
    /// the provisioner's own guard decides.
    async fn covered_hostnames(&self, _hostnames: &[String]) -> HashSet<String> {
        HashSet::new()
    }
}

/// Failure detail returned by [`OnDemandCertProvisioner::provision`]. Carries
/// enough for the manager to update its in-process negative cache to match the
/// backoff the orchestration layer already persisted on the `domains` row.
#[derive(Debug, Clone)]
pub struct CertProvisionFailure {
    /// Full `Display` chain of the underlying error (all `source()` levels).
    pub error_chain: String,
    /// Coarse category mirrored from the audit row (`rate_limited`, `timeout`, …).
    pub category: String,
    /// Backoff deadline (epoch seconds) the orchestration layer computed and
    /// persisted, used to seed the in-process negative cache. `None` falls back
    /// to the manager's own exponential ladder.
    pub backoff_until_epoch: Option<u64>,
}

#[derive(Error, Debug)]
pub enum OnDemandCertError {
    #[error("on-demand cert job channel is closed")]
    ChannelClosed,
}

/// In-process per-host state cache (ADR §3). The authoritative state is the
/// `domains` row; this is the hot-path cache the gate reads to dedup in-flight
/// issuance and enforce the negative-cache backoff without a DB lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OnDemandCertState {
    /// Job enqueued, not yet picked up by the consumer.
    Pending,
    /// Consumer is actively running the ACME flow.
    Issuing,
    /// Last attempt failed; do not retry until `backoff_until_epoch` (epoch secs).
    Failed { backoff_until_epoch: u64 },
    /// The last attempt ended with a certificate, issued now or already in
    /// the store. The certificate loader serves it once its negative cache
    /// for the host expires; until `until_epoch` no handshake enqueues another
    /// job for the host (F-tls-1).
    Issued { until_epoch: u64 },
    /// The host needed an order while the hourly cap on orders was reached:
    /// it is tried again once the cap's window rolls over (`until_epoch`).
    Deferred { until_epoch: u64 },
}

/// Why an enqueue attempt did or did not result in a queued issuance job. Maps
/// 1:1 onto the `on_demand_cert_attempts.outcome` "skipped_*" values for the
/// rejection cases, so the caller (Layer 4) can record an audit row for skips.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnqueueOutcome {
    /// Job was published onto the issuance channel.
    Enqueued,
    /// Hostname is not a direct subdomain of the on-demand zone (or no zone).
    SkippedGate,
    /// No cert-eligible route exists for this hostname (ephemeral or unknown).
    SkippedNoRoute,
    /// Already pending or issuing, or just issued and waiting for the
    /// certificate loader — deduplicated.
    SkippedDuplicate,
    /// Inside an active failure backoff window.
    SkippedBackoff,
    /// Per-IP novelty cap exhausted, or deferred until the hourly order cap's
    /// window rolls over.
    SkippedRateLimit,
    /// On-demand TLS is disabled, or the issuance channel is full/closed.
    SkippedDisabled,
}

/// A unit of work for the background issuance consumer.
#[derive(Clone, Debug)]
struct OnDemandCertJob {
    hostname: String,
}

/// Tunables for the manager, sourced from `OnDemandTlsSettings` at startup.
#[derive(Clone, Debug)]
pub struct OnDemandCertConfig {
    /// On-demand zone suffix (e.g. `1.2.3.4.sslip.io`). A hostname passes the
    /// gate's first check iff it is a direct subdomain of this zone.
    pub zone: String,
    /// ACME account contact email passed through to the provisioner.
    pub email: String,
    /// Concurrent issuance semaphore size (ADR §4 Layer 1).
    pub max_concurrent: u32,
    /// Global per-hour cap on certificate orders sent to the CA (ADR §4
    /// Layer 3). An attempt that sends no order (the host already has a
    /// certificate) does not count.
    pub hourly_cap: u32,
    /// The instance's console host (`console.<zone>`), when on a sslip.io-style
    /// install. The console is served as a fall-through, not a `CachedPeerTable`
    /// route, so the gate's cert-eligible-route check (check 2) would otherwise
    /// reject it. It is nonetheless a stable, low-cardinality host that should
    /// get on-demand HTTPS — so the gate exempts exactly this one hostname from
    /// the route check. `None` (custom-domain installs, or no derivable console
    /// host) means no exemption: the console must get its cert another way.
    pub console_host: Option<String>,
}

/// Max novel hostnames a single source IP may trigger per minute (ADR §4
/// random-SNI flood mitigation, final layer).
const MAX_NOVEL_HOSTNAMES_PER_IP_PER_MINUTE: u32 = 5;

/// Per-IP novelty window length, in seconds.
const PER_IP_WINDOW_SECS: u64 = 60;

/// Global hourly-cap window length, in seconds.
const HOURLY_WINDOW_SECS: u64 = 3600;

/// Hard ceiling on a single issuance attempt. A hung Let's Encrypt endpoint (or
/// the network to it) must never permanently hold a concurrency permit: with
/// `max_concurrent` slots, that many hangs would wedge the feature until process
/// restart. On timeout we abort the task, record a `timeout` failure with
/// backoff, and free the permit. (ADR-018 security review, MEDIUM.)
const ISSUANCE_TIMEOUT_SECS: u64 = 120;

/// How long a host whose attempt ended with a certificate is not enqueued
/// again. It must outlast the certificate loader's negative cache, which keeps
/// answering "no certificate" for the host for up to
/// [`crate::tls_cert_loader::CERT_NEGATIVE_CACHE_TTL`] after the order: every
/// handshake in that gap used to queue another job (F-tls-1). Past it, a host
/// still served no certificate is tried again, and that attempt finds the
/// stored certificate without sending an order.
const ISSUED_MARKER_SECS: u64 = 120;

const _: () = assert!(
    ISSUED_MARKER_SECS > crate::tls_cert_loader::CERT_NEGATIVE_CACHE_TTL.as_secs(),
    "the issued marker must outlast the certificate loader's negative cache"
);

/// Bounded issuance job channel capacity. Generous enough to absorb a burst of
/// distinct stable hostnames after a cold start, small enough to bound memory;
/// when full, `try_enqueue` returns `SkippedDisabled` rather than blocking the
/// Pingora hot path.
const JOB_CHANNEL_CAPACITY: usize = 256;

/// The global hourly cap on certificate orders (ADR §4 Layer 3): a fixed
/// window and a count, both atomics. Spent only by an attempt about to send
/// an order, through [`JobBudget`].
struct HourlyOrderCap {
    cap: u32,
    /// Start of the current window (epoch seconds).
    window_start: AtomicU64,
    /// Orders counted in the current window.
    count: AtomicU32,
}

impl HourlyOrderCap {
    fn new(cap: u32, now: u64) -> Self {
        Self {
            cap,
            window_start: AtomicU64::new(now),
            count: AtomicU32::new(0),
        }
    }

    /// Take a slot at `now`, returning the window it was taken in, or `None`
    /// when the window's slots are spent.
    fn try_take(&self, now: u64) -> Option<u64> {
        let window_start = self.window_start.load(Ordering::Relaxed);
        if now.saturating_sub(window_start) >= HOURLY_WINDOW_SECS {
            self.window_start.store(now, Ordering::Relaxed);
            self.count.store(1, Ordering::Relaxed);
            return Some(now);
        }
        let prev = self.count.fetch_add(1, Ordering::Relaxed);
        if prev >= self.cap {
            // Over cap — back the counter out so it doesn't overflow forever.
            self.count.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        Some(window_start)
    }

    /// Return a slot taken in `window`. One taken in a window that has since
    /// rolled over is not returned: it would free a slot of the new window.
    fn give_back(&self, window: u64) {
        if self.window_start.load(Ordering::Relaxed) == window {
            let _ = self
                .count
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |c| c.checked_sub(1));
        }
    }

    /// When the current window ends (epoch seconds).
    fn window_end(&self) -> u64 {
        self.window_start
            .load(Ordering::Relaxed)
            .saturating_add(HOURLY_WINDOW_SECS)
    }
}

/// No slot held by a [`JobBudget`].
const NO_SLOT: u64 = u64::MAX;

/// One issuance job's access to the [`HourlyOrderCap`], handed to the
/// provisioner. Records whether the job sent an order (it took a slot and
/// kept it) or was refused one, so the manager can tell an issued certificate
/// from one that already existed, and a cap refusal from a failure.
struct JobBudget {
    cap: Arc<HourlyOrderCap>,
    /// Window of the slot this job holds, or [`NO_SLOT`].
    held_window: AtomicU64,
    refused: AtomicBool,
}

impl JobBudget {
    fn new(cap: Arc<HourlyOrderCap>) -> Self {
        Self {
            cap,
            held_window: AtomicU64::new(NO_SLOT),
            refused: AtomicBool::new(false),
        }
    }

    /// The job kept a slot: it sent an order.
    fn sent_order(&self) -> bool {
        self.held_window.load(Ordering::Relaxed) != NO_SLOT
    }

    /// The job needed an order and the cap had no slot left.
    fn was_refused(&self) -> bool {
        self.refused.load(Ordering::Relaxed)
    }
}

impl AcmeOrderBudget for JobBudget {
    fn try_take(&self) -> bool {
        match self.cap.try_take(now_epoch_secs()) {
            Some(window) => {
                self.held_window.store(window, Ordering::Relaxed);
                true
            }
            None => {
                self.refused.store(true, Ordering::Relaxed);
                false
            }
        }
    }

    fn give_back(&self) {
        let window = self.held_window.swap(NO_SLOT, Ordering::Relaxed);
        if window != NO_SLOT {
            self.cap.give_back(window);
        }
    }
}

/// Per-IP novelty counter with a rolling window.
struct IpNoveltyCounter {
    window_start_epoch: AtomicU64,
    count: AtomicU32,
}

/// Result of [`OnDemandCertManager::pre_provision`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PreProvisionSummary {
    /// Hostnames offered.
    pub total: usize,
    /// Skipped because a certificate (exact or wildcard) already covers them.
    pub covered: usize,
    /// Handed to the issuance consumer.
    pub enqueued: usize,
}

/// On-demand certificate manager. Lives in the proxy process.
pub struct OnDemandCertManager {
    config: OnDemandCertConfig,

    /// Hot-path per-host state cache (authoritative state is the `domains` row).
    state: DashMap<String, OnDemandCertState>,

    /// Bounded channel into the background issuance consumer.
    job_tx: mpsc::Sender<OnDemandCertJob>,

    /// Proxy in-memory route table, for the gate's cert-eligible route check.
    route_table: Arc<CachedPeerTable>,

    /// Per-source-IP novelty limiter (ADR §4 random-SNI flood final layer).
    ip_novelty: DashMap<IpAddr, IpNoveltyCounter>,

    /// Same provisioner the consumer drives; kept here for the coverage lookup
    /// in [`Self::pre_provision`].
    provisioner: Arc<dyn OnDemandCertProvisioner>,

    /// Global hourly cap on certificate orders, spent by the jobs that send
    /// one.
    order_cap: Arc<HourlyOrderCap>,
}

impl std::fmt::Debug for OnDemandCertManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Channels, the semaphore, and DashMaps aren't usefully Debug-printable;
        // surface the tunables and live state size so `ProxyConfig`'s derived
        // Debug stays meaningful without dumping internal machinery.
        f.debug_struct("OnDemandCertManager")
            .field("zone", &self.config.zone)
            .field("max_concurrent", &self.config.max_concurrent)
            .field("hourly_cap", &self.config.hourly_cap)
            .field("tracked_hosts", &self.state.len())
            .finish_non_exhaustive()
    }
}

impl OnDemandCertManager {
    /// Build the manager and its background consumer task. The consumer is
    /// spawned onto the current Tokio runtime; callers wire this up at proxy
    /// startup. Returns an `Arc` so the same instance backs both the TLS
    /// callback (`try_enqueue`) and any future surfaces.
    pub fn new(
        config: OnDemandCertConfig,
        route_table: Arc<CachedPeerTable>,
        provisioner: Arc<dyn OnDemandCertProvisioner>,
    ) -> Arc<Self> {
        let (job_tx, job_rx) = mpsc::channel(JOB_CHANNEL_CAPACITY);
        let hourly_cap = config.hourly_cap;

        let manager = Arc::new(Self {
            config,
            state: DashMap::new(),
            job_tx,
            route_table,
            ip_novelty: DashMap::new(),
            provisioner: Arc::clone(&provisioner),
            order_cap: Arc::new(HourlyOrderCap::new(hourly_cap, now_epoch_secs())),
        });

        manager.clone().spawn_consumer(job_rx, provisioner);
        manager
    }

    fn current_epoch_secs(&self) -> u64 {
        now_epoch_secs()
    }

    /// The gate (ADR §2 + §4). Pure, O(1), no DB I/O — safe in the Pingora TLS
    /// callback hot path. Publishes an issuance job and returns
    /// [`EnqueueOutcome::Enqueued`] only when every check passes; otherwise it
    /// returns the specific skip reason so the caller can record an audit row.
    pub fn try_enqueue(&self, sni: &str, peer_ip: Option<IpAddr>) -> EnqueueOutcome {
        let hostname = sni.trim().to_ascii_lowercase();

        // Check 1 — direct subdomain of the configured zone.
        if !self.is_direct_subdomain_of_zone(&hostname) {
            debug!(sni = %hostname, "on-demand cert gate: out of zone");
            return EnqueueOutcome::SkippedGate;
        }

        // Check 2 — a cert-eligible route exists (stable, not ephemeral).
        // Resolve across all lookup strategies (TLS/SNI, HTTP-host, legacy) so
        // stable env hostnames stored in the legacy routes map are seen.
        //
        // Exemption: the console host (`console.<zone>`) is served as a
        // fall-through, not a `CachedPeerTable` route, so it has no route entry
        // to satisfy this check. It is nonetheless a stable, single host that
        // should get on-demand HTTPS, so it bypasses the route check. Everything
        // else still requires a cert-eligible route, which is what keeps a
        // random-SNI flood from creating issuance jobs.
        if !self.is_console_host(&hostname) {
            match self.route_table.resolve_route_for_sni(&hostname) {
                Some(route) if route.cert_eligible => {}
                _ => {
                    debug!(sni = %hostname, "on-demand cert gate: no cert-eligible route");
                    return EnqueueOutcome::SkippedNoRoute;
                }
            }
        }

        // Checks 3 & 4 — one job per host, active backoff and deferral
        // windows. Read-only here; the authoritative pending-mark is done
        // atomically below via the DashMap `entry` API so two concurrent
        // callbacks for the same SNI can't both enqueue.
        let now = self.current_epoch_secs();
        if let Some(entry) = self.state.get(&hostname) {
            if let Some(outcome) = Self::held_by(entry.value(), now) {
                debug!(sni = %hostname, ?outcome, "on-demand cert gate: host already handled");
                return outcome;
            }
        }

        // Check 5a — per-IP novelty limit.
        if let Some(ip) = peer_ip {
            if !self.allow_ip_novelty(ip) {
                warn!(sni = %hostname, peer_ip = %ip, "on-demand cert gate: per-IP novelty cap");
                return EnqueueOutcome::SkippedRateLimit;
            }
        }

        // Atomically claim the pending slot. The DashMap `entry` write lock
        // serializes concurrent callbacks for the same SNI: exactly one caller
        // transitions the entry to `Pending` and proceeds to enqueue; a racing
        // caller that finds the host held (pending, issuing, issued, or in a
        // backoff or deferral window) is turned away. (Re-checked here under the
        // lock to close the read-check→claim race.) A host whose window has
        // elapsed, or with no entry at all, is claimed fresh.
        let claim = match self.state.entry(hostname.clone()) {
            dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                match Self::held_by(occ.get(), now) {
                    Some(outcome) => Err(outcome),
                    None => {
                        occ.insert(OnDemandCertState::Pending);
                        Ok(())
                    }
                }
            }
            dashmap::mapref::entry::Entry::Vacant(vac) => {
                vac.insert(OnDemandCertState::Pending);
                Ok(())
            }
        };
        if let Err(outcome) = claim {
            debug!(sni = %hostname, ?outcome, "on-demand cert gate: dedup/backoff under lock");
            return outcome;
        }

        match self.job_tx.try_send(OnDemandCertJob {
            hostname: hostname.clone(),
        }) {
            Ok(()) => {
                info!(sni = %hostname, "on-demand cert: issuance enqueued");
                EnqueueOutcome::Enqueued
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Channel saturated — undo the pending marker and shed load.
                self.state.remove(&hostname);
                warn!(sni = %hostname, "on-demand cert: job channel full, shedding");
                EnqueueOutcome::SkippedDisabled
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.state.remove(&hostname);
                error!(sni = %hostname, "on-demand cert: job channel closed");
                EnqueueOutcome::SkippedDisabled
            }
        }
    }

    /// Why a host in `state` is not enqueued at `now`, or `None` when it may
    /// be: its window (backoff, deferral, issued marker) has elapsed.
    fn held_by(state: &OnDemandCertState, now: u64) -> Option<EnqueueOutcome> {
        match state {
            OnDemandCertState::Pending | OnDemandCertState::Issuing => {
                Some(EnqueueOutcome::SkippedDuplicate)
            }
            OnDemandCertState::Issued { until_epoch } if *until_epoch > now => {
                Some(EnqueueOutcome::SkippedDuplicate)
            }
            OnDemandCertState::Failed {
                backoff_until_epoch,
            } if *backoff_until_epoch > now => Some(EnqueueOutcome::SkippedBackoff),
            OnDemandCertState::Deferred { until_epoch } if *until_epoch > now => {
                Some(EnqueueOutcome::SkippedRateLimit)
            }
            OnDemandCertState::Issued { .. }
            | OnDemandCertState::Failed { .. }
            | OnDemandCertState::Deferred { .. } => None,
        }
    }

    /// Check 1: `hostname` is a direct (single-label) subdomain of `zone`.
    /// `myapp.<zone>` passes; `<zone>` itself and `deep.sub.<zone>` do not.
    fn is_direct_subdomain_of_zone(&self, hostname: &str) -> bool {
        temps_config::zone_admits(&self.config.zone, hostname)
    }

    /// True iff `hostname` is the configured console host. Used to exempt the
    /// console (a fall-through, not a route) from the cert-eligible-route check
    /// while still requiring it to be in-zone (check 1 runs first). The compare
    /// is case-insensitive against the already-lowercased gate input.
    fn is_console_host(&self, hostname: &str) -> bool {
        self.config
            .console_host
            .as_deref()
            .map(|c| c.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|c| !c.is_empty())
            .is_some_and(|c| c == hostname)
    }

    /// ADR §4 final layer: bound how many novel hostnames a single source IP
    /// can trigger per [`PER_IP_WINDOW_SECS`]. Returns `true` if allowed.
    fn allow_ip_novelty(&self, ip: IpAddr) -> bool {
        let now = self.current_epoch_secs();
        let entry = self
            .ip_novelty
            .entry(ip)
            .or_insert_with(|| IpNoveltyCounter {
                window_start_epoch: AtomicU64::new(now),
                count: AtomicU32::new(0),
            });
        let counter = entry.value();
        let window_start = counter.window_start_epoch.load(Ordering::Relaxed);
        if now.saturating_sub(window_start) >= PER_IP_WINDOW_SECS {
            // Window rolled over — reset.
            counter.window_start_epoch.store(now, Ordering::Relaxed);
            counter.count.store(1, Ordering::Relaxed);
            return true;
        }
        let prev = counter.count.fetch_add(1, Ordering::Relaxed);
        prev < MAX_NOVEL_HOSTNAMES_PER_IP_PER_MINUTE
    }

    /// Seed the in-process state cache from the DB at startup (ADR §3). Rows in
    /// `pending`/`issuing`/`failed` within the last 24h are mirrored so a fresh
    /// proxy doesn't re-enqueue everything during the cold-cache window.
    pub fn seed_state(&self, entries: Vec<(String, OnDemandCertState)>) {
        for (hostname, state) in entries {
            self.state.insert(hostname.to_ascii_lowercase(), state);
        }
    }

    /// Current cached state for a hostname (used by the HTTP-side 503 surface in
    /// Layer 4 and by tests).
    pub fn state_of(&self, hostname: &str) -> Option<OnDemandCertState> {
        self.state
            .get(&hostname.trim().to_ascii_lowercase())
            .map(|e| e.value().clone())
    }

    /// Background consumer (ADR §7). Pulls jobs, bounds concurrency with the
    /// semaphore, and runs each issuance in a panic-isolated task so a panic in
    /// `DomainService`/the ACME client is recorded as a failure and never
    /// reaches a Pingora worker thread (ADR §Risks).
    /// Eagerly enqueue issuance for stable, cert-eligible hostnames taken from
    /// a route-table load, skipping the ones a certificate already covers.
    ///
    /// This is the pre-provisioning path (no TLS handshake in flight, so there
    /// is no peer IP). Coverage is resolved in one batched lookup before the
    /// gate runs, so a reload does not queue a job (and a concurrency slot)
    /// for every host a wildcard certificate already serves. Such a job would
    /// spend no order slot, but it would delay the hosts that need one.
    pub async fn pre_provision(&self, hostnames: &[String]) -> PreProvisionSummary {
        let mut summary = PreProvisionSummary {
            total: hostnames.len(),
            ..PreProvisionSummary::default()
        };
        if hostnames.is_empty() {
            return summary;
        }

        let covered = self.provisioner.covered_hostnames(hostnames).await;
        for hostname in hostnames {
            if covered.contains(hostname) {
                summary.covered += 1;
                continue;
            }
            if let EnqueueOutcome::Enqueued = self.try_enqueue(hostname, None) {
                summary.enqueued += 1;
            }
        }
        summary
    }

    fn spawn_consumer(
        self: Arc<Self>,
        mut job_rx: mpsc::Receiver<OnDemandCertJob>,
        provisioner: Arc<dyn OnDemandCertProvisioner>,
    ) {
        let semaphore = Arc::new(Semaphore::new(self.config.max_concurrent.max(1) as usize));
        tokio::spawn(async move {
            while let Some(job) = job_rx.recv().await {
                let permit = match Arc::clone(&semaphore).acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => {
                        error!("on-demand cert semaphore closed; stopping consumer");
                        break;
                    }
                };
                let manager = Arc::clone(&self);
                let provisioner = Arc::clone(&provisioner);
                tokio::spawn(async move {
                    // Held for the duration of the issuance; dropped on return.
                    let _permit = permit;
                    manager.run_issuance(job.hostname, provisioner).await;
                });
            }
            debug!("on-demand cert job channel drained; consumer exiting");
        });
    }

    /// Run one issuance, catching panics from the provisioner so they become a
    /// recorded failure instead of unwinding into a worker thread.
    async fn run_issuance(&self, hostname: String, provisioner: Arc<dyn OnDemandCertProvisioner>) {
        self.state
            .insert(hostname.clone(), OnDemandCertState::Issuing);

        let email = self.config.email.clone();
        let host_for_task = hostname.clone();
        let budget = Arc::new(JobBudget::new(Arc::clone(&self.order_cap)));
        let job_budget = Arc::clone(&budget);
        let handle = tokio::spawn(async move {
            provisioner
                .provision(&host_for_task, &email, job_budget.as_ref())
                .await
        });

        // Bound the whole attempt: a stuck LE/network call must not hold its
        // concurrency permit forever. On Elapsed we abort the task and fall
        // through to a recorded `timeout` failure.
        let timeout = std::time::Duration::from_secs(ISSUANCE_TIMEOUT_SECS);
        let outcome = match tokio::time::timeout(timeout, handle).await {
            Ok(joined) => joined,
            Err(_elapsed) => {
                let backoff = self.next_backoff_epoch(&hostname);
                self.state.insert(
                    hostname.clone(),
                    OnDemandCertState::Failed {
                        backoff_until_epoch: backoff,
                    },
                );
                error!(
                    sni = %hostname,
                    timeout_secs = ISSUANCE_TIMEOUT_SECS,
                    backoff_until = backoff,
                    "on-demand cert: issuance timed out; recorded as failed (permit released)"
                );
                return;
            }
        };

        match outcome {
            Ok(Ok(())) => {
                // The host has a certificate (`active` on the `domains` row).
                // The SNI loader serves it once its negative cache for the host
                // expires; until then every handshake still misses, so the host
                // stays marked and those handshakes queue nothing (F-tls-1).
                // Past the marker a miss re-enters the state machine cleanly.
                self.state.insert(
                    hostname.clone(),
                    OnDemandCertState::Issued {
                        until_epoch: self.current_epoch_secs() + ISSUED_MARKER_SECS,
                    },
                );
                if budget.sent_order() {
                    info!(sni = %hostname, "on-demand cert: issued");
                } else {
                    info!(
                        sni = %hostname,
                        "on-demand cert: a certificate already covers this host; no order sent"
                    );
                }
            }
            Ok(Err(failure)) if budget.was_refused() => {
                // Nothing was attempted: the hourly order cap is spent. Hold
                // the host until the window rolls over; one line per host and
                // window, not one per handshake.
                let until = self.order_cap.window_end();
                self.state.insert(
                    hostname.clone(),
                    OnDemandCertState::Deferred { until_epoch: until },
                );
                warn!(
                    sni = %hostname,
                    hourly_cap = self.config.hourly_cap,
                    retry_at = until,
                    reason = %failure.error_chain,
                    "on-demand cert: hourly cap on certificate orders reached; this host is \
                     tried again when the window rolls over"
                );
            }
            Ok(Err(failure)) => {
                let backoff = failure
                    .backoff_until_epoch
                    .unwrap_or_else(|| self.next_backoff_epoch(&hostname));
                self.state.insert(
                    hostname.clone(),
                    OnDemandCertState::Failed {
                        backoff_until_epoch: backoff,
                    },
                );
                warn!(
                    sni = %hostname,
                    category = %failure.category,
                    error_chain = %failure.error_chain,
                    backoff_until = backoff,
                    "on-demand cert: issuance failed"
                );
            }
            Err(join_err) => {
                // The issuance task panicked (or was cancelled). Record a
                // failure with a self-computed backoff; the orchestration layer
                // already wrote any partial audit/DB state it reached.
                let backoff = self.next_backoff_epoch(&hostname);
                self.state.insert(
                    hostname.clone(),
                    OnDemandCertState::Failed {
                        backoff_until_epoch: backoff,
                    },
                );
                error!(
                    sni = %hostname,
                    error = %join_err,
                    backoff_until = backoff,
                    "on-demand cert: issuance task panicked; recorded as failed"
                );
            }
        }
    }

    /// Conservative in-process backoff (first rung of the ADR §4 ladder, 5m)
    /// used ONLY when the provisioner did not supply a deadline — i.e. the
    /// issuance task panicked or was cancelled before `temps-domains` could
    /// persist its authoritative exponential backoff (5m → 15m → 1h → 4h → 24h)
    /// on the `domains` row. On the next request after this window the gate
    /// re-enqueues, the provisioner runs again, and the DB ladder (which IS
    /// authoritative) climbs from where it left off. Keeping this a fixed short
    /// delay avoids duplicating the ladder's state here without it.
    fn next_backoff_epoch(&self, _hostname: &str) -> u64 {
        const FIRST_RUNG_SECS: u64 = 300;
        self.current_epoch_secs() + FIRST_RUNG_SECS
    }
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::net::Ipv4Addr;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;
    use temps_routes::{BackendEntry, BackendType, CachedPeerTable, RouteInfo};

    /// A provisioner that records calls and spends the order budget the way
    /// `DomainService::provision_on_demand` does: a host a certificate already
    /// covers sends no order and takes no slot; any other takes one before its
    /// (fake) order, and attempts nothing when none is left.
    struct FakeProvisioner {
        calls: Arc<Mutex<Vec<String>>>,
        succeed: bool,
        covered: HashSet<String>,
    }

    #[async_trait]
    impl OnDemandCertProvisioner for FakeProvisioner {
        async fn provision(
            &self,
            hostname: &str,
            _email: &str,
            budget: &dyn AcmeOrderBudget,
        ) -> Result<(), CertProvisionFailure> {
            self.calls.lock().unwrap().push(hostname.to_string());
            if self.covered.contains(hostname) {
                return Ok(());
            }
            if !budget.try_take() {
                return Err(CertProvisionFailure {
                    error_chain: "the hourly cap on certificate orders is reached".to_string(),
                    category: "order_cap_reached".to_string(),
                    backoff_until_epoch: None,
                });
            }
            if self.succeed {
                Ok(())
            } else {
                Err(CertProvisionFailure {
                    error_chain: "boom".to_string(),
                    category: "internal".to_string(),
                    backoff_until_epoch: None,
                })
            }
        }

        async fn covered_hostnames(&self, hostnames: &[String]) -> HashSet<String> {
            hostnames
                .iter()
                .filter(|h| self.covered.contains(*h))
                .cloned()
                .collect()
        }
    }

    fn empty_route_table() -> Arc<CachedPeerTable> {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        Arc::new(CachedPeerTable::new(Arc::new(db)))
    }

    fn route(cert_eligible: bool) -> RouteInfo {
        RouteInfo {
            backend: BackendType::Upstream {
                backends: vec![BackendEntry {
                    compose_service: None,
                    pinned: None,
                    address: "127.0.0.1:3000".to_string(),
                    container_id: None,
                    container_name: None,

                    node_id: None,
                    state: Default::default(),
                    tier: 0,
                    capacity: None,
                    check_health: false,
                }],
                round_robin_counter: Arc::new(AtomicUsize::new(0)),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible,
        }
    }

    fn manager_with(
        zone: &str,
        route_table: Arc<CachedPeerTable>,
        provisioner: Arc<dyn OnDemandCertProvisioner>,
    ) -> Arc<OnDemandCertManager> {
        manager_with_console(zone, None, route_table, provisioner)
    }

    fn manager_with_console(
        zone: &str,
        console_host: Option<&str>,
        route_table: Arc<CachedPeerTable>,
        provisioner: Arc<dyn OnDemandCertProvisioner>,
    ) -> Arc<OnDemandCertManager> {
        manager_with_cap(zone, console_host, 10, route_table, provisioner)
    }

    fn manager_with_cap(
        zone: &str,
        console_host: Option<&str>,
        hourly_cap: u32,
        route_table: Arc<CachedPeerTable>,
        provisioner: Arc<dyn OnDemandCertProvisioner>,
    ) -> Arc<OnDemandCertManager> {
        OnDemandCertManager::new(
            OnDemandCertConfig {
                zone: zone.to_string(),
                email: "ops@example.com".to_string(),
                max_concurrent: 3,
                hourly_cap,
                console_host: console_host.map(|c| c.to_string()),
            },
            route_table,
            provisioner,
        )
    }

    /// Orders counted against the hourly cap in its current window.
    fn orders_spent(mgr: &OnDemandCertManager) -> u32 {
        mgr.order_cap.count.load(Ordering::SeqCst)
    }

    /// Wait until `host`'s state satisfies `done`, failing after two seconds.
    async fn wait_for_state(
        mgr: &OnDemandCertManager,
        host: &str,
        done: impl Fn(&OnDemandCertState) -> bool,
    ) -> OnDemandCertState {
        for _ in 0..200 {
            if let Some(state) = mgr.state_of(host) {
                if done(&state) {
                    return state;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!(
            "{host} never reached the expected state: {:?}",
            mgr.state_of(host)
        );
    }

    /// `n` handshakes for `host` at once, from as many threads, as the TLS
    /// callback runs them. Returns how many enqueued a job.
    fn concurrent_handshakes(mgr: &Arc<OnDemandCertManager>, host: &str, n: usize) -> usize {
        let barrier = std::sync::Barrier::new(n);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..n)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        mgr.try_enqueue(host, None)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("handshake thread"))
                .filter(|outcome| *outcome == EnqueueOutcome::Enqueued)
                .count()
        })
    }

    fn fake(succeed: bool) -> (Arc<dyn OnDemandCertProvisioner>, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let p = Arc::new(FakeProvisioner {
            calls: Arc::clone(&calls),
            succeed,
            covered: HashSet::new(),
        });
        (p, calls)
    }

    fn fake_covering(
        covered: &[&str],
    ) -> (Arc<dyn OnDemandCertProvisioner>, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let p: Arc<dyn OnDemandCertProvisioner> = Arc::new(FakeProvisioner {
            calls: calls.clone(),
            succeed: true,
            covered: covered.iter().map(|h| h.to_string()).collect(),
        });
        (p, calls)
    }

    #[tokio::test]
    async fn test_pre_provision_skips_covered_hosts_without_spending_the_cap() {
        let (p, calls) = fake_covering(&["a.1.2.3.4.sslip.io", "b.1.2.3.4.sslip.io"]);
        let rt = empty_route_table();
        for host in ["a", "b", "c"] {
            rt.insert_route_for_test(&format!("{host}.1.2.3.4.sslip.io"), route(true));
        }
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        let hosts: Vec<String> = ["a", "b", "c"]
            .iter()
            .map(|h| format!("{h}.1.2.3.4.sslip.io"))
            .collect();
        let summary = mgr.pre_provision(&hosts).await;

        assert_eq!(
            summary,
            PreProvisionSummary {
                total: 3,
                covered: 2,
                enqueued: 1
            }
        );
        // Covered hosts were never tracked, so they hold no gate state.
        assert!(mgr.state_of("a.1.2.3.4.sslip.io").is_none());
        assert!(mgr.state_of("b.1.2.3.4.sslip.io").is_none());
        assert!(mgr.state_of("c.1.2.3.4.sslip.io").is_some());

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(*calls.lock().unwrap(), vec!["c.1.2.3.4.sslip.io"]);
    }

    #[tokio::test]
    async fn test_pre_provision_without_coverage_info_enqueues_every_eligible_host() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("a.1.2.3.4.sslip.io", route(true));
        rt.insert_route_for_test("eph.1.2.3.4.sslip.io", route(false));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        let hosts = vec![
            "a.1.2.3.4.sslip.io".to_string(),
            "eph.1.2.3.4.sslip.io".to_string(),
        ];
        let summary = mgr.pre_provision(&hosts).await;

        // The gate still applies: the ephemeral host has no cert-eligible route.
        assert_eq!(summary.enqueued, 1);
        assert_eq!(summary.covered, 0);
        assert!(mgr.pre_provision(&[]).await == PreProvisionSummary::default());
    }

    fn ip() -> Option<IpAddr> {
        Some(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)))
    }

    #[tokio::test]
    async fn test_gate_rejects_out_of_zone() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("myapp.other.example.com", route(true));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        let outcome = mgr.try_enqueue("myapp.other.example.com", ip());
        assert_eq!(outcome, EnqueueOutcome::SkippedGate);
    }

    #[tokio::test]
    async fn test_gate_rejects_nested_subdomain() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("deep.sub.1.2.3.4.sslip.io", route(true));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        // Direct-subdomain rule: nested labels before the zone must be rejected.
        let outcome = mgr.try_enqueue("deep.sub.1.2.3.4.sslip.io", ip());
        assert_eq!(outcome, EnqueueOutcome::SkippedGate);
    }

    #[tokio::test]
    async fn test_gate_rejects_ephemeral_non_cert_eligible() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        // In-zone host with a route, but the route is an ephemeral
        // per-deployment hostname (cert_eligible = false).
        rt.insert_route_for_test("myapp-prod-42.1.2.3.4.sslip.io", route(false));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        let outcome = mgr.try_enqueue("myapp-prod-42.1.2.3.4.sslip.io", ip());
        assert_eq!(outcome, EnqueueOutcome::SkippedNoRoute);
    }

    #[tokio::test]
    async fn test_gate_rejects_in_zone_with_no_route() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        let outcome = mgr.try_enqueue("ghost.1.2.3.4.sslip.io", ip());
        assert_eq!(outcome, EnqueueOutcome::SkippedNoRoute);
    }

    #[tokio::test]
    async fn test_gate_accepts_console_host_without_route() {
        let (p, calls) = fake(true);
        // No route at all for the console host — it is served as a fall-through,
        // not a CachedPeerTable route. The exemption must let it through anyway.
        let rt = empty_route_table();
        let mgr = manager_with_console(
            "1.2.3.4.sslip.io",
            Some("console.1.2.3.4.sslip.io"),
            rt,
            Arc::clone(&p),
        );

        let outcome = mgr.try_enqueue("console.1.2.3.4.sslip.io", ip());
        assert_eq!(outcome, EnqueueOutcome::Enqueued);

        // Give the background consumer a moment to drain the job.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &["console.1.2.3.4.sslip.io".to_string()]
        );
    }

    #[tokio::test]
    async fn test_console_exemption_is_exact_host_only() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        // The console host is `console.<zone>`; a *different* routeless in-zone
        // host must NOT inherit the exemption (it would defeat the route check).
        let mgr = manager_with_console("1.2.3.4.sslip.io", Some("console.1.2.3.4.sslip.io"), rt, p);

        let outcome = mgr.try_enqueue("ghost.1.2.3.4.sslip.io", ip());
        assert_eq!(outcome, EnqueueOutcome::SkippedNoRoute);
    }

    #[tokio::test]
    async fn test_console_exemption_still_requires_in_zone() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        // A console host configured outside the zone still fails check 1 (which
        // runs before the exemption), so it can never trigger issuance. This
        // guards against a misconfigured console_host bypassing the zone gate.
        let mgr =
            manager_with_console("1.2.3.4.sslip.io", Some("console.other.example.com"), rt, p);

        let outcome = mgr.try_enqueue("console.other.example.com", ip());
        assert_eq!(outcome, EnqueueOutcome::SkippedGate);
    }

    #[tokio::test]
    async fn test_gate_accepts_stable_in_zone_routed_host() {
        let (p, calls) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("myapp.1.2.3.4.sslip.io", route(true));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, Arc::clone(&p));

        let outcome = mgr.try_enqueue("myapp.1.2.3.4.sslip.io", ip());
        assert_eq!(outcome, EnqueueOutcome::Enqueued);

        // Let the background consumer run the issuance.
        for _ in 0..50 {
            if !calls.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &["myapp.1.2.3.4.sslip.io"]
        );
    }

    #[tokio::test]
    async fn test_gate_dedups_in_flight() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("myapp.1.2.3.4.sslip.io", route(true));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        // First enqueue marks pending.
        assert_eq!(
            mgr.try_enqueue("myapp.1.2.3.4.sslip.io", ip()),
            EnqueueOutcome::Enqueued
        );
        // Immediate second enqueue must dedup against the pending/issuing marker.
        let second = mgr.try_enqueue("myapp.1.2.3.4.sslip.io", ip());
        assert_eq!(second, EnqueueOutcome::SkippedDuplicate);
    }

    #[tokio::test]
    async fn test_gate_rejects_during_backoff() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("myapp.1.2.3.4.sslip.io", route(true));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        // Seed an active backoff window in the future.
        let future = now_epoch_secs() + 3600;
        mgr.seed_state(vec![(
            "myapp.1.2.3.4.sslip.io".to_string(),
            OnDemandCertState::Failed {
                backoff_until_epoch: future,
            },
        )]);

        let outcome = mgr.try_enqueue("myapp.1.2.3.4.sslip.io", ip());
        assert_eq!(outcome, EnqueueOutcome::SkippedBackoff);
    }

    #[tokio::test]
    async fn test_gate_reenqueues_after_backoff_elapsed() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("myapp.1.2.3.4.sslip.io", route(true));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        // Backoff already elapsed (in the past) — gate must allow a retry.
        let past = now_epoch_secs().saturating_sub(10);
        mgr.seed_state(vec![(
            "myapp.1.2.3.4.sslip.io".to_string(),
            OnDemandCertState::Failed {
                backoff_until_epoch: past,
            },
        )]);

        let outcome = mgr.try_enqueue("myapp.1.2.3.4.sslip.io", ip());
        assert_eq!(outcome, EnqueueOutcome::Enqueued);
    }

    #[tokio::test]
    async fn test_no_zone_rejects_all() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("myapp.1.2.3.4.sslip.io", route(true));
        let mgr = manager_with("", rt, p);

        assert_eq!(
            mgr.try_enqueue("myapp.1.2.3.4.sslip.io", ip()),
            EnqueueOutcome::SkippedGate
        );
    }

    #[tokio::test]
    async fn test_per_ip_novelty_cap() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        // Enough distinct cert-eligible hosts to exceed the per-IP cap.
        for i in 0..(MAX_NOVEL_HOSTNAMES_PER_IP_PER_MINUTE + 3) {
            rt.insert_route_for_test(&format!("app{i}.1.2.3.4.sslip.io"), route(true));
        }
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        let mut rate_limited = 0;
        for i in 0..(MAX_NOVEL_HOSTNAMES_PER_IP_PER_MINUTE + 3) {
            let outcome = mgr.try_enqueue(&format!("app{i}.1.2.3.4.sslip.io"), ip());
            if outcome == EnqueueOutcome::SkippedRateLimit {
                rate_limited += 1;
            }
        }
        assert!(rate_limited >= 1, "per-IP novelty cap should reject excess");
    }

    #[tokio::test]
    async fn test_failure_records_backoff_in_cache() {
        let (p, calls) = fake(false); // provisioner fails
        let rt = empty_route_table();
        rt.insert_route_for_test("myapp.1.2.3.4.sslip.io", route(true));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, Arc::clone(&p));

        assert_eq!(
            mgr.try_enqueue("myapp.1.2.3.4.sslip.io", ip()),
            EnqueueOutcome::Enqueued
        );

        // Wait for the consumer to fail and record backoff.
        let mut got_backoff = false;
        for _ in 0..100 {
            if let Some(OnDemandCertState::Failed { .. }) = mgr.state_of("myapp.1.2.3.4.sslip.io") {
                got_backoff = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(got_backoff, "failed issuance must record a backoff state");
        assert_eq!(calls.lock().unwrap().len(), 1);

        // A subsequent enqueue is now in backoff.
        assert_eq!(
            mgr.try_enqueue("myapp.1.2.3.4.sslip.io", ip()),
            EnqueueOutcome::SkippedBackoff
        );
    }

    #[tokio::test]
    async fn test_is_direct_subdomain_of_zone() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        assert!(mgr.is_direct_subdomain_of_zone("myapp.1.2.3.4.sslip.io"));
        assert!(mgr.is_direct_subdomain_of_zone("MyApp.1.2.3.4.sslip.io")); // case-insensitive
        assert!(!mgr.is_direct_subdomain_of_zone("1.2.3.4.sslip.io")); // zone itself
        assert!(!mgr.is_direct_subdomain_of_zone("deep.sub.1.2.3.4.sslip.io")); // nested
        assert!(!mgr.is_direct_subdomain_of_zone("myapp.other.com")); // out of zone
        assert!(!mgr.is_direct_subdomain_of_zone(".1.2.3.4.sslip.io")); // empty label
    }

    /// F-tls-1 (a): handshakes for a host that has no certificate yet, both
    /// while its order runs and in the gap after it until the certificate
    /// loader serves the new certificate, queue one job and spend one slot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handshakes_during_issuance_and_the_load_gap_spend_one_slot() {
        let (p, calls) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("myapp.1.2.3.4.sslip.io", route(true));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        assert_eq!(concurrent_handshakes(&mgr, "myapp.1.2.3.4.sslip.io", 32), 1);
        let state = wait_for_state(&mgr, "myapp.1.2.3.4.sslip.io", |s| {
            matches!(s, OnDemandCertState::Issued { .. })
        })
        .await;
        let OnDemandCertState::Issued { until_epoch } = state else {
            unreachable!()
        };
        assert!(
            until_epoch
                >= now_epoch_secs() + crate::tls_cert_loader::CERT_NEGATIVE_CACHE_TTL.as_secs(),
            "the marker outlasts the loader's negative cache"
        );

        // The loader still answers "no certificate" for a while: every
        // handshake then misses again, and none of them queues a job.
        assert_eq!(concurrent_handshakes(&mgr, "myapp.1.2.3.4.sslip.io", 32), 0);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(*calls.lock().unwrap(), vec!["myapp.1.2.3.4.sslip.io"]);
        assert_eq!(orders_spent(&mgr), 1, "one order, one slot");
    }

    /// F-tls-1 (b): a host whose certificate already exists (a handshake
    /// before the loader serves it) runs one job that sends no order and
    /// spends no slot, and later handshakes queue nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_host_with_a_certificate_spends_no_slot() {
        let (p, calls) = fake_covering(&["console.1.2.3.4.sslip.io"]);
        let rt = empty_route_table();
        let mgr = manager_with_console("1.2.3.4.sslip.io", Some("console.1.2.3.4.sslip.io"), rt, p);

        assert_eq!(
            concurrent_handshakes(&mgr, "console.1.2.3.4.sslip.io", 32),
            1
        );
        wait_for_state(&mgr, "console.1.2.3.4.sslip.io", |s| {
            matches!(s, OnDemandCertState::Issued { .. })
        })
        .await;
        assert_eq!(
            concurrent_handshakes(&mgr, "console.1.2.3.4.sslip.io", 32),
            0
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(orders_spent(&mgr), 0, "no order, no slot");
    }

    /// F-tls-1 (c): the cap still bounds real orders. Past it, a host that
    /// needs one sends nothing, is held until the window rolls over, and its
    /// handshakes queue nothing more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_cap_blocks_orders_past_the_limit() {
        let (p, calls) = fake(true);
        let rt = empty_route_table();
        for host in ["a", "b", "c"] {
            rt.insert_route_for_test(&format!("{host}.1.2.3.4.sslip.io"), route(true));
        }
        let mgr = manager_with_cap("1.2.3.4.sslip.io", None, 2, rt, p);

        for host in ["a", "b"] {
            let host = format!("{host}.1.2.3.4.sslip.io");
            assert_eq!(mgr.try_enqueue(&host, None), EnqueueOutcome::Enqueued);
            wait_for_state(&mgr, &host, |s| {
                matches!(s, OnDemandCertState::Issued { .. })
            })
            .await;
        }
        assert_eq!(orders_spent(&mgr), 2);

        // The third host is still enqueued (it might already have a
        // certificate, which needs no slot), but sends no order.
        assert_eq!(
            mgr.try_enqueue("c.1.2.3.4.sslip.io", None),
            EnqueueOutcome::Enqueued
        );
        let state = wait_for_state(&mgr, "c.1.2.3.4.sslip.io", |s| {
            matches!(s, OnDemandCertState::Deferred { .. })
        })
        .await;
        assert_eq!(
            state,
            OnDemandCertState::Deferred {
                until_epoch: mgr.order_cap.window_end()
            }
        );
        assert_eq!(orders_spent(&mgr), 2, "no order past the cap");

        assert_eq!(concurrent_handshakes(&mgr, "c.1.2.3.4.sslip.io", 16), 0);
        assert_eq!(
            mgr.try_enqueue("c.1.2.3.4.sslip.io", None),
            EnqueueOutcome::SkippedRateLimit
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(calls.lock().unwrap().len(), 3, "one job per host");
    }

    /// Past the issued marker (the loader still served nothing), and past a
    /// deferral, a host may be tried again.
    #[tokio::test]
    async fn an_elapsed_marker_or_deferral_lets_the_host_in_again() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("a.1.2.3.4.sslip.io", route(true));
        rt.insert_route_for_test("b.1.2.3.4.sslip.io", route(true));
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);
        let past = now_epoch_secs().saturating_sub(1);
        mgr.seed_state(vec![
            (
                "a.1.2.3.4.sslip.io".to_string(),
                OnDemandCertState::Issued { until_epoch: past },
            ),
            (
                "b.1.2.3.4.sslip.io".to_string(),
                OnDemandCertState::Deferred { until_epoch: past },
            ),
        ]);
        assert_eq!(
            mgr.try_enqueue("a.1.2.3.4.sslip.io", None),
            EnqueueOutcome::Enqueued
        );
        assert_eq!(
            mgr.try_enqueue("b.1.2.3.4.sslip.io", None),
            EnqueueOutcome::Enqueued
        );
    }

    /// A slot given back returns to the window it was taken in, never to a
    /// later one, and never below zero.
    #[test]
    fn a_slot_is_given_back_only_to_its_own_window() {
        let cap = HourlyOrderCap::new(1, 1_000);
        let window = cap.try_take(1_000).expect("a slot");
        assert_eq!(cap.try_take(1_001), None, "the cap is one");
        cap.give_back(window);
        assert_eq!(cap.try_take(1_002), Some(window), "given back");

        // The window rolls over: the old slot is not returned to the new one.
        let next = cap
            .try_take(1_000 + HOURLY_WINDOW_SECS)
            .expect("new window");
        cap.give_back(window);
        assert_eq!(cap.count.load(Ordering::SeqCst), 1);
        cap.give_back(next);
        cap.give_back(next);
        assert_eq!(cap.count.load(Ordering::SeqCst), 0, "never below zero");
    }
}
