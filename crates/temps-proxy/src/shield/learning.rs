// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Fleet learning (ADR 066, D9 and I9): what one ingress saw counts on every
//! ingress.
//!
//! Every [`PROMOTE_INTERVAL`], while `shield.share_observations` is on, one
//! control plane (a transaction-scoped advisory lock picks it) reads the
//! last [`WINDOW`] of `shield_events`, from ClickHouse when it is configured
//! and from Postgres otherwise, and upserts `shield_observed`:
//!
//! | Evidence in the last hour | Proposed | For |
//! |---|---|---|
//! | 1 or more exploit hits from an address | address → `block` | 7 days |
//! | 3 or more failed or abandoned challenges from an address | address → `challenge` | 24 hours |
//! | One JA4 with exploit hits from 20 or more addresses, not a browser's | fingerprint → `challenge` | 24 hours |
//!
//! Learning only proposes: a row is `pending` until an instance admin
//! approves or rejects it, and only approved rows go into a snapshot,
//! together with the pending ones [`super::auto_ban`] banned for a while when
//! the operator turned that on.
//!
//! An exploit hit is any event with a signature (D8), probes for leaked
//! secrets included. A challenge is abandoned when no solution followed it
//! from the same address within [`ABANDONED_AFTER`]. Only the address or
//! fingerprint and a short reason are stored, never a path or a host.
//!
//! The rules are [`promotions`], a pure function of per-subject aggregates;
//! the SQL only counts. Every pass then runs the compiler, which builds a new
//! snapshot revision if the approved rows or the operator's rules changed,
//! so an approved proposal applies on every ingress within about a minute.
//!
//! Every [`PRUNE_INTERVAL`], under its own lock, expired observed rows,
//! Postgres events older than [`EVENT_RETENTION`], snapshot revisions past
//! the [`KEEP_SNAPSHOTS`] newest and expired `challenge_sessions` are
//! deleted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::Utc;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, Statement,
    TransactionTrait,
};
use serde::{Deserialize, Serialize};
use temps_config::{ShieldAutoBanSettings, ShieldSettings};
use temps_core::{AuditLogger, AuditOperation};
use temps_shield::{browsers, signatures, ListVerdict};
use tracing::{debug, error, info, warn};

use super::auto_ban::{self, Ban, Offence, Protected};
use super::sources::{ShieldSources, SourceError, KEEP_SNAPSHOTS};

pub const PROMOTE_INTERVAL: Duration = Duration::from_secs(30);
pub const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How far back the evidence for a promotion reaches.
pub const WINDOW: Duration = Duration::from_secs(60 * 60);
/// A challenge with no solution from the same address this long after it
/// was served was abandoned.
pub const ABANDONED_AFTER: Duration = Duration::from_secs(5 * 60);
pub const EXPLOIT_BLOCK_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
pub const CHALLENGE_FAILURES: u64 = 3;
pub const CHALLENGE_FOR: Duration = Duration::from_secs(24 * 60 * 60);
pub const FINGERPRINT_ADDRESSES: u64 = 20;
pub const FINGERPRINT_FOR: Duration = Duration::from_secs(24 * 60 * 60);
/// How long the Postgres `shield_events` table keeps a row. ClickHouse
/// keeps its own for 30 days by TTL.
pub const EVENT_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// A promote pass, events query included, is abandoned after this, so the
/// lock and its connection are never held into the next pass.
const PASS_TIMEOUT: Duration = Duration::from_secs(25);
const PRUNE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Most addresses one pass promotes: those with an exploit attempt first,
/// then the most signature hits. A probe for leaked secrets is no exploit
/// attempt, so a flood of probing addresses that fills a pass does not keep
/// out the address that sent one exploit, and with it its proposal and ban.
const MAX_ADDRESSES: i64 = 10_000;
/// Most fingerprints one pass considers, the most addresses first.
const MAX_FINGERPRINTS: i64 = 100;
/// Most (fingerprint, address) pairs read for those fingerprints.
const MAX_SIGHTINGS: i64 = 50_000;
/// Most stored rows read to tell new evidence from what was counted.
const MAX_STORED: i64 = 200_000;
/// Timestamps of issued and solved challenges kept per address in
/// ClickHouse; far more than the threshold needs.
const MAX_CHALLENGES_PER_ADDRESS: u32 = 1_000;
const UPSERT_CHUNK: usize = 500;
const PRUNE_BATCH: i64 = 5_000;
/// At most this many batches per prune, a million rows; the rest wait an
/// hour rather than keep the job running.
const MAX_PRUNE_BATCHES: usize = 200;
const PROMOTE_LOCK: &str = "temps_shield_promote";
const PRUNE_LOCK: &str = "temps_shield_prune";
/// `shield_observed.subject` is a `VARCHAR(64)`.
const MAX_SUBJECT_CHARS: usize = 64;
const MAX_REASON_CHARS: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum LearningError {
    #[error("database: {0}")]
    Database(#[from] DbErr),
    #[error("ClickHouse shield_events {operation}: {reason}")]
    ClickHouse {
        operation: &'static str,
        reason: String,
    },
    #[error("could not read the platform Shield settings: {0}")]
    Settings(String),
    #[error("compile: {0}")]
    Compile(#[from] SourceError),
    #[error("Shield {job} took longer than {secs} s and was abandoned")]
    Timeout { job: &'static str, secs: u64 },
    #[error("Shield {job} stopped before it finished: {reason}")]
    Interrupted { job: &'static str, reason: String },
}

/// Where the events are: the same choice the request-log storage makes.
pub enum EvidenceStore {
    Postgres,
    ClickHouse(Box<::clickhouse::Client>),
}

impl EvidenceStore {
    /// ClickHouse when `TEMPS_CLICKHOUSE_*` is configured, else Postgres.
    pub fn from_config(
        config: &temps_config::ServerConfig,
        compression: temps_clickhouse::ClickHouseCompression,
    ) -> Self {
        if !config.is_clickhouse_enabled() {
            return Self::Postgres;
        }
        Self::ClickHouse(Box::new(temps_clickhouse::build_client(
            config.clickhouse_url.as_deref().unwrap_or_default(),
            config.clickhouse_database.as_deref().unwrap_or_default(),
            config.clickhouse_user.as_deref().unwrap_or_default(),
            config.clickhouse_password.as_deref().unwrap_or_default(),
            compression,
        )))
    }
}

/// What `shield_observed.kind` holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObservedKind {
    Ip,
    Ja4,
}

impl ObservedKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ip => "ip",
            Self::Ja4 => "ja4",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "ip" => Some(Self::Ip),
            "ja4" => Some(Self::Ja4),
            _ => None,
        }
    }
}

/// What the window's events say about one address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressEvidence {
    pub ip: IpAddr,
    pub exploits: u64,
    /// The newest exploit signature, as events record it (`CVE-…` or the
    /// signature id).
    pub signature: Option<String>,
    pub failed_challenges: u64,
    pub abandoned_challenges: u64,
    /// Evidence events newer than the stored row's `last_seen`: what this
    /// pass adds to `hits`.
    pub new_hits: u64,
    /// Unix milliseconds of the oldest and newest evidence event.
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
}

/// One address seen with one fingerprint in the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sighting {
    pub ja4: String,
    pub ip: IpAddr,
    pub exploits: u64,
    /// Exploit events newer than the fingerprint row's `last_seen`.
    pub new_exploits: u64,
    /// The address solved a challenge with this fingerprint.
    pub solved: bool,
    /// A User-Agent the address sent with this fingerprint in a request
    /// that was not an exploit.
    pub user_agent: Option<String>,
    pub signature: Option<String>,
    /// Unix milliseconds of its oldest and newest exploit event.
    pub first_seen_ms: Option<i64>,
    pub last_seen_ms: Option<i64>,
}

/// What the window's events say about one fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FingerprintEvidence {
    pub ja4: String,
    /// Addresses that sent an exploit with it.
    pub exploit_addresses: u64,
    /// Addresses with no exploit hit that sent it with a User-Agent that
    /// claims a browser.
    pub browser_addresses: u64,
    /// Addresses that solved a challenge with it: only a browser runs the
    /// challenge page.
    pub solvers: u64,
    pub signature: Option<String>,
    pub new_hits: u64,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
}

/// Fold the sightings of each fingerprint into its evidence.
pub fn fingerprints(sightings: &[Sighting]) -> Vec<FingerprintEvidence> {
    let mut by_ja4: BTreeMap<&str, Vec<&Sighting>> = BTreeMap::new();
    for sighting in sightings {
        by_ja4.entry(&sighting.ja4).or_default().push(sighting);
    }
    by_ja4
        .into_iter()
        .map(|(ja4, sightings)| {
            let exploiting: Vec<&&Sighting> = sightings.iter().filter(|s| s.exploits > 0).collect();
            let exploit_ips: HashSet<IpAddr> = exploiting.iter().map(|s| s.ip).collect();
            let browser_ips: HashSet<IpAddr> = sightings
                .iter()
                .filter(|s| !exploit_ips.contains(&s.ip))
                .filter(|s| {
                    s.user_agent
                        .as_deref()
                        .is_some_and(|ua| browsers::claimed_browser(ua).is_some())
                })
                .map(|s| s.ip)
                .collect();
            let solver_ips: HashSet<IpAddr> = sightings
                .iter()
                .filter(|s| s.solved)
                .map(|s| s.ip)
                .collect();
            let newest = exploiting
                .iter()
                .filter(|s| s.signature.is_some())
                .max_by_key(|s| s.last_seen_ms);
            FingerprintEvidence {
                ja4: ja4.to_string(),
                exploit_addresses: exploit_ips.len() as u64,
                browser_addresses: browser_ips.len() as u64,
                solvers: solver_ips.len() as u64,
                signature: newest.and_then(|s| s.signature.clone()),
                new_hits: exploiting.iter().map(|s| s.new_exploits).sum(),
                first_seen_ms: exploiting
                    .iter()
                    .filter_map(|s| s.first_seen_ms)
                    .min()
                    .unwrap_or(0),
                last_seen_ms: exploiting
                    .iter()
                    .filter_map(|s| s.last_seen_ms)
                    .max()
                    .unwrap_or(0),
            }
        })
        .collect()
}

/// One row to upsert into `shield_observed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Promotion {
    pub kind: ObservedKind,
    /// The address, exactly (no network), or the fingerprint.
    pub subject: String,
    /// `Block` or `Challenge`.
    pub verdict: ListVerdict,
    pub reason: String,
    pub hits: u64,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    /// The newest evidence plus the rule's duration, so a pass that finds
    /// nothing new leaves the row as it was.
    pub expires_at_ms: i64,
}

/// What D9 promotes from the window's evidence: one row per subject, the
/// strongest rule winning.
pub fn promotions(
    addresses: &[AddressEvidence],
    fingerprints: &[FingerprintEvidence],
) -> Vec<Promotion> {
    let mut promoted: BTreeMap<(ObservedKind, String), Promotion> = BTreeMap::new();
    let mut keep = |promotion: Promotion| {
        let key = (promotion.kind, promotion.subject.clone());
        match promoted.get_mut(&key) {
            // The same address written two ways by different ingresses.
            Some(existing) => {
                let hits = existing.hits + promotion.hits;
                if promotion.verdict > existing.verdict
                    || (promotion.verdict == existing.verdict
                        && promotion.expires_at_ms > existing.expires_at_ms)
                {
                    *existing = promotion;
                }
                existing.hits = hits;
            }
            None => {
                promoted.insert(key, promotion);
            }
        }
    };
    for evidence in addresses {
        let subject = evidence.ip.to_canonical().to_string();
        let promotion = |verdict, reason: String, ttl: Duration| Promotion {
            kind: ObservedKind::Ip,
            subject: subject.clone(),
            verdict,
            reason: bounded(&reason),
            hits: evidence.new_hits,
            first_seen_ms: evidence.first_seen_ms,
            last_seen_ms: evidence.last_seen_ms,
            expires_at_ms: expiry(evidence.last_seen_ms, ttl),
        };
        let challenges = evidence.failed_challenges + evidence.abandoned_challenges;
        if evidence.exploits > 0 {
            keep(promotion(
                ListVerdict::Block,
                signature_reason(evidence.signature.as_deref()),
                EXPLOIT_BLOCK_FOR,
            ));
        } else if challenges >= CHALLENGE_FAILURES {
            keep(promotion(
                ListVerdict::Challenge,
                format!("{challenges} failed challenges"),
                CHALLENGE_FOR,
            ));
        }
    }
    for evidence in fingerprints {
        let eligible = evidence.exploit_addresses >= FINGERPRINT_ADDRESSES
            && evidence.ja4.chars().count() <= MAX_SUBJECT_CHARS
            && !evidence.ja4.is_empty()
            && !is_browser(evidence);
        if !eligible {
            continue;
        }
        keep(Promotion {
            kind: ObservedKind::Ja4,
            subject: evidence.ja4.clone(),
            verdict: ListVerdict::Challenge,
            reason: bounded(&format!(
                "{} from {} addresses",
                signature_reason(evidence.signature.as_deref()),
                evidence.exploit_addresses
            )),
            hits: evidence.new_hits,
            first_seen_ms: evidence.first_seen_ms,
            last_seen_ms: evidence.last_seen_ms,
            expires_at_ms: expiry(evidence.last_seen_ms, FINGERPRINT_FOR),
        });
    }
    promoted.into_values().collect()
}

/// A fingerprint browsers use is never promoted, however many scanners
/// copy it. The crate's browser list is short, so this also refuses one
/// that any address without exploit hits sent with a User-Agent claiming
/// a browser, or that solved a challenge with, in the window.
fn is_browser(evidence: &FingerprintEvidence) -> bool {
    browsers::is_known_browser(&evidence.ja4)
        || evidence.browser_addresses > 0
        || evidence.solvers > 0
}

/// "exploit CVE-2021-41773", or "probe secrets-probe" for a signature that
/// only looks for something to exploit.
fn signature_reason(signature: Option<&str>) -> String {
    let Some(signature) = signature.filter(|s| !s.is_empty()) else {
        return "exploit".to_string();
    };
    let recon = signatures::SIGNATURES
        .iter()
        .find(|known| known.cve.unwrap_or(known.id) == signature)
        .is_some_and(|known| known.recon());
    if recon {
        format!("probe {signature}")
    } else {
        format!("exploit {signature}")
    }
}

fn bounded(text: &str) -> String {
    text.chars().take(MAX_REASON_CHARS).collect()
}

fn expiry(last_seen_ms: i64, ttl: Duration) -> i64 {
    last_seen_ms.saturating_add(i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX))
}

/// A `shield_observed` row seen within the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub verdict: ListVerdict,
    pub last_seen_ms: i64,
    pub expires_at_ms: i64,
}

/// Whether upserting `promotion` would change the row: something new was
/// seen, or the verdict or expiry grows. In the steady state of a long
/// attack every pass finds the same evidence, and writes nothing.
pub fn needs_write(promotion: &Promotion, stored: Option<&Stored>) -> bool {
    match stored {
        None => true,
        Some(stored) => {
            promotion.hits > 0
                || promotion.verdict > stored.verdict
                || promotion.expires_at_ms > stored.expires_at_ms
        }
    }
}

/// What one promote pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Promoted {
    pub addresses: usize,
    pub fingerprints: usize,
    /// Rows inserted or updated.
    pub written: usize,
}

/// What one prune pass deleted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pruned {
    pub observed: u64,
    pub events: u64,
    pub snapshots: u64,
    pub challenge_sessions: u64,
}

/// The settings one pass runs with.
#[derive(Debug, Clone, Default)]
struct PassSettings {
    shield: ShieldSettings,
    trusted_proxies: Vec<String>,
}

async fn record_bans(audit: Option<&dyn AuditLogger>, bans: &[Ban]) {
    let Some(audit) = audit else {
        warn!(
            banned = bans.len(),
            "Automatic Shield bans were not audited: no audit log"
        );
        return;
    };
    // The bans already apply; a failed audit entry is reported, not fatal.
    if let Err(e) = audit.create_audit_log(&AutoBanAudit { bans }).await {
        error!(banned = bans.len(), error = %e, "Failed to audit automatic Shield bans");
    }
}

/// The audit record of one pass's automatic bans: the platform is the actor.
#[derive(Debug, Serialize)]
struct AutoBanAudit<'a> {
    bans: &'a [Ban],
}

impl AuditOperation for AutoBanAudit<'_> {
    fn operation_type(&self) -> String {
        "SHIELD_ADDRESSES_BANNED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        "temps-shield"
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

pub struct ShieldLearning {
    db: Arc<DatabaseConnection>,
    events: EvidenceStore,
    sources: Arc<ShieldSources>,
    config: Option<Arc<temps_config::ConfigService>>,
    /// Set once every plugin has registered; the first pass is a minute
    /// after start.
    audit: OnceLock<Arc<dyn AuditLogger>>,
}

impl ShieldLearning {
    pub fn new(
        db: Arc<DatabaseConnection>,
        events: EvidenceStore,
        sources: Arc<ShieldSources>,
    ) -> Self {
        Self {
            db,
            events,
            sources,
            config: None,
            audit: OnceLock::new(),
        }
    }

    /// Where automatic bans are recorded. The first logger set stays.
    pub fn set_audit_logger(&self, audit: Arc<dyn AuditLogger>) {
        let _ = self.audit.set(audit);
    }

    /// Read the platform's Shield settings from `config`; without it their
    /// defaults apply (learning on, automatic bans off).
    pub fn with_config(mut self, config: Arc<temps_config::ConfigService>) -> Self {
        self.config = Some(config);
        self
    }

    /// Promote every [`PROMOTE_INTERVAL`] and prune every
    /// [`PRUNE_INTERVAL`] on the current runtime, both first a minute after
    /// start. Like the source jobs, the task lives as long as the runtime.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let start = tokio::time::Instant::now() + Duration::from_secs(60);
            let mut promote = tokio::time::interval_at(start, PROMOTE_INTERVAL);
            promote.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut prune = tokio::time::interval_at(start, PRUNE_INTERVAL);
            prune.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut failures: u64 = 0;
            loop {
                tokio::select! {
                    _ = promote.tick() => {
                        match self.promote_and_compile().await {
                            Ok(()) => failures = 0,
                            Err(e) => {
                                failures += 1;
                                // First failure, then every ten minutes.
                                if failures == 1 || failures.is_multiple_of(20) {
                                    warn!(failed_passes = failures, error = %e, "Shield promotion failed; trying again");
                                }
                            }
                        }
                    }
                    _ = prune.tick() => {
                        match tokio::time::timeout(PRUNE_TIMEOUT, self.prune()).await {
                            Ok(Ok(Some(pruned))) => debug!(?pruned, "Shield tables pruned"),
                            Ok(Ok(None)) => {}
                            Ok(Err(e)) => warn!(error = %e, "Shield prune failed; trying again in an hour"),
                            Err(_) => warn!(secs = PRUNE_TIMEOUT.as_secs(), "Shield prune timed out; trying again in an hour"),
                        }
                    }
                }
            }
        })
    }

    /// One pass: end the automatic bans if they are off, promote and ban if
    /// sharing is on, then compile, which picks up the operator's rule
    /// changes too.
    async fn promote_and_compile(&self) -> Result<(), LearningError> {
        let settings = self.settings().await?;
        self.pass(&settings).await
    }

    /// What is turned off stops whatever else the pass cannot do: with the
    /// evidence store down or promotion timing out, the bans still end and
    /// the snapshot without them is still compiled.
    async fn pass(&self, settings: &PassSettings) -> Result<(), LearningError> {
        let auto_ban = &settings.shield.auto_ban;
        if !auto_ban.enabled {
            tokio::time::timeout(PASS_TIMEOUT, self.ban(auto_ban, &[]))
                .await
                .map_err(|_| LearningError::Timeout {
                    job: "ending automatic bans",
                    secs: PASS_TIMEOUT.as_secs(),
                })??;
        }
        let learned = if settings.shield.share_observations {
            self.learn(settings).await
        } else {
            Ok(())
        };
        let compiled = self.sources.compile().await;
        learned?;
        if let Some(revision) = compiled? {
            info!(revision, "Shield snapshot compiled");
        }
        Ok(())
    }

    /// Promote what the window's evidence shows, then ban on it.
    async fn learn(&self, settings: &PassSettings) -> Result<(), LearningError> {
        let promoted = tokio::time::timeout(PASS_TIMEOUT, self.promote())
            .await
            .map_err(|_| LearningError::Timeout {
                job: "promotion",
                secs: PASS_TIMEOUT.as_secs(),
            })??;
        if let Some(promoted) = promoted.filter(|p| p.written > 0) {
            info!(
                addresses = promoted.addresses,
                fingerprints = promoted.fingerprints,
                written = promoted.written,
                "Shield observations promoted"
            );
        }
        if settings.shield.auto_ban.enabled {
            tokio::time::timeout(
                PASS_TIMEOUT,
                self.ban(&settings.shield.auto_ban, &settings.trusted_proxies),
            )
            .await
            .map_err(|_| LearningError::Timeout {
                job: "automatic banning",
                secs: PASS_TIMEOUT.as_secs(),
            })??;
        }
        Ok(())
    }

    async fn settings(&self) -> Result<PassSettings, LearningError> {
        let Some(config) = &self.config else {
            return Ok(PassSettings::default());
        };
        let settings = config
            .get_settings()
            .await
            .map_err(|e| LearningError::Settings(e.to_string()))?;
        Ok(PassSettings {
            shield: settings.shield,
            trusted_proxies: settings.trusted_proxy_cidrs,
        })
    }

    /// Ban the pending addresses whose latest events earn it, or, with
    /// automatic bans off, end those still running. Returns the bans made;
    /// `None` when another control plane holds the lock.
    ///
    /// What to ban is read on no transaction and under no lock: the evidence
    /// store can be slow, and a lock held meanwhile would stall the other
    /// control plane, a held connection the pool. Only the write takes the
    /// lock, and it leaves alone a row that changed since it was read.
    pub async fn ban(
        &self,
        settings: &ShieldAutoBanSettings,
        trusted_proxies: &[String],
    ) -> Result<Option<Vec<Ban>>, LearningError> {
        if !settings.enabled {
            let txn = self.db.begin().await?;
            if !try_lock(&txn, PROMOTE_LOCK).await? {
                return Ok(None);
            }
            let lifted = auto_ban::lift_all(&txn).await?;
            txn.commit().await?;
            if lifted > 0 {
                info!(
                    lifted,
                    "Automatic Shield bans are off; ended the running ones"
                );
            }
            return Ok(Some(Vec::new()));
        }
        let db = self.db.as_ref();
        let window_start_ms = Utc::now().timestamp_millis() - millis(WINDOW);
        let mut candidates = auto_ban::candidates(db, settings, window_start_ms).await?;
        if candidates.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let addresses: Vec<IpAddr> = candidates.iter().map(|c| c.ip).collect();
        let protected = Protected::load(db, trusted_proxies, &addresses).await?;
        candidates.retain(|candidate| !protected.covers(candidate.ip));
        let since: Vec<(String, i64)> = candidates
            .iter()
            .map(|c| (c.ip.to_string(), c.since_ms))
            .collect();
        let offences = match &self.events {
            EvidenceStore::Postgres => {
                postgres::offences(db, &since, window_start_ms, settings.probe_threshold).await?
            }
            EvidenceStore::ClickHouse(client) => {
                ch::offences(client, &since, window_start_ms, settings.probe_threshold).await?
            }
        };
        let bans: Vec<Ban> = candidates
            .iter()
            .filter_map(|candidate| {
                auto_ban::decide(settings, candidate, offences.get(&candidate.ip)?)
            })
            .collect();
        if bans.is_empty() {
            return Ok(Some(bans));
        }
        // Writing and auditing run in a task of their own, so the pass's
        // time limit, which is spent mostly on the read above, cannot end
        // them between the two: a ban that is stored is audited.
        let db = self.db.clone();
        let audit = self.audit.get().cloned();
        let written = tokio::spawn(async move {
            let txn = db.begin().await?;
            if !try_lock(&txn, PROMOTE_LOCK).await? {
                return Ok(None);
            }
            let bans = auto_ban::store(&txn, bans).await?;
            txn.commit().await?;
            if !bans.is_empty() {
                info!(banned = bans.len(), "Shield banned addresses");
                record_bans(audit.as_deref(), &bans).await;
            }
            Ok::<_, LearningError>(Some(bans))
        });
        written.await.map_err(|e| LearningError::Interrupted {
            job: "automatic banning",
            reason: e.to_string(),
        })?
    }

    /// Read the window's evidence and upsert what it promotes. `None` when
    /// another control plane holds the lock.
    pub async fn promote(&self) -> Result<Option<Promoted>, LearningError> {
        let txn = self.db.begin().await?;
        if !try_lock(&txn, PROMOTE_LOCK).await? {
            return Ok(None);
        }
        let now_ms = Utc::now().timestamp_millis();
        let window = Window {
            start_ms: now_ms - millis(WINDOW),
            judged_before_ms: now_ms - millis(ABANDONED_AFTER),
        };
        let stored = stored_rows(&txn, window.start_ms).await?;
        let since = |kind| -> Vec<(String, i64)> {
            stored
                .iter()
                .filter(|((k, _), _)| *k == kind)
                .map(|((_, subject), row)| (subject.clone(), row.last_seen_ms))
                .collect()
        };
        let (addresses, sightings) = match &self.events {
            EvidenceStore::Postgres => (
                postgres::addresses(&txn, &since(ObservedKind::Ip), window, MAX_ADDRESSES).await?,
                postgres::sightings(&txn, &since(ObservedKind::Ja4), window).await?,
            ),
            EvidenceStore::ClickHouse(client) => (
                ch::addresses(client, &since(ObservedKind::Ip), window, MAX_ADDRESSES).await?,
                ch::sightings(client, &since(ObservedKind::Ja4), window).await?,
            ),
        };
        let fingerprints = fingerprints(&sightings);
        let promotions = promotions(&addresses, &fingerprints);
        let writes: Vec<&Promotion> = promotions
            .iter()
            .filter(|p| needs_write(p, stored.get(&(p.kind, p.subject.clone()))))
            .collect();
        for chunk in writes.chunks(UPSERT_CHUNK) {
            upsert(&txn, chunk).await?;
        }
        txn.commit().await?;
        Ok(Some(Promoted {
            addresses: promotions
                .iter()
                .filter(|p| p.kind == ObservedKind::Ip)
                .count(),
            fingerprints: promotions
                .iter()
                .filter(|p| p.kind == ObservedKind::Ja4)
                .count(),
            written: writes.len(),
        }))
    }

    /// Delete what is past its time. `None` when another control plane
    /// holds the lock.
    pub async fn prune(&self) -> Result<Option<Pruned>, LearningError> {
        let forget_after_days = self.settings().await?.shield.auto_ban.forget_after_days;
        let txn = self.db.begin().await?;
        if !try_lock(&txn, PRUNE_LOCK).await? {
            return Ok(None);
        }
        let mut pruned = Pruned {
            // A banned address is remembered past its evidence, so coming
            // back earns the next, longer ban.
            observed: txn
                .execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "DELETE FROM shield_observed WHERE expires_at <= now() \
                       AND (offences = 0 OR banned_until IS NULL \
                            OR banned_until <= now() - make_interval(days => $1))",
                    [i32::try_from(forget_after_days).unwrap_or(i32::MAX).into()],
                ))
                .await?
                .rows_affected(),
            // The compiler keeps the same number; this catches revisions
            // left by a compile that failed between its insert and delete.
            snapshots: txn
                .execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "DELETE FROM shield_snapshots WHERE revision NOT IN \
                     (SELECT revision FROM shield_snapshots ORDER BY revision DESC LIMIT $1)",
                    [KEEP_SNAPSHOTS.into()],
                ))
                .await?
                .rows_affected(),
            ..Pruned::default()
        };
        // Phase 1 retired the table; it stays until a migration drops it.
        let sessions = txn
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT to_regclass('challenge_sessions') IS NOT NULL AS present",
            ))
            .await?
            .map(|row| row.try_get::<bool>("", "present"))
            .transpose()?
            .unwrap_or(false);
        if sessions {
            pruned.challenge_sessions = txn
                .execute(Statement::from_string(
                    DatabaseBackend::Postgres,
                    "DELETE FROM challenge_sessions WHERE expires_at <= now()",
                ))
                .await?
                .rows_affected();
        }
        txn.commit().await?;

        // Old events in batches, each its own short transaction under the
        // lock, so a large backlog never becomes one long delete.
        let retention_secs = EVENT_RETENTION.as_secs() as f64;
        for _ in 0..MAX_PRUNE_BATCHES {
            let txn = self.db.begin().await?;
            if !try_lock(&txn, PRUNE_LOCK).await? {
                break;
            }
            let deleted = txn
                .execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "DELETE FROM shield_events WHERE id IN (SELECT id FROM shield_events \
                     WHERE timestamp < now() - make_interval(secs => $1) LIMIT $2)",
                    [retention_secs.into(), PRUNE_BATCH.into()],
                ))
                .await?
                .rows_affected();
            txn.commit().await?;
            pruned.events += deleted;
            if deleted < PRUNE_BATCH as u64 {
                break;
            }
        }
        Ok(Some(pruned))
    }
}

/// The window a pass reads, in Unix milliseconds.
#[derive(Debug, Clone, Copy)]
struct Window {
    start_ms: i64,
    /// Challenges served after this are too recent to call abandoned.
    judged_before_ms: i64,
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

async fn try_lock(txn: &DatabaseTransaction, name: &str) -> Result<bool, DbErr> {
    Ok(txn
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_try_advisory_xact_lock(hashtext($1)) AS acquired",
            [name.into()],
        ))
        .await?
        .map(|row| row.try_get::<bool>("", "acquired"))
        .transpose()?
        .unwrap_or(false))
}

/// Unexpired rows seen within the window: the ones whose `last_seen` tells
/// a new event from one already counted. Rows seen earlier than the window
/// predate every event in it.
async fn stored_rows(
    txn: &DatabaseTransaction,
    window_start_ms: i64,
) -> Result<HashMap<(ObservedKind, String), Stored>, DbErr> {
    let rows = txn
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT kind, subject, verdict, \
             floor(extract(epoch FROM last_seen) * 1000)::bigint AS last_seen_ms, \
             floor(extract(epoch FROM expires_at) * 1000)::bigint AS expires_at_ms \
             FROM shield_observed \
             WHERE expires_at > now() \
               AND last_seen >= to_timestamp(0) + $1 * interval '1 millisecond' \
             ORDER BY last_seen DESC LIMIT $2",
            [window_start_ms.into(), MAX_STORED.into()],
        ))
        .await?;
    let mut stored = HashMap::with_capacity(rows.len());
    for row in rows {
        let kind: String = row.try_get("", "kind")?;
        let verdict: String = row.try_get("", "verdict")?;
        let (Some(kind), Some(verdict)) =
            (ObservedKind::parse(&kind), ListVerdict::parse(&verdict))
        else {
            continue;
        };
        stored.insert(
            (kind, row.try_get::<String>("", "subject")?),
            Stored {
                verdict,
                last_seen_ms: row.try_get("", "last_seen_ms")?,
                expires_at_ms: row.try_get("", "expires_at_ms")?,
            },
        );
    }
    Ok(stored)
}

#[derive(Serialize)]
struct UpsertRow<'a> {
    kind: &'static str,
    subject: &'a str,
    verdict: &'static str,
    reason: &'a str,
    first_seen: i64,
    last_seen: i64,
    hits: i64,
    expires_at: i64,
}

/// Insert or extend the rows. New rows are pending proposals. An unexpired
/// `block` is never turned into a `challenge`, and keeps its reason; a
/// decided row keeps its verdict and reason, so an approval or rejection is
/// never of something other than what the admin saw, and only its evidence
/// grows. An expired row starts over as a new pending proposal; how often it
/// was banned automatically stays, for [`auto_ban`] to go on from.
/// `first_seen` is never later than this database's clock. Events carry the
/// time of the ingress that saw them, and a ban carries the database's; an
/// ingress clock that runs ahead must not date a proposal after its own ban,
/// which is how a ban is told from one of an earlier, expired proposal.
async fn upsert(txn: &DatabaseTransaction, promotions: &[&Promotion]) -> Result<(), DbErr> {
    let rows: Vec<UpsertRow<'_>> = promotions
        .iter()
        .map(|p| UpsertRow {
            kind: p.kind.as_str(),
            subject: &p.subject,
            verdict: p.verdict.as_str(),
            reason: &p.reason,
            first_seen: p.first_seen_ms,
            last_seen: p.last_seen_ms,
            hits: i64::try_from(p.hits).unwrap_or(i64::MAX),
            expires_at: p.expires_at_ms,
        })
        .collect();
    let rows = serde_json::to_value(&rows).map_err(|e| DbErr::Custom(e.to_string()))?;
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO shield_observed AS o \
             (kind, subject, verdict, reason, first_seen, last_seen, hits, expires_at) \
         SELECT p.kind, p.subject, p.verdict, p.reason, \
             LEAST(to_timestamp(0) + p.first_seen * interval '1 millisecond', now()), \
             to_timestamp(0) + p.last_seen * interval '1 millisecond', \
             p.hits, \
             to_timestamp(0) + p.expires_at * interval '1 millisecond' \
         FROM jsonb_to_recordset($1::jsonb) AS p(kind text, subject text, verdict text, \
             reason text, first_seen bigint, last_seen bigint, hits bigint, expires_at bigint) \
         ON CONFLICT (kind, subject) DO UPDATE SET \
             verdict = CASE WHEN o.expires_at > now() \
                 AND (o.verdict = 'block' OR o.status <> 'pending') \
                 THEN o.verdict ELSE EXCLUDED.verdict END, \
             reason = CASE WHEN o.expires_at > now() \
                 AND ((o.verdict = 'block' AND EXCLUDED.verdict <> 'block') \
                     OR o.status <> 'pending') \
                 THEN o.reason ELSE EXCLUDED.reason END, \
             status = CASE WHEN o.expires_at > now() THEN o.status ELSE 'pending' END, \
             decided_at = CASE WHEN o.expires_at > now() THEN o.decided_at END, \
             decided_by = CASE WHEN o.expires_at > now() THEN o.decided_by END, \
             first_seen = CASE WHEN o.expires_at > now() \
                 THEN LEAST(o.first_seen, EXCLUDED.first_seen) ELSE EXCLUDED.first_seen END, \
             last_seen = CASE WHEN o.expires_at > now() \
                 THEN GREATEST(o.last_seen, EXCLUDED.last_seen) ELSE EXCLUDED.last_seen END, \
             hits = CASE WHEN o.expires_at > now() \
                 THEN o.hits + EXCLUDED.hits ELSE EXCLUDED.hits END, \
             expires_at = CASE WHEN o.expires_at > now() \
                 THEN GREATEST(o.expires_at, EXCLUDED.expires_at) ELSE EXCLUDED.expires_at END",
        [rows.into()],
    ))
    .await?;
    Ok(())
}

/// An address as an ingress wrote it, in canonical form.
fn parse_ip(text: &str) -> Option<IpAddr> {
    text.trim()
        .parse::<IpAddr>()
        .ok()
        .map(|ip| ip.to_canonical())
}

fn non_empty(text: Option<String>) -> Option<String> {
    text.filter(|t| !t.is_empty())
}

/// The evidence queries without ClickHouse.
mod postgres {
    use super::*;

    #[derive(Serialize)]
    struct Since<'a> {
        subject: &'a str,
        at: i64,
    }

    fn since_json(since: &[(String, i64)]) -> Result<serde_json::Value, DbErr> {
        let rows: Vec<Since<'_>> = since
            .iter()
            .map(|(subject, at)| Since { subject, at: *at })
            .collect();
        serde_json::to_value(rows).map_err(|e| DbErr::Custom(e.to_string()))
    }

    /// The window's evidence for at most `limit` addresses, those with an
    /// exploit attempt first ([`MAX_ADDRESSES`]).
    pub(super) async fn addresses(
        txn: &DatabaseTransaction,
        since: &[(String, i64)],
        window: Window,
        limit: i64,
    ) -> Result<Vec<AddressEvidence>, DbErr> {
        let probes = serde_json::to_value(auto_ban::probe_signatures())
            .map_err(|e| DbErr::Custom(e.to_string()))?;
        let rows = txn
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "WITH since AS ( \
                     SELECT subject, at FROM jsonb_to_recordset($1::jsonb) AS w(subject text, at bigint) \
                 ), events AS ( \
                     SELECT e.ip, e.signature, \
                         floor(extract(epoch FROM e.timestamp) * 1000)::bigint AS ms, \
                         (e.kind = 'verdict' AND COALESCE(e.signature, '') <> '') AS exploit, \
                         (e.kind = 'verdict' AND COALESCE(e.signature, '') <> '' \
                             AND e.signature NOT IN (SELECT jsonb_array_elements_text($6::jsonb))) \
                             AS attempt, \
                         e.kind = 'challenge_failed' AS failed, \
                         (e.kind = 'challenge_issued' \
                             AND e.timestamp <= to_timestamp(0) + $3 * interval '1 millisecond' \
                             AND NOT EXISTS (SELECT 1 FROM shield_events s \
                                 WHERE s.ip = e.ip AND s.kind = 'challenge_solved' \
                                   AND s.timestamp >= e.timestamp \
                                   AND s.timestamp <= e.timestamp + interval '5 minutes')) AS abandoned, \
                         COALESCE(w.at, -1) AS since \
                     FROM shield_events e LEFT JOIN since w ON w.subject = e.ip \
                     WHERE e.timestamp > to_timestamp(0) + $2 * interval '1 millisecond' \
                       AND ((e.kind = 'verdict' AND COALESCE(e.signature, '') <> '') \
                            OR e.kind IN ('challenge_failed', 'challenge_issued')) \
                 ) \
                 SELECT ip, \
                     count(*) FILTER (WHERE exploit) AS exploits, \
                     (array_agg(signature ORDER BY ms DESC) FILTER (WHERE exploit))[1] AS signature, \
                     count(*) FILTER (WHERE failed) AS failed, \
                     count(*) FILTER (WHERE abandoned) AS abandoned, \
                     count(*) FILTER (WHERE (exploit OR failed OR abandoned) AND ms > since) AS new_hits, \
                     min(ms) FILTER (WHERE exploit OR failed OR abandoned) AS first_seen_ms, \
                     max(ms) FILTER (WHERE exploit OR failed OR abandoned) AS last_seen_ms \
                 FROM events GROUP BY ip \
                 HAVING count(*) FILTER (WHERE exploit) > 0 \
                     OR count(*) FILTER (WHERE failed OR abandoned) >= $4 \
                 ORDER BY count(*) FILTER (WHERE attempt) > 0 DESC, \
                     count(*) FILTER (WHERE exploit) DESC, ip LIMIT $5",
                [
                    since_json(since)?.into(),
                    window.start_ms.into(),
                    window.judged_before_ms.into(),
                    (CHALLENGE_FAILURES as i64).into(),
                    limit.into(),
                    probes.into(),
                ],
            ))
            .await?;
        let mut evidence = Vec::with_capacity(rows.len());
        for row in rows {
            let ip: String = row.try_get("", "ip")?;
            let Some(ip) = parse_ip(&ip) else {
                continue;
            };
            let count = |column: &str| -> Result<u64, DbErr> {
                Ok(u64::try_from(row.try_get::<i64>("", column)?).unwrap_or(0))
            };
            evidence.push(AddressEvidence {
                ip,
                exploits: count("exploits")?,
                signature: non_empty(row.try_get("", "signature")?),
                failed_challenges: count("failed")?,
                abandoned_challenges: count("abandoned")?,
                new_hits: count("new_hits")?,
                first_seen_ms: row
                    .try_get::<Option<i64>>("", "first_seen_ms")?
                    .unwrap_or(0),
                last_seen_ms: row.try_get::<Option<i64>>("", "last_seen_ms")?.unwrap_or(0),
            });
        }
        Ok(evidence)
    }

    /// What each address in `since` sent after its own instant, for those
    /// that sent an exploit or at least `probe_threshold` probes.
    ///
    /// An event carries the address as the listener gave it, which on a
    /// dual-stack listener is `::ffff:a.b.c.d` for an IPv4 client, while a
    /// proposal's subject is `a.b.c.d`. Both forms are looked up and counted
    /// as the one address.
    pub(super) async fn offences<C: ConnectionTrait>(
        conn: &C,
        since: &[(String, i64)],
        window_start_ms: i64,
        probe_threshold: u32,
    ) -> Result<HashMap<IpAddr, Offence>, DbErr> {
        let probes = serde_json::to_value(auto_ban::probe_signatures())
            .map_err(|e| DbErr::Custom(e.to_string()))?;
        let rows = conn
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "WITH asked AS ( \
                     SELECT subject, at FROM jsonb_to_recordset($1::jsonb) AS w(subject text, at bigint) \
                 ), since AS ( \
                     SELECT subject AS stored, subject, at FROM asked \
                     UNION ALL \
                     SELECT '::ffff:' || subject, subject, at FROM asked \
                     WHERE strpos(subject, ':') = 0 \
                 ), events AS ( \
                     SELECT w.subject AS ip, \
                         e.signature IN (SELECT jsonb_array_elements_text($3::jsonb)) AS probe, \
                         jsonb_build_array(left(e.user_agent, $4), COALESCE(e.ja4, '')) AS client \
                     FROM since w JOIN shield_events e ON e.ip = w.stored \
                     WHERE e.timestamp > to_timestamp(0) + $2 * interval '1 millisecond' \
                       AND e.timestamp > to_timestamp(0) + w.at * interval '1 millisecond' \
                       AND e.kind = 'verdict' AND COALESCE(e.signature, '') <> '' \
                 ) \
                 SELECT ip, \
                     count(*) FILTER (WHERE NOT probe) AS exploits, \
                     count(*) FILTER (WHERE probe) AS probes, \
                     to_jsonb((array_agg(DISTINCT client))[1:$5]) AS clients \
                 FROM events GROUP BY ip \
                 HAVING count(*) FILTER (WHERE NOT probe) > 0 \
                     OR count(*) FILTER (WHERE probe) >= $6 \
                 ORDER BY exploits DESC, probes DESC, ip LIMIT $7",
                [
                    since_json(since)?.into(),
                    window_start_ms.into(),
                    probes.into(),
                    (auto_ban::MAX_AGENT_CHARS as i32).into(),
                    (auto_ban::MAX_CLIENTS as i32).into(),
                    i64::from(probe_threshold).into(),
                    (auto_ban::MAX_BANS_PER_PASS as i64).into(),
                ],
            ))
            .await?;
        let mut offences = HashMap::with_capacity(rows.len());
        for row in rows {
            let Some(ip) = parse_ip(&row.try_get::<String>("", "ip")?) else {
                continue;
            };
            let count = |column: &str| -> Result<u64, DbErr> {
                Ok(u64::try_from(row.try_get::<i64>("", column)?).unwrap_or(0))
            };
            offences.insert(
                ip,
                Offence {
                    exploits: count("exploits")?,
                    probes: count("probes")?,
                    clients: serde_json::from_value(row.try_get("", "clients")?)
                        .map_err(|e| DbErr::Custom(format!("clients of {ip}: {e}")))?,
                },
            );
        }
        Ok(offences)
    }

    pub(super) async fn sightings(
        txn: &DatabaseTransaction,
        since: &[(String, i64)],
        window: Window,
    ) -> Result<Vec<Sighting>, DbErr> {
        let rows = txn
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "WITH since AS ( \
                     SELECT subject, at FROM jsonb_to_recordset($1::jsonb) AS w(subject text, at bigint) \
                 ), events AS ( \
                     SELECT ja4, ip, kind, user_agent, signature, \
                         floor(extract(epoch FROM timestamp) * 1000)::bigint AS ms, \
                         (kind = 'verdict' AND COALESCE(signature, '') <> '') AS exploit \
                     FROM shield_events \
                     WHERE timestamp > to_timestamp(0) + $2 * interval '1 millisecond' \
                       AND COALESCE(ja4, '') <> '' \
                 ), candidates AS ( \
                     SELECT ja4 FROM events WHERE exploit GROUP BY ja4 \
                     HAVING count(DISTINCT ip) >= $3 \
                     ORDER BY count(DISTINCT ip) DESC, ja4 LIMIT $4 \
                 ) \
                 SELECT e.ja4, e.ip, \
                     count(*) FILTER (WHERE e.exploit) AS exploits, \
                     count(*) FILTER (WHERE e.exploit AND e.ms > COALESCE(w.at, -1)) AS new_exploits, \
                     bool_or(e.kind = 'challenge_solved') AS solved, \
                     (array_agg(e.user_agent) FILTER (WHERE NOT e.exploit))[1] AS user_agent, \
                     (array_agg(e.signature ORDER BY e.ms DESC) FILTER (WHERE e.exploit))[1] AS signature, \
                     min(e.ms) FILTER (WHERE e.exploit) AS first_seen_ms, \
                     max(e.ms) FILTER (WHERE e.exploit) AS last_seen_ms \
                 FROM events e JOIN candidates c ON c.ja4 = e.ja4 \
                 LEFT JOIN since w ON w.subject = e.ja4 \
                 GROUP BY e.ja4, e.ip ORDER BY e.ja4, e.ip LIMIT $5",
                [
                    since_json(since)?.into(),
                    window.start_ms.into(),
                    (FINGERPRINT_ADDRESSES as i64).into(),
                    MAX_FINGERPRINTS.into(),
                    MAX_SIGHTINGS.into(),
                ],
            ))
            .await?;
        let mut sightings = Vec::with_capacity(rows.len());
        for row in rows {
            let ip: String = row.try_get("", "ip")?;
            let Some(ip) = parse_ip(&ip) else {
                continue;
            };
            let count = |column: &str| -> Result<u64, DbErr> {
                Ok(u64::try_from(row.try_get::<i64>("", column)?).unwrap_or(0))
            };
            sightings.push(Sighting {
                ja4: row.try_get("", "ja4")?,
                ip,
                exploits: count("exploits")?,
                new_exploits: count("new_exploits")?,
                solved: row.try_get::<Option<bool>>("", "solved")?.unwrap_or(false),
                user_agent: non_empty(row.try_get("", "user_agent")?),
                signature: non_empty(row.try_get("", "signature")?),
                first_seen_ms: row.try_get("", "first_seen_ms")?,
                last_seen_ms: row.try_get("", "last_seen_ms")?,
            });
        }
        Ok(sightings)
    }
}

/// The evidence queries against ClickHouse's `shield_events`, where `ip`
/// is an `IPv6` and IPv4 is stored mapped (`::ffff:a.b.c.d`).
mod ch {
    use super::*;

    fn error(operation: &'static str) -> impl Fn(::clickhouse::error::Error) -> LearningError {
        move |e| LearningError::ClickHouse {
            operation,
            reason: e.to_string(),
        }
    }

    /// The stored subjects and their `last_seen`, as two arrays the query
    /// looks up by index. A first, empty entry keeps either array from
    /// being empty, whose type ClickHouse cannot infer; an address on no
    /// row finds index 0, which reads as 0.
    /// ClickHouse's default `max_query_size`: the bytes of query text it
    /// will parse.
    const DEFAULT_MAX_QUERY_SIZE: usize = 262_144;

    /// `query` allowed the text it has once `subjects` and `at` are written
    /// into `sql`. The client inlines what is bound, so a few thousand
    /// addresses pass the default and the query would fail to parse, for as
    /// long as the attack that caused it lasts. Upper bound: every byte of a
    /// subject escaped, plus quotes and a comma; 21 bytes for a number.
    fn sized(
        query: ::clickhouse::query::Query,
        sql: &str,
        subjects: &[String],
        at: &[i64],
    ) -> ::clickhouse::query::Query {
        match max_query_size(sql, subjects, at) {
            Some(size) => query.with_setting("max_query_size", size.to_string()),
            None => query,
        }
    }

    pub(super) fn max_query_size(sql: &str, subjects: &[String], at: &[i64]) -> Option<usize> {
        let subjects_bytes: usize = subjects.iter().map(|s| 2 * s.len() + 3).sum();
        // Headroom for the brackets and the query's other, small binds.
        let needed = sql.len() + subjects_bytes + 21 * at.len() + 16_384;
        (needed > DEFAULT_MAX_QUERY_SIZE).then_some(needed)
    }

    fn since_arrays(since: &[(String, i64)], as_ip: bool) -> (Vec<String>, Vec<i64>) {
        let mut subjects = vec![String::new()];
        let mut at = vec![0];
        for (subject, last_seen) in since {
            let subject = match (as_ip, subject.parse::<IpAddr>()) {
                (true, Ok(IpAddr::V4(v4))) => v4.to_ipv6_mapped().to_string(),
                (true, Ok(IpAddr::V6(v6))) => v6.to_string(),
                (true, Err(_)) => continue,
                (false, _) => subject.clone(),
            };
            subjects.push(subject);
            at.push(*last_seen);
        }
        (subjects, at)
    }

    #[derive(::clickhouse::Row, Deserialize)]
    struct AddressRow {
        address: String,
        exploits: u64,
        last_signature: String,
        failed: u64,
        abandoned: u64,
        new_hits: u64,
        first_seen_ms: i64,
        last_seen_ms: i64,
    }

    /// [`super::postgres::addresses`] against ClickHouse.
    pub(super) async fn addresses(
        client: &::clickhouse::Client,
        since: &[(String, i64)],
        window: Window,
        limit: i64,
    ) -> Result<Vec<AddressEvidence>, LearningError> {
        let (subjects, at) = since_arrays(since, true);
        let exploit = "(kind = 'verdict' AND signature != '')";
        let direct = format!("(kind = 'challenge_failed' OR {exploit})");
        let sql = format!(
            "WITH ? AS since_subjects, ? AS since_ms, ? AS judged_before, \
                 ? AS probe_signatures \
             SELECT address, exploits, last_signature, failed, abandoned, new_hits, \
                 first_seen_ms, last_seen_ms \
             FROM ( \
             SELECT address, exploits, attempts, last_signature, failed, \
                 arrayFilter(t -> t <= judged_before \
                     AND NOT arrayExists(s -> s >= t AND s <= t + {abandon_ms}, solved), issued) \
                     AS abandoned_at, \
                 toUInt64(length(abandoned_at)) AS abandoned, \
                 toUInt64(new_direct + arrayCount(t -> t > since, abandoned_at)) AS new_hits, \
                 toInt64(arrayMin(arrayConcat(direct_first, abandoned_at))) AS first_seen_ms, \
                 toInt64(arrayMax(arrayConcat(direct_last, abandoned_at))) AS last_seen_ms \
             FROM ( \
                 SELECT IPv6NumToString(ip) AS address, \
                     since_ms[indexOf(since_subjects, IPv6NumToString(ip))] AS since, \
                     countIf({exploit}) AS exploits, \
                     countIf({exploit} AND NOT has(probe_signatures, toString(signature))) \
                         AS attempts, \
                     toString(argMaxIf(signature, timestamp, {exploit})) AS last_signature, \
                     countIf(kind = 'challenge_failed') AS failed, \
                     countIf({direct} AND toUnixTimestamp64Milli(timestamp) > since) AS new_direct, \
                     groupArrayIf({max_challenges})(toUnixTimestamp64Milli(timestamp), \
                         kind = 'challenge_issued') AS issued, \
                     groupArrayIf({max_challenges})(toUnixTimestamp64Milli(timestamp), \
                         kind = 'challenge_solved') AS solved, \
                     if(countIf({direct}) > 0, \
                         [minIf(toUnixTimestamp64Milli(timestamp), {direct})], []) AS direct_first, \
                     if(countIf({direct}) > 0, \
                         [maxIf(toUnixTimestamp64Milli(timestamp), {direct})], []) AS direct_last \
                 FROM shield_events \
                 WHERE timestamp > fromUnixTimestamp64Milli(?) \
                   AND (kind IN ('challenge_issued', 'challenge_solved', 'challenge_failed') \
                        OR {exploit}) \
                 GROUP BY ip \
             ) \
             ) \
             WHERE exploits > 0 OR failed + abandoned >= ? \
             ORDER BY attempts > 0 DESC, exploits DESC, address \
             LIMIT ?",
            abandon_ms = millis(ABANDONED_AFTER),
            max_challenges = MAX_CHALLENGES_PER_ADDRESS,
        );
        let rows = sized(client.query(&sql), &sql, &subjects, &at)
            .bind(subjects)
            .bind(at)
            .bind(window.judged_before_ms)
            .bind(auto_ban::probe_signatures())
            .bind(window.start_ms)
            .bind(CHALLENGE_FAILURES)
            .bind(limit)
            .fetch_all::<AddressRow>()
            .await
            .map_err(error("address evidence"))?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                Some(AddressEvidence {
                    ip: parse_ip(&row.address)?,
                    exploits: row.exploits,
                    signature: non_empty(Some(row.last_signature)),
                    failed_challenges: row.failed,
                    abandoned_challenges: row.abandoned,
                    new_hits: row.new_hits,
                    first_seen_ms: row.first_seen_ms,
                    last_seen_ms: row.last_seen_ms,
                })
            })
            .collect())
    }

    #[derive(::clickhouse::Row, Deserialize)]
    struct OffenceRow {
        address: String,
        exploits: u64,
        probes: u64,
        clients: Vec<(String, String)>,
    }

    /// [`super::postgres::offences`] against ClickHouse.
    pub(super) async fn offences(
        client: &::clickhouse::Client,
        since: &[(String, i64)],
        window_start_ms: i64,
        probe_threshold: u32,
    ) -> Result<HashMap<IpAddr, Offence>, LearningError> {
        let (subjects, at) = since_arrays(since, true);
        let sql = format!(
            "WITH ? AS since_subjects, ? AS since_ms, ? AS probe_signatures \
             SELECT IPv6NumToString(ip) AS address, \
                 countIf(NOT has(probe_signatures, toString(signature))) AS exploits, \
                 countIf(has(probe_signatures, toString(signature))) AS probes, \
                 groupUniqArray({max_clients})( \
                     (substringUTF8(user_agent, 1, {max_chars}), toString(ja4))) AS clients \
             FROM shield_events \
             WHERE timestamp > fromUnixTimestamp64Milli(?) \
               AND kind = 'verdict' AND signature != '' \
               AND has(since_subjects, IPv6NumToString(ip)) \
               AND toUnixTimestamp64Milli(timestamp) > \
                   since_ms[indexOf(since_subjects, IPv6NumToString(ip))] \
             GROUP BY ip \
             HAVING exploits > 0 OR probes >= ? \
             ORDER BY exploits DESC, probes DESC, address \
             LIMIT ?",
            max_clients = auto_ban::MAX_CLIENTS,
            max_chars = auto_ban::MAX_AGENT_CHARS,
        );
        let rows = sized(client.query(&sql), &sql, &subjects, &at)
            .bind(subjects)
            .bind(at)
            .bind(auto_ban::probe_signatures())
            .bind(window_start_ms)
            .bind(probe_threshold)
            .bind(auto_ban::MAX_BANS_PER_PASS)
            .fetch_all::<OffenceRow>()
            .await
            .map_err(error("automatic ban evidence"))?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                Some((
                    parse_ip(&row.address)?,
                    Offence {
                        exploits: row.exploits,
                        probes: row.probes,
                        clients: row.clients,
                    },
                ))
            })
            .collect())
    }

    #[derive(::clickhouse::Row, Deserialize)]
    struct SightingRow {
        fingerprint: String,
        address: String,
        exploits: u64,
        new_exploits: u64,
        solved: u8,
        sample_agent: String,
        last_signature: String,
        first_seen_ms: i64,
        last_seen_ms: i64,
    }

    pub(super) async fn sightings(
        client: &::clickhouse::Client,
        since: &[(String, i64)],
        window: Window,
    ) -> Result<Vec<Sighting>, LearningError> {
        let (subjects, at) = since_arrays(since, false);
        let exploit = "(kind = 'verdict' AND signature != '')";
        let sql = format!(
            "WITH ? AS since_subjects, ? AS since_ms \
             SELECT toString(ja4) AS fingerprint, IPv6NumToString(ip) AS address, \
                 countIf({exploit}) AS exploits, \
                 countIf({exploit} AND toUnixTimestamp64Milli(timestamp) > \
                     since_ms[indexOf(since_subjects, toString(ja4))]) AS new_exploits, \
                 toUInt8(countIf(kind = 'challenge_solved') > 0) AS solved, \
                 toString(anyIf(user_agent, NOT {exploit})) AS sample_agent, \
                 toString(argMaxIf(signature, timestamp, {exploit})) AS last_signature, \
                 toInt64(minIf(toUnixTimestamp64Milli(timestamp), {exploit})) AS first_seen_ms, \
                 toInt64(maxIf(toUnixTimestamp64Milli(timestamp), {exploit})) AS last_seen_ms \
             FROM shield_events \
             WHERE timestamp > fromUnixTimestamp64Milli(?) \
               AND ja4 IN ( \
                   SELECT ja4 FROM shield_events \
                   WHERE timestamp > fromUnixTimestamp64Milli(?) AND {exploit} AND ja4 != '' \
                   GROUP BY ja4 HAVING uniqExact(ip) >= ? \
                   ORDER BY uniqExact(ip) DESC, ja4 LIMIT ?) \
             GROUP BY ja4, ip \
             ORDER BY fingerprint, address \
             LIMIT ?"
        );
        let rows = sized(client.query(&sql), &sql, &subjects, &at)
            .bind(subjects)
            .bind(at)
            .bind(window.start_ms)
            .bind(window.start_ms)
            .bind(FINGERPRINT_ADDRESSES)
            .bind(MAX_FINGERPRINTS)
            .bind(MAX_SIGHTINGS)
            .fetch_all::<SightingRow>()
            .await
            .map_err(error("fingerprint evidence"))?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let exploited = row.exploits > 0;
                Some(Sighting {
                    ja4: row.fingerprint,
                    ip: parse_ip(&row.address)?,
                    exploits: row.exploits,
                    new_exploits: row.new_exploits,
                    solved: row.solved > 0,
                    user_agent: non_empty(Some(row.sample_agent)),
                    signature: non_empty(Some(row.last_signature)),
                    first_seen_ms: exploited.then_some(row.first_seen_ms),
                    last_seen_ms: exploited.then_some(row.last_seen_ms),
                })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 1_800_000_000_000;
    const HOUR_MS: i64 = 60 * 60 * 1000;
    const DAY_MS: i64 = 24 * HOUR_MS;
    const SCANNER_JA4: &str = "t13d1311h2_f57a46bbacb6_ab7e3b40a677";
    const CHROME: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                          (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn address(text: &str) -> AddressEvidence {
        AddressEvidence {
            ip: ip(text),
            exploits: 0,
            signature: None,
            failed_challenges: 0,
            abandoned_challenges: 0,
            new_hits: 1,
            first_seen_ms: T - HOUR_MS / 2,
            last_seen_ms: T,
        }
    }

    fn exploiting(text: &str, signature: &str) -> AddressEvidence {
        AddressEvidence {
            exploits: 1,
            signature: Some(signature.to_string()),
            ..address(text)
        }
    }

    fn sighting(ja4: &str, n: u8) -> Sighting {
        Sighting {
            ja4: ja4.to_string(),
            ip: ip(&format!("203.0.113.{n}")),
            exploits: 2,
            new_exploits: 2,
            solved: false,
            user_agent: None,
            signature: Some("CVE-2021-41773".to_string()),
            first_seen_ms: Some(T - HOUR_MS / 2 + i64::from(n)),
            last_seen_ms: Some(T - 1000 + i64::from(n)),
        }
    }

    fn scanners(ja4: &str, count: u8) -> Vec<Sighting> {
        (1..=count).map(|n| sighting(ja4, n)).collect()
    }

    #[test]
    fn one_exploit_hit_blocks_the_address_for_a_week() {
        let promoted = promotions(&[exploiting("198.51.100.7", "CVE-2021-41773")], &[]);
        assert_eq!(
            promoted,
            [Promotion {
                kind: ObservedKind::Ip,
                subject: "198.51.100.7".to_string(),
                verdict: ListVerdict::Block,
                reason: "exploit CVE-2021-41773".to_string(),
                hits: 1,
                first_seen_ms: T - HOUR_MS / 2,
                last_seen_ms: T,
                expires_at_ms: T + 7 * DAY_MS,
            }]
        );
    }

    /// D8: a probe for leaked secrets is not an exploit, but it counts.
    #[test]
    fn a_secrets_probe_counts_and_says_it_was_a_probe() {
        let promoted = promotions(&[exploiting("198.51.100.7", "secrets-probe")], &[]);
        assert_eq!(promoted[0].verdict, ListVerdict::Block);
        assert_eq!(promoted[0].reason, "probe secrets-probe");
    }

    /// An address is stored exactly and in one form, however the ingress
    /// wrote it.
    #[test]
    fn addresses_are_stored_exactly_in_canonical_form() {
        let promoted = promotions(
            &[
                exploiting("::ffff:198.51.100.7", "CVE-2021-41773"),
                exploiting("198.51.100.7", "CVE-2021-44228"),
                exploiting("2001:db8::7", "CVE-2021-44228"),
            ],
            &[],
        );
        let subjects: Vec<&str> = promoted.iter().map(|p| p.subject.as_str()).collect();
        assert_eq!(subjects, ["198.51.100.7", "2001:db8::7"]);
        assert_eq!(promoted[0].hits, 2);
    }

    #[test]
    fn three_failed_or_abandoned_challenges_challenge_the_address_for_a_day() {
        let two = AddressEvidence {
            failed_challenges: 1,
            abandoned_challenges: 1,
            ..address("198.51.100.8")
        };
        assert!(promotions(std::slice::from_ref(&two), &[]).is_empty());
        let three = AddressEvidence {
            abandoned_challenges: 2,
            ..two
        };
        let promoted = promotions(&[three], &[]);
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].verdict, ListVerdict::Challenge);
        assert_eq!(promoted[0].reason, "3 failed challenges");
        assert_eq!(promoted[0].expires_at_ms, T + DAY_MS);
    }

    /// One row per address: an exploit outweighs failed challenges.
    #[test]
    fn the_strongest_rule_wins_for_an_address() {
        let both = AddressEvidence {
            failed_challenges: 5,
            ..exploiting("198.51.100.9", "CVE-2021-41773")
        };
        let promoted = promotions(&[both], &[]);
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].verdict, ListVerdict::Block);
    }

    #[test]
    fn a_fingerprint_is_promoted_from_twenty_exploiting_addresses() {
        let nineteen = fingerprints(&scanners(SCANNER_JA4, 19));
        assert_eq!(nineteen[0].exploit_addresses, 19);
        assert!(promotions(&[], &nineteen).is_empty());

        let twenty = fingerprints(&scanners(SCANNER_JA4, 20));
        assert_eq!(twenty[0].new_hits, 40);
        let promoted = promotions(&[], &twenty);
        assert_eq!(
            promoted,
            [Promotion {
                kind: ObservedKind::Ja4,
                subject: SCANNER_JA4.to_string(),
                verdict: ListVerdict::Challenge,
                reason: "exploit CVE-2021-41773 from 20 addresses".to_string(),
                hits: 40,
                first_seen_ms: T - HOUR_MS / 2 + 1,
                last_seen_ms: T - 1000 + 20,
                expires_at_ms: T - 1000 + 20 + DAY_MS,
            }]
        );
    }

    #[test]
    fn a_fingerprint_browsers_use_is_never_promoted() {
        // On the built-in list.
        let chrome = browsers::KNOWN_BROWSERS[0].0;
        assert!(promotions(&[], &fingerprints(&scanners(chrome, 40))).is_empty());

        // Sent with a browser's User-Agent by an address with no exploit.
        let mut seen = scanners(SCANNER_JA4, 25);
        seen.push(Sighting {
            exploits: 0,
            new_exploits: 0,
            user_agent: Some(CHROME.to_string()),
            first_seen_ms: None,
            last_seen_ms: None,
            ..sighting(SCANNER_JA4, 200)
        });
        let evidence = fingerprints(&seen);
        assert_eq!(evidence[0].browser_addresses, 1);
        assert!(promotions(&[], &evidence).is_empty());

        // Used to solve a challenge, which only a browser does.
        let mut seen = scanners(SCANNER_JA4, 25);
        seen[3].solved = true;
        assert!(promotions(&[], &fingerprints(&seen)).is_empty());
    }

    /// Scanners claim to be browsers too; what they send alongside their
    /// exploits does not make their fingerprint a browser's.
    #[test]
    fn a_scanner_that_claims_a_browser_is_still_promoted() {
        let seen: Vec<Sighting> = scanners(SCANNER_JA4, 20)
            .into_iter()
            .map(|s| Sighting {
                user_agent: Some(CHROME.to_string()),
                ..s
            })
            .collect();
        let promoted = promotions(&[], &fingerprints(&seen));
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].kind, ObservedKind::Ja4);
    }

    #[test]
    fn a_pass_that_finds_nothing_new_writes_nothing() {
        let promotion = promotions(&[exploiting("198.51.100.7", "CVE-2021-41773")], &[])
            .pop()
            .unwrap();
        let stored = Stored {
            verdict: ListVerdict::Block,
            last_seen_ms: T,
            expires_at_ms: T + 7 * DAY_MS,
        };
        assert!(needs_write(&promotion, None));
        assert!(needs_write(&promotion, Some(&stored)));
        let unchanged = Promotion {
            hits: 0,
            ..promotion.clone()
        };
        assert!(!needs_write(&unchanged, Some(&stored)));
        // A stronger verdict is written even with nothing new counted.
        let was_challenged = Stored {
            verdict: ListVerdict::Challenge,
            expires_at_ms: T + DAY_MS,
            ..stored
        };
        assert!(needs_write(&unchanged, Some(&was_challenged)));
    }

    // ── Against the databases ───────────────────────────────────────────

    use crate::service::shield_console_service::ShieldConsoleService;
    use crate::service::shield_proposals::ShieldProposalStatus;
    use crate::shield::ShieldSources;
    use sea_orm::{EntityTrait, QueryOrder};
    use temps_entities::shield_snapshots;
    use temps_shield::{Action, Index, ShieldSnapshot};
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    const BROWSER_LIKE_JA4: &str = "t13d1715h2_5b57614c22b0_3d5424432f57";

    /// One event, `secs_ago` before now.
    struct Event {
        secs_ago: i64,
        kind: &'static str,
        ip: String,
        ja4: Option<&'static str>,
        signature: Option<&'static str>,
        user_agent: &'static str,
    }

    fn event(secs_ago: i64, kind: &'static str, ip: &str) -> Event {
        Event {
            secs_ago,
            kind,
            ip: ip.to_string(),
            ja4: None,
            signature: None,
            user_agent: "scanner/1.0",
        }
    }

    fn exploit(secs_ago: i64, ip: &str, ja4: Option<&'static str>) -> Event {
        Event {
            ja4,
            signature: Some("CVE-2021-41773"),
            ..event(secs_ago, "verdict", ip)
        }
    }

    /// The window as every ingress would have reported it.
    fn scenario() -> Vec<Event> {
        let mut events = vec![
            // One exploit: blocked.
            exploit(600, "45.33.40.7", None),
            // Three failed challenges: challenged.
            event(600, "challenge_failed", "45.33.40.8"),
            event(540, "challenge_failed", "45.33.40.8"),
            event(480, "challenge_failed", "45.33.40.8"),
            // Three challenges never answered: challenged.
            event(1200, "challenge_issued", "45.33.40.9"),
            event(900, "challenge_issued", "45.33.40.9"),
            event(600, "challenge_issued", "45.33.40.9"),
            // An exploit from before the window: nothing.
            exploit(2 * 3600, "45.33.40.12", None),
        ];
        // Three challenges, each solved a minute later: nothing.
        for secs_ago in [1200, 900, 600] {
            events.push(event(secs_ago, "challenge_issued", "45.33.40.10"));
            events.push(event(secs_ago - 60, "challenge_solved", "45.33.40.10"));
        }
        // Three challenges served too recently to call abandoned: nothing.
        for secs_ago in [120, 60, 30] {
            events.push(event(secs_ago, "challenge_issued", "45.33.40.11"));
        }
        // Twenty addresses exploiting with one fingerprint: it is
        // challenged, and each address blocked.
        for n in 1..=20 {
            events.push(exploit(300, &format!("5.188.10.{n}"), Some(SCANNER_JA4)));
        }
        // The same with a fingerprint a browser-claiming visitor without
        // exploits also used: the addresses only.
        for n in 1..=20 {
            events.push(exploit(
                300,
                &format!("5.188.11.{n}"),
                Some(BROWSER_LIKE_JA4),
            ));
        }
        events.push(Event {
            ja4: Some(BROWSER_LIKE_JA4),
            user_agent: "Mozilla/5.0 (X11; Linux x86_64) Gecko/20100101 Firefox/131.0",
            ..event(300, "verdict", "5.188.12.1")
        });
        events
    }

    /// What `scenario` promotes, as (kind, subject, verdict, reason).
    fn expected() -> Vec<(ObservedKind, String, ListVerdict, String)> {
        let mut expected = vec![
            (
                ObservedKind::Ip,
                "45.33.40.7".to_string(),
                ListVerdict::Block,
                "exploit CVE-2021-41773".to_string(),
            ),
            (
                ObservedKind::Ip,
                "45.33.40.8".to_string(),
                ListVerdict::Challenge,
                "3 failed challenges".to_string(),
            ),
            (
                ObservedKind::Ip,
                "45.33.40.9".to_string(),
                ListVerdict::Challenge,
                "3 failed challenges".to_string(),
            ),
            (
                ObservedKind::Ja4,
                SCANNER_JA4.to_string(),
                ListVerdict::Challenge,
                "exploit CVE-2021-41773 from 20 addresses".to_string(),
            ),
        ];
        for block in [10, 11] {
            for n in 1..=20 {
                expected.push((
                    ObservedKind::Ip,
                    format!("5.188.{block}.{n}"),
                    ListVerdict::Block,
                    "exploit CVE-2021-41773".to_string(),
                ));
            }
        }
        expected.sort();
        expected
    }

    fn summary(promotions: &[Promotion]) -> Vec<(ObservedKind, String, ListVerdict, String)> {
        let mut summary: Vec<_> = promotions
            .iter()
            .map(|p| (p.kind, p.subject.clone(), p.verdict, p.reason.clone()))
            .collect();
        summary.sort();
        summary
    }

    async fn insert_postgres(db: &DatabaseConnection, events: &[Event]) {
        for e in events {
            db.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO shield_events (timestamp, project_id, environment_id, request_id, \
                     kind, ip, ja4, verdict, mode, reasons, signature, host, path, user_agent) \
                 VALUES (now() - make_interval(secs => $1), 1, 1, 'req', $2, $3, $4, \
                     CASE WHEN $2 = 'verdict' THEN 'block' ELSE 'challenge' END, 'selective', \
                     '[]'::jsonb, $5, 'app.example.test', '/x', $6)",
                [
                    (e.secs_ago as f64).into(),
                    e.kind.into(),
                    e.ip.clone().into(),
                    e.ja4.map(str::to_string).into(),
                    e.signature.map(str::to_string).into(),
                    e.user_agent.into(),
                ],
            ))
            .await
            .unwrap();
        }
    }

    async fn latest_index(db: &DatabaseConnection) -> Index {
        let row = shield_snapshots::Entity::find()
            .order_by_desc(shield_snapshots::Column::Revision)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        Index::new(&ShieldSnapshot::decode(&row.body).unwrap())
    }

    fn action(index: &Index, ip: &str, ja4: Option<&str>) -> Action {
        index
            .evaluate_client(
                None,
                Some(ip.parse().unwrap()),
                ja4,
                1,
                Utc::now().timestamp(),
            )
            .verdict
            .action
    }

    async fn observed_row(
        db: &DatabaseConnection,
        subject: &str,
    ) -> Option<(String, String, i64, i64)> {
        db.query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT verdict, reason, hits, \
                 floor(extract(epoch FROM expires_at - now()))::bigint AS expires_in \
             FROM shield_observed WHERE subject = $1",
            [subject.into()],
        ))
        .await
        .unwrap()
        .map(|row| {
            (
                row.try_get("", "verdict").unwrap(),
                row.try_get("", "reason").unwrap(),
                row.try_get("", "hits").unwrap(),
                row.try_get("", "expires_in").unwrap(),
            )
        })
    }

    /// Decides `subject`'s proposal the way the console does.
    async fn decide(db: &Arc<DatabaseConnection>, subject: &str, status: ShieldProposalStatus) {
        let id: i64 = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id FROM shield_observed WHERE subject = $1",
                [subject.into()],
            ))
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("no proposal for {subject}"))
            .try_get("", "id")
            .unwrap();
        let console = ShieldConsoleService::new(
            db.clone(),
            Arc::new(crate::storage::shield_stats::PostgresShieldStats::new(
                db.clone(),
            )),
        );
        let decided = console.decide_proposal(id, status, None).await.unwrap();
        assert_eq!(decided.status, status, "{subject}");
    }

    async fn observed_status(db: &DatabaseConnection, subject: &str) -> String {
        db.query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT status FROM shield_observed WHERE subject = $1",
            [subject.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "status")
        .unwrap()
    }

    /// Events become observed rows, the rows become a revision every
    /// ingress acts on, and operator rules, expiry, the sharing setting
    /// and pruning all reach it.
    #[tokio::test]
    async fn promoted_observations_reach_the_snapshot() -> anyhow::Result<()> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping Shield learning integration: Docker runtime unavailable");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        insert_postgres(&db, &scenario()).await;
        let sources = Arc::new(ShieldSources::with_feeds(db.clone(), &[]).unwrap());
        let learning = ShieldLearning::new(db.clone(), EvidenceStore::Postgres, sources.clone());

        // The rules as the pure function applies them, on Postgres's counts.
        let now_ms = Utc::now().timestamp_millis();
        let window = Window {
            start_ms: now_ms - millis(WINDOW),
            judged_before_ms: now_ms - millis(ABANDONED_AFTER),
        };
        let txn = db.begin().await?;
        let addresses = postgres::addresses(&txn, &[], window, MAX_ADDRESSES).await?;
        let sightings = postgres::sightings(&txn, &[], window).await?;
        txn.commit().await?;
        let promoted = promotions(&addresses, &fingerprints(&sightings));
        assert_eq!(summary(&promoted), expected());

        let first = learning.promote().await?.unwrap();
        assert_eq!(first.written, expected().len());
        let (verdict, reason, hits, expires_in) = observed_row(&db, "45.33.40.7").await.unwrap();
        assert_eq!(
            (verdict.as_str(), reason.as_str(), hits),
            ("block", "exploit CVE-2021-41773", 1)
        );
        // Seven days from the hit, ten minutes ago.
        assert!(
            (7 * 86_400 - 700..7 * 86_400 - 500).contains(&expires_in),
            "{expires_in}"
        );
        let (verdict, _, hits, _) = observed_row(&db, SCANNER_JA4).await.unwrap();
        assert_eq!((verdict.as_str(), hits), ("challenge", 20));
        for absent in [
            "45.33.40.10",
            "45.33.40.11",
            "45.33.40.12",
            "5.188.12.1",
            BROWSER_LIKE_JA4,
        ] {
            assert_eq!(observed_row(&db, absent).await, None, "{absent}");
        }

        // The same evidence again changes nothing; a new hit adds one.
        assert_eq!(learning.promote().await?.unwrap().written, 0);
        insert_postgres(&db, &[exploit(5, "45.33.40.7", None)]).await;
        assert_eq!(learning.promote().await?.unwrap().written, 1);
        assert_eq!(observed_row(&db, "45.33.40.7").await.unwrap().2, 2);

        // A blocked address that then fails challenges stays blocked.
        db.execute_unprepared(
            "INSERT INTO shield_observed (kind, subject, verdict, reason, first_seen, last_seen, \
                 hits, expires_at) \
             VALUES ('ip', '45.33.40.20', 'block', 'exploit CVE-2021-44228', \
                 now() - interval '2 hours', now() - interval '2 hours', 1, now() + interval '6 days')",
        )
        .await?;
        insert_postgres(
            &db,
            &[
                event(300, "challenge_failed", "45.33.40.20"),
                event(200, "challenge_failed", "45.33.40.20"),
                event(100, "challenge_failed", "45.33.40.20"),
            ],
        )
        .await;
        assert_eq!(learning.promote().await?.unwrap().written, 1);
        let (verdict, reason, hits, expires_in) = observed_row(&db, "45.33.40.20").await.unwrap();
        assert_eq!(
            (verdict.as_str(), reason.as_str(), hits),
            ("block", "exploit CVE-2021-44228", 4)
        );
        assert!(expires_in > 5 * 86_400, "{expires_in}");

        // Learning only proposes: nothing applies while it waits for review.
        assert_eq!(observed_status(&db, "45.33.40.7").await, "pending");
        assert!(sources.compile_with(true).await?.is_some());
        let index = latest_index(&db).await;
        assert_eq!(action(&index, "45.33.40.7", None), Action::Pass);
        assert_eq!(action(&index, "8.8.4.4", Some(SCANNER_JA4)), Action::Pass);

        // Approved through the console, every ingress acts on them.
        let pending: Vec<String> = db
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT subject FROM shield_observed WHERE status = 'pending'",
            ))
            .await?
            .iter()
            .map(|row| row.try_get("", "subject"))
            .collect::<Result<_, _>>()?;
        assert!(pending.len() >= 3, "{pending:?}");
        for subject in &pending {
            decide(&db, subject, ShieldProposalStatus::Approved).await;
        }
        assert!(sources.compile_with(true).await?.is_some());
        let index = latest_index(&db).await;
        assert_eq!(action(&index, "45.33.40.7", None), Action::Block);
        assert_eq!(action(&index, "45.33.40.8", None), Action::Challenge);
        assert_eq!(
            action(&index, "8.8.4.4", Some(SCANNER_JA4)),
            Action::Challenge
        );
        assert_eq!(
            action(&index, "8.8.4.4", Some(BROWSER_LIKE_JA4)),
            Action::Pass
        );
        // Nothing new: no revision.
        assert_eq!(learning.promote().await?.unwrap().written, 0);
        assert_eq!(sources.compile_with(true).await?, None);

        // A rejection withdraws it, and new evidence keeps the decision.
        decide(&db, "45.33.40.7", ShieldProposalStatus::Rejected).await;
        assert!(sources.compile_with(true).await?.is_some());
        assert_eq!(
            action(&latest_index(&db).await, "45.33.40.7", None),
            Action::Pass
        );
        insert_postgres(&db, &[exploit(4, "45.33.40.7", None)]).await;
        assert_eq!(learning.promote().await?.unwrap().written, 1);
        assert_eq!(observed_status(&db, "45.33.40.7").await, "rejected");
        assert_eq!(sources.compile_with(true).await?, None);
        decide(&db, "45.33.40.7", ShieldProposalStatus::Approved).await;
        assert!(sources.compile_with(true).await?.is_some());

        // An operator allow, platform-wide, wins; removing it is a change.
        db.execute_unprepared(
            "INSERT INTO shield_operator_entries (scope, network, verdict) \
             VALUES ('platform', '45.33.40.7/32', 'allow')",
        )
        .await?;
        assert!(sources.compile_with(true).await?.is_some());
        assert_eq!(
            action(&latest_index(&db).await, "45.33.40.7", None),
            Action::Pass
        );
        db.execute_unprepared("DELETE FROM shield_operator_entries")
            .await?;
        assert!(sources.compile_with(true).await?.is_some());
        assert_eq!(
            action(&latest_index(&db).await, "45.33.40.7", None),
            Action::Block
        );

        // An expired row leaves the next revision.
        db.execute_unprepared(
            "UPDATE shield_observed SET expires_at = now() - interval '1 second' \
             WHERE subject = '45.33.40.8'",
        )
        .await?;
        assert!(sources.compile_with(true).await?.is_some());
        assert_eq!(
            action(&latest_index(&db).await, "45.33.40.8", None),
            Action::Pass
        );

        // With sharing off, nothing learned applies.
        assert!(sources.compile_with(false).await?.is_some());
        let index = latest_index(&db).await;
        assert_eq!(action(&index, "45.33.40.7", None), Action::Pass);
        assert_eq!(action(&index, "8.8.4.4", Some(SCANNER_JA4)), Action::Pass);

        // Pruning drops the expired row and the events past retention only.
        insert_postgres(&db, &[exploit(8 * 86_400, "45.33.40.30", None)]).await;
        let pruned = learning.prune().await?.unwrap();
        assert_eq!((pruned.observed, pruned.events), (1, 1));
        assert_eq!(observed_row(&db, "45.33.40.8").await, None);
        assert!(observed_row(&db, "45.33.40.7").await.is_some());
        let left: i64 = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT count(*) AS left FROM shield_events",
            ))
            .await?
            .unwrap()
            .try_get("", "left")?;
        assert_eq!(left, scenario().len() as i64 + 5);
        Ok(())
    }

    /// A decision lasts as long as its proposal: once it expires, new
    /// evidence proposes the subject again for review, without the old
    /// approval and without applying meanwhile.
    #[tokio::test]
    async fn an_expired_decision_is_proposed_again_for_review() -> anyhow::Result<()> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!(
                    "Skipping Shield proposal expiry integration: Docker runtime unavailable"
                );
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        let sources = Arc::new(ShieldSources::with_feeds(db.clone(), &[]).unwrap());
        let learning = ShieldLearning::new(db.clone(), EvidenceStore::Postgres, sources.clone());
        db.execute_unprepared(
            "INSERT INTO users (id, name, email, created_at, updated_at) VALUES \
                 (1, 'Test User', 'user1@example.test', now(), now()); \
             INSERT INTO shield_observed (kind, subject, verdict, reason, first_seen, last_seen, \
                 hits, expires_at, status, decided_at, decided_by) \
             VALUES ('ip', '45.33.40.50', 'challenge', '3 failed or abandoned challenges', \
                 now() - interval '2 days', now() - interval '2 days', 3, \
                 now() - interval '1 second', 'approved', now() - interval '2 days', 1)",
        )
        .await?;

        insert_postgres(&db, &[exploit(5, "45.33.40.50", None)]).await;
        assert_eq!(learning.promote().await?.unwrap().written, 1);
        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT status, verdict, decided_at IS NULL AS undecided, \
                     decided_by IS NULL AS no_decider, expires_at > now() AS live \
                 FROM shield_observed WHERE subject = '45.33.40.50'",
            ))
            .await?
            .unwrap();
        assert_eq!(row.try_get::<String>("", "status")?, "pending");
        // A pending proposal takes the new evidence's verdict.
        assert_eq!(row.try_get::<String>("", "verdict")?, "block");
        assert!(row.try_get::<bool>("", "undecided")?);
        assert!(row.try_get::<bool>("", "no_decider")?);
        assert!(row.try_get::<bool>("", "live")?);

        assert!(sources.compile_with(true).await?.is_some());
        assert_eq!(
            action(&latest_index(&db).await, "45.33.40.50", None),
            Action::Pass
        );
        Ok(())
    }

    fn probe(secs_ago: i64, ip: &str) -> Event {
        Event {
            signature: Some("secrets-probe"),
            ..exploit(secs_ago, ip, None)
        }
    }

    /// Offenders of every sort, for both backends: who each is, and whether
    /// five probes in an hour or one exploit makes it one.
    fn offending() -> Vec<Event> {
        let mut events = vec![
            exploit(600, "45.33.40.7", None),
            // A browser, or something that passes for one.
            Event {
                user_agent: CHROME,
                ..exploit(600, "45.33.40.8", None)
            },
        ];
        events.extend((0..4).map(|n| probe(300 + n, "45.33.40.20")));
        events.extend((0..5).map(|n| probe(300 + n, "45.33.40.21")));
        // Five, but no hour holds them all.
        events.extend((0..5).map(|n| probe(300 + n * 1_000, "45.33.40.22")));
        // Five within an hour, days ago.
        events.extend((0..5).map(|n| probe(2 * 86_400 + n * 700, "45.33.40.23")));
        events
    }

    /// [`offending`] from addresses [`scenario`] does not use.
    fn offending_elsewhere() -> Vec<Event> {
        offending()
            .into_iter()
            .map(|e| Event {
                ip: e.ip.replace("45.33.40.", "45.33.50."),
                ..e
            })
            .collect()
    }

    #[derive(Default)]
    struct RecordedAudits(std::sync::Mutex<Vec<(String, serde_json::Value)>>);

    #[async_trait::async_trait]
    impl AuditLogger for RecordedAudits {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            assert_eq!(operation.user_id(), None);
            let body = serde_json::from_str(&operation.serialize()?).unwrap();
            self.0
                .lock()
                .unwrap()
                .push((operation.operation_type(), body));
            Ok(())
        }
    }

    /// Moves `subject`'s last ban into the past: it ended `secs` ago.
    async fn end_ban(db: &DatabaseConnection, subject: &str, secs: i64) {
        let moved = db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE shield_observed SET \
                     banned_at = now() - make_interval(secs => $2) - (banned_until - banned_at), \
                     banned_until = now() - make_interval(secs => $2) \
                 WHERE subject = $1 AND banned_until IS NOT NULL",
                [subject.into(), (secs as f64).into()],
            ))
            .await
            .unwrap();
        assert_eq!(moved.rows_affected(), 1, "{subject}");
    }

    fn summarise(bans: &[Ban]) -> Vec<(&str, &str, u32, u32)> {
        let mut bans: Vec<_> = bans
            .iter()
            .map(|ban| (ban.subject.as_str(), ban.verdict, ban.offence, ban.minutes))
            .collect();
        bans.sort_unstable();
        bans
    }

    /// The life of an automatic ban: made without an approval, applied on
    /// every ingress, over by itself, longer the next time, and never over
    /// an admin's decision.
    #[tokio::test]
    async fn offenders_are_banned_for_longer_each_time() -> anyhow::Result<()> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping Shield automatic ban integration: Docker runtime unavailable");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        let sources = Arc::new(ShieldSources::with_feeds(db.clone(), &[]).unwrap());
        let learning = ShieldLearning::new(db.clone(), EvidenceStore::Postgres, sources.clone());
        let audits = Arc::new(RecordedAudits::default());
        learning.set_audit_logger(audits.clone());
        let on = ShieldAutoBanSettings {
            enabled: true,
            first_ban_minutes: 60,
            backoff_multiplier: 24,
            max_ban_minutes: 10_080,
            ..ShieldAutoBanSettings::default()
        };
        insert_postgres(&db, &offending()).await;
        // Never banned: somebody signed in from the first, the second is a
        // trusted proxy, the third has an allow entry, and somebody signed
        // in from the fourth with a second factor.
        for address in ["45.33.41.1", "45.33.41.2", "45.33.41.3", "45.33.41.4"] {
            insert_postgres(&db, &[exploit(60, address, None)]).await;
        }
        db.execute_unprepared(
            "INSERT INTO ip_geolocations (id, ip_address, country, is_eu, created_at, updated_at) \
                 VALUES (901, '45.33.41.1', 'Unknown', false, now(), now()); \
             INSERT INTO audit_logs (user_agent, operation_type, ip_address_id, audit_date, \
                 created_at, data) \
                 VALUES ('ua', 'LOGIN_SUCCESS', 901, now() - interval '3 days', now(), '{}'); \
             INSERT INTO ip_geolocations (id, ip_address, country, is_eu, created_at, updated_at) \
                 VALUES (902, '45.33.41.4', 'Unknown', false, now(), now()); \
             INSERT INTO audit_logs (user_agent, operation_type, ip_address_id, audit_date, \
                 created_at, data) \
                 VALUES ('ua', 'MFA_VERIFIED', 902, now() - interval '3 days', now(), '{}'); \
             INSERT INTO shield_operator_entries (scope, network, verdict) \
                 VALUES ('platform', '45.33.41.3/32', 'allow')",
        )
        .await?;
        let proxies = ["45.33.41.2/32".to_string()];
        learning.promote().await?.unwrap();

        // Off, everything waits for a review.
        let off = ShieldAutoBanSettings::default();
        assert_eq!(learning.ban(&off, &proxies).await?, Some(Vec::new()));
        sources.compile_with(true).await?;
        assert_eq!(
            action(&latest_index(&db).await, "45.33.40.7", None),
            Action::Pass
        );

        let bans = learning.ban(&on, &proxies).await?.unwrap();
        assert_eq!(
            summarise(&bans),
            [
                ("45.33.40.21", "block", 1, 60),
                ("45.33.40.7", "block", 1, 60),
                ("45.33.40.8", "challenge", 1, 60),
            ]
        );
        assert!(sources.compile_with(true).await?.is_some());
        let index = latest_index(&db).await;
        assert_eq!(action(&index, "45.33.40.7", None), Action::Block);
        assert_eq!(action(&index, "45.33.40.8", None), Action::Challenge);
        for passing in [
            "45.33.40.20",
            "45.33.41.1",
            "45.33.41.2",
            "45.33.41.3",
            "45.33.41.4",
        ] {
            assert_eq!(action(&index, passing, None), Action::Pass, "{passing}");
        }
        {
            let recorded = audits.0.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].0, "SHIELD_ADDRESSES_BANNED");
            assert_eq!(recorded[0].1["bans"].as_array().unwrap().len(), 3);
        }

        // Once banned, more of the same starts nothing.
        insert_postgres(&db, &[exploit(90, "45.33.40.7", None)]).await;
        learning.promote().await?.unwrap();
        assert_eq!(learning.ban(&on, &proxies).await?, Some(Vec::new()));

        // It ends by itself. What was sent while it ran does not count.
        end_ban(&db, "45.33.40.7", 60).await;
        assert_eq!(learning.ban(&on, &proxies).await?, Some(Vec::new()));
        assert!(sources.compile_with(true).await?.is_some());
        assert_eq!(
            action(&latest_index(&db).await, "45.33.40.7", None),
            Action::Pass
        );

        // Coming back earns a longer one, up to the longest.
        for (offence, minutes) in [(2, 1_440), (3, 10_080), (4, 10_080)] {
            insert_postgres(&db, &[exploit(5, "45.33.40.7", None)]).await;
            learning.promote().await?.unwrap();
            let bans = learning.ban(&on, &proxies).await?.unwrap();
            assert_eq!(
                summarise(&bans),
                [("45.33.40.7", "block", offence, minutes)]
            );
            end_ban(&db, "45.33.40.7", 20).await;
        }

        // Remembered past its evidence, and forgotten after the time set.
        let count = |days: i32| {
            let db = db.clone();
            let learning = &learning;
            async move {
                db.execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "UPDATE shield_observed SET expires_at = now() - interval '1 second', \
                         banned_at = now() - make_interval(days => $1) - interval '1 hour', \
                         banned_until = now() - make_interval(days => $1) \
                     WHERE subject = '45.33.40.7'",
                    [days.into()],
                ))
                .await
                .unwrap();
                learning.prune().await.unwrap().unwrap().observed
            }
        };
        assert_eq!(count(29).await, 0);
        assert!(observed_row(&db, "45.33.40.7").await.is_some());
        assert_eq!(count(31).await, 1);
        assert_eq!(observed_row(&db, "45.33.40.7").await, None);

        // An admin's no lifts the ban, and nothing bans it again meanwhile.
        decide(&db, "45.33.40.21", ShieldProposalStatus::Rejected).await;
        insert_postgres(&db, &[exploit(1, "45.33.40.21", None)]).await;
        learning.promote().await?.unwrap();
        let again = learning.ban(&on, &proxies).await?.unwrap();
        assert!(!again.iter().any(|ban| ban.subject == "45.33.40.21"));
        sources.compile_with(true).await?;
        let index = latest_index(&db).await;
        assert_eq!(action(&index, "45.33.40.21", None), Action::Pass);
        assert_eq!(action(&index, "45.33.40.8", None), Action::Challenge);

        // Turning it off ends the bans still running.
        assert_eq!(learning.ban(&off, &proxies).await?, Some(Vec::new()));
        assert!(sources.compile_with(true).await?.is_some());
        assert_eq!(
            action(&latest_index(&db).await, "45.33.40.8", None),
            Action::Pass
        );
        Ok(())
    }

    /// Turning automatic bans off ends them on the next pass even when that
    /// pass can learn nothing: the evidence store does not answer here.
    #[tokio::test]
    async fn turning_bans_off_ends_them_though_nothing_can_be_learned() -> anyhow::Result<()> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping Shield automatic ban integration: Docker runtime unavailable");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        let sources = Arc::new(ShieldSources::with_feeds(db.clone(), &[]).unwrap());
        db.execute_unprepared(
            "INSERT INTO shield_observed (kind, subject, verdict, reason, first_seen, last_seen, \
             hits, expires_at, banned_at, banned_until, ban_verdict, offences) \
             VALUES ('ip', '45.33.40.7', 'block', 'exploit CVE-2021-41773', now(), now(), 1, \
             now() + interval '7 days', now(), now() + interval '1 hour', 'block', 1)",
        )
        .await?;
        sources.compile_with(true).await?;
        assert_eq!(
            action(&latest_index(&db).await, "45.33.40.7", None),
            Action::Block
        );

        // Nothing listens there, so promotion fails.
        let unreachable = ::clickhouse::Client::default().with_url("http://127.0.0.1:1");
        let learning = ShieldLearning::new(
            db.clone(),
            EvidenceStore::ClickHouse(Box::new(unreachable)),
            sources.clone(),
        );
        let off = PassSettings::default();
        assert!(off.shield.share_observations && !off.shield.auto_ban.enabled);
        let pass = learning.pass(&off).await;
        assert!(
            matches!(pass, Err(LearningError::ClickHouse { .. })),
            "{pass:?}"
        );
        assert_eq!(
            action(&latest_index(&db).await, "45.33.40.7", None),
            Action::Pass
        );
        Ok(())
    }

    /// A sign-in that stopped at its second factor, or at a required
    /// password change, signed nobody in: its address is banned like any
    /// other. One that was completed still protects its address.
    #[tokio::test]
    async fn an_unfinished_sign_in_protects_nobody() -> anyhow::Result<()> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping Shield automatic ban integration: Docker runtime unavailable");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        let sources = Arc::new(ShieldSources::with_feeds(db.clone(), &[]).unwrap());
        let learning = ShieldLearning::new(db.clone(), EvidenceStore::Postgres, sources);
        let on = ShieldAutoBanSettings {
            enabled: true,
            ..ShieldAutoBanSettings::default()
        };
        for address in ["45.33.42.1", "45.33.42.2", "45.33.42.3"] {
            insert_postgres(&db, &[exploit(60, address, None)]).await;
        }
        db.execute_unprepared(
            r#"INSERT INTO ip_geolocations (id, ip_address, country, is_eu, created_at, updated_at) VALUES
                 (911, '45.33.42.1', 'Unknown', false, now(), now()),
                 (912, '45.33.42.2', 'Unknown', false, now(), now()),
                 (913, '45.33.42.3', 'Unknown', false, now(), now());
               INSERT INTO audit_logs (user_agent, operation_type, ip_address_id, audit_date, created_at, data) VALUES
                 ('ua', 'LOGIN_SUCCESS', 911, now() - interval '1 day', now(),
                  '{"user_id":7,"success":true,"login_method":"password","pending_step":"second_factor"}'),
                 ('ua', 'LOGIN_SUCCESS', 912, now() - interval '1 day', now(),
                  '{"user_id":7,"success":true,"login_method":"password","pending_step":"password_change"}'),
                 ('ua', 'LOGIN_SUCCESS', 913, now() - interval '1 day', now(),
                  '{"user_id":7,"success":true,"login_method":"password","pending_step":null}')"#,
        )
        .await?;
        learning.promote().await?.unwrap();
        let bans = learning.ban(&on, &[]).await?.unwrap();
        let mut banned: Vec<&str> = bans.iter().map(|ban| ban.subject.as_str()).collect();
        banned.sort_unstable();
        assert_eq!(banned, ["45.33.42.1", "45.33.42.2"]);
        Ok(())
    }

    /// A dual-stack listener reports an IPv4 client as `::ffff:a.b.c.d` and
    /// the event is stored so; the proposal is for `a.b.c.d`. The ban finds
    /// the events under either form.
    #[tokio::test]
    async fn an_address_stored_in_its_mapped_form_is_banned() -> anyhow::Result<()> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping Shield automatic ban integration: Docker runtime unavailable");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        let sources = Arc::new(ShieldSources::with_feeds(db.clone(), &[]).unwrap());
        let learning = ShieldLearning::new(db.clone(), EvidenceStore::Postgres, sources);
        let on = ShieldAutoBanSettings {
            enabled: true,
            ..ShieldAutoBanSettings::default()
        };
        insert_postgres(
            &db,
            &[
                exploit(60, "::ffff:45.33.43.1", None),
                exploit(50, "45.33.43.1", None),
                exploit(40, "::ffff:45.33.43.2", None),
            ],
        )
        .await;
        learning.promote().await?.unwrap();
        let bans = learning.ban(&on, &[]).await?.unwrap();
        let mut banned: Vec<&str> = bans.iter().map(|ban| ban.subject.as_str()).collect();
        banned.sort_unstable();
        assert_eq!(banned, ["45.33.43.1", "45.33.43.2"]);
        Ok(())
    }

    /// The pass's time limit can run out while the audit entry of bans that
    /// are already stored is being written. The entry is written all the same.
    #[tokio::test]
    async fn a_pass_that_runs_out_of_time_still_audits_its_bans() -> anyhow::Result<()> {
        struct SlowAudits {
            gate: tokio::sync::Semaphore,
            recorded: RecordedAudits,
        }

        #[async_trait::async_trait]
        impl AuditLogger for SlowAudits {
            async fn create_audit_log(
                &self,
                operation: &dyn AuditOperation,
            ) -> temps_core::AuditResult<()> {
                if let Ok(permit) = self.gate.acquire().await {
                    permit.forget();
                }
                self.recorded.create_audit_log(operation).await
            }
        }

        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping Shield automatic ban integration: Docker runtime unavailable");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        let sources = Arc::new(ShieldSources::with_feeds(db.clone(), &[]).unwrap());
        let learning = ShieldLearning::new(db.clone(), EvidenceStore::Postgres, sources);
        let audits = Arc::new(SlowAudits {
            gate: tokio::sync::Semaphore::new(0),
            recorded: RecordedAudits::default(),
        });
        learning.set_audit_logger(audits.clone());
        let on = ShieldAutoBanSettings {
            enabled: true,
            ..ShieldAutoBanSettings::default()
        };
        insert_postgres(&db, &[exploit(60, "45.33.44.1", None)]).await;
        learning.promote().await?.unwrap();

        // The pass is given up on while the audit log is not answering.
        let abandoned =
            tokio::time::timeout(Duration::from_millis(1500), learning.ban(&on, &[])).await;
        assert!(abandoned.is_err(), "the audit entry was not waited for");
        assert!(audits.recorded.0.lock().unwrap().is_empty());

        audits.gate.add_permits(1);
        let written = async {
            while audits.recorded.0.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), written).await?;
        let recorded = audits.recorded.0.lock().unwrap();
        assert_eq!(recorded[0].0, "SHIELD_ADDRESSES_BANNED");
        assert_eq!(recorded[0].1["bans"][0]["subject"], "45.33.44.1");
        Ok(())
    }

    /// A few thousand addresses written into a ClickHouse query pass the
    /// text it parses by default; the query then asks for what it needs.
    #[test]
    fn a_clickhouse_query_naming_thousands_of_addresses_asks_for_room() {
        let few = vec!["::ffff:45.33.40.7".to_string(); 100];
        assert_eq!(ch::max_query_size("SELECT 1", &few, &[0; 100]), None);
        let many: Vec<String> = (0..10_000u32)
            .map(|n| format!("::ffff:45.{}.{}.7", n / 256, n % 256))
            .collect();
        let at = vec![1_800_000_000_000i64; many.len()];
        let needed = ch::max_query_size("SELECT 1", &many, &at).expect("more than the default");
        let written: usize = many.iter().map(|s| s.len() + 3).sum::<usize>() + 14 * at.len();
        assert!(
            needed > written && needed > 262_144,
            "{needed} for {written}"
        );
    }

    /// A pass with room for fewer addresses than have evidence takes those
    /// with an exploit attempt first: one exploit outranks any number of
    /// probes for leaked secrets, so a flood of probing addresses does not
    /// keep the exploiting one from being proposed and banned.
    #[tokio::test]
    async fn a_full_pass_takes_exploit_attempts_before_probes() -> anyhow::Result<()> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping Shield learning integration: Docker runtime unavailable");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        let mut events = vec![exploit(600, "45.33.45.9", None)];
        for prober in ["45.33.45.1", "45.33.45.2", "45.33.45.3"] {
            events.extend((0..5).map(|n| probe(300 + n, prober)));
        }
        insert_postgres(&db, &events).await;
        let now_ms = Utc::now().timestamp_millis();
        let window = Window {
            start_ms: now_ms - millis(WINDOW),
            judged_before_ms: now_ms - millis(ABANDONED_AFTER),
        };
        let txn = db.begin().await?;
        let full = postgres::addresses(&txn, &[], window, 3).await?;
        let everyone = postgres::addresses(&txn, &[], window, MAX_ADDRESSES).await?;
        txn.commit().await?;

        let taken: Vec<(String, u64)> = full
            .iter()
            .map(|a| (a.ip.to_string(), a.exploits))
            .collect();
        assert_eq!(
            taken,
            [
                ("45.33.45.9".to_string(), 1),
                ("45.33.45.1".to_string(), 5),
                ("45.33.45.2".to_string(), 5),
            ]
        );
        // With room for all, nobody is left out.
        assert_eq!(everyone.len(), 4);
        Ok(())
    }

    /// While the evidence for a ban is being read, however slowly, the lock
    /// is free for the other control plane and no transaction is open.
    #[tokio::test]
    async fn a_slow_evidence_read_holds_no_lock() -> anyhow::Result<()> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping Shield automatic ban integration: Docker runtime unavailable");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        let sources = Arc::new(ShieldSources::with_feeds(db.clone(), &[]).unwrap());
        db.execute_unprepared(
            "INSERT INTO shield_observed (kind, subject, verdict, reason, first_seen, last_seen, \
             hits, expires_at) VALUES ('ip', '45.33.40.7', 'block', 'exploit CVE-2021-41773', \
             now(), now(), 1, now() + interval '7 days')",
        )
        .await?;

        // An evidence store that takes the question and never answers it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (asked, was_asked) = tokio::sync::oneshot::channel();
        let silent = tokio::spawn(async move {
            let mut asked = Some(asked);
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
                if let Some(asked) = asked.take() {
                    let _ = asked.send(());
                }
            }
        });
        let slow = ::clickhouse::Client::default().with_url(format!("http://127.0.0.1:{port}"));
        let learning = Arc::new(ShieldLearning::new(
            db.clone(),
            EvidenceStore::ClickHouse(Box::new(slow)),
            sources,
        ));
        let on = ShieldAutoBanSettings {
            enabled: true,
            ..ShieldAutoBanSettings::default()
        };
        let banning = tokio::spawn({
            let learning = learning.clone();
            async move { learning.ban(&on, &[]).await }
        });
        tokio::time::timeout(Duration::from_secs(10), was_asked).await??;

        let txn = db.begin().await?;
        assert!(
            try_lock(&txn, PROMOTE_LOCK).await?,
            "the ban pass holds the lock while it reads the evidence"
        );
        drop(txn);
        assert!(!banning.is_finished());
        banning.abort();
        silent.abort();
        Ok(())
    }

    /// An ingress whose clock runs ahead stamps its events in this
    /// database's future. Its proposal is still first seen no later than the
    /// ban that follows, which is what tells that ban from an earlier
    /// proposal's.
    #[tokio::test]
    async fn a_fast_ingress_clock_does_not_date_a_proposal_after_its_ban() -> anyhow::Result<()> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping Shield automatic ban integration: Docker runtime unavailable");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        let sources = Arc::new(ShieldSources::with_feeds(db.clone(), &[]).unwrap());
        let learning = ShieldLearning::new(db.clone(), EvidenceStore::Postgres, sources);
        let on = ShieldAutoBanSettings {
            enabled: true,
            ..ShieldAutoBanSettings::default()
        };
        // Ten minutes ahead of the database.
        insert_postgres(&db, &[exploit(-600, "45.33.40.7", None)]).await;
        learning.promote().await?.unwrap();
        let bans = learning.ban(&on, &[]).await?.unwrap();
        assert_eq!(bans.len(), 1, "{bans:?}");

        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT first_seen <= now() AS seen_by_now, \
                     banned_at >= first_seen AS ban_is_its_own \
                 FROM shield_observed WHERE subject = '45.33.40.7'",
            ))
            .await?
            .expect("the proposal");
        assert!(row.try_get::<bool>("", "seen_by_now")?);
        assert!(row.try_get::<bool>("", "ban_is_its_own")?);
        Ok(())
    }

    /// The preview counts whoever an hour of probes, or one exploit, at any
    /// time in its window would have had banned.
    #[tokio::test]
    async fn the_preview_finds_every_offender_of_the_week() -> anyhow::Result<()> {
        use crate::storage::shield_stats::{
            OffenderQuery, PostgresShieldStats, ShieldStatsStorage,
        };

        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping Shield ban preview integration: Docker runtime unavailable");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = database.connection_arc();
        insert_postgres(&db, &offending()).await;
        let stats = PostgresShieldStats::new(db);
        for (probe_threshold, expected) in OFFENDERS {
            let mut found = stats
                .offenders(&OffenderQuery {
                    start: Utc::now() - chrono::Duration::days(7),
                    probe_threshold,
                    probe_signatures: auto_ban::probe_signatures(),
                    limit: 100,
                })
                .await?;
            found.sort_unstable();
            let expected: Vec<IpAddr> = expected.iter().map(|text| ip(text)).collect();
            assert_eq!(found, expected, "threshold {probe_threshold}");
        }
        Ok(())
    }

    /// Whom [`offending`] makes an offender at each probe threshold.
    const OFFENDERS: [(u32, &[&str]); 3] = [
        (
            1,
            &[
                "45.33.40.7",
                "45.33.40.8",
                "45.33.40.20",
                "45.33.40.21",
                "45.33.40.22",
                "45.33.40.23",
            ],
        ),
        (
            5,
            &["45.33.40.7", "45.33.40.8", "45.33.40.21", "45.33.40.23"],
        ),
        (6, &["45.33.40.7", "45.33.40.8"]),
    ];

    /// The ClickHouse queries count what the Postgres ones do.
    #[tokio::test]
    async fn clickhouse_evidence_matches_the_rules() -> anyhow::Result<()> {
        use testcontainers::{
            core::{wait::HttpWaitStrategy, ContainerPort, WaitFor},
            runners::AsyncRunner,
            GenericImage, ImageExt,
        };
        let image = GenericImage::new("clickhouse/clickhouse-server", "26.2.5")
            .with_exposed_port(ContainerPort::Tcp(8123))
            .with_wait_for(WaitFor::http(
                HttpWaitStrategy::new("/ping")
                    .with_port(ContainerPort::Tcp(8123))
                    .with_expected_status_code(200u16),
            ))
            .with_env_var("CLICKHOUSE_DB", "shield_test")
            .with_env_var("CLICKHOUSE_PASSWORD", "test");
        let container = match image.start().await {
            Ok(container) => container,
            Err(error) => {
                eprintln!(
                    "Skipping ClickHouse Shield learning test: cannot start container ({error})"
                );
                return Ok(());
            }
        };
        let port = container.get_host_port_ipv4(8123).await?;
        let client = temps_clickhouse::build_client(
            &format!("http://127.0.0.1:{port}"),
            "shield_test",
            "default",
            "test",
            temps_clickhouse::ClickHouseCompression::default(),
        );
        let mut ready = false;
        for _ in 0..50 {
            if client.query("SELECT 1").execute().await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(ready, "ClickHouse never became ready");
        // The table as the event writer creates it.
        client
            .query(
                "CREATE TABLE shield_events (
                   timestamp DateTime64(3),
                   project_id Int32,
                   environment_id Int32,
                   node_id Nullable(Int32),
                   request_id String,
                   kind LowCardinality(String),
                   ip IPv6,
                   ja4 LowCardinality(String) DEFAULT '',
                   verdict Enum8('pass' = 0, 'log' = 1, 'challenge' = 2, 'block' = 3),
                   mode LowCardinality(String),
                   reasons Array(LowCardinality(String)),
                   signature LowCardinality(String) DEFAULT '',
                   host String,
                   path String,
                   user_agent String,
                   difficulty Nullable(UInt8),
                   solve_ms Nullable(UInt32)
                 ) ENGINE = MergeTree
                 ORDER BY (environment_id, timestamp)
                 TTL toDateTime(timestamp) + INTERVAL 30 DAY",
            )
            .execute()
            .await?;
        for e in scenario().into_iter().chain(offending_elsewhere()) {
            client
                .query(
                    "INSERT INTO shield_events (timestamp, project_id, environment_id, request_id, \
                         kind, ip, ja4, verdict, mode, reasons, signature, host, path, user_agent) \
                     SELECT now64(3) - toIntervalSecond(?), 1, 1, 'req', ?, toIPv6(?), ?, \
                         if(? = 'verdict', 'block', 'challenge'), 'selective', [], ?, \
                         'app.example.test', '/x', ?",
                )
                .bind(e.secs_ago)
                .bind(e.kind)
                .bind(&e.ip)
                .bind(e.ja4.unwrap_or(""))
                .bind(e.kind)
                .bind(e.signature.unwrap_or(""))
                .bind(e.user_agent)
                .execute()
                .await?;
        }

        let now_ms = Utc::now().timestamp_millis();
        let window = Window {
            start_ms: now_ms - millis(WINDOW),
            judged_before_ms: now_ms - millis(ABANDONED_AFTER),
        };
        let addresses = ch::addresses(&client, &[], window, MAX_ADDRESSES).await?;
        let sightings = ch::sightings(&client, &[], window).await?;
        let mut promoted = promotions(&addresses, &fingerprints(&sightings));
        promoted.retain(|p| !p.subject.starts_with("45.33.50."));
        assert_eq!(summary(&promoted), expected());
        let abandoned = addresses.iter().find(|a| a.ip == ip("45.33.40.9")).unwrap();
        assert_eq!((abandoned.abandoned_challenges, abandoned.new_hits), (3, 3));

        // What a stored row already counted is not new.
        let blocked = addresses.iter().find(|a| a.ip == ip("45.33.40.7")).unwrap();
        let scanner = fingerprints(&sightings)
            .into_iter()
            .find(|f| f.ja4 == SCANNER_JA4)
            .unwrap();
        let since_ip = [("45.33.40.7".to_string(), blocked.last_seen_ms)];
        let again = ch::addresses(&client, &since_ip, window, MAX_ADDRESSES).await?;
        let again = again.iter().find(|a| a.ip == blocked.ip).unwrap();
        assert_eq!((again.exploits, again.new_hits), (1, 0));

        // A pass with room for fewer addresses than have evidence takes the
        // ones with an exploit attempt first, however hard the others probe.
        let full = ch::addresses(&client, &[], window, 2).await?;
        let taken: Vec<(String, u64, Option<&str>)> = full
            .iter()
            .map(|a| (a.ip.to_string(), a.exploits, a.signature.as_deref()))
            .collect();
        assert_eq!(taken.len(), 2, "{taken:?}");
        assert!(
            taken
                .iter()
                .all(|(_, _, signature)| *signature == Some("CVE-2021-41773")),
            "an exploit attempt outranks the addresses with five probes each: {taken:?}"
        );
        let since_ja4 = [(SCANNER_JA4.to_string(), scanner.last_seen_ms)];
        let again = fingerprints(&ch::sightings(&client, &since_ja4, window).await?);
        let again = again.iter().find(|f| f.ja4 == SCANNER_JA4).unwrap();
        assert_eq!((again.exploit_addresses, again.new_hits), (20, 0));

        // What an automatic ban weighs: only the addresses asked about, only
        // after each one's instant, and only once it is enough.
        let since: Vec<(String, i64)> = ["45.33.50.8", "45.33.50.20", "45.33.50.21"]
            .iter()
            .map(|subject| (subject.to_string(), window.start_ms))
            .chain([("45.33.50.7".to_string(), now_ms)])
            .collect();
        let offences = ch::offences(&client, &since, window.start_ms, 5).await?;
        let mut found: Vec<_> = offences
            .iter()
            .map(|(ip, offence)| (ip.to_string(), offence.exploits, offence.probes))
            .collect();
        found.sort();
        assert_eq!(
            found,
            [
                ("45.33.50.21".to_string(), 0, 5),
                ("45.33.50.8".to_string(), 1, 0)
            ]
        );
        assert_eq!(
            offences[&ip("45.33.50.8")].clients,
            [(CHROME.to_string(), String::new())]
        );
        // More addresses than the text ClickHouse parses by default holds.
        let many: Vec<(String, i64)> = (0..9_000u32)
            .map(|n| (format!("45.{}.{}.9", 100 + n / 256, n % 256), now_ms))
            .chain(since.iter().cloned())
            .collect();
        let offences = ch::offences(&client, &many, window.start_ms, 5).await?;
        assert_eq!(offences.len(), 2, "{:?}", offences.keys());

        // The preview, on the same events as Postgres's.
        let stats_client = client.clone();
        let stats = crate::storage::shield_stats::ClickHouseShieldStats::new(client);
        for (probe_threshold, expected) in OFFENDERS {
            use crate::storage::shield_stats::{OffenderQuery, ShieldStatsStorage};
            let mut found: Vec<String> = stats
                .offenders(&OffenderQuery {
                    start: Utc::now() - chrono::Duration::days(7),
                    probe_threshold,
                    probe_signatures: auto_ban::probe_signatures(),
                    limit: 1_000,
                })
                .await?
                .iter()
                .map(|ip| ip.to_string())
                .filter(|ip| ip.starts_with("45.33.50."))
                .collect();
            found.sort();
            let mut expected: Vec<String> = expected
                .iter()
                .map(|ip| ip.replace("45.33.40.", "45.33.50."))
                .collect();
            expected.sort();
            assert_eq!(found, expected, "threshold {probe_threshold}");
        }

        // One address probing every 13 seconds for six days: 40,000 probes,
        // 277 in its busiest hour. Its probe times are all read at these
        // thresholds, and finding the hour must not cost their square: that
        // takes gigabytes, and this query is allowed one.
        let stats = crate::storage::shield_stats::ClickHouseShieldStats::new(
            stats_client
                .clone()
                .with_setting("max_memory_usage", "1000000000"),
        );
        stats_client
            .query(
                "INSERT INTO shield_events (timestamp, project_id, environment_id, request_id, \
                     kind, ip, ja4, verdict, mode, reasons, signature, host, path, user_agent) \
                 SELECT now64(3) - toIntervalSecond(number * 13), 1, 1, 'req', 'verdict', \
                     toIPv6('45.33.60.1'), '', 'block', 'selective', [], ?, \
                     'app.example.test', '/.env', 'scanner' FROM numbers(40000)",
            )
            .bind(&auto_ban::probe_signatures()[0])
            .execute()
            .await?;
        for (probe_threshold, offends) in [(250, true), (277, true), (278, false), (1000, false)] {
            use crate::storage::shield_stats::{OffenderQuery, ShieldStatsStorage};
            let found = stats
                .offenders(&OffenderQuery {
                    start: Utc::now() - chrono::Duration::days(7),
                    probe_threshold,
                    probe_signatures: auto_ban::probe_signatures(),
                    limit: 1_000,
                })
                .await?;
            assert_eq!(
                found.contains(&ip("45.33.60.1")),
                offends,
                "threshold {probe_threshold}"
            );
        }
        Ok(())
    }
}
