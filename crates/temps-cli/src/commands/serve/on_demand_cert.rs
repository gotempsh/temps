// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Wiring for ADR-018 on-demand HTTP-01 TLS (Layer 5).
//!
//! Both proxy startup paths — the standalone `temps proxy`
//! ([`crate::commands::proxy`]) and the single-binary `temps serve`
//! ([`super::proxy`]) — call [`build_on_demand_cert_manager`] to construct the
//! [`OnDemandCertManager`] when `AppSettings.on_demand_tls.enabled` is true. When
//! the feature is disabled (the default) this returns `None`, so the TLS callback
//! keeps its existing fail-fast behavior with zero behavior change.
//!
//! Responsibilities of this layer (everything outside the manager's own gate):
//!   - read [`OnDemandTlsSettings`] at startup and bail to `None` when disabled;
//!   - derive the on-demand zone from `settings.on_demand_tls.zone` or, failing
//!     that, from the `external_url`'s `*.sslip.io` pattern;
//!   - refuse to enable when `external_url` resolves to loopback (local mode):
//!     Let's Encrypt can't reach `127.0.0.1` for the HTTP-01 challenge (ADR §6);
//!   - build the [`OnDemandCertProvisioner`] adapter over
//!     [`DomainService::provision_on_demand`] (the ACME flow stays in
//!     `temps-domains` — this crate only injects the trait);
//!   - rebuild the in-process state cache from the `domains` table at startup
//!     (rows in `on_demand_pending`/`on_demand_issuing`/`on_demand_failed` within
//!     the last 24h, ADR §3) so a fresh proxy doesn't re-enqueue everything.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use temps_config::{AppSettings, LetsEncryptSettings, OnDemandZoneUnavailable};
use temps_core::EncryptionService;
use temps_database::DbConnection;
use temps_domains::{DefaultCertificateRepository, DomainService, LetsEncryptProvider};
use temps_entities::{domains, settings};
use temps_proxy::on_demand_cert::{
    attempt_may_run_until, AcmeOrderBudget, CertProvisionFailure, OnDemandCertConfig,
    OnDemandCertManager, OnDemandCertProvisioner, OnDemandCertState,
};
use temps_proxy::CachedPeerTable;
use tracing::{info, warn};

/// State-cache seed lookback window (ADR §3): rows older than this are treated as
/// stale and not mirrored into the in-process cache on startup.
const STATE_SEED_LOOKBACK_HOURS: i64 = 24;

/// Adapter that satisfies [`OnDemandCertProvisioner`] by driving
/// [`DomainService::provision_on_demand`]. Lives in the wiring layer so the proxy
/// crate stays free of any `temps-domains`/ACME-client dependency (mirrors the
/// `ContainerLifecycleAdapter` pattern for scale-to-zero).
struct DomainServiceProvisioner {
    domain_service: Arc<DomainService>,
    db: Arc<DbConnection>,
    /// ACME contact email as it was when the proxy started. Only a fallback:
    /// the stored `letsencrypt.email` is read again on every issuance (see
    /// [`Self::resolve_email`]), so an email set after boot -- from the
    /// console banner or the settings page -- takes effect without a restart.
    configured_email: Option<String>,
}

impl DomainServiceProvisioner {
    /// Resolve the ACME account email for this attempt. The stored
    /// `letsencrypt.email` is the single source of truth -- there is NO
    /// fallback to the first user's email or a placeholder, because those
    /// produced invalid contacts (e.g. the `system@localhost` system user).
    ///
    /// The settings row is read on every call: issuance is bounded by the
    /// hourly cap and per-host backoff, so one primary-key lookup per attempt
    /// is negligible next to the ACME order it precedes. If the read itself
    /// fails the boot-time value is used, so a database blip does not turn a
    /// configured install into "no email". Returns empty when unset; the caller
    /// (`provision_on_demand`) treats empty as a clean, logged failure.
    async fn resolve_email(&self) -> String {
        match settings::Entity::find_by_id(1).one(self.db.as_ref()).await {
            Ok(row) => row
                .and_then(|r| acme_email_from_settings_json(r.data))
                .unwrap_or_default(),
            Err(e) => {
                warn!(
                    "on-demand TLS: could not re-read the ACME contact email from settings: {};                      using the value from startup",
                    e
                );
                self.configured_email
                    .as_deref()
                    .map(str::trim)
                    .map(str::to_string)
                    .unwrap_or_default()
            }
        }
    }
}

/// The trimmed, non-empty `letsencrypt.email` of a stored settings document.
fn acme_email_from_settings_json(data: serde_json::Value) -> Option<String> {
    AppSettings::from_json(data)
        .letsencrypt
        .email
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty())
}

#[async_trait]
impl OnDemandCertProvisioner for DomainServiceProvisioner {
    async fn provision(
        &self,
        hostname: &str,
        _email: &str,
        budget: &dyn AcmeOrderBudget,
    ) -> Result<(), CertProvisionFailure> {
        // The manager hands us the boot-time email it was configured with, but
        // the stored setting is re-read here so an email set after boot is
        // honored without a proxy restart.
        let email = self.resolve_email().await;
        self.domain_service
            .provision_on_demand(hostname, &email, budget)
            .await
            .map_err(map_provision_error)
    }

    async fn covered_hostnames(&self, hostnames: &[String]) -> HashSet<String> {
        match self.domain_service.find_covered_hostnames(hostnames).await {
            Ok(covered) => covered,
            Err(e) => {
                // Fail open: `provision_on_demand` re-checks coverage itself, so
                // a lookup error costs at most a skipped no-op job.
                warn!(
                    hosts = hostnames.len(),
                    "on-demand TLS: certificate coverage lookup failed, pre-provisioning without it: {}",
                    e
                );
                HashSet::new()
            }
        }
    }
}

/// Convert a stored backoff deadline to the whole epoch second the proxy's
/// negative cache compares against, rounding any fraction **up**. The cache
/// holds a host while `backoff_until_epoch > now_secs`; rounding down would
/// open it up to a second before the stored deadline, and every attempt in
/// that window is refused by the stored-deadline check in `temps-domains` and
/// re-cached at the same already-elapsed second, so connections keep queuing
/// jobs until the deadline actually passes.
fn deadline_epoch_secs(deadline: chrono::DateTime<chrono::Utc>) -> u64 {
    let secs = deadline.timestamp();
    let secs = if deadline.timestamp_subsec_nanos() > 0 {
        secs.saturating_add(1)
    } else {
        secs
    };
    secs.max(0) as u64
}

/// Map a `DomainServiceError` from the on-demand flow into the proxy-side
/// [`CertProvisionFailure`]. `temps-domains` already persisted the authoritative
/// `on_demand_backoff_until` on the `domains` row and returns that deadline with
/// every failure (the rate-limit `Retry-After`, or the ladder rung); the
/// manager's negative cache must wait exactly that long, because it is what
/// holds the host back. Only when no deadline was stored (the failure state
/// could not be written) do we return `None`, and the manager falls back to its
/// short first rung.
fn map_provision_error(err: temps_domains::DomainServiceError) -> CertProvisionFailure {
    use temps_domains::DomainServiceError as E;
    let error_chain = err.to_string();
    match &err {
        E::OnDemandRateLimited { retry_after, .. } => CertProvisionFailure {
            error_chain,
            category: "rate_limited".to_string(),
            backoff_until_epoch: retry_after.map(deadline_epoch_secs),
        },
        // Nothing was attempted; the manager holds the host until the cap's
        // window rolls over (it owns the cap, so it knows when).
        E::OnDemandOrderCapReached { .. } => CertProvisionFailure {
            error_chain,
            category: "order_cap_reached".to_string(),
            backoff_until_epoch: None,
        },
        E::OnDemandBackoffActive { backoff_until, .. } => CertProvisionFailure {
            error_chain,
            category: "backoff_active".to_string(),
            backoff_until_epoch: Some(deadline_epoch_secs(*backoff_until)),
        },
        E::OnDemandIssuanceFailed {
            category,
            backoff_until,
            ..
        } => CertProvisionFailure {
            error_chain,
            category: category.clone(),
            backoff_until_epoch: backoff_until.map(deadline_epoch_secs),
        },
        _ => CertProvisionFailure {
            error_chain,
            category: "internal".to_string(),
            backoff_until_epoch: None,
        },
    }
}

/// Derive the conventional console host (`console.<zone>`) for the gate's
/// console exemption.
///
/// The installer's quick/sslip.io flow serves the console at `console.<zone>`
/// (e.g. `console.1.2.3.4.sslip.io`) as a fall-through, so it has no
/// `CachedPeerTable` route. The gate exempts exactly this host from the
/// cert-eligible-route check (it is still subject to the in-zone check) so the
/// console gets HTTPS on demand. Returns `None` for an empty zone.
///
/// Note: this only covers the `console.<zone>` convention. A custom-domain
/// (advanced) install serves the console at the bare base domain and ships a
/// wildcard cert that already covers it, so the console there is served from
/// that cert and never reaches the on-demand path — the `console.<zone>`
/// exemption is simply unused in that case (harmless).
fn derive_console_host(zone: &str) -> Option<String> {
    let zone = zone.trim().trim_end_matches('.').to_ascii_lowercase();
    if zone.is_empty() {
        return None;
    }
    Some(format!("console.{zone}"))
}

/// Orders certificates as `letsencrypt` says: from staging or production, and
/// with which key. A startup snapshot, so a change applies at restart.
fn certificate_provider(
    repository: Arc<DefaultCertificateRepository>,
    letsencrypt: &LetsEncryptSettings,
) -> LetsEncryptProvider {
    LetsEncryptProvider::new(repository)
        .with_environment(letsencrypt.environment.clone())
        .with_key_algorithm(letsencrypt.key_algorithm)
}

/// Build the [`OnDemandCertManager`] for a proxy process when on-demand TLS is
/// enabled, or `None` when the feature is off / cannot be safely enabled.
///
/// This runs inside an existing Tokio runtime context (both callers invoke it
/// from `rt.block_on(...)`), so it can spawn the manager's background consumer
/// and perform the startup DB read for the state-cache seed.
///
/// `settings` is the already-fetched `AppSettings` (both startup paths fetch it
/// for `preview_domain`); we reuse it rather than issuing a second query.
pub async fn build_on_demand_cert_manager(
    settings: &AppSettings,
    db: Arc<DbConnection>,
    encryption_service: Arc<EncryptionService>,
    route_table: Arc<CachedPeerTable>,
) -> Option<Arc<OnDemandCertManager>> {
    let zone = match settings.on_demand_zone() {
        Ok(zone) => zone,
        Err(OnDemandZoneUnavailable::Disabled) => return None,
        Err(OnDemandZoneUnavailable::LoopbackExternalUrl) => {
            // Local-mode guard (ADR §6): refuse to enable on loopback and warn.
            warn!(
                external_url = settings.external_url.as_deref().unwrap_or_default(),
                "on-demand TLS is enabled but external_url is loopback (local mode); \
                 Let's Encrypt cannot reach 127.0.0.1 for the HTTP-01 challenge. \
                 Disabling on-demand TLS for this process."
            );
            return None;
        }
        Err(OnDemandZoneUnavailable::NoZone) => {
            warn!(
                "on-demand TLS is enabled but no zone could be derived \
                 (set on_demand_tls.zone, use a *.sslip.io external_url, or set a public \
                 preview domain). \
                 Disabling on-demand TLS for this process."
            );
            return None;
        }
    };
    let cfg = &settings.on_demand_tls;

    let email = settings
        .letsencrypt
        .email
        .as_ref()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty());

    // Warn at boot if on-demand TLS is enabled but has no ACME contact yet:
    // issuance fails cleanly ("no ACME contact email configured") and backs off
    // until one is saved, which is picked up on the next attempt with no
    // restart. There is no fallback by design.
    if email.is_none() {
        warn!(
            "on-demand TLS is enabled but no Let's Encrypt contact email is set \
             (settings.letsencrypt.email is empty). Certificate issuance cannot \
             proceed until one is set in the console (Settings → Certificates) \
             or with `temps setup --letsencrypt-email you@example.com`; no \
             restart is needed."
        );
    }

    // Build the DomainService that drives the ACME flow. Reuses the same
    // repository + LetsEncryptProvider construction as the domains plugin so
    // on-demand issuance is byte-for-byte the same code path as manual
    // provisioning.
    let repository = Arc::new(DefaultCertificateRepository::new(
        db.clone(),
        encryption_service.clone(),
    ));
    let cert_provider = Arc::new(certificate_provider(
        repository.clone(),
        &settings.letsencrypt,
    ));
    // The DNS preflight keeps an environment URL whose hostname has no DNS
    // record yet (e.g. a base domain with only an apex record, no wildcard)
    // from sending an order that cannot validate and spending the CA's
    // failed-authorization budget; it takes the normal backoff ladder instead.
    let domain_service = Arc::new(
        DomainService::new(db.clone(), cert_provider, repository, encryption_service)
            .with_dns_preflight(true),
    );

    let provisioner: Arc<dyn OnDemandCertProvisioner> = Arc::new(DomainServiceProvisioner {
        domain_service,
        db: db.clone(),
        configured_email: email.clone(),
    });

    // Derive the console host so the gate exempts it from the cert-eligible
    // route check. On a sslip.io install the console is served at
    // `console.<zone>` (the deploy-script convention; the proxy itself serves
    // the console as a fall-through for any unmatched host, so it has no route
    // table entry). The console is in-zone, stable, and single — exactly the
    // shape on-demand TLS should cover — so `quick` mode gets console HTTPS
    // without the eager HTTP-01 step the old `testing` mode performed.
    let console_host = derive_console_host(&zone);

    let manager = OnDemandCertManager::new(
        OnDemandCertConfig {
            zone: zone.clone(),
            // The provisioner re-resolves the email per call; this is the boot
            // value passed through to it (and surfaced in logs/tests).
            email: email.unwrap_or_default(),
            max_concurrent: cfg.max_concurrent.max(1),
            hourly_cap: cfg.hourly_cap.max(1),
            console_host,
        },
        route_table,
        provisioner,
    );

    // Rebuild the in-process state cache from the domains table (ADR §3).
    match seed_state_from_db(db.as_ref()).await {
        Ok(seed) => {
            let count = seed.len();
            manager.seed_state(seed);
            info!(
                zone = %zone,
                max_concurrent = cfg.max_concurrent.max(1),
                hourly_cap = cfg.hourly_cap.max(1),
                seeded_hosts = count,
                "on-demand TLS enabled: certificate manager started"
            );
        }
        Err(e) => {
            // Non-fatal: a cold cache only risks duplicate no-op jobs that the
            // DB-level WHERE-NOT-EXISTS guard in provision_on_demand absorbs.
            warn!(
                zone = %zone,
                "on-demand TLS enabled but state-cache seed from DB failed: {}. \
                 Starting with a cold cache.",
                e
            );
        }
    }

    Some(manager)
}

/// Read the `domains` rows currently in an on-demand state (within the lookback
/// window) and translate them into in-process [`OnDemandCertState`] seeds.
async fn seed_state_from_db(
    db: &DbConnection,
) -> Result<Vec<(String, OnDemandCertState)>, sea_orm::DbErr> {
    let cutoff = Utc::now() - ChronoDuration::hours(STATE_SEED_LOOKBACK_HOURS);

    let rows = domains::Entity::find()
        .filter(domains::live())
        .filter(domains::Column::Status.is_in([
            "on_demand_pending",
            "on_demand_issuing",
            "on_demand_failed",
        ]))
        .filter(domains::Column::UpdatedAt.gte(cutoff))
        .all(db)
        .await?;

    let mut seeds = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(state) = seed_for_row(&row.status, row.updated_at, row.on_demand_backoff_until)
        else {
            continue;
        };
        seeds.push((row.domain, state));
    }
    Ok(seeds)
}

/// The in-process state a stored on-demand row seeds, or `None` for a status
/// that is not an on-demand one.
///
/// A row still `on_demand_pending` or `on_demand_issuing` at startup belongs
/// to an attempt that died with the previous process: the job queue and the
/// task are in memory, and nothing now running will ever finish it. Seeding it
/// as in progress would hold its host for good, since nothing clears an
/// in-progress state. It is seeded as a failure that holds the host only until
/// any attempt that could still be running elsewhere has timed out; starting a
/// new attempt overwrites the row, so retrying it is safe.
fn seed_for_row(
    status: &str,
    updated_at: chrono::DateTime<chrono::Utc>,
    backoff_until: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<OnDemandCertState> {
    match status {
        "on_demand_pending" | "on_demand_issuing" => Some(OnDemandCertState::Failed {
            backoff_until_epoch: attempt_may_run_until(deadline_epoch_secs(updated_at)),
        }),
        "on_demand_failed" => {
            // Mirror the persisted backoff; a failed row with no backoff (or
            // one already elapsed) seeds epoch 0 so the gate treats it as
            // "retry allowed" rather than blocking forever.
            let backoff_until_epoch = backoff_until.map(deadline_epoch_secs).unwrap_or(0);
            Some(OnDemandCertState::Failed {
                backoff_until_epoch,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded_backoff(status: &str, updated_ago_secs: i64) -> u64 {
        let updated_at = Utc::now() - ChronoDuration::seconds(updated_ago_secs);
        match seed_for_row(status, updated_at, None) {
            Some(OnDemandCertState::Failed {
                backoff_until_epoch,
            }) => backoff_until_epoch,
            other => panic!("{status} seeded {other:?}, not a failure with a deadline"),
        }
    }

    /// A row left `pending` or `issuing` by a process that is gone must not
    /// seed an in-progress state: nothing running now would ever clear it,
    /// and the host would stay blocked.
    #[test]
    fn a_row_left_in_progress_by_a_dead_process_does_not_block_its_host_for_good() {
        let now = Utc::now().timestamp() as u64;
        for status in ["on_demand_pending", "on_demand_issuing"] {
            // Abandoned long ago: the host may be retried straight away.
            assert!(
                seeded_backoff(status, 3600) <= now,
                "{status} row from an hour ago still blocks its host"
            );
            // Updated just now: held only until its attempt could have timed out.
            let fresh = seeded_backoff(status, 0);
            assert!(fresh > now, "{status} row from now does not hold its host");
            assert!(
                fresh <= attempt_may_run_until(now) + 1,
                "{status} row from now holds its host past an attempt's timeout"
            );
        }
    }

    #[test]
    fn a_failed_row_seeds_its_stored_backoff_and_other_statuses_seed_nothing() {
        let now = Utc::now();
        let until = now + ChronoDuration::minutes(30);
        assert_eq!(
            seed_for_row("on_demand_failed", now, Some(until)),
            Some(OnDemandCertState::Failed {
                backoff_until_epoch: deadline_epoch_secs(until)
            })
        );
        assert_eq!(
            seed_for_row("on_demand_failed", now, None),
            Some(OnDemandCertState::Failed {
                backoff_until_epoch: 0
            })
        );
        assert_eq!(seed_for_row("active", now, None), None);
    }

    #[tokio::test]
    async fn certificates_on_demand_use_the_stored_key() {
        use temps_config::CertificateKeyAlgorithm;
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let encryption = Arc::new(EncryptionService::new(&"0".repeat(64)).unwrap());
        let repository = Arc::new(DefaultCertificateRepository::new(db, encryption));
        for (stored, expected) in [
            (serde_json::json!({}), CertificateKeyAlgorithm::EcdsaP384),
            (
                serde_json::json!({ "letsencrypt": { "key_algorithm": "ecdsa-p256" } }),
                CertificateKeyAlgorithm::EcdsaP256,
            ),
        ] {
            let settings = AppSettings::from_json(stored);
            let provider = certificate_provider(repository.clone(), &settings.letsencrypt);
            assert_eq!(provider.key_algorithm().await.unwrap(), expected);
        }
    }

    #[test]
    fn acme_email_is_read_trimmed_from_stored_settings() {
        let data = serde_json::json!({ "letsencrypt": { "email": "  ops@example.com " } });
        assert_eq!(
            acme_email_from_settings_json(data).as_deref(),
            Some("ops@example.com")
        );
    }

    #[test]
    fn acme_email_absent_blank_or_missing_section_is_none() {
        for data in [
            serde_json::json!({}),
            serde_json::json!({ "letsencrypt": {} }),
            serde_json::json!({ "letsencrypt": { "email": null } }),
            serde_json::json!({ "letsencrypt": { "email": "   " } }),
        ] {
            assert_eq!(acme_email_from_settings_json(data), None);
        }
    }

    async fn provisioner_with(
        stored: Result<Vec<settings::Model>, sea_orm::DbErr>,
        configured_email: Option<&str>,
    ) -> DomainServiceProvisioner {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
        mock = match stored {
            Ok(rows) => mock.append_query_results(vec![rows]),
            Err(e) => mock.append_query_errors(vec![e]),
        };
        let db = Arc::new(mock.into_connection());
        let encryption = Arc::new(
            EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("test encryption key"),
        );
        let repository = Arc::new(DefaultCertificateRepository::new(
            db.clone(),
            encryption.clone(),
        ));
        let provider = Arc::new(LetsEncryptProvider::new(repository.clone()));
        DomainServiceProvisioner {
            domain_service: Arc::new(DomainService::new(
                db.clone(),
                provider,
                repository,
                encryption,
            )),
            db,
            configured_email: configured_email.map(str::to_string),
        }
    }

    fn settings_row(data: serde_json::Value) -> settings::Model {
        settings::Model {
            id: 1,
            data,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn resolve_email_prefers_the_stored_value_over_the_boot_value() {
        // Started without an email, saved one afterwards: the stored value wins.
        let p = provisioner_with(
            Ok(vec![settings_row(
                serde_json::json!({ "letsencrypt": { "email": "ops@example.com" } }),
            )]),
            None,
        )
        .await;
        assert_eq!(p.resolve_email().await, "ops@example.com");
    }

    #[tokio::test]
    async fn resolve_email_follows_a_removed_email_rather_than_the_boot_value() {
        let p = provisioner_with(
            Ok(vec![settings_row(serde_json::json!({}))]),
            Some("old@example.com"),
        )
        .await;
        assert_eq!(p.resolve_email().await, "");
    }

    #[tokio::test]
    async fn resolve_email_falls_back_to_the_boot_value_when_the_read_fails() {
        let p = provisioner_with(
            Err(sea_orm::DbErr::Custom("connection reset".to_string())),
            Some(" boot@example.com "),
        )
        .await;
        assert_eq!(p.resolve_email().await, "boot@example.com");
    }

    #[test]
    fn console_host_derived_from_zone() {
        assert_eq!(
            derive_console_host("1.2.3.4.sslip.io").as_deref(),
            Some("console.1.2.3.4.sslip.io")
        );
    }

    #[test]
    fn console_host_trims_and_lowercases_zone() {
        assert_eq!(
            derive_console_host("  5.6.7.8.SSLIP.IO. ").as_deref(),
            Some("console.5.6.7.8.sslip.io")
        );
    }

    #[test]
    fn console_host_none_for_empty_zone() {
        assert_eq!(derive_console_host("   "), None);
        assert_eq!(derive_console_host(""), None);
    }

    #[test]
    fn map_rate_limited_error_carries_retry_after_epoch() {
        // A Retry-After with a fraction of a second: the cache must not
        // reopen before it, so the epoch rounds up.
        let deadline = chrono::DateTime::from_timestamp(4_102_444_800, 250_000_000).unwrap();
        let err = temps_domains::DomainServiceError::OnDemandRateLimited {
            hostname: "app.1.2.3.4.sslip.io".to_string(),
            detail: "too many certs".to_string(),
            retry_after: Some(deadline),
        };
        let failure = map_provision_error(err);
        assert_eq!(failure.category, "rate_limited");
        assert_eq!(failure.backoff_until_epoch, Some(4_102_444_801));
    }

    #[test]
    fn map_issuance_failed_error_carries_the_persisted_ladder_deadline() {
        // The ladder deadline must reach the proxy's negative cache: without
        // it the cache retried every 5 minutes whatever the ladder said.
        let deadline = chrono::DateTime::from_timestamp(4_102_444_800, 900_000).unwrap();
        let err = temps_domains::DomainServiceError::OnDemandIssuanceFailed {
            hostname: "app.1.2.3.4.sslip.io".to_string(),
            category: "challenge_mismatch".to_string(),
            error_chain: "challenge token not served".to_string(),
            backoff_until: Some(deadline),
        };
        let failure = map_provision_error(err);
        assert_eq!(failure.category, "challenge_mismatch");
        assert_eq!(failure.backoff_until_epoch, Some(4_102_444_801));
    }

    #[test]
    fn map_issuance_failed_error_without_a_stored_deadline_has_none() {
        let err = temps_domains::DomainServiceError::OnDemandIssuanceFailed {
            hostname: "app.1.2.3.4.sslip.io".to_string(),
            category: "internal".to_string(),
            error_chain: "no ACME contact email configured".to_string(),
            backoff_until: None,
        };
        let failure = map_provision_error(err);
        assert_eq!(failure.category, "internal");
        assert_eq!(failure.backoff_until_epoch, None);
    }

    #[test]
    fn map_order_cap_reached_leaves_the_deadline_to_the_manager() {
        // F-tls-1: nothing was attempted; the manager owns the cap and holds
        // the host until its window rolls over.
        let err = temps_domains::DomainServiceError::OnDemandOrderCapReached {
            hostname: "app.1.2.3.4.sslip.io".to_string(),
        };
        let failure = map_provision_error(err);
        assert_eq!(failure.category, "order_cap_reached");
        assert_eq!(failure.backoff_until_epoch, None);
    }

    #[test]
    fn map_backoff_active_error_holds_the_host_until_the_stored_deadline() {
        // A refusal because another process's backoff still runs must hand
        // the proxy that deadline, not let it fall back to the first rung.
        let until = chrono::DateTime::from_timestamp(4_102_444_800, 0).unwrap();
        let err = temps_domains::DomainServiceError::OnDemandBackoffActive {
            hostname: "app.1.2.3.4.sslip.io".to_string(),
            backoff_until: until,
        };
        let failure = map_provision_error(err);
        assert_eq!(failure.category, "backoff_active");
        assert_eq!(failure.backoff_until_epoch, Some(4_102_444_800));
    }

    #[test]
    fn a_fractional_backoff_deadline_never_reopens_the_cache_early() {
        // Regression: rounding down let the proxy retry up to a second before
        // the stored deadline; temps-domains refused each of those attempts
        // and the same elapsed second was cached again, so every connection
        // in that window queued another job.
        let stored = chrono::DateTime::from_timestamp(4_102_444_800, 900_000_000).unwrap();
        let epoch = deadline_epoch_secs(stored);
        assert_eq!(epoch, 4_102_444_801);
        // The proxy holds while `epoch > now_secs`; at the stored deadline's
        // own second the host is still held.
        assert!(epoch > stored.timestamp() as u64);

        let err = temps_domains::DomainServiceError::OnDemandBackoffActive {
            hostname: "app.1.2.3.4.sslip.io".to_string(),
            backoff_until: stored,
        };
        assert_eq!(
            map_provision_error(err).backoff_until_epoch,
            Some(4_102_444_801)
        );
    }

    #[test]
    fn a_whole_second_deadline_is_not_pushed_back() {
        let stored = chrono::DateTime::from_timestamp(4_102_444_800, 0).unwrap();
        assert_eq!(deadline_epoch_secs(stored), 4_102_444_800);
    }

    #[test]
    fn a_deadline_before_the_epoch_clamps_to_zero() {
        let stored = chrono::DateTime::from_timestamp(-10, 500_000_000).unwrap();
        assert_eq!(deadline_epoch_secs(stored), 0);
    }
}
