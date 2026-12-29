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
//!   1. it is a **direct** subdomain of the configured on-demand zone, or
//!      that name with the zone's IP address spelled the other way
//!      ([`temps_config::respelled_in_zone`]);
//!   2. it has a route in the proxy's in-memory route table AND that route is
//!      **cert-eligible** (stable env/console host, NOT an ephemeral
//!      per-deployment hostname — see [`temps_routes::RouteInfo::cert_eligible`]),
//!      or it is the preview of a sandbox port someone with access asked for
//!      ([`CachedPeerTable::is_preview_cert_host`]);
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
pub const ISSUANCE_TIMEOUT_SECS: u64 = 120;

/// The first second at which an attempt recorded as in progress at
/// `updated_epoch` can no longer be running: its timeout, then the time an
/// aborted task may take to stop. A `domains` row still `on_demand_issuing`
/// past it belongs to an attempt that died with its process, so startup
/// seeding holds the host only until then.
pub fn attempt_may_run_until(updated_epoch: u64) -> u64 {
    updated_epoch.saturating_add(ISSUANCE_TIMEOUT_SECS + ABORTED_TASK_DRAIN.as_secs())
}

/// The most orders an hour the cap can count: each of its counts has 16 bits.
/// A configured cap above it is enforced as this, with a warning.
pub const MAX_HOURLY_CAP: u32 = 0xFFFF;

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

/// How long a timed-out issuance task, once aborted, may take to stop.
const ABORTED_TASK_DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// How soon a host refused while some of the window's slots were only
/// reserved is tried again. A reservation ends within one attempt (at most
/// [`ISSUANCE_TIMEOUT_SECS`]): spent on an order or given back, and a slot
/// given back must not stay idle until the window rolls over.
const RESERVED_RETRY_SECS: u64 = 30;

/// How often expired per-host entries (issued markers, deferrals, elapsed
/// backoffs) are removed from the state cache, at most.
const STATE_SWEEP_INTERVAL_SECS: u64 = ISSUED_MARKER_SECS;

/// One state of the [`HourlyOrderCap`]: its window, the orders sent in it,
/// and the slots reserved by attempts that have not sent theirs yet. A
/// reservation is not tied to a window: it stays counted across a rollover
/// until it is spent or given back, so an order it sends after the rollover
/// was already counted against the new window's cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CapWindow {
    /// Start of the window, in epoch seconds (32 bits last until 2106).
    start: u32,
    spent: u16,
    reserved: u16,
}

impl CapWindow {
    fn pack(self) -> u64 {
        (u64::from(self.start) << 32) | (u64::from(self.spent) << 16) | u64::from(self.reserved)
    }

    fn unpack(packed: u64) -> Self {
        Self {
            start: (packed >> 32) as u32,
            spent: (packed >> 16) as u16,
            reserved: packed as u16,
        }
    }

    /// This window at `now`: once it has ended, a fresh one that carries
    /// the reservations still outstanding.
    fn at(self, now: u32) -> Self {
        if u64::from(now.saturating_sub(self.start)) >= HOURLY_WINDOW_SECS {
            Self {
                start: now,
                spent: 0,
                reserved: self.reserved,
            }
        } else {
            self
        }
    }

    fn end(self) -> u64 {
        u64::from(self.start) + HOURLY_WINDOW_SECS
    }
}

/// `now` (epoch seconds) as the cap stores it.
fn cap_seconds(now: u64) -> u32 {
    u32::try_from(now).unwrap_or(u32::MAX)
}

/// Why the cap refused a slot, and when the host may try again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CapRefusal {
    /// The end of the window that refused it, or sooner
    /// ([`RESERVED_RETRY_SECS`]) when some of its slots were only reserved.
    retry_at: u64,
}

/// The global hourly cap on certificate orders (ADR §4 Layer 3): a fixed
/// window, the orders sent in it and the slots reserved now, packed in one
/// atomic ([`CapWindow`]) so the rollover, a reservation, a spend and a
/// refund each change all of them in a single compare-and-swap. No lock: the
/// cap sits next to the TLS path. Reserved by an attempt that may send an
/// order, spent when it sends one, through [`JobBudget`]; orders sent plus
/// slots reserved never pass the cap, so neither do a window's orders. Each
/// count has 16 bits, so the cap is at most 65,535 orders an hour.
struct HourlyOrderCap {
    cap: u16,
    window: AtomicU64,
}

impl HourlyOrderCap {
    fn new(cap: u32, now: u64) -> Self {
        let enforced = u16::try_from(cap).unwrap_or(u16::MAX);
        if cap > MAX_HOURLY_CAP {
            warn!(
                configured_hourly_cap = cap,
                enforced_hourly_cap = MAX_HOURLY_CAP,
                "on-demand TLS: the configured hourly cap is above the most the order counter \
                 holds; enforcing the maximum"
            );
        }
        Self {
            cap: enforced,
            window: AtomicU64::new(
                CapWindow {
                    start: cap_seconds(now),
                    spent: 0,
                    reserved: 0,
                }
                .pack(),
            ),
        }
    }

    /// Apply `change` to the window at `now` (rolled over if it has ended)
    /// in one compare-and-swap, retried until no other worker changed it in
    /// between. `change` returns the new window and what to answer, or only
    /// what to answer to leave the window as it is.
    fn update<T>(&self, now: u64, change: impl Fn(CapWindow) -> (Option<CapWindow>, T)) -> T {
        let now = cap_seconds(now);
        let mut current = self.window.load(Ordering::Acquire);
        loop {
            let (next, answer) = change(CapWindow::unpack(current).at(now));
            let Some(next) = next else {
                return answer;
            };
            match self.window.compare_exchange_weak(
                current,
                next.pack(),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return answer,
                Err(actual) => current = actual,
            }
        }
    }

    /// Reserve a slot at `now`, or say why there is none.
    fn try_take(&self, now: u64) -> Result<(), CapRefusal> {
        self.update(now, |window| {
            if u32::from(window.spent) + u32::from(window.reserved) >= u32::from(self.cap) {
                let retry_at = if window.spent < self.cap {
                    window.end().min(now.saturating_add(RESERVED_RETRY_SECS))
                } else {
                    window.end()
                };
                return (None, Err(CapRefusal { retry_at }));
            }
            let reserved = CapWindow {
                reserved: window.reserved + 1,
                ..window
            };
            (Some(reserved), Ok(()))
        })
    }

    /// The order a reserved slot was for is being sent: the reservation
    /// becomes an order of the window it goes out in, which already counted
    /// it.
    fn spend(&self, now: u64) {
        self.update(now, |window| {
            let spent = CapWindow {
                spent: window.spent.saturating_add(1),
                reserved: window.reserved.saturating_sub(1),
                ..window
            };
            (Some(spent), ())
        })
    }

    /// Return a reserved slot that was not spent, in whichever window is
    /// current: the reservation was counted there too.
    fn give_back(&self, now: u64) {
        self.update(now, |window| {
            if window.reserved == 0 {
                return (None, ());
            }
            let returned = CapWindow {
                reserved: window.reserved - 1,
                ..window
            };
            (Some(returned), ())
        })
    }

    /// The window as it stands at `now`.
    #[cfg(test)]
    fn window_at(&self, now: u64) -> CapWindow {
        CapWindow::unpack(self.window.load(Ordering::Acquire)).at(cap_seconds(now))
    }
}

/// One issuance job's access to the [`HourlyOrderCap`], handed to the
/// provisioner. Records whether the job sent an order (it spent its slot) or
/// was refused one and until when, so the manager can tell an issued
/// certificate from one that already existed, and a cap refusal from a
/// failure. A slot still reserved when the job ends is given back.
struct JobBudget {
    cap: Arc<HourlyOrderCap>,
    /// The job holds a reserved slot.
    holding: AtomicBool,
    spent: AtomicBool,
    /// When the refused host may try again (epoch seconds), or 0.
    refused_until: AtomicU64,
}

impl JobBudget {
    fn new(cap: Arc<HourlyOrderCap>) -> Self {
        Self {
            cap,
            holding: AtomicBool::new(false),
            spent: AtomicBool::new(false),
            refused_until: AtomicU64::new(0),
        }
    }

    /// The job spent a slot: it sent an order.
    fn sent_order(&self) -> bool {
        self.spent.load(Ordering::Acquire)
    }

    /// When the job needed an order and the cap had no slot left: when the
    /// host may try again.
    fn refused_until(&self) -> Option<u64> {
        match self.refused_until.load(Ordering::Acquire) {
            0 => None,
            until => Some(until),
        }
    }

    /// Release the job's reservation, if it held one: true at most once
    /// per reservation.
    fn release(&self) -> bool {
        self.holding.swap(false, Ordering::AcqRel)
    }
}

impl AcmeOrderBudget for JobBudget {
    fn try_take(&self) -> bool {
        match self.cap.try_take(now_epoch_secs()) {
            Ok(()) => {
                if self.holding.swap(true, Ordering::AcqRel) {
                    // A second reservation without the first spent or given
                    // back: return the first rather than leak it.
                    self.cap.give_back(now_epoch_secs());
                }
                true
            }
            Err(refusal) => {
                self.refused_until
                    .store(refusal.retry_at.max(1), Ordering::Release);
                false
            }
        }
    }

    fn spend(&self) {
        if self.release() {
            self.cap.spend(now_epoch_secs());
            self.spent.store(true, Ordering::Release);
        }
    }

    fn give_back(&self) {
        if self.release() {
            self.cap.give_back(now_epoch_secs());
        }
    }
}

impl Drop for JobBudget {
    /// A job that ends (or is cut off by the issuance timeout) with its slot
    /// still reserved never sent the order: give the slot back.
    fn drop(&mut self) {
        self.give_back();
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

    /// When expired entries were last removed from `state` (epoch seconds).
    last_state_sweep: AtomicU64,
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
            last_state_sweep: AtomicU64::new(now_epoch_secs()),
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

        // `app.203.0.113.7.sslip.io` names the same server as
        // `app.203-0-113-7.sslip.io`. Checks 1 and 2 judge it by the name the
        // zone spells, so it is admitted exactly when that one is; the
        // certificate, and every limit below, is for the name the client asked
        // for (#2475).
        let respelled = temps_config::respelled_in_zone(&self.config.zone, &hostname);
        let name_in_zone = respelled.as_deref().unwrap_or(&hostname);

        // Check 1 — direct subdomain of the configured zone.
        if !self.is_direct_subdomain_of_zone(name_in_zone) {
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
        //
        // A sandbox preview is not routed by the table either. It is exempt
        // only for a port someone with access asked for: the `ws-<id>-<port>`
        // shape alone would let anyone spend the order cap on 65535 names.
        if !self.is_console_host(name_in_zone)
            && !self.route_table.is_preview_cert_host(name_in_zone)
        {
            match self.route_table.resolve_route_for_sni(name_in_zone) {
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
                    manager.sweep_expired_state(manager.current_epoch_secs());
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
        let mut handle = tokio::spawn(async move {
            provisioner
                .provision(&host_for_task, &email, job_budget.as_ref())
                .await
        });

        // Bound the whole attempt: a stuck LE/network call must not hold its
        // concurrency permit forever. On Elapsed we abort the task, so its
        // budget drops and gives back a slot it still reserves (reservations
        // carry over a window rollover, so a detached task would keep one),
        // and record a failure.
        let timeout = std::time::Duration::from_secs(ISSUANCE_TIMEOUT_SECS);
        let outcome = match tokio::time::timeout(timeout, &mut handle).await {
            Ok(joined) => joined,
            Err(_elapsed) => {
                handle.abort();
                // An aborted task stops at its next await; bounded in case it
                // is stuck in a call that never yields.
                let _ = tokio::time::timeout(ABORTED_TASK_DRAIN, handle).await;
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
            Ok(Err(failure)) if budget.refused_until().is_some() => {
                // Nothing was attempted: the hourly order cap is reached. Hold
                // the host until the window that refused it rolls over, or
                // briefly when some of its slots were only reserved (they may
                // come back); one line per host and window, not one per
                // handshake.
                let until = budget
                    .refused_until()
                    .unwrap_or_else(|| self.current_epoch_secs() + RESERVED_RETRY_SECS);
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
                     tried again at retry_at"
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

    /// Remove the per-host entries whose window has passed (an issued marker,
    /// a deferral, an elapsed backoff) at `now`, at most once every
    /// [`STATE_SWEEP_INTERVAL_SECS`]. The gate treats an expired entry as no
    /// entry, so removing it changes nothing but memory: without this, each
    /// host that ever got a certificate kept its marker for the proxy's
    /// lifetime. Runs after an issuance job (control path, never the TLS
    /// callback), so the map holds the hosts handled recently, not every
    /// host ever seen.
    fn sweep_expired_state(&self, now: u64) {
        let last = self.last_state_sweep.load(Ordering::Acquire);
        if now.saturating_sub(last) < STATE_SWEEP_INTERVAL_SECS
            || self
                .last_state_sweep
                .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }
        let before = self.state.len();
        self.state
            .retain(|_, state| Self::held_by(state, now).is_some());
        debug!(
            removed = before.saturating_sub(self.state.len()),
            tracked_hosts = self.state.len(),
            "on-demand cert: removed expired host entries"
        );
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
            // The (fake) order goes out.
            budget.spend();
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

    /// A provisioner that reserves a slot and then never finishes, as an
    /// attempt whose account setup stalls before its order does.
    struct StalledProvisioner;

    #[async_trait]
    impl OnDemandCertProvisioner for StalledProvisioner {
        async fn provision(
            &self,
            _hostname: &str,
            _email: &str,
            budget: &dyn AcmeOrderBudget,
        ) -> Result<(), CertProvisionFailure> {
            assert!(budget.try_take(), "a slot");
            std::future::pending().await
        }

        async fn covered_hostnames(&self, _hostnames: &[String]) -> HashSet<String> {
            HashSet::new()
        }
    }

    /// An attempt cut off by the issuance timeout is cancelled, and its
    /// reserved slot comes back: reservations carry over a rollover, so one
    /// a stalled attempt kept would block every order after it.
    #[tokio::test(start_paused = true)]
    async fn an_attempt_cut_off_by_the_timeout_gives_its_slot_back() {
        let p: Arc<dyn OnDemandCertProvisioner> = Arc::new(StalledProvisioner);
        let mgr = manager_with_cap(
            "1.2.3.4.sslip.io",
            None,
            1,
            empty_route_table(),
            Arc::clone(&p),
        );
        let host = "stalled.1.2.3.4.sslip.io";
        mgr.run_issuance(host.to_string(), p).await;
        assert!(
            matches!(mgr.state_of(host), Some(OnDemandCertState::Failed { .. })),
            "{:?}",
            mgr.state_of(host)
        );
        assert_eq!(
            mgr.order_cap.window_at(now_epoch_secs()).reserved,
            0,
            "the timed-out attempt still holds its slot"
        );
        assert!(mgr.order_cap.try_take(now_epoch_secs()).is_ok());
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
                    direct: None,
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
        u32::from(mgr.order_cap.window_at(now_epoch_secs()).spent)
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

    /// A preview has no route. Only the port someone with access asked for is
    /// admitted: the same sandbox's other ports are names a stranger can make
    /// up, and none of them may spend an order.
    #[tokio::test]
    async fn test_gate_accepts_only_the_preview_port_that_was_asked_for() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        rt.insert_preview_cert_host_for_test("ws-0123456789abcdef-3000.1.2.3.4.sslip.io");
        let mgr = manager_with("1.2.3.4.sslip.io", rt, p);

        for made_up in [
            "ws-0123456789abcdef-3001.1.2.3.4.sslip.io",
            "ws-fedcba9876543210-3000.1.2.3.4.sslip.io",
        ] {
            assert_eq!(
                mgr.try_enqueue(made_up, ip()),
                EnqueueOutcome::SkippedNoRoute
            );
            assert!(mgr.state_of(made_up).is_none(), "{made_up} left state");
        }
        assert_eq!(
            mgr.try_enqueue("ws-0123456789abcdef-3000.1.2.3.4.sslip.io", ip()),
            EnqueueOutcome::Enqueued
        );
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

    /// #2475: with the zone spelled `1-2-3-4.sslip.io`, the same names
    /// spelled `1.2.3.4` reach this server too. They get a certificate of
    /// their own, for exactly the names that get one in the zone's spelling.
    #[tokio::test]
    async fn the_other_spelling_of_the_address_is_admitted_like_the_zones_own() {
        for (zone, other) in [
            ("1-2-3-4.sslip.io", "1.2.3.4.sslip.io"),
            ("1.2.3.4.sslip.io", "1-2-3-4.sslip.io"),
        ] {
            let (p, calls) = fake(true);
            let rt = empty_route_table();
            rt.insert_route_for_test(&format!("myapp.{zone}"), route(true));
            rt.insert_route_for_test(&format!("myapp-d42.{zone}"), route(false));
            let mgr = manager_with_console(zone, Some(&format!("console.{zone}")), rt, p);

            for host in ["myapp", "console"] {
                let host = format!("{host}.{other}");
                assert_eq!(mgr.try_enqueue(&host, ip()), EnqueueOutcome::Enqueued);
                wait_for_state(&mgr, &host, |s| {
                    matches!(s, OnDemandCertState::Issued { .. })
                })
                .await;
            }
            // The order is for the name the client sent, not the zone's.
            let mut issued = calls.lock().unwrap().clone();
            issued.sort();
            assert_eq!(
                issued,
                [format!("console.{other}"), format!("myapp.{other}")]
            );
            assert_eq!(orders_spent(&mgr), 2, "they count against the cap");

            // No route, or one that never gets a certificate.
            for host in ["ghost", "myapp-d42"] {
                assert_eq!(
                    mgr.try_enqueue(&format!("{host}.{other}"), ip()),
                    EnqueueOutcome::SkippedNoRoute,
                    "{host}.{other}"
                );
            }
            // Another server's address is out of the zone however it is spelled.
            for host in ["myapp.1.2.3.5.sslip.io", "myapp.1-2-3-5.sslip.io"] {
                assert_eq!(mgr.try_enqueue(host, ip()), EnqueueOutcome::SkippedGate);
            }
        }
    }

    /// `app-1.1.2.3.4.sslip.io` is the address 1.1.2.3: an order for it could
    /// only fail, so a forged SNI must not cause one.
    #[tokio::test]
    async fn a_name_that_resolves_to_another_address_is_not_admitted() {
        let (p, _) = fake(true);
        let rt = empty_route_table();
        rt.insert_route_for_test("app-1.1-2-3-4.sslip.io", route(true));
        let mgr = manager_with("1-2-3-4.sslip.io", rt, p);
        assert_eq!(
            mgr.try_enqueue("app-1.1.2.3.4.sslip.io", ip()),
            EnqueueOutcome::SkippedGate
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

    /// After a restart, a host whose stored attempt was abandoned (the
    /// process that ran it is gone) is held only until that attempt could
    /// have timed out, then retried: nothing is left to clear the hold.
    #[tokio::test]
    async fn a_host_seeded_from_an_abandoned_attempt_is_retried_once_it_could_have_timed_out() {
        let host = "myapp.1.2.3.4.sslip.io";
        let now = now_epoch_secs();
        let run = |updated: u64| async move {
            let (p, _) = fake(true);
            let rt = empty_route_table();
            rt.insert_route_for_test(host, route(true));
            let mgr = manager_with("1.2.3.4.sslip.io", rt, p);
            mgr.seed_state(vec![(
                host.to_string(),
                OnDemandCertState::Failed {
                    backoff_until_epoch: attempt_may_run_until(updated),
                },
            )]);
            mgr.try_enqueue(host, ip())
        };

        // Updated just now: an attempt may still be running somewhere.
        assert_eq!(run(now).await, EnqueueOutcome::SkippedBackoff);
        // Updated longer ago than a timeout plus the drain: nothing runs.
        let stale = now - (ISSUANCE_TIMEOUT_SECS + ABORTED_TASK_DRAIN.as_secs() + 1);
        assert_eq!(run(stale).await, EnqueueOutcome::Enqueued);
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
                until_epoch: mgr.order_cap.window_at(now_epoch_secs()).end()
            },
            "every slot was spent: held until the window rolls over"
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

    /// With the window expired, workers taking at once roll it over once:
    /// exactly `cap` of them get a slot.
    #[test]
    fn workers_rolling_the_window_over_at_once_never_pass_the_cap() {
        for trial in 0..2_000 {
            let cap = HourlyOrderCap::new(1, 1_000);
            let now = 1_000 + HOURLY_WINDOW_SECS;
            let barrier = std::sync::Barrier::new(8);
            let taken = std::thread::scope(|scope| {
                let workers: Vec<_> = (0..8)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            cap.try_take(now).is_ok()
                        })
                    })
                    .collect();
                workers
                    .into_iter()
                    .map(|w| w.join().expect("worker"))
                    .filter(|took| *took)
                    .count()
            });
            assert_eq!(taken, 1, "trial {trial}: a cap of one gave {taken} slots");
        }
    }

    /// A cap above what the counter holds is enforced as that maximum, not
    /// wrapped or dropped to something lower: 65,535 slots are taken, then
    /// the next is refused. The cap that fits is enforced as configured.
    #[test]
    fn a_cap_above_the_counter_range_is_enforced_as_the_maximum() {
        let cap = HourlyOrderCap::new(MAX_HOURLY_CAP + 1, 1_000);
        assert_eq!(u32::from(cap.cap), MAX_HOURLY_CAP);
        for _ in 0..MAX_HOURLY_CAP {
            assert!(cap.try_take(1_000).is_ok());
        }
        assert!(cap.try_take(1_000).is_err());

        let exact = HourlyOrderCap::new(MAX_HOURLY_CAP, 1_000);
        assert_eq!(u32::from(exact.cap), MAX_HOURLY_CAP);
        let small = HourlyOrderCap::new(25, 1_000);
        assert_eq!(small.cap, 25);
    }

    /// An attempt recorded at `t` may still be running until its timeout and
    /// the abort's drain have passed, and not a second longer.
    #[test]
    fn an_attempt_may_run_until_its_timeout_and_the_abort_drain_pass() {
        assert_eq!(
            attempt_may_run_until(1_000),
            1_000 + ISSUANCE_TIMEOUT_SECS + ABORTED_TASK_DRAIN.as_secs()
        );
        assert_eq!(attempt_may_run_until(u64::MAX), u64::MAX);
    }

    /// A slot reserved before a rollover and spent after it is counted in
    /// the new window from the rollover on: the orders sent in a window
    /// never pass the cap, however the reservation crossed the boundary.
    #[test]
    fn a_reservation_that_crosses_a_rollover_is_counted_in_the_new_window() {
        let cap = HourlyOrderCap::new(1, 1_000);
        cap.try_take(4_599).expect("a slot");
        let rolled = 1_000 + HOURLY_WINDOW_SECS;
        if cap.try_take(rolled).is_ok() {
            cap.spend(rolled);
        }
        cap.spend(rolled + 1);
        let window = cap.window_at(rolled + 1);
        assert_eq!(
            (window.spent, window.reserved),
            (1, 0),
            "a cap of one sent {} orders in one window",
            window.spent
        );
    }

    /// A slot reserved before a rollover, given back or spent while another
    /// worker takes a slot in the new window: the new window never holds
    /// more than the cap, in orders sent and slots reserved together.
    #[test]
    fn a_refund_or_spend_racing_a_rollover_never_passes_the_cap() {
        for trial in 0..20_000 {
            let spend = trial % 2 == 0;
            let cap = HourlyOrderCap::new(1, 1_000);
            cap.try_take(1_000).expect("a slot");
            let next = 1_000 + HOURLY_WINDOW_SECS;
            let barrier = std::sync::Barrier::new(2);
            let took = std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    if spend {
                        cap.spend(next);
                    } else {
                        cap.give_back(next);
                    }
                });
                let taker = scope.spawn(|| {
                    barrier.wait();
                    cap.try_take(next).is_ok()
                });
                taker.join().expect("taker")
            });
            let window = cap.window_at(next);
            assert!(
                window.spent + window.reserved <= 1,
                "trial {trial}: a cap of one holds {window:?}"
            );
            assert_eq!(
                (window.spent, window.reserved),
                match (spend, took) {
                    (true, false) => (1, 0),
                    (false, true) => (0, 1),
                    (false, false) => (0, 0),
                    (true, true) => unreachable!("trial {trial}: two slots in a cap of one"),
                },
                "trial {trial}"
            );
        }
    }

    /// A slot given back frees one slot, once, in whichever window is
    /// current, and never takes the count below zero.
    #[test]
    fn a_slot_given_back_frees_one_slot_and_never_below_zero() {
        let cap = HourlyOrderCap::new(1, 1_000);
        cap.try_take(1_000).expect("a slot");
        assert!(cap.try_take(1_001).is_err(), "the cap is one");
        cap.give_back(1_001);
        assert_eq!(cap.try_take(1_002), Ok(()), "given back");

        // The window rolls over: the reservation is still counted until it
        // is given back.
        let rolled = 1_000 + HOURLY_WINDOW_SECS;
        assert!(cap.try_take(rolled).is_err(), "still reserved");
        cap.give_back(rolled);
        assert_eq!(cap.try_take(rolled), Ok(()), "given back in the new window");
        cap.give_back(rolled);
        cap.give_back(rolled);
        assert_eq!(cap.window_at(rolled).reserved, 0, "never below zero");
    }

    /// A spent slot stays spent, and an order sent after its window rolled
    /// over counts in the window it went out in.
    #[test]
    fn a_spent_slot_is_counted_where_its_order_went_out() {
        let cap = HourlyOrderCap::new(2, 1_000);
        cap.try_take(1_000).expect("a slot");
        cap.spend(1_001);
        cap.give_back(1_001);
        let now = cap.window_at(1_001);
        assert_eq!((now.spent, now.reserved), (1, 0));

        cap.try_take(1_002).expect("a slot");
        let rolled = 1_000 + HOURLY_WINDOW_SECS;
        cap.spend(rolled);
        let next = cap.window_at(rolled);
        assert_eq!(
            (next.start, next.spent, next.reserved),
            (cap_seconds(rolled), 1, 0)
        );
    }

    /// The cap refuses with the end of the window that refused it when its
    /// slots are spent, and with a short retry when some are only reserved:
    /// a reservation given back must not leave the host waiting an hour.
    #[test]
    fn a_refusal_says_when_to_try_again() {
        let cap = HourlyOrderCap::new(2, 1_000);
        cap.try_take(1_000).expect("a slot");
        cap.spend(1_000);
        cap.try_take(1_010).expect("a slot");
        assert_eq!(
            cap.try_take(1_020),
            Err(CapRefusal {
                retry_at: 1_020 + RESERVED_RETRY_SECS
            }),
            "one slot is only reserved"
        );
        cap.give_back(1_030);
        assert!(
            cap.try_take(1_030 + RESERVED_RETRY_SECS).is_ok(),
            "it came back"
        );

        let full = HourlyOrderCap::new(1, 1_000);
        full.try_take(1_000).expect("a slot");
        full.spend(1_000);
        assert_eq!(
            full.try_take(4_500),
            Err(CapRefusal {
                retry_at: 1_000 + HOURLY_WINDOW_SECS
            }),
            "every slot spent: the end of this window"
        );
        // Near the end of a window with a reservation, never past its end.
        let late = HourlyOrderCap::new(1, 1_000);
        late.try_take(4_590).expect("a slot");
        assert_eq!(
            late.try_take(4_595),
            Err(CapRefusal {
                retry_at: 1_000 + HOURLY_WINDOW_SECS
            })
        );
    }

    /// A job records the deadline of the window that refused it, not of
    /// whichever window is current when the manager reads it; and a job
    /// that ends with its slot still reserved gives it back.
    #[test]
    fn a_job_keeps_its_refusal_deadline_and_returns_an_unspent_slot() {
        let now = now_epoch_secs();
        let cap = Arc::new(HourlyOrderCap::new(1, now));
        cap.try_take(now).expect("a slot");
        cap.spend(now);
        let refused = JobBudget::new(Arc::clone(&cap));
        assert!(!refused.try_take());
        let deadline = refused.refused_until().expect("refused");
        assert_eq!(deadline, cap.window_at(now).end());
        // Another worker rolls the window over before the manager reads it.
        cap.try_take(now + HOURLY_WINDOW_SECS)
            .expect("the next window");
        assert_eq!(refused.refused_until(), Some(deadline));
        assert!(!refused.sent_order());

        let cap = Arc::new(HourlyOrderCap::new(1, now));
        {
            let job = JobBudget::new(Arc::clone(&cap));
            assert!(job.try_take());
            assert!(!JobBudget::new(Arc::clone(&cap)).try_take(), "reserved");
        }
        assert_eq!(cap.window_at(now).reserved, 0, "given back on drop");
        let job = JobBudget::new(Arc::clone(&cap));
        assert!(job.try_take());
        job.spend();
        drop(job);
        let window = cap.window_at(now);
        assert_eq!(
            (window.spent, window.reserved),
            (1, 0),
            "a spent slot stays spent"
        );
    }

    /// Expired entries (issued markers, deferrals, elapsed backoffs) are
    /// removed after a job, at most once per interval; live ones stay.
    #[tokio::test]
    async fn expired_host_entries_are_removed() {
        let (p, _) = fake(true);
        let mgr = manager_with("1.2.3.4.sslip.io", empty_route_table(), p);
        let now = now_epoch_secs() + STATE_SWEEP_INTERVAL_SECS;
        let host = |h: &str| format!("{h}.1.2.3.4.sslip.io");
        mgr.seed_state(vec![
            (
                host("issued"),
                OnDemandCertState::Issued {
                    until_epoch: now - 1,
                },
            ),
            (
                host("deferred"),
                OnDemandCertState::Deferred { until_epoch: now },
            ),
            (
                host("failed"),
                OnDemandCertState::Failed {
                    backoff_until_epoch: now - 10,
                },
            ),
            (
                host("live"),
                OnDemandCertState::Issued {
                    until_epoch: now + 60,
                },
            ),
            (
                host("backoff"),
                OnDemandCertState::Failed {
                    backoff_until_epoch: now + 60,
                },
            ),
            (host("pending"), OnDemandCertState::Pending),
            (host("issuing"), OnDemandCertState::Issuing),
        ]);
        mgr.sweep_expired_state(now);
        let mut left: Vec<String> = mgr.state.iter().map(|e| e.key().clone()).collect();
        left.sort();
        assert_eq!(
            left,
            ["backoff", "issuing", "live", "pending"].map(host).to_vec()
        );

        // Not again within the interval.
        mgr.seed_state(vec![(
            host("issued"),
            OnDemandCertState::Issued {
                until_epoch: now - 1,
            },
        )]);
        mgr.sweep_expired_state(now + 1);
        assert!(mgr.state_of(&host("issued")).is_some());
        mgr.sweep_expired_state(now + STATE_SWEEP_INTERVAL_SECS);
        assert!(mgr.state_of(&host("issued")).is_none());
    }
}
