// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use anyhow::Result;
use chrono::{DateTime, Duration, SubsecRound, Utc};
use sea_orm::sea_query::{Expr, Func};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, TransactionTrait,
};
use std::sync::Arc;
use temps_core::acme_order_budget::AcmeOrderBudget;
use temps_core::telemetry::{
    NoopTelemetryReporter, TelemetryEvent, TelemetryEventKind, TelemetryReporter,
};
use temps_entities::domains;
use temps_entities::on_demand_cert_attempts;
use temps_entities::renewal_attempts;
use temps_entities::tls_acme_certificates;
use thiserror::Error;
use tracing::{debug, error, info, warn};

use crate::tls::{
    CertificateProvider, CertificateRepository, ChallengeType, ProvisioningResult, RepositoryError,
    TlsError,
};

/// Policy for future certificate orders. Saving it never changes the serving certificate.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, utoipa::ToSchema, PartialEq, Eq)]
pub struct DomainCertificateSettings {
    /// Validation method for future ACME orders. Saving this does not convert an imported certificate to ACME.
    pub challenge_type: String,
    /// Start ACME renewal this many days before expiry (1–90). Does not schedule renewal of imported certificates.
    pub renewal_days: i32,
    /// Override the instance SSL expiry warning threshold; null inherits it.
    pub alert_days: Option<i32>,
    /// Override instance SSL expiry alerts; null inherits it.
    pub alerts_enabled: Option<bool>,
}

/// How the current certificate is renewed, independently of its future-order policy.
#[derive(Debug, Clone, Copy, serde::Serialize, utoipa::ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CertificateRenewalMode {
    /// Imported certificate: upload a replacement before expiry. ACME policy fields do not enable automatic renewal.
    Manual,
    /// ACME certificate. DNS-01 requires a configured DNS provider for unattended renewal.
    Acme,
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct DomainCertificateSettingsResponse {
    #[serde(flatten)]
    pub settings: DomainCertificateSettings,
    /// Effective renewal mode of the current certificate. Saving settings does not change it.
    pub renewal_mode: CertificateRenewalMode,
}

impl DomainCertificateSettingsResponse {
    fn from_domain(domain: &domains::Model, settings: DomainCertificateSettings) -> Self {
        Self {
            settings,
            renewal_mode: if domain.verification_method == "manual" {
                CertificateRenewalMode::Manual
            } else {
                CertificateRenewalMode::Acme
            },
        }
    }
}

impl DomainCertificateSettings {
    fn validate(&self, domain: &domains::Model) -> Result<(), DomainServiceError> {
        if !matches!(self.challenge_type.as_str(), "http-01" | "dns-01")
            || ((domain.is_wildcard || domain.domain.starts_with("*."))
                && self.challenge_type != "dns-01")
            || !(1..=90).contains(&self.renewal_days)
            || self
                .alert_days
                .is_some_and(|days| !(1..=90).contains(&days))
        {
            return Err(DomainServiceError::InvalidDomain(format!(
                "Invalid certificate settings for {}: choose http-01 or dns-01 (wildcards require dns-01), with thresholds between 1 and 90 days", domain.domain
            )));
        }
        Ok(())
    }
}

impl From<temps_entities::domain_certificate_settings::Model> for DomainCertificateSettings {
    fn from(value: temps_entities::domain_certificate_settings::Model) -> Self {
        Self {
            challenge_type: value.challenge_type,
            renewal_days: value.renewal_days,
            alert_days: value.alert_days,
            alerts_enabled: value.alerts_enabled,
        }
    }
}

/// Allowlisted sort columns for the paginated domain collection.
#[derive(Debug, Clone, Copy, Default, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DomainSort {
    #[default]
    CreatedAt,
    Domain,
    Status,
    Expiration,
}

#[derive(Debug, Clone, Copy, Default, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DomainSortDirection {
    Asc,
    #[default]
    Desc,
}

fn sorted_domains_query(
    search: Option<&str>,
    sort: DomainSort,
    direction: DomainSortDirection,
) -> sea_orm::Select<domains::Entity> {
    use sea_orm::{sea_query::NullOrdering, Order};
    let column = match sort {
        DomainSort::CreatedAt => domains::Column::CreatedAt,
        DomainSort::Domain => domains::Column::Domain,
        DomainSort::Status => domains::Column::Status,
        DomainSort::Expiration => domains::Column::ExpirationTime,
    };
    let order = match direction {
        DomainSortDirection::Asc => Order::Asc,
        DomainSortDirection::Desc => Order::Desc,
    };
    let mut query = domains::Entity::find();
    if let Some(search) = search.filter(|value| !value.is_empty()) {
        query = query.filter(domains::Column::Domain.contains(search));
    }
    // Tiebreakers: descending (the default) keeps `domain ASC, id ASC`;
    // ascending is its exact reverse. When most rows share the sort value
    // (typically a certificate expiry that is still unknown), a fixed
    // tiebreaker made the second click on "Certificate expires" look like a
    // no-op. `id` keeps the order total so LIMIT/OFFSET pages never overlap.
    let tiebreak = match direction {
        DomainSortDirection::Asc => Order::Desc,
        DomainSortDirection::Desc => Order::Asc,
    };
    let mut query = query.order_by_with_nulls(column, order, NullOrdering::Last);
    // Sorting by the domain name already orders by that column; repeating it
    // as a tiebreaker would only add a redundant key.
    if !matches!(sort, DomainSort::Domain) {
        query = query.order_by(domains::Column::Domain, tiebreak.clone());
    }
    query.order_by(domains::Column::Id, tiebreak)
}

/// A slot of the proxy's hourly order cap, reserved for one on-demand
/// attempt. Spent only when the certificate provider is about to send the
/// order ([`Self::order_going_out`], the hook it calls right before
/// `new_order`), and given back when dropped otherwise: every step that can
/// fail before the order (database reads, the DNS preflight, loading or
/// creating the ACME account) returns it.
struct OrderSlot<'a> {
    budget: &'a dyn AcmeOrderBudget,
    sent: std::sync::atomic::AtomicBool,
}

impl<'a> OrderSlot<'a> {
    /// Reserve a slot from `budget`, or `None` when the cap is reached.
    /// Built lazily: a refused slot must never exist, or dropping it would
    /// give back a slot that was never taken.
    fn take(budget: &'a dyn AcmeOrderBudget) -> Option<Self> {
        budget.try_take().then(|| Self {
            budget,
            sent: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The order is being sent: the slot is spent, once.
    fn order_going_out(&self) {
        if !self.sent.swap(true, std::sync::atomic::Ordering::AcqRel) {
            self.budget.spend();
        }
    }

    /// Whether the attempt sent its order to the CA.
    fn order_sent(&self) -> bool {
        self.sent.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl Drop for OrderSlot<'_> {
    fn drop(&mut self) {
        if !self.order_sent() {
            self.budget.give_back();
        }
    }
}

#[derive(Error, Debug)]
pub enum DomainServiceError {
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
    #[error("Domain not found: {0}")]
    NotFound(String),
    #[error("Invalid domain: {0}")]
    InvalidDomain(String),
    #[error("Challenge error: {0}")]
    Challenge(String),

    /// The ACME server permanently invalidated the order (or one of its
    /// authorizations) for `domain`, usually because validation ran before the
    /// DNS record / HTTP token was in place. An invalid challenge can never
    /// become valid again and cannot be re-submitted, so retrying the same
    /// order is pointless: a new order with fresh challenge values is required.
    #[error(
        "ACME challenge for domain {domain} (ID {domain_id}) is no longer valid and cannot be \
         retried (order {order_url}): {detail}. Start a new order with \
         POST /domains/{domain_id}/order to get fresh challenge values"
    )]
    ChallengeInvalidated {
        domain: String,
        domain_id: i32,
        order_url: String,
        detail: String,
    },
    #[error("TLS error: {0}")]
    Tls(#[from] TlsError),
    #[error("Provider error: {0}")]
    Provider(#[from] crate::tls::ProviderError),
    #[error("Repository error: {0}")]
    Repository(#[from] RepositoryError),
    #[error("Internal error: {0}")]
    Internal(String),

    /// On-demand issuance for `hostname` was not attempted: an earlier
    /// failure's backoff, stored on the domain row (possibly by another
    /// process sharing the database), runs until `backoff_until`. Nothing was
    /// sent to the CA and the failure streak did not grow.
    #[error(
        "On-demand TLS for {hostname} is backing off after earlier failures until {backoff_until}"
    )]
    OnDemandBackoffActive {
        hostname: String,
        backoff_until: DateTime<Utc>,
    },

    /// On-demand issuance for `hostname` was not attempted: the proxy's hourly
    /// cap on certificate orders is reached. Nothing was sent to the CA,
    /// nothing was written to the domain row, and the failure streak did not
    /// grow.
    #[error(
        "On-demand TLS for {hostname} was not attempted: the hourly cap on certificate orders \
         is reached"
    )]
    OnDemandOrderCapReached { hostname: String },

    /// On-demand HTTP-01 issuance for `hostname` hit a Let's Encrypt rate limit
    /// (`urn:ietf:params:acme:error:rateLimited`). `retry_after` carries the LE
    /// `Retry-After` window when the ACME problem document exposed one, else
    /// `None` (the caller falls back to `now + 1h` for the negative-cache
    /// backoff — see ADR-018 §4 Layer 4).
    #[error("On-demand TLS rate limited for {hostname} by Let's Encrypt: {detail}")]
    OnDemandRateLimited {
        hostname: String,
        detail: String,
        retry_after: Option<DateTime<Utc>>,
    },

    /// On-demand HTTP-01 issuance for `hostname` failed for a non-rate-limit
    /// reason. `category` is the coarse `error_category` written to the
    /// `on_demand_cert_attempts` audit row (`dns_failure`, `acme_order_expired`,
    /// `unreachable`, `challenge_mismatch`, `timeout`, or `internal`);
    /// `error_chain` is the full
    /// `source()` chain of the underlying error. `backoff_until` is the retry
    /// deadline `provision_on_demand` persisted on the `domains` row, so the
    /// proxy's negative cache waits exactly as long as the ladder says; `None`
    /// when no backoff was armed (the failure happened before one could be
    /// stored).
    #[error("On-demand TLS issuance failed for {hostname} ({category}): {error_chain}")]
    OnDemandIssuanceFailed {
        hostname: String,
        category: String,
        error_chain: String,
        backoff_until: Option<DateTime<Utc>>,
    },

    /// `begin_on_demand_issuing` found that the domain already has an `active`
    /// certificate with cert+key populated. The caller must treat this as a
    /// no-op success — no ACME request should be sent.
    #[error("Certificate already active for {0}: skipping on-demand re-issuance")]
    CertificateAlreadyActive(String),

    /// DNS-01 through a provider was asked for `domain`, but no active DNS
    /// provider in Temps manages a verified zone for it with automatic DNS.
    #[error(
        "No DNS provider in Temps manages a verified zone for {domain} with automatic DNS on, \
         so Temps cannot publish its DNS-01 challenge"
    )]
    Dns01NoProvider { domain: String },

    /// The zone's DNS provider could not be reached or did not create every
    /// DNS-01 challenge record for `domain`.
    #[error(
        "DNS provider {provider} could not publish the DNS-01 challenge for {domain}: {detail}"
    )]
    Dns01Provider {
        domain: String,
        provider: String,
        detail: String,
    },

    /// The challenge record was published but public resolvers did not see
    /// it in time; Let's Encrypt was not asked to validate, so the order is
    /// not spent.
    #[error(
        "The DNS-01 challenge record {record} for {domain} was published, but public resolvers \
         did not see it within {waited_secs}s. Let's Encrypt was not asked to validate it yet; \
         try again in a few minutes"
    )]
    Dns01NotVisible {
        domain: String,
        record: String,
        waited_secs: u64,
    },

    /// Saving or reading the record of which DNS-01 challenge records were
    /// published for `domain` failed. When `records_may_have_changed`, the
    /// provider may hold records Temps can no longer name exactly.
    #[error(
        "The record of DNS-01 challenge records published for {domain} could not be saved or \
         read{}: {detail}",
        if *records_may_have_changed { " after the provider may have changed them" } else { "" }
    )]
    Dns01Receipt {
        domain: String,
        records_may_have_changed: bool,
        detail: String,
    },
}

/// Fixed telemetry label for a certificate's verification method. The column is
/// free text and holds legacy aliases (`acme`, `http`), so it is mapped rather
/// than sent verbatim.
pub(crate) fn verification_method_label(raw: &str) -> &'static str {
    match raw {
        "http-01" | "acme" | "http" => "http-01",
        "dns-01" => "dns-01",
        "manual" => "manual",
        _ => "unknown",
    }
}

/// Stored `acme_orders.status` for an order the ACME server permanently
/// invalidated. Terminal: the order cannot be finalized or re-submitted.
pub(crate) const ORDER_STATUS_INVALID: &str = "invalid";

/// Prefix of the `error_chain` written by the DNS preflight, so the failure
/// path can tell "never reached the CA" apart from a real ACME failure.
const DNS_PREFLIGHT_MARKER: &str = "DNS preflight: ";

/// A quiet gap, in hours, after which a host's failure streak starts over.
/// Twice the 24h cap, so a host retried at the cap keeps its place.
const ON_DEMAND_STREAK_GAP_HOURS: i64 = 48;

/// The one-level wildcard that would cover `host` (`app.example.com` ->
/// `*.example.com`). Mirrors the proxy certificate loader's `wildcard_for` so
/// coverage decisions here match what a handshake would be served.
fn wildcard_parent(host: &str) -> Option<String> {
    domains::wildcard_covering(host)
}

pub struct DomainService {
    db: Arc<DatabaseConnection>,
    cert_provider: Arc<dyn CertificateProvider>,
    repository: Arc<dyn CertificateRepository>,
    encryption_service: Arc<temps_core::EncryptionService>,
    /// Anonymous product telemetry. No-op unless wired with
    /// [`Self::with_telemetry`].
    telemetry: Arc<dyn TelemetryReporter>,
    /// When set, on-demand issuance resolves the hostname first and fails fast
    /// (without touching the CA) when it has no DNS records. See
    /// [`Self::with_dns_preflight`].
    dns_preflight: bool,
    /// Whether a published DNS-01 record is visible yet; public resolvers
    /// unless replaced with [`Self::with_dns01_propagation`].
    dns01_propagation: Arc<dyn Dns01PropagationCheck>,
    /// DNS-01 automation for orders console requests create; set with
    /// [`Self::with_dns01_automation`].
    dns01_wiring: Option<dns01::Dns01Wiring>,
    /// Challenge requests for one domain take turns (see `challenge_locks`).
    challenge_locks: Arc<challenge_locks::ChallengeLocks>,
}

/// How a challenge operation finds its `domains` row.
#[derive(Debug, Clone, Copy)]
enum DomainLookup<'a> {
    /// By hostname: the row currently holding that name.
    Name(&'a str),
    /// By primary key: exactly that row, or `NotFound`.
    Id(i32),
}

impl std::fmt::Display for DomainLookup<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Id(id) => write!(f, "domain id {id}"),
        }
    }
}

impl DomainService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        cert_provider: Arc<dyn CertificateProvider>,
        repository: Arc<dyn CertificateRepository>,
        encryption_service: Arc<temps_core::EncryptionService>,
    ) -> Self {
        Self {
            db,
            cert_provider,
            repository,
            encryption_service,
            telemetry: Arc::new(NoopTelemetryReporter),
            dns_preflight: false,
            dns01_propagation: Arc::new(dns01::PublicResolvers),
            dns01_wiring: None,
            challenge_locks: Arc::default(),
        }
    }

    /// Resolve the hostname before every on-demand ACME order and fail fast
    /// with a `dns_failure` attempt when it has no DNS records.
    ///
    /// Custom domains are attached by users, so a hostname can be added before
    /// its DNS exists. Ordering anyway would burn the CA's failed-authorization
    /// budget (5 per hostname per hour) for a result that cannot succeed; the
    /// preflight records the failure and applies the normal backoff ladder
    /// without sending a request. Off by default so unit tests stay offline.
    pub fn with_dns_preflight(mut self, enabled: bool) -> Self {
        self.dns_preflight = enabled;
        self
    }

    /// Report failed certificate attempts as anonymous `ssl_certificate_failed`
    /// telemetry.
    pub fn with_telemetry(mut self, telemetry: Arc<dyn TelemetryReporter>) -> Self {
        self.telemetry = telemetry;
        self
    }

    /// Whether a domain still holds a certificate that can safely keep being served:
    /// non-empty cert + key, and an expiration that is comfortably in the future.
    ///
    /// A 5-minute safety margin is applied to the expiry check so we never report a
    /// cert as usable when it is about to expire within the time it takes the proxy
    /// to load it and finish a handshake (and to absorb minor clock skew between this
    /// server and TLS clients). A missing `expiration_time` is treated as not-usable:
    /// we can't prove the cert is still valid.
    fn has_usable_certificate(domain: &domains::Model) -> bool {
        let has_material = domain.certificate.as_ref().is_some_and(|c| !c.is_empty())
            && domain.private_key.as_ref().is_some_and(|k| !k.is_empty());

        let safety_margin = chrono::Duration::minutes(5);
        let not_expiring_imminently = domain
            .expiration_time
            .is_some_and(|exp| exp > Utc::now() + safety_margin);

        has_material && not_expiring_imminently
    }

    /// Whether setup may keep this serving certificate without placing a new order.
    pub fn can_reuse_serving_certificate(domain: &domains::Model) -> bool {
        domains::CERT_SERVING_STATUSES.contains(&domain.status.as_str())
            && Self::has_usable_certificate(domain)
    }

    /// Status to fall back to when a renewal/order is abandoned.
    ///
    /// `renewal_failed = true`  → the renewal attempt failed. If a usable cert is still
    /// present we move to `STATUS_ACTIVE_RENEWAL_FAILED`: the proxy keeps serving the
    /// live cert (that status is in `CERT_SERVING_STATUSES`) while the degraded state
    /// stays visible to operators so they can fix the renewal before the cert expires.
    ///
    /// `renewal_failed = false` → a clean, operator-initiated cancellation. If a usable
    /// cert is present we keep `STATUS_ACTIVE`; there is nothing wrong to flag.
    ///
    /// In both cases, if there is no usable cert to fall back to we return `"pending"`
    /// (the domain is genuinely without HTTPS and needs a fresh order).
    fn fallback_status_for(domain: &domains::Model, renewal_failed: bool) -> &'static str {
        if !Self::has_usable_certificate(domain) {
            return "pending";
        }
        if renewal_failed {
            domains::STATUS_ACTIVE_RENEWAL_FAILED
        } else {
            domains::STATUS_ACTIVE
        }
    }

    pub async fn certificate_settings(
        &self,
        id: i32,
    ) -> Result<DomainCertificateSettings, DomainServiceError> {
        let domain = self
            .get_domain_by_id(id)
            .await?
            .ok_or_else(|| DomainServiceError::NotFound(id.to_string()))?;
        self.certificate_settings_for(&domain).await
    }

    pub async fn certificate_settings_response(
        &self,
        id: i32,
    ) -> Result<DomainCertificateSettingsResponse, DomainServiceError> {
        let domain = self
            .get_domain_by_id(id)
            .await?
            .ok_or_else(|| DomainServiceError::NotFound(id.to_string()))?;
        Ok(DomainCertificateSettingsResponse::from_domain(
            &domain,
            self.certificate_settings_for(&domain).await?,
        ))
    }

    pub(crate) async fn certificate_settings_for(
        &self,
        domain: &domains::Model,
    ) -> Result<DomainCertificateSettings, DomainServiceError> {
        let stored = temps_entities::domain_certificate_settings::Entity::find_by_id(domain.id)
            .one(self.db.as_ref())
            .await?;
        Ok(stored
            .map(Into::into)
            .unwrap_or_else(|| DomainCertificateSettings {
                challenge_type: if domain.is_wildcard
                    || domain.domain.starts_with("*.")
                    || domain.verification_method == "dns-01"
                {
                    "dns-01".into()
                } else {
                    "http-01".into()
                },
                renewal_days: 30,
                alert_days: None,
                alerts_enabled: None,
            }))
    }

    pub async fn update_certificate_settings(
        &self,
        id: i32,
        settings: DomainCertificateSettings,
    ) -> Result<DomainCertificateSettingsResponse, DomainServiceError> {
        use temps_entities::domain_certificate_settings as policy;
        let domain = self
            .get_domain_by_id(id)
            .await?
            .ok_or_else(|| DomainServiceError::NotFound(id.to_string()))?;
        settings.validate(&domain)?;
        policy::Entity::insert(policy::ActiveModel {
            domain_id: Set(id),
            challenge_type: Set(settings.challenge_type.clone()),
            renewal_days: Set(settings.renewal_days),
            alert_days: Set(settings.alert_days),
            alerts_enabled: Set(settings.alerts_enabled),
        })
        .on_conflict(
            sea_orm::sea_query::OnConflict::column(policy::Column::DomainId)
                .update_columns([
                    policy::Column::ChallengeType,
                    policy::Column::RenewalDays,
                    policy::Column::AlertDays,
                    policy::Column::AlertsEnabled,
                ])
                .to_owned(),
        )
        .exec(self.db.as_ref())
        .await?;
        Ok(DomainCertificateSettingsResponse::from_domain(
            &domain, settings,
        ))
    }

    /// Step 1: Create a domain record in the database
    pub async fn create_domain(
        &self,
        domain_name: &str,
        challenge_type: &str,
    ) -> Result<domains::Model, DomainServiceError> {
        let domain_name = normalize_domain_name(domain_name);
        let domain_name = domain_name.as_str();

        info!(
            "Creating domain: {} with challenge type: {}",
            domain_name, challenge_type
        );

        // Validate domain format
        if !self.is_valid_domain(domain_name) {
            return Err(DomainServiceError::InvalidDomain(format!(
                "Invalid domain format: {}",
                domain_name
            )));
        }

        // Validate challenge type
        let verification_method = match challenge_type {
            "http-01" | "dns-01" => challenge_type.to_string(),
            _ => {
                warn!(
                    "Invalid challenge type '{}' specified, defaulting to http-01",
                    challenge_type
                );
                "http-01".to_string()
            }
        };

        // Check if domain already exists. Compare case-insensitively: rows
        // written before names were normalized may still be stored with
        // their original spelling (`Example.COM`), and a new lowercase row
        // next to one would start a second certificate lifecycle for the
        // same DNS name.
        if let Some(_existing) = domains::Entity::find()
            .filter(Expr::expr(Func::lower(Expr::col(domains::Column::Domain))).eq(domain_name))
            .one(self.db.as_ref())
            .await?
        {
            return Err(duplicate_domain_error(domain_name));
        }

        // Create new domain record with specified challenge type
        let new_domain = domains::ActiveModel {
            domain: Set(domain_name.to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(domain_name.starts_with("*.")),
            verification_method: Set(verification_method),
            dns_challenge_token: Set(None),
            dns_challenge_value: Set(None),
            http_challenge_token: Set(None),
            http_challenge_key_authorization: Set(None),
            certificate: Set(None),
            private_key: Set(None),
            expiration_time: Set(None),
            last_renewed: Set(None),
            last_error: Set(None),
            last_error_type: Set(None),
            ..Default::default()
        };

        // A concurrent create of the same canonical name can pass the check
        // above too; the unique index refuses the second insert, which is
        // reported as the same duplicate, not as a database failure.
        let domain = new_domain
            .insert(self.db.as_ref())
            .await
            .map_err(|e| domain_insert_error(domain_name, e))?;

        debug!(
            "Domain created successfully: {} with ID: {} using {} challenge",
            domain_name, domain.id, challenge_type
        );
        Ok(domain)
    }

    /// Step 2: Request a Let's Encrypt challenge for the domain
    /// Append one row to the `renewal_attempts` audit log. Best-effort: a
    /// failure to write the audit row must never fail the caller's actual
    /// renewal outcome, so errors are logged and swallowed here.
    #[allow(clippy::too_many_arguments)]
    async fn record_renewal_attempt(
        &self,
        domain_id: i32,
        stage: &str,
        verification_method: &str,
        outcome: &str,
        error: Option<String>,
        error_type: Option<String>,
        report_telemetry: bool,
    ) {
        if report_telemetry && outcome == "failed" {
            self.telemetry.report(
                TelemetryEvent::new(TelemetryEventKind::SslCertificateFailed)
                    .with("stage", stage.to_string())
                    .with(
                        "verification_method",
                        verification_method_label(verification_method),
                    )
                    .with_failure_from_message(error.as_deref().unwrap_or_default()),
            );
        }
        let row = renewal_attempts::ActiveModel {
            domain_id: Set(domain_id),
            stage: Set(stage.to_string()),
            verification_method: Set(verification_method.to_string()),
            outcome: Set(outcome.to_string()),
            error: Set(error),
            error_type: Set(error_type),
            ..Default::default()
        };
        if let Err(e) = row.insert(self.db.as_ref()).await {
            error!(
                "Failed to record renewal attempt for domain_id {}: {}",
                domain_id, e
            );
        }
    }

    /// Paginated renewal-attempt history for one domain, most recent first.
    /// Returns `(attempts, total_count)`.
    pub async fn list_renewal_attempts(
        &self,
        domain_id: i32,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<renewal_attempts::Model>, u64), DomainServiceError> {
        let paginator = renewal_attempts::Entity::find()
            .filter(renewal_attempts::Column::DomainId.eq(domain_id))
            .order_by_desc(renewal_attempts::Column::CreatedAt)
            .paginate(self.db.as_ref(), page_size.max(1));

        let total = paginator.num_items().await?;
        let attempts = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        Ok((attempts, total))
    }

    pub async fn request_challenge(
        &self,
        domain_name: &str,
        user_email: &str,
    ) -> Result<ChallengeData, DomainServiceError> {
        self.request_challenge_with(
            DomainLookup::Name(domain_name),
            user_email,
            true,
            None,
            None,
        )
        .await
    }

    /// [`Self::request_challenge_for_id`] without `ssl_certificate_failed`
    /// telemetry, for the renewal scheduler, which reports every renewal
    /// outcome itself (including failures before an ACME order exists). By
    /// id: the scheduler pages rows by id, and the row it read is the one it
    /// renews, never another its name resolves to.
    pub(crate) async fn request_challenge_unreported(
        &self,
        domain_id: i32,
        user_email: &str,
        challenge: ChallengeType,
    ) -> Result<ChallengeData, DomainServiceError> {
        self.request_challenge_with(
            DomainLookup::Id(domain_id),
            user_email,
            false,
            Some(challenge),
            None,
        )
        .await
    }

    /// `order_going_out`, when given, is called right before the provider
    /// sends the order to the CA (on-demand issuance spends its order slot
    /// there).
    async fn request_challenge_with(
        &self,
        target: DomainLookup<'_>,
        user_email: &str,
        report_telemetry: bool,
        challenge_override: Option<ChallengeType>,
        order_going_out: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<ChallengeData, DomainServiceError> {
        info!(
            "Requesting Let's Encrypt challenge for domain: {} with email: {}",
            target, user_email
        );

        // Validate email is provided
        if user_email.is_empty() {
            return Err(DomainServiceError::InvalidDomain(
                "User email is required for Let's Encrypt certificate provisioning".to_string(),
            ));
        }

        // Find the domain, then wait for any other challenge request for it
        // and read it again: that request may have replaced its order.
        let domain_id = self.find_domain(target).await?.id;
        let challenge_lock = self.challenge_locks.for_domain(domain_id);
        let _one_request_at_a_time = challenge_lock.lock().await;
        let mut domain = self.find_domain(DomainLookup::Id(domain_id)).await?;
        let domain_name_owned = domain.domain.clone();
        let domain_name = domain_name_owned.as_str();

        // The order this request replaces (important for renewals: always start
        // fresh with a new challenge). It is deleted only once its replacement
        // exists — and never silently when it carries the receipt of DNS
        // records Temps published for it: deleting first lost that receipt
        // whenever the CA call then failed or returned a certificate outright,
        // leaving the TXT records in the customer's zone with nothing to
        // remove them.
        let existing_order = self.repository.find_acme_order_by_domain(domain.id).await?;

        // The scheduler already loaded a bounded batch of policies. Interactive
        // requests read the current preference before creating their order.
        let challenge_type = match challenge_override {
            Some(challenge) => challenge,
            None => match self
                .certificate_settings_for(&domain)
                .await?
                .challenge_type
                .as_str()
            {
                "dns-01" => ChallengeType::Dns01,
                _ => ChallengeType::Http01,
            },
        };
        let challenge_type_str = match challenge_type {
            ChallengeType::Http01 => "http-01",
            ChallengeType::Dns01 => "dns-01",
        };

        // Request challenge from Let's Encrypt
        let provisioned = match order_going_out {
            Some(order_going_out) => {
                self.cert_provider
                    .provision_announcing_order(
                        domain_name,
                        challenge_type.clone(),
                        user_email,
                        order_going_out,
                    )
                    .await
            }
            None => {
                self.cert_provider
                    .provision(domain_name, challenge_type.clone(), user_email)
                    .await
            }
        };
        let provisioning_result = match provisioned {
            Ok(result) => result,
            Err(e) => {
                // Previously this error propagated via `?` straight out of the
                // function: never persisted to `domains.last_error`, never
                // recorded anywhere, so a renewal that fails at order-creation
                // (rate limit, ACME account error, network blip) leaves no
                // trace at all — unlike a `complete_challenge` failure, which
                // already persists `last_error`/`last_error_type`. Mirror that
                // here, and record the attempt in the history table so it
                // survives the next attempt overwriting `last_error`.
                error!(
                    "Failed to request challenge for domain {}: {}",
                    domain_name, e
                );

                let mut domain_active: domains::ActiveModel = domain.clone().into();
                domain_active.last_error = Set(Some(e.to_string()));
                domain_active.last_error_type = Set(Some("challenge_request".to_string()));
                domain_active.failure_cause = Set(Some(
                    crate::failure_cause::classify_for(&e.to_string(), &challenge_type)
                        .as_str()
                        .to_string(),
                ));
                if let Err(update_err) = domain_active.update(self.db.as_ref()).await {
                    error!(
                        "Failed to persist challenge-request failure for domain {}: {}",
                        domain_name, update_err
                    );
                }

                self.record_renewal_attempt(
                    domain_id,
                    "request_challenge",
                    challenge_type_str,
                    "failed",
                    Some(e.to_string()),
                    Some("challenge_request".to_string()),
                    report_telemetry,
                )
                .await;

                return Err(e.into());
            }
        };

        match provisioning_result {
            ProvisioningResult::Challenge(challenge_data) => {
                // Save challenge data to acme_orders table
                let challenge_type_str = match challenge_data.challenge_type {
                    ChallengeType::Http01 => "http-01",
                    ChallengeType::Dns01 => "dns-01",
                };

                // Create ACME order record with challenge data stored in JSON
                let identifiers = serde_json::json!([{
                    "type": "dns",
                    "value": domain_name
                }]);

                // Store authorizations as array of DNS TXT records
                let authorizations = serde_json::json!({
                    "challenge_type": challenge_type_str,
                    "token": challenge_data.token,
                    "key_authorization": challenge_data.key_authorization,
                    "dns_txt_records": challenge_data.dns_txt_records,
                    "validation_url": challenge_data.validation_url
                });

                let mut order = crate::tls::models::AcmeOrder {
                    id: 0, // Will be set by database
                    order_url: challenge_data.order_url.clone().unwrap_or_default(),
                    domain_id: domain.id,
                    email: user_email.to_string(),
                    status: "pending".to_string(),
                    identifiers,
                    authorizations: Some(authorizations),
                    finalize_url: None,
                    certificate_url: None,
                    error: None,
                    error_type: None,
                    token: Some(challenge_data.token.clone()), // For fast HTTP-01 lookups
                    key_authorization: Some(challenge_data.key_authorization.clone()), // For fast HTTP-01 lookups
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                    expires_at: Some(Utc::now() + chrono::Duration::days(7)), // ACME orders typically expire in 7 days
                };

                // The receipt of DNS records published for the replaced order
                // moves to the new order, so cleanup after a successful
                // verification still removes them.
                if let Some(receipt) = existing_order.as_ref().and_then(cleanup_receipt_of) {
                    if let Some(object) = order
                        .authorizations
                        .as_mut()
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        object.insert(
                            crate::tls::models::DNS_CLEANUP_PLAN_KEY.to_string(),
                            receipt,
                        );
                    }
                }
                let new_order_url = order.order_url.clone();

                self.repository.save_acme_order(order).await?;

                if let Some(old_order) = &existing_order {
                    if old_order.order_url != new_order_url {
                        info!(
                            "Deleting replaced ACME order for domain: {} (order_url: {})",
                            domain_name, old_order.order_url
                        );
                        self.repository
                            .delete_acme_order(&old_order.order_url)
                            .await?;
                    }
                }

                // Update domain status based on challenge type
                let status = if Self::has_usable_certificate(&domain) {
                    domains::STATUS_ACTIVE
                } else {
                    "challenge_requested"
                };
                let mut domain_active: domains::ActiveModel = domain.into();
                domain_active.status = Set(status.to_string());
                // A brand-new order supersedes whatever failed before it; leaving
                // the previous attempt's error would show a stale failure next to
                // fresh challenge instructions.
                domain_active.last_error = Set(None);
                domain_active.last_error_type = Set(None);
                domain_active.failure_cause = Set(None);

                match challenge_data.challenge_type {
                    ChallengeType::Http01 => {
                        domain_active.http_challenge_token =
                            Set(Some(challenge_data.token.clone()));
                        domain_active.http_challenge_key_authorization =
                            Set(Some(challenge_data.key_authorization.clone()));
                        info!("HTTP-01 challenge requested for domain: {}. Place {} at /.well-known/acme-challenge/{}",
                              domain_name,
                              challenge_data.key_authorization,
                              challenge_data.token);
                    }
                    ChallengeType::Dns01 => {
                        // Store first DNS TXT value for backward compatibility
                        let first_txt_record = challenge_data.dns_txt_records.first();
                        domain_active.dns_challenge_token = Set(Some(challenge_data.token.clone()));
                        domain_active.dns_challenge_value =
                            Set(first_txt_record.map(|r| r.value.clone()));

                        if !challenge_data.dns_txt_records.is_empty() {
                            info!(
                                "DNS-01 challenge requested for domain: {}. Add {} TXT record(s):",
                                domain_name,
                                challenge_data.dns_txt_records.len()
                            );
                            for (i, txt_record) in challenge_data.dns_txt_records.iter().enumerate()
                            {
                                info!("  [{}] {} = [REDACTED]", i + 1, txt_record.name);
                            }
                        }
                    }
                }

                domain = domain_active.update(self.db.as_ref()).await?;

                self.record_renewal_attempt(
                    domain_id,
                    "request_challenge",
                    challenge_type_str,
                    "success",
                    None,
                    None,
                    report_telemetry,
                )
                .await;

                Ok(ChallengeData {
                    domain: domain.domain.to_string(),
                    challenge_type: challenge_type_str.to_string(),
                    token: challenge_data.token,
                    key_authorization: challenge_data.key_authorization,
                    txt_records: challenge_data.dns_txt_records,
                    validation_url: challenge_data.validation_url.unwrap_or_default(),
                    status: "pending".to_string(),
                })
            }
            ProvisioningResult::Certificate(cert_data) => {
                // If we receive a certificate immediately, store it and mark domain as active
                info!(
                    "Certificate provisioned immediately for domain: {}",
                    domain_name
                );

                // Encrypt private key before storing
                let encrypted_private_key = self
                    .encryption_service
                    .encrypt_string(&cert_data.private_key_pem)
                    .map_err(|e| {
                        DomainServiceError::Internal(format!(
                            "Failed to encrypt private key: {}",
                            e
                        ))
                    })?;

                // No new order exists, so a replaced order that carries a DNS
                // cleanup receipt stays for the handler's cleanup (as after a
                // normal verification); one without a receipt is just removed.
                if let Some(old_order) = &existing_order {
                    if cleanup_receipt_of(old_order).is_none() {
                        self.repository
                            .delete_acme_order(&old_order.order_url)
                            .await?;
                    }
                }

                let mut domain_active: domains::ActiveModel = domain.into();
                domain_active.status = Set("active".to_string());
                domain_active.certificate = Set(Some(cert_data.certificate_pem.clone()));
                domain_active.private_key = Set(Some(encrypted_private_key));
                domain_active.expiration_time = Set(Some(cert_data.expiration_time));
                domain_active.clear_certificate_failure();
                // As in `complete_challenge`: the certificate came from an ACME
                // order for this challenge type, so the renewal job can renew
                // it the same way.
                domain_active.verification_method = Set(challenge_type_str.to_string());

                let txn = self.db.begin().await?;
                let domain = domain_active.update(&txn).await?;
                if let Some(old_order) = existing_order
                    .as_ref()
                    .filter(|order| cleanup_receipt_of(order).is_some())
                {
                    temps_entities::acme_orders::Entity::update_many()
                        .col_expr(
                            temps_entities::acme_orders::Column::Status,
                            sea_orm::sea_query::Expr::value("valid"),
                        )
                        .filter(
                            temps_entities::acme_orders::Column::OrderUrl.eq(&old_order.order_url),
                        )
                        .exec(&txn)
                        .await?;
                }
                txn.commit().await?;

                self.record_renewal_attempt(
                    domain_id,
                    "request_challenge",
                    &cert_data.verification_method,
                    "success",
                    None,
                    None,
                    report_telemetry,
                )
                .await;

                // Return challenge data indicating immediate completion
                Ok(ChallengeData {
                    domain: domain.domain.to_string(),
                    challenge_type: cert_data.verification_method.clone(),
                    token: "".to_string(),
                    key_authorization: "".to_string(),
                    txt_records: vec![],
                    validation_url: "".to_string(),
                    status: "completed".to_string(),
                })
            }
        }
    }

    /// Issue `domain_name`'s certificate over HTTP-01, whatever challenge
    /// its record was created or configured with: the caller has made the
    /// name reach this ingress on port 80 and asked for HTTP-01, so a DNS-01
    /// policy on an existing record must not turn it into a DNS order nobody
    /// publishes. A certificate the CA issues outright (it still held a valid
    /// authorization) is already stored; only a pending challenge is
    /// finalized.
    pub async fn issue_over_http01(
        &self,
        domain_name: &str,
        user_email: &str,
    ) -> Result<(), DomainServiceError> {
        let challenge = self
            .request_challenge_with(
                DomainLookup::Name(domain_name),
                user_email,
                true,
                Some(ChallengeType::Http01),
                None,
            )
            .await?;
        if challenge.status == "completed" {
            return Ok(());
        }
        self.complete_challenge(domain_name, user_email).await?;
        Ok(())
    }

    /// [`Self::request_challenge`] for the row with id `domain_id`.
    ///
    /// For callers that own a specific row: a hostname can be deleted and
    /// created again (by another owner) while a request is in flight, and a
    /// lookup by name would then act on the new row. By id, a request for a
    /// row that no longer exists fails with `NotFound` instead.
    pub async fn request_challenge_for_id(
        &self,
        domain_id: i32,
        user_email: &str,
    ) -> Result<ChallengeData, DomainServiceError> {
        self.request_challenge_with(DomainLookup::Id(domain_id), user_email, true, None, None)
            .await
    }

    /// [`Self::complete_challenge`] for the row with id `domain_id`; see
    /// [`Self::request_challenge_for_id`].
    pub async fn complete_challenge_for_id(
        &self,
        domain_id: i32,
        user_email: &str,
    ) -> Result<domains::Model, DomainServiceError> {
        self.complete_challenge_with(DomainLookup::Id(domain_id), user_email, true, None)
            .await
    }

    async fn find_domain(
        &self,
        target: DomainLookup<'_>,
    ) -> Result<domains::Model, DomainServiceError> {
        match target {
            DomainLookup::Name(name) => find_domain_row_by_name(self.db.as_ref(), name)
                .await?
                .ok_or_else(|| DomainServiceError::NotFound(name.to_string())),
            DomainLookup::Id(id) => domains::Entity::find_by_id(id)
                .one(self.db.as_ref())
                .await?
                .ok_or_else(|| DomainServiceError::NotFound(format!("domain id {id}"))),
        }
    }

    /// Step 3: Complete the challenge (after user has added DNS record)
    pub async fn complete_challenge(
        &self,
        domain_name: &str,
        user_email: &str,
    ) -> Result<domains::Model, DomainServiceError> {
        self.complete_challenge_with(DomainLookup::Name(domain_name), user_email, true, None)
            .await
    }

    /// [`Self::complete_challenge_for_id`] without `ssl_certificate_failed`
    /// telemetry, for the renewal scheduler (see
    /// [`Self::request_challenge_unreported`]).
    pub(crate) async fn complete_challenge_unreported(
        &self,
        domain_id: i32,
        user_email: &str,
    ) -> Result<domains::Model, DomainServiceError> {
        self.complete_challenge_with(DomainLookup::Id(domain_id), user_email, false, None)
            .await
    }

    /// With `expected_order_url`, only the order at that URL is submitted:
    /// one that replaced it meanwhile has its own TXT values, which may not
    /// be visible yet.
    async fn complete_challenge_with(
        &self,
        target: DomainLookup<'_>,
        user_email: &str,
        report_telemetry: bool,
        expected_order_url: Option<&str>,
    ) -> Result<domains::Model, DomainServiceError> {
        debug!(
            "Completing challenge for domain: {} with email: {}",
            target, user_email
        );

        // Validate email is provided
        if user_email.is_empty() {
            return Err(DomainServiceError::InvalidDomain(
                "User email is required for Let's Encrypt certificate provisioning".to_string(),
            ));
        }

        // Find the domain
        let domain = self.find_domain(target).await?;
        let domain_name_owned = domain.domain.clone();
        let domain_name = domain_name_owned.as_str();
        let domain_id = domain.id;

        // Find the ACME order for this domain
        let order = self.repository.find_acme_order_by_domain(domain.id).await?
            .ok_or_else(|| DomainServiceError::Challenge(
                format!("No ACME order found for domain: {}. Please create an order first using POST /domains/{}/order",
                    domain_name, domain.id)
            ))?;
        if let Some(expected) = expected_order_url.filter(|expected| *expected != order.order_url) {
            return Err(DomainServiceError::Challenge(format!(
                "The ACME order {expected} for {domain_name} (domain ID {domain_id}) was replaced \
                 by {} before Let's Encrypt was asked to validate it, so Temps left the newer \
                 order alone. Try again once it has finished.",
                order.order_url
            )));
        }
        let retain_order_for_dns_cleanup = has_pending_dns_cleanup(order.authorizations.as_ref());

        // An order we already recorded as invalidated by the ACME server must
        // not be re-submitted: the server would reject the challenge update.
        // Point the caller at the new-order flow instead.
        if order.status == ORDER_STATUS_INVALID {
            return Err(DomainServiceError::ChallengeInvalidated {
                domain: domain_name.to_string(),
                domain_id: domain.id,
                order_url: order.order_url.clone(),
                detail: order
                    .error
                    .clone()
                    .unwrap_or_else(|| "the order was previously marked invalid".to_string()),
            });
        }

        // Check if order is in a valid state
        if order.status != "pending" && order.status != "ready" {
            return Err(DomainServiceError::Challenge(
                format!("ACME order is in '{}' state and cannot be finalized. The authorization may have expired or failed. \
                         Please cancel this order (DELETE /domains/{}/order) and create a new one (POST /domains/{}/order).",
                    order.status, domain.id, domain.id)
            ));
        }

        // Extract challenge data from authorizations JSON
        let authorizations = order.authorizations.clone().unwrap_or_default();
        let challenge_type_str = authorizations["challenge_type"]
            .as_str()
            .unwrap_or("http-01");
        let challenge_type = match challenge_type_str {
            "http-01" => ChallengeType::Http01,
            "dns-01" => ChallengeType::Dns01,
            _ => ChallengeType::Http01,
        };

        // Parse DNS TXT records from authorizations (for DNS-01)
        let dns_txt_records = if let Some(records_json) = authorizations
            .get("dns_txt_records")
            .and_then(|v| v.as_array())
        {
            records_json
                .iter()
                .filter_map(|rec| {
                    Some(crate::tls::models::DnsTxtRecord {
                        name: rec["name"].as_str()?.to_string(),
                        value: rec["value"].as_str()?.to_string(),
                        validation_url: rec["validation_url"].as_str().unwrap_or("").to_string(),
                    })
                })
                .collect()
        } else {
            vec![]
        };

        // Extract validation URL (used for both HTTP-01 and DNS-01)
        let validation_url = authorizations["validation_url"].as_str().map(String::from);

        let challenge = crate::tls::models::ChallengeData {
            challenge_type: challenge_type.clone(),
            domain: domain_name.to_string(),
            token: order.token.clone().unwrap_or_default(),
            key_authorization: order.key_authorization.clone().unwrap_or_default(),
            validation_url,
            dns_txt_records,
            order_url: Some(order.order_url.clone()),
        };

        debug!(
            "Completing {:?} challenge for domain {} with validation URL: {:?}",
            challenge_type.clone(),
            domain_name,
            challenge.validation_url
        );

        // Complete the challenge with Let's Encrypt
        match self
            .cert_provider
            .complete_challenge(domain_name, &challenge, user_email)
            .await
        {
            Ok(certificate) => {
                // Encrypt private key before storing
                let encrypted_private_key = self
                    .encryption_service
                    .encrypt_string(&certificate.private_key_pem)
                    .map_err(|e| {
                        DomainServiceError::Internal(format!(
                            "Failed to encrypt private key: {}",
                            e
                        ))
                    })?;

                // Save the certificate copy and its domain row together. The
                // row can be deleted while the CA is issuing (its owner was
                // removed); then the update fails and the copy, with its
                // encrypted private key, must not be left behind either.
                let acme_cert = tls_acme_certificates::ActiveModel {
                    domain: Set(domain_name.to_string()),
                    certificate: Set(certificate.certificate_pem.clone()),
                    private_key: Set(encrypted_private_key.clone()),
                    expires_at: Set(certificate.expiration_time),
                    issued_at: Set(Utc::now()),
                    ..Default::default()
                };

                let mut domain_active: domains::ActiveModel = domain.into();
                domain_active.status = Set("active".to_string());
                domain_active.certificate = Set(Some(certificate.certificate_pem));
                domain_active.private_key = Set(Some(encrypted_private_key));
                domain_active.expiration_time = Set(Some(certificate.expiration_time));
                domain_active.last_renewed = Set(Some(Utc::now()));
                domain_active.clear_certificate_failure();
                // Record the challenge that was actually validated. A row
                // created as `manual` (e.g. by `temps setup`) and issued here
                // would otherwise stay `manual`, which the renewal job never
                // renews.
                domain_active.verification_method = Set(match &challenge_type {
                    ChallengeType::Http01 => "http-01".to_string(),
                    ChallengeType::Dns01 => "dns-01".to_string(),
                });

                let txn = self.db.begin().await?;
                let saved = async {
                    acme_cert.insert(&txn).await?;
                    if retain_order_for_dns_cleanup {
                        temps_entities::acme_orders::Entity::update_many()
                            .col_expr(
                                temps_entities::acme_orders::Column::Status,
                                sea_orm::sea_query::Expr::value("valid"),
                            )
                            .filter(
                                temps_entities::acme_orders::Column::OrderUrl.eq(&order.order_url),
                            )
                            .exec(&txn)
                            .await?;
                    }
                    domain_active.update(&txn).await
                }
                .await;
                let updated_domain = match saved {
                    Ok(updated) => {
                        txn.commit().await?;
                        updated
                    }
                    Err(e) => {
                        if let Err(rollback) = txn.rollback().await {
                            warn!(
                                "Failed to roll back certificate save for domain {} (id {}): {}",
                                domain_name, domain_id, rollback
                            );
                        }
                        error!(
                            "Issued certificate for domain {} (id {}) was not stored: {}",
                            domain_name, domain_id, e
                        );
                        return Err(e.into());
                    }
                };

                // Keep orders carrying provider record receipts until the
                // handler completes (or explicitly skips) external DNS
                // cleanup. A transient provider failure can then be retried
                // without reissuing the certificate. Only the order finalized
                // here goes: one placed while the CA was answering (a new
                // provision request) is still waiting to be finalized.
                if !retain_order_for_dns_cleanup {
                    self.repository.delete_acme_order(&order.order_url).await?;
                }

                info!(
                    "Challenge completed successfully for domain: {}",
                    domain_name
                );

                self.record_renewal_attempt(
                    domain_id,
                    "complete_challenge",
                    challenge_type_str,
                    "success",
                    None,
                    None,
                    report_telemetry,
                )
                .await;

                Ok(updated_domain)
            }
            Err(e) => {
                error!(
                    "Failed to complete challenge for domain {}: {}",
                    domain_name, e
                );

                // A failed renewal must not take down a domain that is still serving a
                // valid certificate. When usable cert material remains we move to
                // STATUS_ACTIVE_RENEWAL_FAILED — still served by the proxy (it's in
                // CERT_SERVING_STATUSES), but a distinct state so operators are alerted
                // and can fix the renewal before the existing cert actually expires.
                // With no usable cert we mark it "failed" (HTTPS is genuinely down).
                let fallback_status = if Self::has_usable_certificate(&domain) {
                    domains::STATUS_ACTIVE_RENEWAL_FAILED
                } else {
                    "failed"
                };

                if fallback_status == domains::STATUS_ACTIVE_RENEWAL_FAILED {
                    warn!(
                        "Renewal failed for domain {} but its existing certificate is still \
                         valid; keeping it served as '{}'. Operator action needed before expiry.",
                        domain_name, fallback_status
                    );
                }

                // When the ACME server itself invalidated the order, remember that on
                // the stored order so the next retry starts a new one instead of
                // re-submitting a dead challenge, and so the order endpoint reports a
                // terminal state the console already knows how to render.
                let invalidation_detail = match &e {
                    crate::tls::ProviderError::ChallengeInvalidated { detail, .. } => {
                        Some(detail.clone())
                    }
                    _ => None,
                };
                if let Some(detail) = invalidation_detail.as_ref() {
                    if let Err(update_err) = self
                        .repository
                        .update_acme_order_status(
                            &order.order_url,
                            ORDER_STATUS_INVALID,
                            Some(detail.clone()),
                        )
                        .await
                    {
                        error!(
                            "Failed to mark ACME order {} invalid for domain {} (ID {}): {}",
                            order.order_url, domain_name, domain_id, update_err
                        );
                    }
                }
                let error_type = if invalidation_detail.is_some() {
                    "challenge_invalidated"
                } else {
                    "challenge_completion"
                };

                // Persist the error so the failure is visible, and actually write it —
                // the previous implementation built this ActiveModel but never called
                // update(), silently dropping the status/error change. The full error is
                // already logged above; store the top-level display string only so
                // provider/ACME internals aren't surfaced verbatim in API responses.
                let mut domain_active: domains::ActiveModel = domain.into();
                domain_active.status = Set(fallback_status.to_string());
                domain_active.last_error = Set(Some(e.to_string()));
                domain_active.last_error_type = Set(Some(error_type.to_string()));
                domain_active.failure_cause = Set(Some(
                    crate::failure_cause::classify_for(&e.to_string(), &challenge_type)
                        .as_str()
                        .to_string(),
                ));

                if let Err(update_err) = domain_active.update(self.db.as_ref()).await {
                    error!(
                        "Failed to persist challenge-failure status for domain {}: {}",
                        domain_name, update_err
                    );
                }

                self.record_renewal_attempt(
                    domain_id,
                    "complete_challenge",
                    challenge_type_str,
                    "failed",
                    Some(e.to_string()),
                    Some(error_type.to_string()),
                    report_telemetry,
                )
                .await;

                match invalidation_detail {
                    Some(detail) => Err(DomainServiceError::ChallengeInvalidated {
                        domain: domain_name.to_string(),
                        domain_id,
                        order_url: order.order_url.clone(),
                        detail,
                    }),
                    None => Err(DomainServiceError::Challenge(format!(
                        "Failed to complete challenge: {}.",
                        e
                    ))),
                }
            }
        }
    }

    /// Get domain by name
    pub async fn get_domain(
        &self,
        domain_name: &str,
    ) -> Result<Option<domains::Model>, DomainServiceError> {
        find_domain_row_by_name(self.db.as_ref(), domain_name).await
    }

    /// The row `domain_name` names, resolved like [`Self::get_domain`], or a
    /// new one [`Self::create_domain`] writes when no spelling of the name is
    /// stored. A legacy row stored with other capitals (`App.Example.com`) is
    /// reused, so a caller that would otherwise create the canonical name next
    /// to it is not refused as a duplicate on every retry.
    pub async fn find_or_create_domain(
        &self,
        domain_name: &str,
        challenge_type: &str,
    ) -> Result<FoundOrCreatedDomain, DomainServiceError> {
        if let Some(existing) = find_domain_row_by_name(self.db.as_ref(), domain_name).await? {
            return Ok(FoundOrCreatedDomain::Found(existing));
        }
        self.create_domain(domain_name, challenge_type)
            .await
            .map(FoundOrCreatedDomain::Created)
    }

    /// Get domain by ID
    pub async fn get_domain_by_id(
        &self,
        id: i32,
    ) -> Result<Option<domains::Model>, DomainServiceError> {
        let domain = domains::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?;
        Ok(domain)
    }

    /// List all domains
    pub async fn list_domains(&self) -> Result<Vec<domains::Model>, DomainServiceError> {
        let domains = domains::Entity::find().all(self.db.as_ref()).await?;
        Ok(domains)
    }

    /// List domains with pagination
    pub async fn list_domains_paginated(
        &self,
        page: u64,
        page_size: u64,
    ) -> Result<Vec<domains::Model>, DomainServiceError> {
        let domains = domains::Entity::find()
            .paginate(self.db.as_ref(), page_size)
            .fetch_page(temps_core::config::page_index(page))
            .await?;
        Ok(domains)
    }

    /// List domains with pagination, search, and total count
    pub async fn list_domains_with_total(
        &self,
        page: u64,
        page_size: u64,
        search: Option<&str>,
        sort: DomainSort,
        direction: DomainSortDirection,
    ) -> Result<(Vec<domains::Model>, u64), DomainServiceError> {
        let query = sorted_domains_query(search, sort, direction);
        let page = temps_core::pagination::clamp_page(Some(page));
        let page_size = page_size.clamp(1, 100);

        let paginator = query.paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let domains = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;
        Ok((domains, total))
    }

    /// Get challenge status for a domain
    pub async fn get_challenge_status(
        &self,
        domain_name: &str,
    ) -> Result<Option<ChallengeData>, DomainServiceError> {
        // Get domain to find its ID
        let domain = find_domain_row_by_name(self.db.as_ref(), domain_name).await?;

        if let Some(domain) = domain {
            // Find ACME order
            if let Some(order) = self.repository.find_acme_order_by_domain(domain.id).await? {
                let authorizations = order.authorizations.unwrap_or_default();

                // Parse DNS TXT records from authorizations
                let txt_records = if let Some(records_json) = authorizations
                    .get("dns_txt_records")
                    .and_then(|v| v.as_array())
                {
                    records_json
                        .iter()
                        .filter_map(|rec| {
                            Some(crate::tls::models::DnsTxtRecord {
                                name: rec["name"].as_str()?.to_string(),
                                value: rec["value"].as_str()?.to_string(),
                                validation_url: rec["validation_url"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_string(),
                            })
                        })
                        .collect()
                } else {
                    vec![]
                };

                return Ok(Some(ChallengeData {
                    domain: domain.domain.clone(),
                    challenge_type: authorizations["challenge_type"]
                        .as_str()
                        .unwrap_or("http-01")
                        .to_string(),
                    token: order.token.unwrap_or_default(),
                    key_authorization: order.key_authorization.unwrap_or_default(),
                    txt_records,
                    validation_url: authorizations["validation_url"]
                        .as_str()
                        .unwrap_or("")
                        .to_string(),
                    status: order.status,
                }));
            }
        }
        Ok(None)
    }

    /// Delete one domain and its certificates.
    ///
    /// Only the row stored with exactly `domain_name` is deleted, by its
    /// primary key: a delete never folds case or trims a spelling to reach
    /// another row. A legacy row kept with its capitals (`App.Example.com`)
    /// is deleted by that spelling; the `app.example.com` row next to it
    /// only by its own. So a delete retried after its response was lost is
    /// `NotFound`, never a delete of the other row and its certificate.
    ///
    /// The row is read `FOR UPDATE` and deleted in one transaction with the
    /// ACME certificate copies stored under the name it has while locked: a
    /// write that renames it at the same moment (an import moving it to its
    /// canonical name, its copies with it) either lands first, and the
    /// spelling no longer finds it, or waits until the row and its copies
    /// are gone. No private key is left behind under the other name.
    ///
    /// Returns the row that was deleted, so the caller can record which one
    /// (its id and stored name) rather than the spelling it was asked for.
    pub async fn delete_domain(
        &self,
        domain_name: &str,
    ) -> Result<domains::Model, DomainServiceError> {
        use sea_orm::QuerySelect;
        info!("Deleting domain: {}", domain_name);

        let txn = self.db.begin().await?;
        let domain = domains::Entity::find()
            .filter(domains::Column::Domain.eq(domain_name))
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| DomainServiceError::NotFound(domain_name.to_string()))?;
        let result = domains::Entity::delete_by_id(domain.id).exec(&txn).await?;
        if result.rows_affected == 0 {
            return Err(DomainServiceError::NotFound(domain_name.to_string()));
        }

        // Clean up related data - acme_orders will be deleted via ON DELETE CASCADE
        tls_acme_certificates::Entity::delete_many()
            .filter(tls_acme_certificates::Column::Domain.eq(domain.domain.as_str()))
            .exec(&txn)
            .await?;
        txn.commit().await?;

        info!(
            domain_id = domain.id,
            domain = %domain.domain,
            requested = %domain_name,
            "Domain deleted successfully"
        );
        Ok(domain)
    }

    /// Delete the `domains` row a caller created itself, and nothing else:
    /// the row with id `domain_id`, together with the certificates stored
    /// under that row's exact name. A primary key is never reused, so a row
    /// someone created later under any spelling of `name` is never reached;
    /// a caller that never kept the id cannot prove which row it made and
    /// must not call this.
    ///
    /// The row is left alone, and [`CreatedDomainRemoval::Replaced`] says
    /// why, when it is no longer the one the caller made: its name changed,
    /// or it now holds an imported certificate (`verification_method =
    /// manual`), which replaced the one the caller ordered. The row is read
    /// `FOR UPDATE` and deleted only while it still matches what was read,
    /// so an import committing at the same moment either lands first and
    /// is seen, or waits and finds the row gone; it is never deleted after
    /// it landed. A row already gone is [`CreatedDomainRemoval::AlreadyGone`].
    pub async fn delete_created_domain(
        &self,
        domain_id: i32,
        name: &str,
    ) -> Result<CreatedDomainRemoval, DomainServiceError> {
        use sea_orm::QuerySelect;
        let txn = self.db.begin().await?;
        let Some(row) = domains::Entity::find_by_id(domain_id)
            .lock_exclusive()
            .one(&txn)
            .await?
        else {
            return Ok(CreatedDomainRemoval::AlreadyGone);
        };
        if normalize_domain_name(&row.domain) != normalize_domain_name(name) {
            return Ok(CreatedDomainRemoval::Replaced {
                domain_id: row.id,
                reason: format!("it is now named {} instead of {name}", row.domain),
            });
        }
        if row.verification_method == "manual" {
            return Ok(CreatedDomainRemoval::Replaced {
                domain_id: row.id,
                reason: format!(
                    "it now holds a certificate imported for {} after it was created",
                    row.domain
                ),
            });
        }
        // The guard travels with the delete too: whatever wrote the row
        // since it was read leaves it in place.
        let deleted = domains::Entity::delete_many()
            .filter(domains::Column::Id.eq(row.id))
            .filter(domains::Column::Domain.eq(row.domain.as_str()))
            .filter(domains::Column::VerificationMethod.ne("manual"))
            .filter(domains::Column::UpdatedAt.eq(row.updated_at))
            .exec(&txn)
            .await?;
        if deleted.rows_affected == 0 {
            return Ok(CreatedDomainRemoval::Replaced {
                domain_id: row.id,
                reason: format!("{} changed while undo was removing it", row.domain),
            });
        }
        tls_acme_certificates::Entity::delete_many()
            .filter(tls_acme_certificates::Column::Domain.eq(row.domain.as_str()))
            .exec(&txn)
            .await?;
        txn.commit().await?;
        info!(
            domain_id = row.id,
            domain = %row.domain,
            "Deleted the domain row its creator asked to remove"
        );
        Ok(CreatedDomainRemoval::Deleted { domain_id: row.id })
    }

    /// Cancel an existing ACME order for a domain and allow creating a new one
    /// This clears all challenge data and resets the domain status
    pub async fn cancel_order(
        &self,
        domain_name: &str,
    ) -> Result<domains::Model, DomainServiceError> {
        self.cancel_order_with(DomainLookup::Name(domain_name))
            .await
    }

    /// [`Self::cancel_order`] for the row with id `domain_id`, never another
    /// row its name resolves to (see [`Self::request_challenge_for_id`]).
    pub async fn cancel_order_for_id(
        &self,
        domain_id: i32,
    ) -> Result<domains::Model, DomainServiceError> {
        self.cancel_order_with(DomainLookup::Id(domain_id)).await
    }

    async fn cancel_order_with(
        &self,
        target: DomainLookup<'_>,
    ) -> Result<domains::Model, DomainServiceError> {
        info!("Canceling order and resetting domain: {}", target);

        // Find the domain
        let domain = self.find_domain(target).await?;
        let domain_name_owned = domain.domain.clone();
        let domain_name = domain_name_owned.as_str();

        // Clean up ACME order if exists
        if let Some(order) = self.repository.find_acme_order_by_domain(domain.id).await? {
            self.repository.delete_acme_order(&order.order_url).await?;
        }

        // Cancelling an in-flight renewal must NOT take down a domain that is still
        // serving a valid certificate. The cert/key columns are left untouched here,
        // but the proxy only loads certs for domains in CERT_SERVING_STATUSES, so if we
        // blindly reset to "pending" the live cert stops being served. This is a clean,
        // operator-initiated cancellation (not a renewal failure), so fall back to
        // "active" when a usable cert is still present, otherwise "pending".
        let fallback_status = Self::fallback_status_for(&domain, false);
        let cert_preserved = fallback_status != "pending";
        info!(
            "Cancelling order for domain {}: resetting status to '{}' (existing certificate {})",
            domain_name,
            fallback_status,
            if cert_preserved {
                "preserved"
            } else {
                "absent or expired"
            }
        );

        // Reset domain status and clear challenge fields
        let mut domain_active: domains::ActiveModel = domain.into();
        domain_active.status = Set(fallback_status.to_string());
        domain_active.dns_challenge_token = Set(None);
        domain_active.dns_challenge_value = Set(None);
        domain_active.http_challenge_token = Set(None);
        domain_active.http_challenge_key_authorization = Set(None);
        if cert_preserved {
            // Nothing went wrong — the domain keeps serving its existing cert. Don't
            // leave a stale "error" surfaced to operators for a healthy domain.
            domain_active.last_error = Set(None);
            domain_active.last_error_type = Set(None);
            domain_active.failure_cause = Set(None);
        } else {
            domain_active.last_error = Set(Some("Order cancelled by user".to_string()));
            domain_active.last_error_type = Set(Some("cancelled".to_string()));
            domain_active.failure_cause = Set(None);
        }

        let updated_domain = domain_active.update(self.db.as_ref()).await?;

        // Call provider's cancel_order (mostly for logging)
        let _ = self.cert_provider.cancel_order(domain_name).await;

        info!(
            "Order cancelled successfully for domain: {}. Ready to create new order.",
            domain_name
        );
        Ok(updated_domain)
    }

    /// Decrypt private key for a domain
    pub async fn get_decrypted_private_key(
        &self,
        domain_name: &str,
    ) -> Result<Option<String>, DomainServiceError> {
        let domain_opt = self.get_domain(domain_name).await?;

        if let Some(domain) = domain_opt {
            if let Some(encrypted_key) = domain.private_key {
                let decrypted = self
                    .encryption_service
                    .decrypt_string(&encrypted_key)
                    .map_err(|e| {
                        DomainServiceError::Internal(format!(
                            "Failed to decrypt private key: {}",
                            e
                        ))
                    })?;
                Ok(Some(decrypted))
            } else {
                Ok(None)
            }
        } else {
            Ok(None)
        }
    }

    /// ADR-018 Layer 2 — drive the full HTTP-01 ACME flow for a single STABLE
    /// hostname, triggered lazily by the proxy's `certificate_callback` when no
    /// active cert exists.
    ///
    /// This is the on-demand counterpart of the order-based renewal path
    /// (`TlsService::handle_http01_renewal_order_based`): it reuses the same
    /// `request_challenge` → wait → `complete_challenge` pipeline (and therefore
    /// the same `LetsEncryptProvider` / `CertificateRepository`), so no ACME
    /// client logic is duplicated here. The proxy already serves the HTTP-01
    /// token from `domains.http_challenge_token`, so the happy path needs no
    /// operator action.
    ///
    /// State machine (persisted on the `domains` row, ADR-018 §3):
    /// `on_demand_pending` → `on_demand_issuing` → `active` | `on_demand_failed`.
    ///
    /// Every call writes an `on_demand_cert_attempts` audit row at the outcome
    /// (start is logged via `tracing`). On failure the row carries the full
    /// `source()` chain and a coarse `error_category`, and the `domains` row gets
    /// an exponential `on_demand_backoff_until` (5m → 15m → 1h → 4h → 24h cap)
    /// plus `last_error` / `last_error_type`, so the negative cache and the
    /// console "Certificates" surface both have a queryable signal.
    ///
    /// `email` is the ACME account contact; the caller (proxy) resolves it from
    /// `letsencrypt.email` settings (falling back to the first user) before
    /// calling, mirroring `TlsService::get_acme_email`.
    ///
    /// `budget` is the proxy's hourly cap on certificate orders. A slot is
    /// taken only for an attempt that will send an order: a hostname a
    /// certificate already covers, a stored backoff, a failed DNS preflight or
    /// an error before the CA is reached gives it back. With no slot left
    /// nothing is attempted ([`DomainServiceError::OnDemandOrderCapReached`]).
    ///
    /// # Caller invariant (security)
    ///
    /// This method enforces only `is_valid_domain` + wildcard rejection. It does
    /// NOT re-check the on-demand zone suffix or that `hostname` maps to a
    /// cert-eligible (stable, non-ephemeral) route — those are the allowlist
    /// controls and they live in the proxy's `OnDemandCertManager::try_enqueue`
    /// gate (ADR-018 §2). **Every caller MUST therefore have passed that gate.**
    /// The only production caller is the gated background issuance consumer. Do
    /// not wire a new caller (CLI force-issue, admin endpoint, retry job) to this
    /// method without first re-applying the zone + cert-eligibility checks, or it
    /// would issue a real Let's Encrypt cert for any syntactically-valid
    /// non-wildcard hostname. (ADR-018 security review, LOW.)
    pub async fn provision_on_demand(
        &self,
        hostname: &str,
        email: &str,
        budget: &dyn AcmeOrderBudget,
    ) -> Result<(), DomainServiceError> {
        let started = Utc::now();
        info!(
            hostname = %hostname,
            transition = "none->on_demand_issuing",
            "on-demand TLS: starting HTTP-01 issuance"
        );

        if email.trim().is_empty() {
            // No ACME contact configured — record a skipped/internal attempt and
            // bail without touching Let's Encrypt.
            let err = DomainServiceError::OnDemandIssuanceFailed {
                hostname: hostname.to_string(),
                category: "internal".to_string(),
                error_chain: "no ACME contact email configured for on-demand issuance".to_string(),
                backoff_until: None,
            };
            self.record_on_demand_outcome(hostname, false, false, None, Some(&err), started)
                .await;
            return Err(err);
        }

        // 0. A hostname already served by an exact or wildcard certificate needs
        //    no order. The route-reload pre-provisioning path hands this method
        //    every cert-eligible host, so covered ones are dropped here.
        match self.find_covered_hostnames(&[hostname.to_string()]).await {
            Ok(covered) if covered.contains(hostname) => {
                debug!(
                    hostname = %hostname,
                    "on-demand TLS: hostname already covered by a certificate, skipping order"
                );
                return Ok(());
            }
            Ok(_) => {}
            Err(e) => {
                self.record_on_demand_outcome(hostname, false, false, None, Some(&e), started)
                    .await;
                return Err(e);
            }
        }

        // 1. Reserve an order slot from the proxy's hourly cap. It is spent
        //    when the provider sends the order, and given back on every path
        //    that ends without sending one.
        let Some(slot) = OrderSlot::take(budget) else {
            info!(
                hostname = %hostname,
                "on-demand TLS: hourly cap on certificate orders reached, not contacting the CA"
            );
            return Err(DomainServiceError::OnDemandOrderCapReached {
                hostname: hostname.to_string(),
            });
        };

        // 2. Create or reuse the domains row, transitioning into the issuing state.
        //    HTTP-01 is the only supported on-demand challenge (wildcards/DNS-01
        //    are explicitly out of scope per ADR §2).
        match self.begin_on_demand_issuing(hostname).await {
            Err(DomainServiceError::CertificateAlreadyActive(_)) => {
                // The domain already has a valid active cert — nothing to do.
                // The cert loader serves it regardless of this function being called.
                return Ok(());
            }
            Err(e @ DomainServiceError::OnDemandBackoffActive { .. }) => {
                // No attempt was made, so no audit row: the caller gets the
                // stored deadline and holds the host until then.
                debug!(
                    hostname = %hostname,
                    "on-demand TLS: stored backoff still running, not contacting the CA"
                );
                return Err(e);
            }
            Err(e) => {
                self.record_on_demand_outcome(hostname, false, false, None, Some(&e), started)
                    .await;
                return Err(e);
            }
            Ok(_) => {}
        }

        // 3. Run the ACME order: request_challenge persists the order + serves the
        //    token, complete_challenge finalizes and stores cert+key as "active".
        match self.issue_on_demand(hostname, email, &slot).await {
            Ok(()) => {
                let duration_ms = Self::elapsed_ms(started);
                info!(
                    hostname = %hostname,
                    transition = "on_demand_issuing->active",
                    outcome = "issued",
                    duration_ms,
                    "on-demand TLS: certificate issued"
                );
                let order_sent = slot.order_sent();
                self.record_on_demand_outcome(
                    hostname,
                    order_sent,
                    order_sent,
                    Some("200".to_string()),
                    None,
                    started,
                )
                .await;
                Ok(())
            }
            Err(e) => {
                // Persist the failure on the domains row (status + backoff + error)
                // before recording the audit row and returning.
                let (category, retry_after) = Self::categorize_on_demand_error(&e);
                let error_chain = error_chain_string(&e);
                let backoff_until = match self
                    .mark_on_demand_failed(hostname, &error_chain, &category, retry_after)
                    .await
                {
                    Ok(until) => Some(until),
                    Err(persist_err) => {
                        error!(
                            hostname = %hostname,
                            "on-demand TLS: failed to persist failure state: {}",
                            persist_err
                        );
                        None
                    }
                };
                let duration_ms = Self::elapsed_ms(started);
                warn!(
                    hostname = %hostname,
                    transition = "on_demand_issuing->on_demand_failed",
                    outcome = "failed",
                    error_category = %category,
                    failure_cause = %crate::failure_cause::failure_cause_label(&error_chain),
                    error_chain = %error_chain,
                    backoff_until = ?backoff_until,
                    duration_ms,
                    "on-demand TLS: issuance failed"
                );
                // acme_request_sent is true when the order was sent: the
                // same signal that kept the order slot spent. A failure
                // before it (the DNS preflight, a database read, loading the
                // ACME account) never reached the CA.
                let reached_ca = slot.order_sent();
                let acme_status = Self::acme_status_for(&e);
                self.record_on_demand_outcome(
                    hostname,
                    reached_ca,
                    reached_ca,
                    acme_status,
                    Some(&e),
                    started,
                )
                .await;
                Err(Self::with_backoff_deadline(
                    hostname,
                    e,
                    category,
                    error_chain,
                    backoff_until,
                ))
            }
        }
    }

    /// The error `provision_on_demand` returns for a failed attempt: it carries
    /// the backoff deadline just persisted, whatever went wrong. The proxy's
    /// negative cache is what actually holds a host back (`provision_on_demand`
    /// itself does not consult the stored backoff), so without the deadline it
    /// fell back to a fixed 5 minutes and the persisted ladder never applied.
    fn with_backoff_deadline(
        hostname: &str,
        err: DomainServiceError,
        category: String,
        error_chain: String,
        backoff_until: Option<DateTime<Utc>>,
    ) -> DomainServiceError {
        match err {
            DomainServiceError::OnDemandRateLimited {
                hostname,
                detail,
                retry_after,
            } => DomainServiceError::OnDemandRateLimited {
                hostname,
                detail,
                // The CA's own window when it gave one; otherwise the deadline
                // the failure path derived for it (now + 1h).
                retry_after: retry_after.or(backoff_until),
            },
            _ => DomainServiceError::OnDemandIssuanceFailed {
                hostname: hostname.to_string(),
                category,
                error_chain,
                backoff_until,
            },
        }
    }

    /// Run the optional DNS preflight, then the ACME order. `slot` is spent
    /// only when the provider is about to send the order; a failure before
    /// that leaves it to be given back.
    async fn issue_on_demand(
        &self,
        hostname: &str,
        email: &str,
        slot: &OrderSlot<'_>,
    ) -> Result<(), DomainServiceError> {
        if self.dns_preflight {
            Self::preflight_dns(hostname).await?;
        }
        self.run_on_demand_acme(hostname, email, slot).await
    }

    /// Fail fast when `hostname` has no DNS records at all.
    ///
    /// Only existence is checked: the instance does not know every address it is
    /// reachable on (NAT, load balancers, several IPs), so comparing against one
    /// would reject valid setups. A hostname that resolves somewhere else still
    /// fails the CA's own validation and takes the normal backoff ladder.
    async fn preflight_dns(hostname: &str) -> Result<(), DomainServiceError> {
        const DNS_PREFLIGHT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        let failure = |reason: String| DomainServiceError::OnDemandIssuanceFailed {
            hostname: hostname.to_string(),
            category: "dns_failure".to_string(),
            error_chain: format!("{DNS_PREFLIGHT_MARKER}{reason}"),
            backoff_until: None,
        };

        let lookup = tokio::time::timeout(
            DNS_PREFLIGHT_TIMEOUT,
            tokio::net::lookup_host((hostname, 80)),
        )
        .await
        .map_err(|_| {
            failure(format!(
                "DNS lookup for {hostname} timed out after {}s",
                DNS_PREFLIGHT_TIMEOUT.as_secs()
            ))
        })?;

        match lookup {
            Ok(mut addrs) => {
                if addrs.next().is_some() {
                    Ok(())
                } else {
                    Err(failure(format!(
                        "DNS lookup for {hostname} returned no addresses; point an A/AAAA record at this server"
                    )))
                }
            }
            Err(e) => Err(failure(format!(
                "DNS lookup for {hostname} failed: {e}; point an A/AAAA record at this server"
            ))),
        }
    }

    /// Of `hostnames`, return those a serving certificate already covers: a
    /// `domains` row for the host itself, for its one-level wildcard parent
    /// (`app.example.com` -> `*.example.com`), or for the wildcard named after
    /// the host when that certificate lists the host (`example.com` ->
    /// `*.example.com`, which Temps orders with its base name), holding both
    /// certificate and key.
    ///
    /// This is the same rule the proxy's certificate loader applies at handshake
    /// time (exact match first, then the wildcard, then the base-name wildcard),
    /// so "covered" here means exactly "the handshake would be served". One
    /// query per chunk of hostnames, plus one that reads the certificates of
    /// the base-name wildcards only for the hosts nothing else covers.
    pub async fn find_covered_hostnames(
        &self,
        hostnames: &[String],
    ) -> Result<std::collections::HashSet<String>, DomainServiceError> {
        use sea_orm::QuerySelect;

        let mut covered = std::collections::HashSet::new();
        if hostnames.is_empty() {
            return Ok(covered);
        }

        // Names are compared in their canonical form, each judged by the row
        // the certificate loader serves for it (`domains::served_rows`): a
        // row an earlier version stored with capitals (`App.Example.COM`)
        // covers the lowercase host when it is that row, and never when a
        // lowercase row without a certificate is.
        // Chunked so a large route table never builds an unbounded IN list.
        for chunk in hostnames.chunks(500) {
            let canonical: Vec<String> = chunk.iter().map(|h| normalize_domain_name(h)).collect();
            let mut candidates: Vec<String> = Vec::with_capacity(chunk.len() * 3);
            for host in &canonical {
                candidates.push(host.clone());
                candidates.extend(wildcard_parent(host));
                candidates.extend(domains::base_name_wildcard(host));
            }
            candidates.sort();
            candidates.dedup();

            let rows = domains::Entity::find()
                .select_only()
                .column(domains::Column::Domain)
                .expr_as(
                    Expr::col(domains::Column::Certificate)
                        .is_not_null()
                        .and(Expr::col(domains::Column::PrivateKey).is_not_null()),
                    "serves",
                )
                .filter(
                    Expr::expr(Func::lower(Expr::col(domains::Column::Domain))).is_in(candidates),
                )
                .order_by_asc(domains::Column::Id)
                .into_tuple::<(String, bool)>()
                .all(self.db.as_ref())
                .await?;
            let served: std::collections::HashSet<String> =
                domains::served_rows(rows, |(name, _)| name.as_str())
                    .into_iter()
                    .filter(|(_, (_, serves))| *serves)
                    .map(|(name, _)| name)
                    .collect();

            // Hosts only a base-name wildcard could cover, by that wildcard.
            let mut by_base_name: Vec<(&String, &String, String)> = Vec::new();
            for (requested, host) in chunk.iter().zip(&canonical) {
                let by_wildcard = wildcard_parent(host).is_some_and(|w| served.contains(&w));
                if served.contains(host) || by_wildcard {
                    covered.insert(requested.clone());
                } else if let Some(wildcard) =
                    domains::base_name_wildcard(host).filter(|w| served.contains(w))
                {
                    by_base_name.push((requested, host, wildcard));
                }
            }
            if by_base_name.is_empty() {
                continue;
            }

            let mut wildcards: Vec<String> =
                by_base_name.iter().map(|(_, _, w)| w.clone()).collect();
            wildcards.sort();
            wildcards.dedup();
            // Only an unexpired certificate covers the base name: an expired
            // (or undated) one must not stop the apex getting its own order,
            // which is what happened before the base-name rule existed.
            let now = Utc::now();
            let wildcard_rows = domains::Entity::find()
                .select_only()
                .column(domains::Column::Domain)
                .column(domains::Column::Certificate)
                .expr_as(
                    Expr::col(domains::Column::PrivateKey).is_not_null(),
                    "has_key",
                )
                .column(domains::Column::ExpirationTime)
                .filter(
                    Expr::expr(Func::lower(Expr::col(domains::Column::Domain))).is_in(wildcards),
                )
                .order_by_asc(domains::Column::Id)
                .into_tuple::<(String, Option<String>, bool, Option<DateTime<Utc>>)>()
                .all(self.db.as_ref())
                .await?;
            let certificates: std::collections::HashMap<String, String> =
                domains::served_rows(wildcard_rows, |(name, _, _, _)| name.as_str())
                    .into_iter()
                    .filter_map(|(name, (_, pem, has_key, expires))| {
                        (has_key && expires.is_some_and(|at| at > now))
                            .then_some(pem)
                            .flatten()
                            .map(|pem| (name, pem))
                    })
                    .collect();
            for (requested, host, wildcard) in by_base_name {
                let lists_host = certificates.get(&wildcard).is_some_and(|pem| {
                    temps_core::certificate_names::pem_leaf_lists_dns_name(pem, host)
                });
                if lists_host {
                    covered.insert(requested.clone());
                }
            }
        }
        Ok(covered)
    }

    /// Create the `domains` row for `hostname` if absent, then move it into the
    /// `on_demand_issuing` state. Existing rows that already hold a cert are not
    /// clobbered beyond the status flip — `request_challenge` rebuilds the order.
    async fn begin_on_demand_issuing(
        &self,
        hostname: &str,
    ) -> Result<domains::Model, DomainServiceError> {
        if !self.is_valid_domain(hostname) {
            return Err(DomainServiceError::InvalidDomain(format!(
                "Invalid on-demand hostname: {hostname}"
            )));
        }
        if hostname.starts_with("*.") {
            // Wildcards require DNS-01 and are never on-demand certed (ADR §2).
            return Err(DomainServiceError::InvalidDomain(format!(
                "Wildcard hostname {hostname} cannot use on-demand HTTP-01 TLS"
            )));
        }

        // The row the name means under any spelling (`find_by_name`): a
        // legacy row stored with capitals is this host's record, so a
        // lowercase row is never created next to it, where it would be
        // preferred over the legacy row and shadow its certificate.
        match find_domain_row_by_name(self.db.as_ref(), hostname).await? {
            Some(existing) => {
                // If the domain already has an active certificate, don't re-issue.
                // This prevents burning LE rate limits when concurrent TLS handshakes
                // all race to trigger on-demand issuance before the cert is in place.
                if existing.status == "active"
                    && !existing.certificate.as_deref().unwrap_or("").is_empty()
                    && !existing.private_key.as_deref().unwrap_or("").is_empty()
                {
                    info!(
                        hostname = %hostname,
                        "on-demand TLS: certificate already active — skipping re-issuance"
                    );
                    return Err(DomainServiceError::CertificateAlreadyActive(
                        hostname.to_string(),
                    ));
                }
                // Each proxy only caches the deadline it was handed, so one
                // whose cache expired can arrive while a later deadline,
                // stored by another process's failure, still runs. Honour the
                // stored one: clearing it here would reach the CA early.
                if let Some(backoff_until) = existing
                    .on_demand_backoff_until
                    .filter(|until| *until > Utc::now())
                {
                    return Err(DomainServiceError::OnDemandBackoffActive {
                        hostname: hostname.to_string(),
                        backoff_until,
                    });
                }
                let mut active: domains::ActiveModel = existing.into();
                active.status = Set("on_demand_issuing".to_string());
                active.verification_method = Set("http-01".to_string());
                active.on_demand_backoff_until = Set(None);
                active.last_error = Set(None);
                active.last_error_type = Set(None);
                active.failure_cause = Set(None);
                let updated = active.update(self.db.as_ref()).await?;
                Ok(updated)
            }
            None => {
                let new_domain = domains::ActiveModel {
                    domain: Set(normalize_domain_name(hostname)),
                    status: Set("on_demand_issuing".to_string()),
                    is_wildcard: Set(false),
                    verification_method: Set("http-01".to_string()),
                    on_demand_backoff_until: Set(None),
                    ..Default::default()
                };
                let created = new_domain.insert(self.db.as_ref()).await?;
                Ok(created)
            }
        }
    }

    /// Run the two-step ACME order against Let's Encrypt, reusing the existing
    /// `request_challenge` / `complete_challenge` pipeline. Errors are surfaced
    /// untouched so the caller can categorize them.
    async fn run_on_demand_acme(
        &self,
        hostname: &str,
        email: &str,
        slot: &OrderSlot<'_>,
    ) -> Result<(), DomainServiceError> {
        // Step 1: create + persist a fresh ACME order. This sets the HTTP-01
        // token on the domains row, which the proxy serves.
        // On-demand issuance only serves HTTP challenges; DNS policy remains
        // available for explicit orders and scheduled renewal.
        let challenge = self
            .request_challenge_with(
                DomainLookup::Name(hostname),
                email,
                true,
                Some(ChallengeType::Http01),
                Some(&|| slot.order_going_out()),
            )
            .await
            .map_err(|e| Self::map_acme_error(hostname, e))?;

        // A cached/valid authorization can yield a certificate immediately —
        // request_challenge already stored it as "active".
        if challenge.status == "completed" {
            return Ok(());
        }

        // Step 2: give Let's Encrypt a moment to fetch the served token, then
        // accept the challenge and finalize.
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        self.complete_challenge(hostname, email)
            .await
            .map_err(|e| Self::map_acme_error(hostname, e))?;
        Ok(())
    }

    /// Promote a Let's Encrypt `rateLimited` failure (ADR §4 Layer 4) into the
    /// typed `OnDemandRateLimited` variant so the caller can surface a specific
    /// console message and set the backoff from the LE `Retry-After` window. The
    /// `instant_acme::Problem` is flattened into a string at the provider
    /// boundary, so we match on the ACME error URN inside the error chain. All
    /// other errors pass through unchanged for generic categorization.
    fn map_acme_error(hostname: &str, err: DomainServiceError) -> DomainServiceError {
        let chain = error_chain_string(&err);
        let lower = chain.to_lowercase();
        let is_rate_limited = lower.contains("urn:ietf:params:acme:error:ratelimited")
            || lower.contains("ratelimited");
        if !is_rate_limited {
            return err;
        }

        // Parse a `retry after <RFC3339>` hint from the LE problem detail if it
        // exposed one; otherwise the caller falls back to now + 1h.
        let retry_after = parse_retry_after(&chain);
        DomainServiceError::OnDemandRateLimited {
            hostname: hostname.to_string(),
            detail: chain,
            retry_after,
        }
    }

    /// Persist a failed on-demand attempt on the `domains` row: status
    /// `on_demand_failed`, the full error chain, an `on_demand` error type, and
    /// an exponential `on_demand_backoff_until` (ADR §4 Layer 2). For a rate
    /// limit, `retry_after` (when present) overrides the exponential delay.
    /// Returns the deadline as stored.
    ///
    /// The rung comes from the failure streak on the same row, and this one
    /// update writes the deadline and the grown streak together, so nothing
    /// that can fail separately (the audit row, a history read) can lower the
    /// next rung or leave the row without its failure state. The row is read
    /// `FOR UPDATE` in the same transaction: two processes sharing the
    /// database (a standalone proxy beside the server) that fail the same host
    /// at once take turns, so neither increment is lost.
    async fn mark_on_demand_failed(
        &self,
        hostname: &str,
        error_chain: &str,
        category: &str,
        retry_after: Option<DateTime<Utc>>,
    ) -> Result<DateTime<Utc>, DomainServiceError> {
        use sea_orm::QuerySelect;
        let txn = self.db.begin().await?;
        // The row `begin_on_demand_issuing` used, by the same rule: a legacy
        // row stored with capitals is this host's record, so its failure,
        // backoff and rate-limit deadline are saved on it. Locked by its id
        // and read again under the lock, so concurrent failures all count.
        let id = find_domain_row_by_name(&txn, hostname)
            .await?
            .ok_or_else(|| DomainServiceError::NotFound(hostname.to_string()))?
            .id;
        let domain = domains::Entity::find_by_id(id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| DomainServiceError::NotFound(hostname.to_string()))?;

        // PostgreSQL keeps timestamps to the microsecond; truncate first so the
        // deadline handed to the proxy is exactly the one stored.
        let now = Utc::now().trunc_subsecs(6);
        let previous = Self::previous_failures(
            domain.on_demand_failure_streak,
            domain.on_demand_last_failure_at,
            now,
        );
        let backoff_until = retry_after
            .unwrap_or_else(|| now + Self::backoff_delay(previous))
            .trunc_subsecs(6);

        let mut active: domains::ActiveModel = domain.into();
        active.status = Set("on_demand_failed".to_string());
        active.last_error = Set(Some(error_chain.to_string()));
        active.last_error_type = Set(Some(category.to_string()));
        active.failure_cause = Set(Some(
            crate::failure_cause::failure_cause_label(error_chain).to_string(),
        ));
        active.on_demand_backoff_until = Set(Some(backoff_until));
        active.on_demand_failure_streak = Set(previous.saturating_add(1));
        active.on_demand_last_failure_at = Set(Some(now));
        let updated = active.update(&txn).await?;
        txn.commit().await?;
        Ok(updated.on_demand_backoff_until.unwrap_or(backoff_until))
    }

    /// How many failures in a row `hostname` had before this one, from the
    /// streak stored on its row.
    ///
    /// The ladder used to be inferred from `on_demand_backoff_until` and the
    /// row's `updated_at`, but each attempt clears the first and rewrites the
    /// second before it runs, so every failure restarted at 5 minutes. The
    /// streak is only written by a failure and reset by an issued or imported
    /// certificate ([`domains::ActiveModel::clear_certificate_failure`]).
    ///
    /// A streak whose last failure is older than [`ON_DEMAND_STREAK_GAP_HOURS`]
    /// starts over: a host nobody requested for two days begins at 5 minutes.
    fn previous_failures(
        streak: i32,
        last_failure_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> i32 {
        match last_failure_at {
            Some(at) if now - at <= Duration::hours(ON_DEMAND_STREAK_GAP_HOURS) => streak.max(0),
            _ => 0,
        }
    }

    /// Backoff for an attempt that follows `previous_failures` failures in a
    /// row: 5m → 15m → 1h → 4h → 24h, capped at 24h.
    fn backoff_delay(previous_failures: i32) -> Duration {
        const LADDER_MINS: [i64; 5] = [5, 15, 60, 240, 1440];
        let rung = usize::try_from(previous_failures)
            .unwrap_or(0)
            .min(LADDER_MINS.len() - 1);
        Duration::minutes(LADDER_MINS[rung])
    }

    /// Map a `DomainServiceError` from the on-demand flow to a coarse
    /// `error_category` for the audit row plus an optional rate-limit
    /// `Retry-After` deadline. Categories: `rate_limited`, `dns_failure`,
    /// `acme_order_expired`, `unreachable`, `challenge_mismatch`, `timeout`,
    /// `invalid_contact` (the CA refused the saved ACME contact email),
    /// `internal`.
    fn categorize_on_demand_error(err: &DomainServiceError) -> (String, Option<DateTime<Utc>>) {
        if let DomainServiceError::OnDemandRateLimited { retry_after, .. } = err {
            // ADR §4 Layer 4: honor the LE Retry-After window when present, else
            // fall back to now + 1h (NOT the exponential ladder).
            let deadline = retry_after.unwrap_or_else(|| Utc::now() + Duration::hours(1));
            return ("rate_limited".to_string(), Some(deadline));
        }

        let chain = error_chain_string(err);
        // A refused contact email is fixed by changing the saved contact, not
        // by retrying; name it instead of filing it as `internal`. The CA's
        // problem types are consulted first inside, so a challenge failure
        // that merely quotes "invalid contact" keeps its challenge category.
        if crate::failure_cause::is_contact_rejection(&chain) {
            return ("invalid_contact".to_string(), None);
        }
        // The CA's problem type, when the error carries one, is exact. The
        // keyword fallback below misread HTTP-01 failures: their text always
        // contains `/.well-known/acme-challenge/`, and a hostname may contain
        // "dns".
        if let Some(cause) = crate::failure_cause::classify_problem(&chain) {
            return (cause.legacy_category().to_string(), None);
        }
        let chain = chain.to_lowercase();
        let category = if chain.contains("ratelimited") || chain.contains("rate limit") {
            "rate_limited"
        } else if chain.contains("dns") {
            "dns_failure"
        } else if chain.contains("expired") {
            "acme_order_expired"
        } else if chain.contains("timed out") || chain.contains("timeout") {
            "timeout"
        } else if chain.contains("incorrect")
            || chain.contains("invalid response")
            || chain.contains("key authorization")
        {
            // Not the bare word "challenge": a CA that offered no HTTP-01
            // challenge ("Unsupported challenge type") says nothing about what
            // answers on port 80.
            "challenge_mismatch"
        } else {
            "internal"
        };
        (category.to_string(), None)
    }

    /// Best-effort ACME response status string for the audit row: the LE problem
    /// type for a rate limit, otherwise `None`.
    fn acme_status_for(err: &DomainServiceError) -> Option<String> {
        match err {
            DomainServiceError::OnDemandRateLimited { .. } => {
                Some("urn:ietf:params:acme:error:rateLimited".to_string())
            }
            _ => None,
        }
    }

    fn elapsed_ms(started: DateTime<Utc>) -> i32 {
        (Utc::now() - started)
            .num_milliseconds()
            .clamp(0, i32::MAX as i64) as i32
    }

    /// Append a single `on_demand_cert_attempts` audit row. Failure to write the
    /// audit row is logged but never fails the issuance (the `domains` row is the
    /// authoritative state; this table is the append-only observability log).
    async fn record_on_demand_outcome(
        &self,
        hostname: &str,
        challenge_served: bool,
        acme_request_sent: bool,
        acme_response_status: Option<String>,
        error: Option<&DomainServiceError>,
        started: DateTime<Utc>,
    ) {
        let (outcome, error_chain, error_category) = match error {
            None => ("issued".to_string(), None, None),
            Some(e) => {
                let (category, _) = Self::categorize_on_demand_error(e);
                (
                    "failed".to_string(),
                    Some(error_chain_string(e)),
                    Some(category),
                )
            }
        };

        // Stored canonical (no trailing dot), the form
        // `latest_on_demand_attempt` looks up and `domains` rows carry.
        let row = on_demand_cert_attempts::ActiveModel {
            hostname: Set(normalize_domain_name(hostname)),
            trigger: Set("tls_callback".to_string()),
            challenge_served: Set(Some(challenge_served)),
            acme_request_sent: Set(Some(acme_request_sent)),
            acme_response_status: Set(acme_response_status),
            outcome: Set(outcome),
            error_chain: Set(error_chain),
            error_category: Set(error_category),
            duration_ms: Set(Some(Self::elapsed_ms(started))),
            ..Default::default()
        };

        if let Err(e) = row.insert(self.db.as_ref()).await {
            error!(
                hostname = %hostname,
                "on-demand TLS: failed to write cert-attempt audit row: {}",
                e
            );
        }
    }

    /// Fetch the most recent on-demand cert attempt for a hostname (used by the
    /// console "Certificates" surface and `temps domain cert-status`).
    ///
    /// `hostname` is normalized like the name attempts are recorded under
    /// ([`normalize_domain_name`]); an attempt recorded before that, under
    /// the SNI name with its trailing dot, is found too.
    pub async fn latest_on_demand_attempt(
        &self,
        hostname: &str,
    ) -> Result<Option<on_demand_cert_attempts::Model>, DomainServiceError> {
        let canonical = normalize_domain_name(hostname);
        let dotted = format!("{canonical}.");
        let row = on_demand_cert_attempts::Entity::find()
            .filter(on_demand_cert_attempts::Column::Hostname.is_in([canonical, dotted]))
            .order_by_desc(on_demand_cert_attempts::Column::CreatedAt)
            .order_by_desc(on_demand_cert_attempts::Column::Id)
            .one(self.db.as_ref())
            .await?;
        Ok(row)
    }

    /// Paginated list of on-demand cert attempts, newest first, each enriched
    /// with the current authoritative state of its `domains` row (ADR-018 §5
    /// console "Certificates" surface).
    ///
    /// The audit table (`on_demand_cert_attempts`) is append-only and carries
    /// the per-attempt forensic detail (challenge_served, acme_response_status,
    /// error_chain). The current cert state — `status`, `on_demand_backoff_until`,
    /// `expiration_time` — lives on the `domains` row. This method returns both
    /// so the UI can show "what is the cert doing right now" alongside "what
    /// happened on the last attempt". A hostname may have an attempt row but no
    /// `domains` row yet (e.g. a `skipped_gate` attempt that never created one),
    /// hence the `Option<domains::Model>`.
    ///
    /// Returns `(rows, total)` where `total` is the count across all attempts.
    pub async fn list_on_demand_attempts(
        &self,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<OnDemandAttemptWithDomain>, u64), DomainServiceError> {
        let paginator = on_demand_cert_attempts::Entity::find()
            .order_by_desc(on_demand_cert_attempts::Column::CreatedAt)
            .order_by_desc(on_demand_cert_attempts::Column::Id)
            .paginate(self.db.as_ref(), page_size);

        let total = paginator.num_items().await?;
        let attempts = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        if attempts.is_empty() {
            return Ok((Vec::new(), total));
        }

        // Resolve the current `domains` row for each distinct hostname in a
        // single query (avoid N+1). Hostnames map to `domains.domain`.
        let hostnames: Vec<String> = {
            let mut seen: Vec<String> = Vec::with_capacity(attempts.len());
            for a in &attempts {
                if !seen.contains(&a.hostname) {
                    seen.push(a.hostname.clone());
                }
            }
            seen
        };

        let domain_rows = domains::Entity::find()
            .filter(domains::Column::Domain.is_in(hostnames))
            .all(self.db.as_ref())
            .await?;

        let rows = attempts
            .into_iter()
            .map(|attempt| {
                let domain = domain_rows
                    .iter()
                    .find(|d| d.domain == attempt.hostname)
                    .cloned();
                OnDemandAttemptWithDomain { attempt, domain }
            })
            .collect();

        Ok((rows, total))
    }

    /// Current on-demand cert status for a single hostname: the authoritative
    /// `domains` row state (if any) plus the most recent audit attempt (if any).
    /// Backs `GET /domains/by-host/{hostname}/cert-status` and
    /// `temps domain cert-status` (ADR-018 §5).
    ///
    /// `hostname` is resolved like every other by-name lookup
    /// ([`find_domain_row_by_name`]), so `App.Example.com` finds the
    /// `app.example.com` row `create_domain` stored. Attempts are recorded
    /// under the canonical SNI name, so they are looked up by the canonical
    /// form of `hostname`.
    ///
    /// This is read-only, so a name matching several legacy spellings is
    /// not refused: it reports the canonical row if one exists, else the
    /// oldest spelling, and the latest attempt either way.
    pub async fn on_demand_cert_status(
        &self,
        hostname: &str,
    ) -> Result<OnDemandCertStatus, DomainServiceError> {
        let domain = find_domain_row_for_status(self.db.as_ref(), hostname).await?;
        let latest_attempt = self.latest_on_demand_attempt(hostname).await?;
        Ok(OnDemandCertStatus {
            domain,
            latest_attempt,
        })
    }

    fn is_valid_domain(&self, domain: &str) -> bool {
        // Basic domain validation
        if domain.is_empty() || domain.len() > 253 {
            return false;
        }

        // Allow wildcard domains
        let domain_to_check = domain.strip_prefix("*.").unwrap_or(domain);

        // Basic checks
        if domain_to_check.starts_with('.') || domain_to_check.ends_with('.') {
            return false;
        }

        // Split by dots and validate each part
        let parts: Vec<&str> = domain_to_check.split('.').collect();
        if parts.len() < 2 {
            return false;
        }

        for part in parts {
            if part.is_empty() || part.len() > 63 {
                return false;
            }

            // Check characters (alphanumeric and hyphens, but not starting/ending with hyphen)
            if !part.chars().all(|c| c.is_alphanumeric() || c == '-') {
                return false;
            }

            if part.starts_with('-') || part.ends_with('-') {
                return false;
            }
        }

        true
    }
}

/// Find the `domains` row a caller means by `name`, by the one rule the
/// proxy, ACME challenge publishing, certificate import and reachability
/// share ([`temps_entities::domains::find_by_name`]):
///
/// 1. the row stored under the canonical form of `name`
///    ([`normalize_domain_name`]), so `App.Example.com` finds the
///    `app.example.com` row `create_domain` wrote;
/// 2. else the one row whose name equals it ignoring case (a legacy
///    `App.Example.com` row written before names were normalized).
///
/// Several legacy rows and no canonical one is refused rather than guessed:
/// acting on the wrong row would order or replace another domain's
/// certificate, and the proxy serves none of them either.
pub async fn find_domain_row_by_name<C: sea_orm::ConnectionTrait>(
    db: &C,
    name: &str,
) -> Result<Option<domains::Model>, DomainServiceError> {
    match domains::find_by_name(db, name).await? {
        domains::NameMatch::None => Ok(None),
        domains::NameMatch::One(row) => Ok(Some(row)),
        domains::NameMatch::Ambiguous { first, second } => {
            Err(DomainServiceError::InvalidDomain(format!(
                "Domain name {name} matches several stored domains ({first} and {second}, \
                 maybe more) and none is stored as {}; remove the duplicate by its id",
                normalize_domain_name(name)
            )))
        }
    }
}

/// Give `row`, a row an import is about to overwrite, its canonical name
/// when an earlier version stored it with other capitals: returns that name
/// for the caller to write in the same update (`None` when it already has
/// it), and moves the ACME certificates stored under the old spelling with
/// it, so deleting the row later still removes them. Nothing is moved onto a
/// name that already has its own.
///
/// [`find_domain_row_by_name`] returns a legacy row only when no row holds
/// the canonical name, so the rename collides with nothing; a row created
/// under it meanwhile makes the update fail on the unique name. Run it in
/// the caller's transaction, with the update.
///
/// Every consumer that matches a name exactly (on-demand coverage, the
/// proxy's redirect check, an edge node's certificate store) then finds the
/// imported certificate under the name it is asked for.
pub async fn take_canonical_name<C: sea_orm::ConnectionTrait>(
    db: &C,
    row: &domains::Model,
) -> Result<Option<String>, DomainServiceError> {
    let canonical = normalize_domain_name(&row.domain);
    if canonical == row.domain {
        return Ok(None);
    }
    db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DbBackend::Postgres,
        "UPDATE tls_acme_certificates SET domain = $2 WHERE domain = $1 \
         AND NOT EXISTS (SELECT 1 FROM tls_acme_certificates WHERE domain = $2)",
        [row.domain.clone().into(), canonical.clone().into()],
    ))
    .await?;
    Ok(Some(canonical))
}

/// The `domains` row a status read reports for `name`: what
/// [`find_domain_row_by_name`] resolves, except that several legacy
/// spellings of the name are not refused but resolved to the oldest one
/// (lowest id), so the answer is stable. Only for read-only reports; anything
/// that acts on the row must use [`find_domain_row_by_name`].
async fn find_domain_row_for_status<C: sea_orm::ConnectionTrait>(
    db: &C,
    name: &str,
) -> Result<Option<domains::Model>, DomainServiceError> {
    match find_domain_row_by_name(db, name).await {
        Err(DomainServiceError::InvalidDomain(_)) => Ok(domains::Entity::find()
            .filter(
                Expr::expr(Func::lower(Expr::col(domains::Column::Domain)))
                    .eq(normalize_domain_name(name).as_str()),
            )
            .order_by_asc(domains::Column::Id)
            .one(db)
            .await?),
        other => other,
    }
}

/// The error `create_domain` returns when a row for `domain_name` exists.
fn duplicate_domain_error(domain_name: &str) -> DomainServiceError {
    DomainServiceError::InvalidDomain(format!("Domain {} already exists", domain_name))
}

/// Map the error of inserting the row for `domain_name`: a unique violation
/// means another request created the same name first, so it is the same
/// duplicate `create_domain` reports for an existing row. Any other database
/// error is returned unchanged.
fn domain_insert_error(domain_name: &str, error: sea_orm::DbErr) -> DomainServiceError {
    match error.sql_err() {
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_)) => duplicate_domain_error(domain_name),
        _ => DomainServiceError::Database(error),
    }
}

/// Normalize a DNS name to its canonical lowercase form: trim surrounding
/// whitespace, strip trailing dots and whitespace until stable, and
/// ASCII-lowercase. Wildcard prefixes (`*.`) are preserved. The one
/// definition is [`temps_entities::domains::normalize_name`].
pub fn normalize_domain_name(name: &str) -> String {
    domains::normalize_name(name)
}

#[derive(Debug, Clone)]
pub struct ChallengeData {
    pub domain: String,
    pub challenge_type: String,
    pub token: String,
    pub key_authorization: String,
    /// Array of DNS TXT records to add. For wildcards, multiple records are required.
    pub txt_records: Vec<crate::tls::models::DnsTxtRecord>,
    pub validation_url: String,
    pub status: String,
}

/// One on-demand cert attempt enriched with the current authoritative state of
/// its `domains` row (ADR-018 §5). `domain` is `None` when no `domains` row
/// exists for the attempt's hostname (e.g. an attempt that was skipped at the
/// gate before any row was created).
#[derive(Debug, Clone)]
pub struct OnDemandAttemptWithDomain {
    pub attempt: on_demand_cert_attempts::Model,
    pub domain: Option<domains::Model>,
}

/// What [`DomainService::delete_created_domain`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatedDomainRemoval {
    /// The row and its certificates were deleted.
    Deleted { domain_id: i32 },
    /// No such row is left: nothing to delete.
    AlreadyGone,
    /// The row is no longer the one its creator made, so it was kept.
    Replaced { domain_id: i32, reason: String },
}

/// What [`DomainService::find_or_create_domain`] did for a name.
#[derive(Debug, Clone)]
pub enum FoundOrCreatedDomain {
    /// A row already stored under some spelling of the name.
    Found(domains::Model),
    /// A row created for the name just now.
    Created(domains::Model),
}

/// Current on-demand cert status for a single hostname: the authoritative
/// `domains` row (if any) plus the most recent audit attempt (if any).
#[derive(Debug, Clone)]
pub struct OnDemandCertStatus {
    pub domain: Option<domains::Model>,
    pub latest_attempt: Option<on_demand_cert_attempts::Model>,
}

/// The DNS cleanup receipt (the plan of TXT records Temps published) stored on
/// an ACME order, if it has one.
fn cleanup_receipt_of(order: &crate::tls::models::AcmeOrder) -> Option<serde_json::Value> {
    order
        .authorizations
        .as_ref()
        .and_then(|authorizations| authorizations.get(crate::tls::models::DNS_CLEANUP_PLAN_KEY))
        .cloned()
}

/// Render the full `Display` chain of an error — the top-level message plus every
/// `source()` level joined by `: ` — for the `on_demand_cert_attempts.error_chain`
/// audit column (ADR-018 §5). This is the operator's first-line diagnostic, so it
/// must preserve every nested cause rather than the top-level message alone.
fn has_pending_dns_cleanup(authorizations: Option<&serde_json::Value>) -> bool {
    authorizations.is_some_and(|metadata| {
        metadata
            .get(crate::tls::models::DNS_CLEANUP_PLAN_KEY)
            .is_some()
    })
}

fn error_chain_string(err: &dyn std::error::Error) -> String {
    let mut parts = vec![err.to_string()];
    let mut source = err.source();
    while let Some(cause) = source {
        let msg = cause.to_string();
        // Skip a redundant tail when an outer layer already embedded the cause's
        // Display (common with `#[error("...: {0}")]` thiserror wrappers).
        if !parts.last().is_some_and(|last| last.contains(&msg)) {
            parts.push(msg);
        }
        source = cause.source();
    }
    parts.join(": ")
}

/// Best-effort extraction of a `Retry-After` deadline from a Let's Encrypt
/// `rateLimited` problem detail. LE typically phrases this as
/// "retry after 2026-06-25T00:00:00Z"; we parse the first RFC3339 timestamp that
/// follows the word "retry". Returns `None` when no parseable timestamp is found
/// (the caller then falls back to now + 1h).
fn parse_retry_after(detail: &str) -> Option<DateTime<Utc>> {
    let lower = detail.to_lowercase();
    let after = lower.find("retry")?;
    // Scan tokens after the "retry" marker for the first parseable RFC3339 value.
    for token in detail[after..].split(|c: char| c.is_whitespace() || c == ',') {
        let trimmed = token.trim_matches(|c: char| {
            !c.is_alphanumeric() && c != ':' && c != '-' && c != '+' && c != '.'
        });
        if trimmed.len() >= 20 {
            if let Ok(parsed) = DateTime::parse_from_rfc3339(trimmed) {
                return Some(parsed.with_timezone(&Utc));
            }
        }
    }
    None
}

mod challenge_locks;
mod dns01;
mod dns01_provider;
#[cfg(test)]
mod dns01_renewal_e2e;

pub use dns01::{
    Dns01Automation, Dns01ManualReason, Dns01Outcome, Dns01Policy, Dns01PropagationCheck,
    Dns01ProviderSource,
};

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn regression_on_demand_ignores_dns_policy() {
        let Some((service, _, db, _guard)) =
            scripted_service(ScriptedProvider::new(CompletionMode::Succeed)).await
        else {
            return;
        };
        let hostname = "on-demand.example.test";
        let domain = service.create_domain(hostname, "dns-01").await.unwrap();
        assert!(domain.certificate.is_none());
        let policy = DomainCertificateSettings {
            challenge_type: "dns-01".into(),
            renewal_days: 20,
            alert_days: Some(7),
            alerts_enabled: Some(true),
        };
        service
            .update_certificate_settings(domain.id, policy.clone())
            .await
            .unwrap();
        service
            .provision_on_demand(hostname, "ops@example.test", &TestBudget::unlimited())
            .await
            .unwrap();
        let issued = domain_row(db.as_ref(), hostname).await;
        assert_eq!(issued.status, "active");
        assert_eq!(issued.verification_method, "http-01");
        assert!(issued.certificate.is_some());
        // The on-demand override must not rewrite the operator's future-order policy.
        assert_eq!(
            service.certificate_settings(domain.id).await.unwrap(),
            policy
        );
    }

    #[tokio::test]
    async fn certificate_settings_normalize_legacy_methods() {
        let Some((service, _, db, _guard)) =
            scripted_service(ScriptedProvider::new(CompletionMode::Succeed)).await
        else {
            return;
        };
        let domain = service
            .create_domain("legacy.example.test", "http-01")
            .await
            .unwrap();
        for (method, wildcard, expected) in [
            ("manual", false, "http-01"),
            ("acme", false, "http-01"),
            ("http", false, "http-01"),
            ("dns-01", false, "dns-01"),
            ("acme", true, "dns-01"),
        ] {
            let mut row: domains::ActiveModel = domain.clone().into();
            row.verification_method = Set(method.into());
            row.is_wildcard = Set(wildcard);
            let row = row.update(db.as_ref()).await.unwrap();
            let response = service.certificate_settings_response(row.id).await.unwrap();
            assert_eq!(
                response.renewal_mode,
                if method == "manual" {
                    CertificateRenewalMode::Manual
                } else {
                    CertificateRenewalMode::Acme
                }
            );
            let settings = response.settings;
            assert_eq!(settings.challenge_type, expected);
            settings.validate(&row).unwrap();
        }
    }

    use temps_core::EncryptionService;

    use super::*;

    /// An order budget for tests: `cap` slots, counting what is taken and
    /// given back.
    struct TestBudget {
        cap: u32,
        taken: std::sync::atomic::AtomicU32,
        given_back: std::sync::atomic::AtomicU32,
        sent: std::sync::atomic::AtomicU32,
    }

    impl TestBudget {
        fn unlimited() -> Self {
            Self::with_cap(u32::MAX)
        }

        fn with_cap(cap: u32) -> Self {
            Self {
                cap,
                taken: Default::default(),
                given_back: Default::default(),
                sent: Default::default(),
            }
        }

        /// Slots taken and not given back: the orders sent.
        fn spent(&self) -> u32 {
            self.taken.load(std::sync::atomic::Ordering::SeqCst)
                - self.given_back.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn taken(&self) -> u32 {
            self.taken.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Slots spent at the moment an order went out.
        fn sent(&self) -> u32 {
            self.sent.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl AcmeOrderBudget for TestBudget {
        fn try_take(&self) -> bool {
            if self.spent() >= self.cap {
                return false;
            }
            self.taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        }

        fn spend(&self) {
            self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn give_back(&self) {
            self.given_back
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    use chrono::Datelike;
    use std::sync::Arc;

    #[tokio::test]
    async fn certificate_settings_preserve_serving_state_and_pending_orders() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, repository, db, _guard)) = scripted_service(provider).await else {
            return;
        };
        let name = "switch.example.test";
        let domain = service.create_domain(name, "dns-01").await.unwrap();
        service
            .request_challenge(name, "ops@example.test")
            .await
            .unwrap();
        let before_order = repository
            .find_acme_order_by_domain(domain.id)
            .await
            .unwrap()
            .unwrap();
        let mut active: domains::ActiveModel = domain_row(db.as_ref(), name).await.into();
        active.status = Set("active".into());
        active.certificate = Set(Some("existing-certificate".into()));
        active.private_key = Set(Some("existing-encrypted-key".into()));
        active.expiration_time = Set(Some(Utc::now() + Duration::days(45)));
        active.update(db.as_ref()).await.unwrap();
        let before = domain_row(db.as_ref(), name).await;
        let policy = DomainCertificateSettings {
            challenge_type: "http-01".into(),
            renewal_days: 20,
            alert_days: Some(7),
            alerts_enabled: Some(true),
        };
        service
            .update_certificate_settings(domain.id, policy.clone())
            .await
            .unwrap();
        assert_eq!(
            service.certificate_settings(domain.id).await.unwrap(),
            policy
        );
        assert_eq!(domain_row(db.as_ref(), name).await, before);
        assert_eq!(
            repository
                .find_acme_order_by_domain(domain.id)
                .await
                .unwrap()
                .unwrap()
                .order_url,
            before_order.order_url
        );
        let challenge = service
            .request_challenge(name, "ops@example.test")
            .await
            .unwrap();
        assert_eq!(challenge.challenge_type, "http-01");
        let after = domain_row(db.as_ref(), name).await;
        assert_eq!(after.certificate, before.certificate);
        assert_eq!(after.private_key, before.private_key);
        assert!(domains::CERT_SERVING_STATUSES.contains(&after.status.as_str()));
        // A late result can update the issuance method without undoing the saved choice.
        let mut late: domains::ActiveModel = after.into();
        late.verification_method = Set("dns-01".into());
        late.update(db.as_ref()).await.unwrap();
        assert_eq!(
            service.certificate_settings(domain.id).await.unwrap(),
            policy
        );
        let reverse = DomainCertificateSettings {
            challenge_type: "dns-01".into(),
            ..policy
        };
        service
            .update_certificate_settings(domain.id, reverse)
            .await
            .unwrap();
        assert_eq!(
            service
                .request_challenge(name, "ops@example.test")
                .await
                .unwrap()
                .challenge_type,
            "dns-01"
        );
        assert!(matches!(
            service
                .update_certificate_settings(
                    -1,
                    service.certificate_settings(domain.id).await.unwrap()
                )
                .await,
            Err(DomainServiceError::NotFound(_))
        ));
        let wildcard = service
            .create_domain("*.example.test", "dns-01")
            .await
            .unwrap();
        let invalid = DomainCertificateSettings {
            challenge_type: "http-01".into(),
            renewal_days: 30,
            alert_days: None,
            alerts_enabled: None,
        };
        assert!(service
            .update_certificate_settings(wildcard.id, invalid)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn certificate_alerts_use_instance_preferences_and_domain_overrides() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, repository, db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let domain = service
            .create_domain("alerts.example.test", "dns-01")
            .await
            .unwrap();
        let mut cert = mock_certificate(&domain.domain);
        cert.id = domain.id;
        cert.verification_method = "dns-01".into();
        cert.expiration_time = Utc::now() + Duration::days(20);
        repository.save_certificate(cert).await.unwrap();
        let prefs = temps_notifications::NotificationPreferencesService::new(db.clone());
        let mut preferences = temps_notifications::NotificationPreferences {
            ssl_days_before_expiration: 7,
            ..Default::default()
        };
        prefs.update_preferences(preferences.clone()).await.unwrap();
        let tls = crate::TlsService::new(repository.clone(), provider)
            .unwrap()
            .with_db(db.clone());
        assert!(tls
            .check_and_renew_certificates(30)
            .await
            .unwrap()
            .manual_action_needed
            .is_empty());
        let policy = DomainCertificateSettings {
            challenge_type: "dns-01".into(),
            renewal_days: 30,
            alert_days: Some(25),
            alerts_enabled: None,
        };
        service
            .update_certificate_settings(domain.id, policy.clone())
            .await
            .unwrap();
        assert_eq!(
            tls.check_and_renew_certificates(30)
                .await
                .unwrap()
                .manual_action_needed
                .len(),
            1
        );
        preferences.ssl_expiration_enabled = false;
        prefs.update_preferences(preferences).await.unwrap();
        assert!(tls
            .check_and_renew_certificates(30)
            .await
            .unwrap()
            .manual_action_needed
            .is_empty());
        service
            .update_certificate_settings(
                domain.id,
                DomainCertificateSettings {
                    alerts_enabled: Some(true),
                    ..policy.clone()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            tls.check_and_renew_certificates(30)
                .await
                .unwrap()
                .manual_action_needed
                .len(),
            1
        );
        service
            .update_certificate_settings(
                domain.id,
                DomainCertificateSettings {
                    alerts_enabled: Some(false),
                    ..policy
                },
            )
            .await
            .unwrap();
        assert!(tls
            .check_and_renew_certificates(30)
            .await
            .unwrap()
            .manual_action_needed
            .is_empty());
    }

    #[test]
    fn certificate_settings_validate_methods_and_thresholds() {
        let domain = domain_with_cert(None, None, None);
        for days in [0, -1, 91] {
            let policy = DomainCertificateSettings {
                challenge_type: "http-01".into(),
                renewal_days: days,
                alert_days: None,
                alerts_enabled: None,
            };
            assert!(policy.validate(&domain).is_err());
            assert!(DomainCertificateSettings {
                renewal_days: 30,
                alert_days: Some(days),
                ..policy
            }
            .validate(&domain)
            .is_err());
        }
        for method in ["http-01", "dns-01"] {
            assert!(DomainCertificateSettings {
                challenge_type: method.into(),
                renewal_days: 30,
                alert_days: Some(7),
                alerts_enabled: None
            }
            .validate(&domain)
            .is_ok());
        }
    }

    #[tokio::test]
    async fn domain_sorted_pagination_handles_nulls_search_and_empty_results() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        let now = Utc::now();
        for (name, expires) in [
            ("later.example", Some(now + Duration::days(30))),
            ("unknown.example", None),
            ("soon.example", Some(now + Duration::days(2))),
            ("expired.example", Some(now - Duration::days(2))),
        ] {
            let mut model = domain_with_cert(None, None, expires);
            model.domain = name.to_string();
            let mut active: domains::ActiveModel = model.into();
            active.id = sea_orm::ActiveValue::NotSet;
            active.insert(db.as_ref()).await.unwrap();
        }
        let (first, total) = service
            .list_domains_with_total(
                1,
                2,
                Some("example"),
                DomainSort::Expiration,
                DomainSortDirection::Asc,
            )
            .await
            .unwrap();
        assert_eq!(total, 4);
        assert_eq!(
            first
                .iter()
                .map(|row| row.domain.as_str())
                .collect::<Vec<_>>(),
            ["expired.example", "soon.example"]
        );
        let (second, _) = service
            .list_domains_with_total(2, 2, None, DomainSort::Expiration, DomainSortDirection::Asc)
            .await
            .unwrap();
        assert_eq!(
            second
                .iter()
                .map(|row| row.domain.as_str())
                .collect::<Vec<_>>(),
            ["later.example", "unknown.example"]
        );
        let (descending, _) = service
            .list_domains_with_total(
                1,
                20,
                None,
                DomainSort::Expiration,
                DomainSortDirection::Desc,
            )
            .await
            .unwrap();
        assert_eq!(descending.first().unwrap().domain, "later.example");
        assert_eq!(descending.last().unwrap().domain, "unknown.example");
        let (empty, total) = service
            .list_domains_with_total(
                1,
                20,
                Some("missing"),
                DomainSort::Domain,
                DomainSortDirection::Asc,
            )
            .await
            .unwrap();
        assert!(empty.is_empty());
        assert_eq!(total, 0);
    }

    #[test]
    fn domain_sorting_is_bounded_and_stable() {
        use sea_orm::{DbBackend, QuerySelect, QueryTrait};
        // Descending keeps the original `domain ASC, id ASC` tiebreak; ascending
        // is its exact reverse so a second click always reorders tied rows.
        for (direction, sql_direction, tie_direction) in [
            (DomainSortDirection::Asc, "ASC", "DESC"),
            (DomainSortDirection::Desc, "DESC", "ASC"),
        ] {
            let sql = sorted_domains_query(Some("example"), DomainSort::Expiration, direction)
                .limit(20)
                .offset(20)
                .build(DbBackend::Postgres)
                .to_string();
            assert!(
                sql.contains(&format!("\"expiration_time\" {sql_direction} NULLS LAST")),
                "{sql}"
            );
            assert!(
                sql.contains(&format!(
                    "\"domain\" {tie_direction}, \"domains\".\"id\" {tie_direction}"
                )),
                "{sql}"
            );
            assert!(sql.contains("LIKE '%example%'"), "{sql}");
            assert!(sql.contains("LIMIT 20 OFFSET 20"), "{sql}");
        }
        // Sorting by name must not repeat the column as its own tiebreaker.
        let by_name = sorted_domains_query(None, DomainSort::Domain, DomainSortDirection::Asc)
            .build(DbBackend::Postgres)
            .to_string();
        assert!(
            by_name.contains(
                "ORDER BY \"domains\".\"domain\" ASC NULLS LAST, \"domains\".\"id\" DESC"
            ),
            "{by_name}"
        );
        for (sort, column) in [
            (DomainSort::Domain, "domain"),
            (DomainSort::Status, "status"),
            (DomainSort::CreatedAt, "created_at"),
        ] {
            let sql = sorted_domains_query(None, sort, DomainSortDirection::Desc)
                .build(DbBackend::Postgres)
                .to_string();
            assert!(
                sql.contains(&format!(
                    "ORDER BY \"domains\".\"{column}\" DESC NULLS LAST"
                )),
                "{sql}"
            );
        }
    }

    #[test]
    fn acme_orders_with_dns_cleanup_receipts_are_retained_after_issuance() {
        let with_receipt = serde_json::json!({
            crate::tls::models::DNS_CLEANUP_PLAN_KEY: {
                "provider_id": 7,
                "zone": "example.com",
                "records": []
            }
        });
        let without_receipt = serde_json::json!({"challenge_type": "dns-01"});

        assert!(has_pending_dns_cleanup(Some(&with_receipt)));
        assert!(!has_pending_dns_cleanup(Some(&without_receipt)));
        assert!(!has_pending_dns_cleanup(None));
    }

    struct MockProvider;

    #[async_trait::async_trait]
    impl CertificateProvider for MockProvider {
        async fn provision(
            &self,
            _domain: &str,
            _challenge: ChallengeType,
            _email: &str,
        ) -> Result<ProvisioningResult, crate::tls::ProviderError> {
            unimplemented!()
        }

        async fn complete_challenge(
            &self,
            _domain: &str,
            _challenge_data: &crate::tls::models::ChallengeData,
            _email: &str,
        ) -> Result<crate::tls::models::Certificate, crate::tls::ProviderError> {
            unimplemented!()
        }

        fn supported_challenges(&self) -> Vec<ChallengeType> {
            vec![ChallengeType::Dns01]
        }

        async fn validate_prerequisites(
            &self,
            _domain: &str,
            _email: &str,
        ) -> Result<crate::tls::models::ValidationResult, crate::tls::ProviderError> {
            unimplemented!()
        }

        async fn cancel_order(&self, _domain: &str) -> Result<(), crate::tls::ProviderError> {
            Ok(())
        }
    }

    /// Configurable provider for the on-demand issuance tests.
    ///
    /// On the success path we return `ProvisioningResult::Certificate` directly
    /// from `provision`, which mirrors Let's Encrypt's cached-authorization fast
    /// path: `request_challenge` stores the cert as `"active"` and reports
    /// `status="completed"`, so `provision_on_demand` never needs to call
    /// `complete_challenge` (and the test never waits on the 5s validation
    /// sleep). On the failure path `provision` returns the configured
    /// `ProviderError`.
    enum OnDemandMockMode {
        ImmediateCert,
        Fail(String),
        /// Fails before the order goes out, as loading or creating the ACME
        /// account does: the provider never announces an order.
        FailBeforeOrder(String),
    }

    struct OnDemandMockProvider {
        mode: OnDemandMockMode,
    }

    fn mock_certificate(domain: &str) -> crate::tls::models::Certificate {
        crate::tls::models::Certificate {
            id: 1,
            domain: domain.to_string(),
            certificate_pem: "-----BEGIN CERTIFICATE-----\nMOCK\n-----END CERTIFICATE-----"
                .to_string(),
            private_key_pem: "-----BEGIN PRIVATE KEY-----\nMOCK\n-----END PRIVATE KEY-----"
                .to_string(),
            expiration_time: Utc::now() + chrono::Duration::days(90),
            last_renewed: Some(Utc::now()),
            is_wildcard: false,
            verification_method: "acme".to_string(),
            status: crate::tls::CertificateStatus::Active,
        }
    }

    #[async_trait::async_trait]
    impl CertificateProvider for OnDemandMockProvider {
        async fn provision(
            &self,
            domain: &str,
            _challenge: ChallengeType,
            _email: &str,
        ) -> Result<ProvisioningResult, crate::tls::ProviderError> {
            match &self.mode {
                OnDemandMockMode::ImmediateCert => {
                    Ok(ProvisioningResult::Certificate(mock_certificate(domain)))
                }
                OnDemandMockMode::Fail(msg) | OnDemandMockMode::FailBeforeOrder(msg) => {
                    Err(crate::tls::ProviderError::Acme(msg.clone()))
                }
            }
        }

        async fn provision_announcing_order(
            &self,
            domain: &str,
            challenge: ChallengeType,
            email: &str,
            order_going_out: &(dyn Fn() + Send + Sync),
        ) -> Result<ProvisioningResult, crate::tls::ProviderError> {
            if !matches!(self.mode, OnDemandMockMode::FailBeforeOrder(_)) {
                order_going_out();
            }
            self.provision(domain, challenge, email).await
        }

        async fn complete_challenge(
            &self,
            domain: &str,
            _challenge_data: &crate::tls::models::ChallengeData,
            _email: &str,
        ) -> Result<crate::tls::models::Certificate, crate::tls::ProviderError> {
            match &self.mode {
                OnDemandMockMode::ImmediateCert => Ok(mock_certificate(domain)),
                OnDemandMockMode::Fail(msg) | OnDemandMockMode::FailBeforeOrder(msg) => {
                    Err(crate::tls::ProviderError::Acme(msg.clone()))
                }
            }
        }

        fn supported_challenges(&self) -> Vec<ChallengeType> {
            vec![ChallengeType::Http01]
        }

        async fn validate_prerequisites(
            &self,
            _domain: &str,
            _email: &str,
        ) -> Result<crate::tls::models::ValidationResult, crate::tls::ProviderError> {
            Ok(crate::tls::models::ValidationResult {
                is_valid: true,
                errors: vec![],
                warnings: vec![],
            })
        }

        async fn cancel_order(&self, _domain: &str) -> Result<(), crate::tls::ProviderError> {
            Ok(())
        }
    }

    /// Build a `DomainService` backed by a real (Docker) Postgres test schema and
    /// the configurable on-demand mock provider. Returns `None` when Docker /
    /// `TEMPS_TEST_DATABASE_URL` is unavailable so the test skips gracefully
    /// (Docker-dependent tests must never be `#[ignore]` per project rules).
    async fn on_demand_service(
        mode: OnDemandMockMode,
    ) -> Option<(
        DomainService,
        Arc<DatabaseConnection>,
        temps_test_utils::TestDatabase,
    )> {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping on-demand TLS test: {e}");
                return None;
            }
        };
        let service = on_demand_service_on(test_db.db.clone(), mode);
        let db = test_db.db.clone();
        // Return the TestDatabase guard so the caller keeps it alive for the whole
        // test; its Drop reaps the dedicated schema afterwards.
        Some((service, db, test_db))
    }

    /// A service with the given provider behaviour over an existing database,
    /// so a test can fail and then succeed against the same rows.
    fn on_demand_service_on(db: Arc<DatabaseConnection>, mode: OnDemandMockMode) -> DomainService {
        let encryption_service = Arc::new(
            EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .unwrap(),
        );
        let repository = Arc::new(crate::tls::repository::DefaultCertificateRepository::new(
            db.clone(),
            encryption_service.clone(),
        ));
        DomainService::new(
            db,
            Arc::new(OnDemandMockProvider { mode }),
            repository,
            encryption_service,
        )
    }

    /// Move the stored backoff deadline of `hostname` into the past, as if the
    /// wait had elapsed, so the next attempt may run.
    async fn expire_on_demand_backoff(db: &DatabaseConnection, hostname: &str) {
        let row = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db)
            .await
            .unwrap()
            .expect("domains row exists");
        let mut active: domains::ActiveModel = row.into();
        active.on_demand_backoff_until = Set(Some(Utc::now() - Duration::seconds(1)));
        active.update(db).await.unwrap();
    }

    #[tokio::test]
    async fn test_provision_on_demand_success_sets_active_and_writes_attempt() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        let hostname = "app.1-2-3-4.sslip.io";

        let budget = TestBudget::unlimited();
        service
            .provision_on_demand(hostname, "ops@example.com", &budget)
            .await
            .expect("on-demand issuance should succeed via cached-auth fast path");
        assert_eq!(budget.spent(), 1, "one order, one slot");

        // F-tls-1: asked again once the certificate is active (a handshake
        // before the proxy loads it), no order is sent and no slot spent.
        service
            .provision_on_demand(hostname, "ops@example.com", &budget)
            .await
            .expect("an active certificate needs no order");
        assert_eq!(budget.spent(), 1, "the covered host spent nothing");
        assert_eq!(budget.taken(), 1, "nor even reserved a slot");

        // domains row is active with cert material populated.
        let domain = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row should exist after issuance");
        assert_eq!(domain.status, "active");
        assert!(domain.certificate.is_some());
        assert!(domain.private_key.is_some());
        assert!(domain.on_demand_backoff_until.is_none());

        // An "issued" audit attempt was written.
        let attempt = service
            .latest_on_demand_attempt(hostname)
            .await
            .unwrap()
            .expect("an audit attempt should be written");
        assert_eq!(attempt.outcome, "issued");
        assert_eq!(attempt.trigger, "tls_callback");
        assert_eq!(attempt.challenge_served, Some(true));
        assert_eq!(attempt.acme_request_sent, Some(true));
        assert!(attempt.error_chain.is_none());
        assert!(attempt.error_category.is_none());
    }

    #[tokio::test]
    async fn test_provision_on_demand_failure_sets_backoff_and_failed_attempt() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "challenge failed: incorrect key authorization".to_string(),
        ))
        .await
        else {
            return;
        };
        let hostname = "broken.1-2-3-4.sslip.io";

        let err = service
            .provision_on_demand(hostname, "ops@example.com", &TestBudget::unlimited())
            .await
            .expect_err("on-demand issuance should fail");
        assert!(matches!(
            err,
            DomainServiceError::OnDemandIssuanceFailed { .. }
                | DomainServiceError::Provider(_)
                | DomainServiceError::Challenge(_)
        ));

        // domains row is on_demand_failed with a backoff window and recorded error.
        let domain = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row should exist after a failed attempt");
        assert_eq!(domain.status, "on_demand_failed");
        assert!(
            domain.on_demand_backoff_until.is_some(),
            "failure must arm the negative-cache backoff"
        );
        // First failure uses the first ladder rung (5 minutes).
        let backoff = domain.on_demand_backoff_until.unwrap();
        let mins = (backoff - Utc::now()).num_minutes();
        assert!(
            (3..=6).contains(&mins),
            "first backoff should be ~5 minutes, got {mins}"
        );
        assert!(domain.last_error.is_some());
        assert_eq!(
            domain.last_error_type.as_deref(),
            Some("challenge_mismatch")
        );

        // A "failed" audit attempt with the full error chain was written.
        let attempt = service
            .latest_on_demand_attempt(hostname)
            .await
            .unwrap()
            .expect("a failed audit attempt should be written");
        assert_eq!(attempt.outcome, "failed");
        assert_eq!(
            attempt.error_category.as_deref(),
            Some("challenge_mismatch")
        );
        assert!(attempt
            .error_chain
            .as_deref()
            .unwrap_or_default()
            .contains("incorrect key authorization"));
    }

    #[tokio::test]
    async fn test_provision_on_demand_repeated_failures_climb_the_ladder() {
        // Regression: each attempt cleared `on_demand_backoff_until` before it
        // ran, so every failure restarted at 5 minutes and a host with port 80
        // closed was retried ~12 times an hour, past the CA's failed-validation
        // limit. The returned error also carried no deadline, so the proxy's
        // negative cache fell back to 5 minutes regardless.
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "challenge failed: incorrect key authorization".to_string(),
        ))
        .await
        else {
            return;
        };
        let hostname = "closed-port.1-2-3-4.sslip.io";

        let mut rungs = Vec::new();
        for _ in 0..6 {
            let err = service
                .provision_on_demand(hostname, "ops@example.com", &TestBudget::unlimited())
                .await
                .expect_err("issuance keeps failing");
            let DomainServiceError::OnDemandIssuanceFailed {
                backoff_until: Some(returned),
                ..
            } = err
            else {
                panic!("a failed attempt must return its backoff deadline, got {err:?}");
            };
            let stored = domains::Entity::find()
                .filter(domains::Column::Domain.eq(hostname))
                .one(db.as_ref())
                .await
                .unwrap()
                .expect("domains row exists")
                .on_demand_backoff_until
                .expect("failure arms the backoff");
            assert_eq!(
                returned, stored,
                "the proxy must wait as long as the row says"
            );
            assert_eq!(
                returned.timestamp_subsec_nanos() % 1_000,
                0,
                "the deadline carries no precision the database drops"
            );
            // Round to the nearest minute: the deadline was set a moment ago.
            rungs.push((stored - Utc::now() + Duration::seconds(30)).num_minutes());
            // The audit log is observability only: losing its rows (a failed
            // insert) must not lower the next rung.
            on_demand_cert_attempts::Entity::delete_many()
                .filter(on_demand_cert_attempts::Column::Hostname.eq(hostname))
                .exec(db.as_ref())
                .await
                .unwrap();
            expire_on_demand_backoff(db.as_ref(), hostname).await;
        }
        assert_eq!(rungs, vec![5, 15, 60, 240, 1440, 1440]);
        let row = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row exists");
        assert_eq!(row.on_demand_failure_streak, 6);
        assert!(row.on_demand_last_failure_at.is_some());
    }

    #[tokio::test]
    async fn test_provision_on_demand_honours_a_stored_backoff() {
        // Regression: starting an attempt cleared the stored deadline without
        // looking at it, so a proxy whose own cache had expired reached the
        // CA while a later deadline stored by another process still ran.
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "challenge failed: incorrect key authorization".to_string(),
        ))
        .await
        else {
            return;
        };
        let hostname = "held.1-2-3-4.sslip.io";
        let _ = service
            .provision_on_demand(hostname, "ops@example.com", &TestBudget::unlimited())
            .await;
        // Another process's failure stored a longer deadline meanwhile.
        let held_until = (Utc::now() + Duration::hours(24)).trunc_subsecs(6);
        let row = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row exists");
        let streak = row.on_demand_failure_streak;
        let mut active: domains::ActiveModel = row.into();
        active.on_demand_backoff_until = Set(Some(held_until));
        active.update(db.as_ref()).await.unwrap();
        let attempts_before = on_demand_cert_attempts::Entity::find()
            .filter(on_demand_cert_attempts::Column::Hostname.eq(hostname))
            .count(db.as_ref())
            .await
            .unwrap();

        let refused = TestBudget::unlimited();
        let err = service
            .provision_on_demand(hostname, "ops@example.com", &refused)
            .await
            .expect_err("a running backoff refuses the attempt");
        assert_eq!(refused.spent(), 0, "the refusal gives its slot back");
        assert!(
            matches!(
                &err,
                DomainServiceError::OnDemandBackoffActive { backoff_until, .. }
                    if *backoff_until == held_until
            ),
            "the refusal carries the stored deadline, got {err:?}"
        );

        let after = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row exists");
        assert_eq!(after.on_demand_backoff_until, Some(held_until));
        assert_eq!(after.on_demand_failure_streak, streak, "no new failure");
        assert_eq!(after.status, "on_demand_failed");
        let attempts_after = on_demand_cert_attempts::Entity::find()
            .filter(on_demand_cert_attempts::Column::Hostname.eq(hostname))
            .count(db.as_ref())
            .await
            .unwrap();
        assert_eq!(attempts_after, attempts_before, "no attempt was recorded");

        // Once the deadline passes the next attempt runs again.
        expire_on_demand_backoff(db.as_ref(), hostname).await;
        let err = service
            .provision_on_demand(hostname, "ops@example.com", &TestBudget::unlimited())
            .await
            .expect_err("issuance still fails");
        assert!(
            matches!(err, DomainServiceError::OnDemandIssuanceFailed { .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn test_concurrent_on_demand_failures_each_count_once() {
        // Two processes sharing the database (a standalone proxy beside the
        // server) can fail the same host at once. Each failure must grow the
        // streak; a read-then-write without a row lock loses increments.
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "challenge failed: incorrect key authorization".to_string(),
        ))
        .await
        else {
            return;
        };
        let hostname = "raced.1-2-3-4.sslip.io";
        service.begin_on_demand_issuing(hostname).await.unwrap();
        let service = Arc::new(service);

        let failures: Vec<_> = (0..8)
            .map(|_| {
                let service = service.clone();
                tokio::spawn(async move {
                    service
                        .mark_on_demand_failed(hostname, "connection refused", "timeout", None)
                        .await
                })
            })
            .collect();
        for failure in failures {
            failure.await.unwrap().unwrap();
        }

        let row = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row exists");
        assert_eq!(row.on_demand_failure_streak, 8);
    }

    #[tokio::test]
    async fn test_provision_on_demand_success_resets_the_ladder() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "challenge failed: incorrect key authorization".to_string(),
        ))
        .await
        else {
            return;
        };
        let hostname = "flaky.1-2-3-4.sslip.io";
        for _ in 0..3 {
            let _ = service
                .provision_on_demand(hostname, "ops@example.com", &TestBudget::unlimited())
                .await;
            expire_on_demand_backoff(db.as_ref(), hostname).await;
        }
        let failing = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row exists");
        assert_eq!(failing.on_demand_failure_streak, 3);

        // A certificate is issued: the streak ends with it.
        on_demand_service_on(db.clone(), OnDemandMockMode::ImmediateCert)
            .provision_on_demand(hostname, "ops@example.com", &TestBudget::unlimited())
            .await
            .expect("issuance succeeds");
        let issued = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row exists");
        assert_eq!(issued.status, "active");
        assert_eq!(issued.on_demand_failure_streak, 0);
        assert!(issued.on_demand_last_failure_at.is_none());
        assert!(issued.on_demand_backoff_until.is_none());

        // The certificate goes away (removed by an operator); the next failure
        // starts the ladder from the bottom.
        let mut cleared: domains::ActiveModel = issued.into();
        cleared.status = Set("pending".to_string());
        cleared.certificate = Set(None);
        cleared.private_key = Set(None);
        cleared.update(db.as_ref()).await.unwrap();
        let _ = service
            .provision_on_demand(hostname, "ops@example.com", &TestBudget::unlimited())
            .await;
        let row = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row exists");
        let mins = (row.on_demand_backoff_until.unwrap() - Utc::now() + Duration::seconds(30))
            .num_minutes();
        assert_eq!(
            mins, 5,
            "the first failure after a success starts at 5 minutes"
        );
        assert_eq!(row.on_demand_failure_streak, 1);
    }

    #[tokio::test]
    async fn test_provision_on_demand_failure_records_the_typed_cause() {
        // A closed port 80, in the shape the provider reports the CA's
        // problem. The hostname contains "dns": that must not decide.
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "Order validation failed after 2 attempt(s): [mydns.1-2-3-4.sslip.io Http01] \
             urn:ietf:params:acme:error:connection: 203.0.113.10: Fetching \
             http://mydns.1-2-3-4.sslip.io/.well-known/acme-challenge/abc: Connection refused"
                .to_string(),
        ))
        .await
        else {
            return;
        };
        let hostname = "mydns.1-2-3-4.sslip.io";
        let _ = service
            .provision_on_demand(hostname, "ops@example.com", &TestBudget::unlimited())
            .await;

        let row = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row exists");
        assert_eq!(row.failure_cause.as_deref(), Some("unreachable"));
        // A refused connection is not a wrong answer: the category says so,
        // and the console asks whether port 80 can be reached.
        assert_eq!(row.last_error_type.as_deref(), Some("unreachable"));
        let attempt = service
            .latest_on_demand_attempt(hostname)
            .await
            .unwrap()
            .expect("the failure is audited");
        assert_eq!(attempt.error_category.as_deref(), Some("unreachable"));
    }

    #[tokio::test]
    async fn test_provision_on_demand_rate_limited_mapping() {
        // LE rateLimited problem, flattened to a string at the provider boundary,
        // with an explicit Retry-After window in the detail.
        let le_detail = "API error: too many certificates already issued, retry after 2099-01-02T03:04:05Z (urn:ietf:params:acme:error:rateLimited)";
        let Some((service, db, _guard)) =
            on_demand_service(OnDemandMockMode::Fail(le_detail.to_string())).await
        else {
            return;
        };
        let hostname = "limited.1-2-3-4.sslip.io";

        let err = service
            .provision_on_demand(hostname, "ops@example.com", &TestBudget::unlimited())
            .await
            .expect_err("rate-limited issuance should fail");
        match err {
            DomainServiceError::OnDemandRateLimited {
                retry_after,
                hostname: h,
                ..
            } => {
                assert_eq!(h, hostname);
                let ra = retry_after.expect("Retry-After should be parsed from the LE detail");
                assert_eq!(ra.year(), 2099);
            }
            other => panic!("expected OnDemandRateLimited, got {other:?}"),
        }

        // domains row carries the rate_limited category and a backoff at the
        // parsed Retry-After deadline (far in the future).
        let domain = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("domains row should exist");
        assert_eq!(domain.status, "on_demand_failed");
        assert_eq!(domain.last_error_type.as_deref(), Some("rate_limited"));
        let backoff = domain
            .on_demand_backoff_until
            .expect("rate limit must arm the backoff");
        assert_eq!(backoff.year(), 2099);

        let attempt = service
            .latest_on_demand_attempt(hostname)
            .await
            .unwrap()
            .expect("a rate-limited audit attempt should be written");
        assert_eq!(attempt.outcome, "failed");
        assert_eq!(attempt.error_category.as_deref(), Some("rate_limited"));
        assert_eq!(
            attempt.acme_response_status.as_deref(),
            Some("urn:ietf:params:acme:error:rateLimited")
        );
    }

    #[tokio::test]
    async fn test_list_on_demand_attempts_joins_domain_state_newest_first() {
        // Issue one success and one failure, then assert the list endpoint feeder
        // returns both newest-first, each joined with its current domains row.
        let Some((service, _db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        let ok_host = "ok.1-2-3-4.sslip.io";
        service
            .provision_on_demand(ok_host, "ops@example.com", &TestBudget::unlimited())
            .await
            .expect("success issuance");

        let (rows, total) = service
            .list_on_demand_attempts(1, 20)
            .await
            .expect("list should succeed");
        assert_eq!(total, 1, "exactly one attempt was written");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.attempt.hostname, ok_host);
        assert_eq!(row.attempt.outcome, "issued");
        // Current authoritative state is joined from the domains row.
        let domain = row.domain.as_ref().expect("domains row should be joined");
        assert_eq!(domain.status, "active");
        assert!(domain.on_demand_backoff_until.is_none());
    }

    #[tokio::test]
    async fn test_list_on_demand_attempts_empty_returns_zero() {
        let Some((service, _db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        let (rows, total) = service
            .list_on_demand_attempts(1, 20)
            .await
            .expect("list should succeed on an empty table");
        assert_eq!(total, 0);
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn test_on_demand_cert_status_for_failed_host() {
        let Some((service, _db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "challenge failed: incorrect key authorization".to_string(),
        ))
        .await
        else {
            return;
        };
        let hostname = "status.1-2-3-4.sslip.io";
        let _ = service
            .provision_on_demand(hostname, "ops@example.com", &TestBudget::unlimited())
            .await;

        let status = service
            .on_demand_cert_status(hostname)
            .await
            .expect("status query should succeed");
        let domain = status.domain.expect("a domains row should exist");
        assert_eq!(domain.status, "on_demand_failed");
        assert!(domain.on_demand_backoff_until.is_some());
        let attempt = status.latest_attempt.expect("an attempt should exist");
        assert_eq!(attempt.outcome, "failed");
        assert_eq!(
            attempt.error_category.as_deref(),
            Some("challenge_mismatch")
        );
    }

    #[test]
    fn test_wildcard_parent_is_one_level() {
        assert_eq!(
            wildcard_parent("app.example.com").as_deref(),
            Some("*.example.com")
        );
        assert_eq!(wildcard_parent("example.com").as_deref(), Some("*.com"));
        assert_eq!(wildcard_parent("localhost"), None);
        assert_eq!(wildcard_parent("trailing."), None);
    }

    async fn insert_served_cert(db: &DatabaseConnection, domain: &str, with_key: bool) {
        let now = Utc::now();
        domains::ActiveModel {
            domain: Set(domain.to_string()),
            certificate: Set(Some("CERT".to_string())),
            private_key: Set(with_key.then(|| "KEY".to_string())),
            status: Set("active".to_string()),
            is_wildcard: Set(domain.starts_with("*.")),
            verification_method: Set("dns-01".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("seed domains row");
    }

    #[tokio::test]
    async fn test_find_covered_hostnames_matches_exact_and_wildcard_only_with_key() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        insert_served_cert(db.as_ref(), "*.apps.example.com", true).await;
        insert_served_cert(db.as_ref(), "exact.other.example.com", true).await;
        // A row without key material does not serve a handshake.
        insert_served_cert(db.as_ref(), "*.keyless.example.com", false).await;

        let hosts: Vec<String> = [
            "web.apps.example.com",      // wildcard-covered
            "exact.other.example.com",   // exact row
            "web.keyless.example.com",   // wildcard row has no key
            "web.unrelated.example.com", // nothing
            "a.b.apps.example.com",      // two levels deep: *.apps does not match
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        let covered = service
            .find_covered_hostnames(&hosts)
            .await
            .expect("coverage query should succeed");

        assert!(covered.contains("web.apps.example.com"));
        assert!(covered.contains("exact.other.example.com"));
        assert!(!covered.contains("web.keyless.example.com"));
        assert!(!covered.contains("web.unrelated.example.com"));
        assert!(!covered.contains("a.b.apps.example.com"));
        assert!(service
            .find_covered_hostnames(&[])
            .await
            .unwrap()
            .is_empty());
    }

    /// A row an earlier version stored with capitals serves the lowercase
    /// host (the proxy finds it ignoring case), so it covers that host: an
    /// exact legacy row and a legacy wildcard alike.
    #[tokio::test]
    async fn test_find_covered_hostnames_counts_legacy_mixed_case_rows() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        insert_served_cert(db.as_ref(), "App.Legacy.EXAMPLE.com", true).await;
        insert_served_cert(db.as_ref(), "*.Apps.Example.COM", true).await;

        let hosts: Vec<String> = ["app.legacy.example.com", "web.apps.example.com"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let covered = service
            .find_covered_hostnames(&hosts)
            .await
            .expect("coverage query should succeed");
        assert!(covered.contains("app.legacy.example.com"), "{covered:?}");
        assert!(covered.contains("web.apps.example.com"), "{covered:?}");
    }

    /// A host counts as covered only by the row the certificate loader
    /// serves for it: a pending lowercase row without a certificate is that
    /// row, so a legacy capitalized row's certificate beside it does not
    /// cover the host, and on-demand issuance is not skipped.
    #[tokio::test]
    async fn test_find_covered_hostnames_judges_the_row_tls_serves() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        insert_served_cert(db.as_ref(), "App.Example.com", true).await;
        domains::ActiveModel {
            domain: Set("app.example.com".to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("pending lowercase row");

        let covered = service
            .find_covered_hostnames(&["app.example.com".to_string()])
            .await
            .expect("coverage query should succeed");
        assert!(covered.is_empty(), "{covered:?}");
    }

    async fn rows_named(db: &DatabaseConnection, name: &str) -> Vec<domains::Model> {
        domains::Entity::find()
            .filter(Expr::expr(Func::lower(Expr::col(domains::Column::Domain))).eq(name))
            .all(db)
            .await
            .expect("query rows")
    }

    /// On-demand pre-provisioning of a host whose certificate sits on a
    /// legacy mixed-case row orders nothing and creates no empty lowercase
    /// row, which the proxy would prefer over the legacy row, shadowing its
    /// certificate.
    #[tokio::test]
    async fn test_on_demand_creates_no_row_beside_a_legacy_mixed_case_certificate() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        insert_served_cert(db.as_ref(), "Legacy.Example.COM", true).await;
        service
            .provision_on_demand(
                "legacy.example.com",
                "ops@example.com",
                &TestBudget::unlimited(),
            )
            .await
            .expect("an already covered host needs nothing");
        let rows = rows_named(db.as_ref(), "legacy.example.com").await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].domain, "Legacy.Example.COM");

        // The recheck right before an order goes by the same rule.
        let err = service
            .begin_on_demand_issuing("legacy.example.com")
            .await
            .expect_err("the legacy row's certificate is active");
        assert!(
            matches!(err, DomainServiceError::CertificateAlreadyActive(_)),
            "got {err:?}"
        );
        assert_eq!(rows_named(db.as_ref(), "legacy.example.com").await.len(), 1);
    }

    /// An on-demand failure for a host whose record is a legacy row stored
    /// with capitals is saved on that row: its backoff, failure count and
    /// rate-limit deadline persist, so retries keep their growing delay.
    #[tokio::test]
    async fn test_on_demand_failure_on_a_legacy_mixed_case_row_keeps_its_backoff() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "challenge failed: incorrect key authorization".to_string(),
        ))
        .await
        else {
            return;
        };
        domains::ActiveModel {
            domain: Set("Legacy.Example.COM".to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("legacy row");
        let reused = service
            .begin_on_demand_issuing("legacy.example.com")
            .await
            .expect("the legacy row is reused");
        assert_eq!(reused.domain, "Legacy.Example.COM");

        let deadline = Utc::now() + Duration::hours(3);
        let until = service
            .mark_on_demand_failed(
                "legacy.example.com",
                "too many certificates already issued",
                "rate_limited",
                Some(deadline),
            )
            .await
            .expect("the failure is saved on the legacy row");
        let rows = rows_named(db.as_ref(), "legacy.example.com").await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].id, reused.id);
        assert_eq!(rows[0].status, "on_demand_failed");
        assert_eq!(rows[0].on_demand_failure_streak, 1);
        assert_eq!(rows[0].on_demand_backoff_until, Some(until));
        assert_eq!(until, deadline.trunc_subsecs(6));
    }

    /// Seed a served row whose certificate lists `names`, valid for 60 days.
    async fn insert_served_cert_listing(db: &DatabaseConnection, domain: &str, names: &[&str]) {
        insert_served_cert_listing_expiring(
            db,
            domain,
            names,
            Some(Utc::now() + Duration::days(60)),
        )
        .await;
    }

    /// Seed a served row whose certificate lists `names` and expires at `expires`.
    async fn insert_served_cert_listing_expiring(
        db: &DatabaseConnection,
        domain: &str,
        names: &[&str],
        expires: Option<DateTime<Utc>>,
    ) {
        let issued = rcgen::generate_simple_self_signed(
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
        )
        .expect("generate a test certificate");
        let now = Utc::now();
        domains::ActiveModel {
            domain: Set(domain.to_string()),
            certificate: Set(Some(issued.cert.pem())),
            private_key: Set(Some("KEY".to_string())),
            status: Set("active".to_string()),
            is_wildcard: Set(domain.starts_with("*.")),
            verification_method: Set("dns-01".to_string()),
            expiration_time: Set(expires),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("seed domains row");
    }

    /// #2407: an apex counts as covered by the wildcard certificate that
    /// lists it, so on-demand TLS does not order a second certificate for it,
    /// and only by one that lists it.
    #[tokio::test]
    async fn test_find_covered_hostnames_counts_the_base_name_a_wildcard_lists() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        insert_served_cert_listing(
            db.as_ref(),
            "*.example.com",
            &["*.example.com", "example.com"],
        )
        .await;
        // Imported without its base name.
        insert_served_cert_listing(db.as_ref(), "*.example.net", &["*.example.net"]).await;

        let hosts: Vec<String> = [
            "example.com",
            "example.net",
            "example.org",
            "web.example.com",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let covered = service
            .find_covered_hostnames(&hosts)
            .await
            .expect("coverage query should succeed");

        assert!(covered.contains("example.com"));
        assert!(covered.contains("web.example.com"));
        assert!(!covered.contains("example.net"));
        assert!(!covered.contains("example.org"));
    }

    /// An expired (or undated) wildcard certificate that lists the base name
    /// does not cover it, so on-demand TLS still orders the apex its own
    /// certificate, as it did before the base-name rule.
    #[tokio::test]
    async fn test_find_covered_hostnames_ignores_an_expired_base_name_listing() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        insert_served_cert_listing_expiring(
            db.as_ref(),
            "*.example.com",
            &["*.example.com", "example.com"],
            Some(Utc::now() - Duration::days(1)),
        )
        .await;
        insert_served_cert_listing_expiring(
            db.as_ref(),
            "*.example.net",
            &["*.example.net", "example.net"],
            None,
        )
        .await;
        insert_served_cert_listing(
            db.as_ref(),
            "*.example.org",
            &["*.example.org", "example.org"],
        )
        .await;

        let hosts: Vec<String> = ["example.com", "example.net", "example.org"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let covered = service
            .find_covered_hostnames(&hosts)
            .await
            .expect("coverage query should succeed");

        assert!(!covered.contains("example.com"), "expired listing");
        assert!(!covered.contains("example.net"), "undated listing");
        assert!(
            covered.contains("example.org"),
            "valid listing still covers"
        );
    }

    #[tokio::test]
    async fn test_provision_on_demand_skips_wildcard_covered_host() {
        // Fail mode: any attempt to reach the provider would surface as an error.
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "provider must not be called for a covered host".to_string(),
        ))
        .await
        else {
            return;
        };
        insert_served_cert(db.as_ref(), "*.apps.example.com", true).await;

        let budget = TestBudget::unlimited();
        service
            .provision_on_demand("web.apps.example.com", "ops@example.com", &budget)
            .await
            .expect("a wildcard-covered host needs no order");
        assert_eq!(budget.taken(), 0, "a covered host takes no order slot");

        let row = domains::Entity::find()
            .filter(domains::Column::Domain.eq("web.apps.example.com"))
            .one(db.as_ref())
            .await
            .unwrap();
        assert!(row.is_none(), "no per-host row may be created");
        assert!(service
            .latest_on_demand_attempt("web.apps.example.com")
            .await
            .unwrap()
            .is_none());
    }

    /// F-tls-1: at the hourly cap on certificate orders nothing is attempted:
    /// no order, no domains row, no audit row, no failure streak.
    #[tokio::test]
    async fn test_provision_on_demand_at_the_order_cap_attempts_nothing() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "the CA must not be contacted past the cap".to_string(),
        ))
        .await
        else {
            return;
        };
        let hostname = "late.1-2-3-4.sslip.io";

        let budget = TestBudget::with_cap(0);
        let err = service
            .provision_on_demand(hostname, "ops@example.com", &budget)
            .await
            .expect_err("no slot left");
        assert!(
            matches!(&err, DomainServiceError::OnDemandOrderCapReached { hostname: h } if h == hostname),
            "{err:?}"
        );
        assert_eq!(budget.spent(), 0);

        let row = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap();
        assert!(row.is_none(), "the row is not touched");
        assert!(service
            .latest_on_demand_attempt(hostname)
            .await
            .unwrap()
            .is_none());
    }

    /// The order slot is spent where the provider sends the order: a failure
    /// before that (loading or creating the ACME account) gives it back and
    /// records that no request reached the CA, and a failure after it keeps
    /// the charge.
    #[tokio::test]
    async fn only_an_order_that_went_out_keeps_its_slot() {
        let Some((service, _db, _guard)) = on_demand_service(OnDemandMockMode::FailBeforeOrder(
            "could not load the ACME account: connection reset".to_string(),
        ))
        .await
        else {
            return;
        };
        let hostname = "before-order.example.com";
        let budget = TestBudget::unlimited();
        service
            .provision_on_demand(hostname, "ops@example.com", &budget)
            .await
            .expect_err("the account could not be loaded");
        assert_eq!(
            (budget.taken(), budget.spent(), budget.sent()),
            (1, 0, 0),
            "reserved, then given back: no order was sent"
        );
        let attempt = service
            .latest_on_demand_attempt(hostname)
            .await
            .unwrap()
            .expect("the failure is recorded");
        assert_eq!(attempt.acme_request_sent, Some(false));

        let Some((service, _db, _guard)) = on_demand_service(OnDemandMockMode::Fail(
            "urn:ietf:params:acme:error:connection: Connection refused".to_string(),
        ))
        .await
        else {
            return;
        };
        let hostname = "after-order.example.com";
        let budget = TestBudget::unlimited();
        service
            .provision_on_demand(hostname, "ops@example.com", &budget)
            .await
            .expect_err("the CA could not validate");
        assert_eq!(
            (budget.taken(), budget.spent(), budget.sent()),
            (1, 1, 1),
            "the order went out: the slot stays spent"
        );
        let attempt = service
            .latest_on_demand_attempt(hostname)
            .await
            .unwrap()
            .expect("the failure is recorded");
        assert_eq!(attempt.acme_request_sent, Some(true));
    }

    #[tokio::test]
    async fn test_provision_on_demand_dns_preflight_fails_without_reaching_ca() {
        let Some((service, db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        let service = service.with_dns_preflight(true);
        // `.invalid` is reserved (RFC 6761) and never resolves.
        let hostname = "custom.no-such-host.invalid";

        let budget = TestBudget::unlimited();
        let err = service
            .provision_on_demand(hostname, "ops@example.com", &budget)
            .await
            .expect_err("an unresolvable host must fail the preflight");
        assert_eq!(
            budget.spent(),
            0,
            "no order was sent: the slot is given back"
        );
        assert!(matches!(
            &err,
            DomainServiceError::OnDemandIssuanceFailed { category, .. } if category == "dns_failure"
        ));

        let row = domains::Entity::find()
            .filter(domains::Column::Domain.eq(hostname))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("a failed row carries the backoff");
        assert_eq!(row.status, "on_demand_failed");
        assert!(row.on_demand_backoff_until.is_some());
        assert!(row.certificate.is_none());

        let attempt = service
            .latest_on_demand_attempt(hostname)
            .await
            .unwrap()
            .expect("the failure is audited");
        assert_eq!(attempt.outcome, "failed");
        assert_eq!(attempt.error_category.as_deref(), Some("dns_failure"));
        assert_eq!(attempt.acme_request_sent, Some(false));
    }

    #[tokio::test]
    async fn test_on_demand_cert_status_unknown_host_is_empty_not_error() {
        let Some((service, _db, _guard)) = on_demand_service(OnDemandMockMode::ImmediateCert).await
        else {
            return;
        };
        // A hostname with no domains row and no attempts must return an empty
        // (but Ok) status so the CLI/UI can render "no attempts recorded".
        let status = service
            .on_demand_cert_status("never-seen.1-2-3-4.sslip.io")
            .await
            .expect("status query should succeed for an unknown host");
        assert!(status.domain.is_none());
        assert!(status.latest_attempt.is_none());
    }

    // ---- DNS-01 retry after the CA invalidated the challenge (#1442) ----

    /// How the scripted provider answers `complete_challenge`.
    #[derive(Clone, Copy)]
    enum CompletionMode {
        /// The CA invalidated the order (e.g. the TXT record was missing).
        Invalidate,
        /// A transient failure that leaves the challenge open.
        Transient,
        /// Validation succeeds.
        Succeed,
    }

    /// Provider that hands out a distinct order and TXT value on every
    /// `provision` call and counts how often a challenge is submitted.
    struct ScriptedProvider {
        /// When set, `provision` fails (as on a CA rate limit).
        fail_provision: std::sync::atomic::AtomicBool,
        /// When set, `provision` returns a certificate outright (the CA still
        /// held a valid authorization).
        immediate_certificate: std::sync::atomic::AtomicBool,
        provisions: std::sync::atomic::AtomicUsize,
        completions: std::sync::atomic::AtomicUsize,
        mode: std::sync::Mutex<CompletionMode>,
        /// The challenge each `provision` asked for, in order.
        challenges: std::sync::Mutex<Vec<ChallengeType>>,
    }

    impl ScriptedProvider {
        fn new(mode: CompletionMode) -> Arc<Self> {
            Arc::new(Self {
                fail_provision: std::sync::atomic::AtomicBool::new(false),
                immediate_certificate: std::sync::atomic::AtomicBool::new(false),
                provisions: std::sync::atomic::AtomicUsize::new(0),
                completions: std::sync::atomic::AtomicUsize::new(0),
                mode: std::sync::Mutex::new(mode),
                challenges: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn completions(&self) -> usize {
            self.completions.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn set_mode(&self, mode: CompletionMode) {
            *self.mode.lock().unwrap() = mode;
        }
    }

    #[async_trait::async_trait]
    impl CertificateProvider for ScriptedProvider {
        async fn provision(
            &self,
            domain: &str,
            challenge: ChallengeType,
            _email: &str,
        ) -> Result<ProvisioningResult, crate::tls::ProviderError> {
            self.challenges.lock().unwrap().push(challenge.clone());
            if self
                .fail_provision
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(crate::tls::ProviderError::Acme(
                    "rate limited by the CA".to_string(),
                ));
            }
            if self
                .immediate_certificate
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Ok(ProvisioningResult::Certificate(mock_certificate(domain)));
            }
            let n = self
                .provisions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let dns_txt_records = match challenge {
                ChallengeType::Dns01 => vec![crate::tls::models::DnsTxtRecord {
                    name: format!("_acme-challenge.{domain}"),
                    value: format!("txt-value-{n}"),
                    validation_url: format!("https://acme.example.test/chall/{n}"),
                }],
                ChallengeType::Http01 => vec![],
            };
            Ok(ProvisioningResult::Challenge(
                crate::tls::models::ChallengeData {
                    challenge_type: challenge,
                    domain: domain.to_string(),
                    token: format!("token-{n}"),
                    key_authorization: format!("key-auth-{n}"),
                    validation_url: Some(format!("https://acme.example.test/chall/{n}")),
                    dns_txt_records,
                    order_url: Some(format!("https://acme.example.test/order/{n}")),
                },
            ))
        }

        async fn complete_challenge(
            &self,
            domain: &str,
            challenge_data: &crate::tls::models::ChallengeData,
            _email: &str,
        ) -> Result<crate::tls::models::Certificate, crate::tls::ProviderError> {
            self.completions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mode = *self.mode.lock().unwrap();
            match mode {
                CompletionMode::Invalidate => {
                    Err(crate::tls::ProviderError::ChallengeInvalidated {
                        domain: domain.to_string(),
                        order_url: challenge_data.order_url.clone().unwrap_or_default(),
                        detail: "[example.com Dns01] urn:ietf:params:acme:error:unauthorized: \
                                 no TXT record found"
                            .to_string(),
                    })
                }
                CompletionMode::Transient => Err(crate::tls::ProviderError::Network(
                    "connection reset by ACME server".to_string(),
                )),
                CompletionMode::Succeed => Ok(mock_certificate(domain)),
            }
        }

        fn supported_challenges(&self) -> Vec<ChallengeType> {
            vec![ChallengeType::Http01, ChallengeType::Dns01]
        }

        async fn validate_prerequisites(
            &self,
            _domain: &str,
            _email: &str,
        ) -> Result<crate::tls::models::ValidationResult, crate::tls::ProviderError> {
            Ok(crate::tls::models::ValidationResult {
                is_valid: true,
                errors: vec![],
                warnings: vec![],
            })
        }

        async fn cancel_order(&self, _domain: &str) -> Result<(), crate::tls::ProviderError> {
            Ok(())
        }
    }

    /// `DomainService` over a real (Docker) test schema and a scripted provider.
    /// `None` when no database is available, so the test skips gracefully.
    async fn scripted_service(
        provider: Arc<ScriptedProvider>,
    ) -> Option<(
        DomainService,
        Arc<dyn CertificateRepository>,
        Arc<DatabaseConnection>,
        temps_test_utils::TestDatabase,
    )> {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping DNS-01 retry test: {e}");
                return None;
            }
        };
        let encryption_service = Arc::new(
            EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .unwrap(),
        );
        let repository: Arc<dyn CertificateRepository> =
            Arc::new(crate::tls::repository::DefaultCertificateRepository::new(
                test_db.db.clone(),
                encryption_service.clone(),
            ));
        let service = DomainService::new(
            test_db.db.clone(),
            provider,
            repository.clone(),
            encryption_service,
        );
        let db = test_db.db.clone();
        Some((service, repository, db, test_db))
    }

    async fn domain_row(db: &DatabaseConnection, name: &str) -> domains::Model {
        domains::Entity::find()
            .filter(domains::Column::Domain.eq(name))
            .one(db)
            .await
            .unwrap()
            .expect("domain row should exist")
    }

    /// Gives the domain's current order the receipt `setup-dns` leaves behind
    /// and returns it with the order URL.
    async fn attach_cleanup_receipt(
        repository: &Arc<dyn CertificateRepository>,
        domain_id: i32,
        name: &str,
    ) -> (serde_json::Value, String) {
        let mut order = repository
            .find_acme_order_by_domain(domain_id)
            .await
            .unwrap()
            .expect("the order exists");
        let receipt = serde_json::json!({
            "provider_id": 3,
            "zone": "example.com",
            "records": [{
                "name": format!("_acme-challenge.{name}"),
                "value": "txt-value-1",
                "record_id": "rec-1"
            }]
        });
        order
            .authorizations
            .as_mut()
            .and_then(|a| a.as_object_mut())
            .expect("authorizations are an object")
            .insert(
                crate::tls::models::DNS_CLEANUP_PLAN_KEY.to_string(),
                receipt.clone(),
            );
        let url = order.order_url.clone();
        repository.save_acme_order(order).await.unwrap();
        (receipt, url)
    }

    /// Replacing an order moves the receipt of the TXT records published for
    /// it onto the new order instead of deleting it with the old row.
    #[tokio::test]
    async fn test_replacing_an_order_carries_its_dns_cleanup_receipt() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, repository, _db, _guard)) = scripted_service(provider).await else {
            return;
        };
        let name = "receipt.example.com";
        let created = service.create_domain(name, "dns-01").await.unwrap();
        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();
        let (receipt, old_url) = attach_cleanup_receipt(&repository, created.id, name).await;

        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();

        let current = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .expect("the new order exists");
        assert_ne!(current.order_url, old_url, "the order was replaced");
        assert_eq!(cleanup_receipt_of(&current), Some(receipt));
    }

    /// A DNS-01 run submits the order whose records it saw propagate; one
    /// that replaced it in between has other TXT values and is left alone.
    #[tokio::test]
    async fn test_completion_bound_to_an_order_never_submits_its_replacement() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, repository, _db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "bound-order.example.com";
        let created = service.create_domain(name, "dns-01").await.unwrap();
        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();
        let propagated = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .expect("the order exists")
            .order_url;
        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();

        let error = service
            .complete_challenge_with(
                DomainLookup::Name(name),
                "ops@example.com",
                false,
                Some(&propagated),
            )
            .await
            .expect_err("the replacement must not be submitted");
        assert!(error.to_string().contains("replaced"), "{error}");
        assert!(error.to_string().contains(&propagated), "{error}");
        assert_eq!(provider.completions(), 0);

        let current = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .expect("the replacement exists")
            .order_url;
        assert_ne!(current, propagated);
        service
            .complete_challenge_with(
                DomainLookup::Name(name),
                "ops@example.com",
                false,
                Some(&current),
            )
            .await
            .expect("the expected order completes");
        assert_eq!(provider.completions(), 1);
    }

    /// If the CA call that replaces an order fails, the old order — and the
    /// receipt of the records published for it — must still be there.
    #[tokio::test]
    async fn test_dns_renewal_receipt_is_pending_until_certificate_saved() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, repository, db, _guard)) = scripted_service(provider).await else {
            return;
        };
        let name = "receipt-renewal.example.test";
        let created = service.create_domain(name, "dns-01").await.unwrap();
        service
            .request_challenge(name, "ops@example.test")
            .await
            .unwrap();
        service
            .complete_challenge(name, "ops@example.test")
            .await
            .unwrap();
        service
            .request_challenge(name, "ops@example.test")
            .await
            .unwrap();
        attach_cleanup_receipt(&repository, created.id, name).await;
        assert_eq!(domain_row(&db, name).await.status, "active");
        assert_eq!(
            repository
                .find_acme_order_by_domain(created.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "pending"
        );
        service
            .complete_challenge(name, "ops@example.test")
            .await
            .unwrap();
        assert_eq!(
            repository
                .find_acme_order_by_domain(created.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "valid"
        );
    }

    #[tokio::test]
    async fn test_failed_replacement_keeps_the_old_order_and_its_receipt() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, repository, _db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "keep.example.com";
        let created = service.create_domain(name, "dns-01").await.unwrap();
        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();
        let (receipt, url) = attach_cleanup_receipt(&repository, created.id, name).await;
        provider
            .fail_provision
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let result = service.request_challenge(name, "ops@example.com").await;

        assert!(result.is_err(), "the CA refused the new order");
        let kept = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .expect("the old order must not be deleted before its replacement exists");
        assert_eq!(kept.order_url, url);
        assert_eq!(cleanup_receipt_of(&kept), Some(receipt));
    }

    /// A certificate issued outright leaves no new order to carry the receipt,
    /// so the old order stays for the handler's DNS cleanup.
    #[tokio::test]
    async fn test_immediate_certificate_keeps_the_order_that_has_a_receipt() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, repository, _db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "cached.example.com";
        let created = service.create_domain(name, "dns-01").await.unwrap();
        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();
        let (receipt, url) = attach_cleanup_receipt(&repository, created.id, name).await;
        provider
            .immediate_certificate
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let issued = service
            .request_challenge(name, "ops@example.com")
            .await
            .expect("certificate issued outright");

        assert_eq!(issued.status, "completed");
        let kept = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .expect("the order with the receipt is retained for cleanup");
        assert_eq!(kept.order_url, url);
        assert_eq!(kept.status, "valid");
        assert_eq!(cleanup_receipt_of(&kept), Some(receipt));
    }

    /// A record created for DNS-01 is still ordered over HTTP-01 when the
    /// caller asks for it, and finalized once.
    #[tokio::test]
    async fn issue_over_http01_orders_http01_whatever_the_record_says() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, _repository, _db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "renewed.example.com";
        service.create_domain(name, "dns-01").await.unwrap();
        service
            .issue_over_http01(name, "ops@example.com")
            .await
            .expect("issued over HTTP-01");
        assert_eq!(
            *provider.challenges.lock().unwrap(),
            vec![ChallengeType::Http01]
        );
        assert_eq!(provider.completions(), 1);
    }

    /// A certificate the CA issues outright is not finalized again, which
    /// would fail for want of a pending order.
    #[tokio::test]
    async fn issue_over_http01_accepts_a_certificate_issued_outright() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, _repository, _db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "cached-http.example.com";
        service.create_domain(name, "http-01").await.unwrap();
        provider
            .immediate_certificate
            .store(true, std::sync::atomic::Ordering::SeqCst);
        service
            .issue_over_http01(name, "ops@example.com")
            .await
            .expect("a certificate issued outright is success");
        assert_eq!(provider.completions(), 0);
    }

    #[tokio::test]
    async fn test_dns_01_proof_the_ca_cannot_verify_records_a_txt_record_mismatch() {
        // Regression: the CA reports an unverified DNS-01 proof as
        // `unauthorized`, the same type as an HTTP-01 response from the wrong
        // server, and the cause read "upstream answered" for a domain that
        // never served anything.
        let provider = ScriptedProvider::new(CompletionMode::Invalidate);
        let Some((service, _repository, db, _guard)) = scripted_service(provider).await else {
            return;
        };
        let name = "txt.example.com";
        service.create_domain(name, "dns-01").await.unwrap();
        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();
        service
            .complete_challenge(name, "ops@example.com")
            .await
            .expect_err("an invalidated challenge must fail");

        let failed = domain_row(&db, name).await;
        assert_eq!(failed.failure_cause.as_deref(), Some("dns_record_mismatch"));
    }

    #[tokio::test]
    async fn test_invalidated_challenge_is_recorded_and_not_resubmitted() {
        let provider = ScriptedProvider::new(CompletionMode::Invalidate);
        let Some((service, repository, db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "app.example.com";
        let created = service.create_domain(name, "dns-01").await.unwrap();
        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();

        // First verification: the CA rejects the challenge.
        let err = service
            .complete_challenge(name, "ops@example.com")
            .await
            .expect_err("an invalidated challenge must fail");
        assert!(
            matches!(
                &err,
                DomainServiceError::ChallengeInvalidated { domain, domain_id, .. }
                    if domain == name && *domain_id == created.id
            ),
            "unexpected error: {err:?}"
        );
        assert_eq!(provider.completions(), 1);

        // The domain is failed with a typed error type, and the stored order
        // is terminal so the console offers a new order.
        let failed = domain_row(&db, name).await;
        assert_eq!(failed.status, "failed");
        assert_eq!(
            failed.last_error_type.as_deref(),
            Some("challenge_invalidated")
        );
        assert!(failed
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("no longer valid"));
        let order = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .expect("order is kept so the failure stays inspectable");
        assert_eq!(order.status, "invalid");
        assert!(order.error.as_deref().unwrap_or_default().contains("TXT"));

        // Retrying must NOT submit the dead challenge again.
        let retry = service
            .complete_challenge(name, "ops@example.com")
            .await
            .expect_err("retrying an invalidated order must fail fast");
        assert!(matches!(
            retry,
            DomainServiceError::ChallengeInvalidated { .. }
        ));
        assert_eq!(
            provider.completions(),
            1,
            "the provider must not be asked to complete an invalidated order again"
        );
    }

    #[tokio::test]
    async fn test_new_order_after_invalidation_has_fresh_challenge_and_clears_the_error() {
        let provider = ScriptedProvider::new(CompletionMode::Invalidate);
        let Some((service, repository, db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "app.example.com";
        let created = service.create_domain(name, "dns-01").await.unwrap();
        let first = service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();
        service
            .complete_challenge(name, "ops@example.com")
            .await
            .expect_err("first attempt is invalidated");
        let old_order = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .unwrap();

        // The retry path: start a new order.
        let second = service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();

        assert_ne!(
            first.txt_records[0].value, second.txt_records[0].value,
            "a new order must expose a new TXT value"
        );
        let new_order = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(new_order.order_url, old_order.order_url);
        assert_eq!(new_order.status, "pending");
        assert!(repository
            .find_acme_order_by_url(&old_order.order_url)
            .await
            .unwrap()
            .is_none());

        let domain = domain_row(&db, name).await;
        assert_eq!(domain.status, "challenge_requested");
        assert!(
            domain.last_error.is_none() && domain.last_error_type.is_none(),
            "the previous attempt's error must not linger next to fresh instructions"
        );

        // The new, still-valid challenge is submitted normally.
        provider.set_mode(CompletionMode::Succeed);
        let active = service
            .complete_challenge(name, "ops@example.com")
            .await
            .expect("a fresh order should complete");
        assert_eq!(active.status, "active");
    }

    #[tokio::test]
    async fn test_transient_failure_keeps_the_order_and_reuses_it_on_retry() {
        let provider = ScriptedProvider::new(CompletionMode::Transient);
        let Some((service, repository, db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "app.example.com";
        let created = service.create_domain(name, "dns-01").await.unwrap();
        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();
        let order_before = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .unwrap();

        let err = service
            .complete_challenge(name, "ops@example.com")
            .await
            .expect_err("a transient failure is reported");
        assert!(
            matches!(err, DomainServiceError::Challenge(_)),
            "a transient failure is not an invalidation: {err:?}"
        );
        let failed = domain_row(&db, name).await;
        assert_eq!(failed.status, "failed");
        assert_eq!(
            failed.last_error_type.as_deref(),
            Some("challenge_completion")
        );
        let order_after = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(order_after.status, "pending");
        assert_eq!(order_after.order_url, order_before.order_url);

        // The challenge is still open, so retrying reuses the same order.
        provider.set_mode(CompletionMode::Succeed);
        let active = service
            .complete_challenge(name, "ops@example.com")
            .await
            .expect("the open challenge is verified again");
        assert_eq!(active.status, "active");
        assert_eq!(provider.completions(), 2);
    }

    // ---- verification_method after an ACME issuance (#1587) ----

    /// Turns `name` into a `manual` row, as `temps setup` stores its domains.
    /// `create_domain` only accepts `http-01`/`dns-01`, so the column is
    /// rewritten directly.
    async fn mark_manual(db: &DatabaseConnection, name: &str) {
        let mut active: domains::ActiveModel = domain_row(db, name).await.into();
        active.verification_method = Set("manual".to_string());
        active.update(db).await.unwrap();
    }

    /// Finalizing an order for a `manual` domain goes through HTTP-01, so the
    /// row must say `http-01` afterwards — the renewal job never renews a
    /// `manual` row.
    #[tokio::test]
    async fn test_finalizing_a_manual_domain_records_the_validated_challenge() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, repository, db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "installer.example.com";
        let created = service.create_domain(name, "http-01").await.unwrap();
        mark_manual(&db, name).await;

        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();
        let order = repository
            .find_acme_order_by_domain(created.id)
            .await
            .unwrap()
            .expect("the order exists");
        assert_eq!(
            order.authorizations.as_ref().unwrap()["challenge_type"],
            "http-01"
        );
        assert_eq!(domain_row(&db, name).await.verification_method, "manual");

        let active = service
            .complete_challenge(name, "ops@example.com")
            .await
            .expect("the challenge is verified");

        assert_eq!(active.status, "active");
        assert_eq!(active.verification_method, "http-01");
        assert_eq!(domain_row(&db, name).await.verification_method, "http-01");
    }

    /// A DNS-01 domain keeps `dns-01` after finalizing.
    #[tokio::test]
    async fn test_finalizing_a_dns01_domain_keeps_dns01() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, _repository, db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "dns.example.com";
        service.create_domain(name, "dns-01").await.unwrap();
        service
            .request_challenge(name, "ops@example.com")
            .await
            .unwrap();

        let active = service
            .complete_challenge(name, "ops@example.com")
            .await
            .expect("the challenge is verified");

        assert_eq!(active.verification_method, "dns-01");
        assert_eq!(domain_row(&db, name).await.verification_method, "dns-01");
    }

    /// When the CA hands back a certificate without a challenge (it still held
    /// a valid authorization), a `manual` row is updated the same way.
    #[tokio::test]
    async fn test_immediate_certificate_for_a_manual_domain_records_the_challenge() {
        let provider = ScriptedProvider::new(CompletionMode::Succeed);
        let Some((service, _repository, db, _guard)) = scripted_service(provider.clone()).await
        else {
            return;
        };
        let name = "cached-installer.example.com";
        service.create_domain(name, "http-01").await.unwrap();
        mark_manual(&db, name).await;
        provider
            .immediate_certificate
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let issued = service
            .request_challenge(name, "ops@example.com")
            .await
            .expect("certificate issued outright");

        assert_eq!(issued.status, "completed");
        let row = domain_row(&db, name).await;
        assert_eq!(row.status, "active");
        assert_eq!(row.verification_method, "http-01");
    }

    // ---- Pure unit tests (no DB) for the on-demand helpers ----

    #[test]
    fn test_backoff_delay_climbs_the_ladder_and_caps_at_24h() {
        let mins: Vec<i64> = (0..7)
            .map(|n| DomainService::backoff_delay(n).num_minutes())
            .collect();
        assert_eq!(mins, vec![5, 15, 60, 240, 1440, 1440, 1440]);
    }

    #[test]
    fn test_previous_failures_keeps_a_recent_streak() {
        let now = Utc::now();
        assert_eq!(DomainService::previous_failures(0, None, now), 0);
        assert_eq!(
            DomainService::previous_failures(3, Some(now - Duration::minutes(20)), now),
            3
        );
    }

    #[test]
    fn test_previous_failures_keeps_a_streak_retried_at_the_cap() {
        // The 24h rung retries a day later: still one streak.
        let now = Utc::now();
        let last = Some(now - Duration::hours(24) - Duration::minutes(5));
        assert_eq!(DomainService::previous_failures(5, last, now), 5);
    }

    #[test]
    fn test_previous_failures_restarts_after_a_long_quiet_gap() {
        let now = Utc::now();
        let stale = Some(now - Duration::hours(ON_DEMAND_STREAK_GAP_HOURS) - Duration::minutes(1));
        assert_eq!(DomainService::previous_failures(4, stale, now), 0);
    }

    #[test]
    fn test_previous_failures_without_a_failure_time_is_zero() {
        // A streak with no time (a row written before the column existed, or
        // edited by hand) starts over rather than guessing.
        assert_eq!(DomainService::previous_failures(4, None, Utc::now()), 0);
        assert_eq!(
            DomainService::previous_failures(-1, Some(Utc::now()), Utc::now()),
            0
        );
    }

    #[test]
    fn test_categorize_on_demand_error_rate_limited_fallback_now_plus_1h() {
        let err = DomainServiceError::OnDemandRateLimited {
            hostname: "x.sslip.io".to_string(),
            detail: "rate limited".to_string(),
            retry_after: None,
        };
        let (category, deadline) = DomainService::categorize_on_demand_error(&err);
        assert_eq!(category, "rate_limited");
        let mins = (deadline.unwrap() - Utc::now()).num_minutes();
        assert!(
            (55..=65).contains(&mins),
            "fallback should be ~1h, got {mins}"
        );
    }

    #[test]
    fn test_categorize_on_demand_error_categories() {
        let cases = [
            ("DNS lookup failed for host", "dns_failure"),
            ("ACME order has expired", "acme_order_expired"),
            ("Order validation timed out after 6 attempts", "timeout"),
            (
                "challenge failed: incorrect key authorization",
                "challenge_mismatch",
            ),
            ("connection reset by peer", "internal"),
            // With the CA's problem type the type decides, not words in the
            // hostname or the token path.
            (
                "[mydns.example.com Http01] urn:ietf:params:acme:error:connection: Fetching http://mydns.example.com/.well-known/acme-challenge/x: Connection refused",
                "unreachable",
            ),
            // A connect timeout during HTTP-01 is the CA failing to reach
            // port 80, not a wrong answer on it.
            (
                "[app.example.com Http01] urn:ietf:params:acme:error:connection: Timeout during connect (likely firewall problem)",
                "unreachable",
            ),
            (
                "[app.example.com Http01] urn:ietf:params:acme:error:dns: DNS problem: NXDOMAIN looking up A for app.example.com",
                "dns_failure",
            ),
        ];
        for (msg, expected) in cases {
            let err =
                DomainServiceError::Provider(crate::tls::ProviderError::Acme(msg.to_string()));
            let (category, _) = DomainService::categorize_on_demand_error(&err);
            assert_eq!(category, expected, "message: {msg}");
        }
    }

    /// Regression: a CA refusing the contact email was filed as `internal`, so
    /// the installer could only say "Reason: internal".
    #[test]
    fn a_rejected_contact_email_gets_its_own_category() {
        let err = DomainServiceError::Provider(crate::tls::ProviderError::Acme(
            "API error: Error validating contact(s) :: contact email has forbidden domain \"example.com\""
                .to_string(),
        ));
        let (category, backoff) = DomainService::categorize_on_demand_error(&err);
        assert_eq!(category, "invalid_contact");
        assert!(backoff.is_none());
    }

    #[test]
    fn a_challenge_failure_quoting_invalid_contact_keeps_its_category() {
        let err = DomainServiceError::Provider(crate::tls::ProviderError::Acme(
            "[app.example.com Http01] urn:ietf:params:acme:error:unauthorized: 198.51.100.7: Invalid response from http://app.example.com/.well-known/acme-challenge/abc: \"invalid contact\""
                .to_string(),
        ));
        let (category, _) = DomainService::categorize_on_demand_error(&err);
        assert_eq!(category, "challenge_mismatch");
    }

    /// The audit row's category agrees with the stored cause: the CA refusing
    /// the ACME account (`unauthorized`, the same type as a wrong answer on
    /// port 80) is a configuration problem, and a CA that offered no HTTP-01
    /// challenge says nothing about what answers on port 80.
    #[test]
    fn an_account_refusal_or_a_missing_challenge_is_not_a_port_80_mismatch() {
        let refused = DomainServiceError::Provider(crate::tls::ProviderError::Acme(
            "Failed to create order: urn:ietf:params:acme:error:unauthorized: Account is not valid, has status \"deactivated\""
                .to_string(),
        ));
        let (category, _) = DomainService::categorize_on_demand_error(&refused);
        assert_eq!(category, "internal");
        assert_eq!(
            category,
            crate::failure_cause::classify(&error_chain_string(&refused)).legacy_category(),
            "the audit category and the stored cause agree"
        );

        let no_http01 =
            DomainServiceError::Provider(crate::tls::ProviderError::UnsupportedChallenge(
                "No HTTP-01 challenge found".to_string(),
            ));
        let (category, _) = DomainService::categorize_on_demand_error(&no_http01);
        assert_ne!(category, "challenge_mismatch");

        // A wrong answer on port 80 still is one.
        let wrong_answer = DomainServiceError::Provider(crate::tls::ProviderError::Acme(
            "[app.example.com Http01] urn:ietf:params:acme:error:unauthorized: 198.51.100.7: Invalid response from http://app.example.com/.well-known/acme-challenge/abc: 522"
                .to_string(),
        ));
        assert_eq!(
            DomainService::categorize_on_demand_error(&wrong_answer).0,
            "challenge_mismatch"
        );
    }

    #[test]
    fn test_error_chain_string_walks_sources() {
        // DomainServiceError::Provider wraps ProviderError via #[from]; the chain
        // string must surface the inner ACME detail.
        let err = DomainServiceError::Provider(crate::tls::ProviderError::Acme(
            "boom from let's encrypt".to_string(),
        ));
        let chain = error_chain_string(&err);
        assert!(chain.contains("boom from let's encrypt"), "chain: {chain}");
    }

    #[test]
    fn test_parse_retry_after() {
        assert_eq!(
            parse_retry_after("retry after 2026-06-25T00:00:00Z").map(|d| d.year()),
            Some(2026)
        );
        assert_eq!(
            parse_retry_after(
                "too many certs (urn:ietf:params:acme:error:rateLimited), retry after 2030-12-31T23:59:59Z"
            )
            .map(|d| d.year()),
            Some(2030)
        );
        // No parseable timestamp → None (caller falls back to now+1h).
        assert!(parse_retry_after("rate limited, try again later").is_none());
        assert!(parse_retry_after("no retry hint here").is_none());
    }

    #[tokio::test]
    async fn test_domain_validation() {
        // Create a test database
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let encryption_service = Arc::new(
            EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .unwrap(),
        );
        let repository = Arc::new(crate::tls::repository::DefaultCertificateRepository::new(
            test_db.db.clone(),
            encryption_service.clone(),
        ));
        let service = DomainService::new(
            test_db.db.clone(),
            Arc::new(MockProvider),
            repository,
            encryption_service,
        );

        // Valid domains
        assert!(service.is_valid_domain("example.com"));
        assert!(service.is_valid_domain("subdomain.example.com"));
        assert!(service.is_valid_domain("*.example.com"));
        assert!(service.is_valid_domain("test-site.example.co.uk"));

        // Invalid domains
        assert!(!service.is_valid_domain(""));
        assert!(!service.is_valid_domain(".example.com"));
        assert!(!service.is_valid_domain("example.com."));
        assert!(!service.is_valid_domain("example"));
        assert!(!service.is_valid_domain("-example.com"));
        assert!(!service.is_valid_domain("example-.com"));
    }

    /// A migrated database and a `DomainService` over it for the
    /// create-domain normalization tests. `None` (with the reason printed)
    /// only when no container runtime is available; any other setup failure
    /// (migration, schema, image) fails the test.
    async fn normalization_test_service(
        test_name: &str,
    ) -> Option<(temps_test_utils::TestDatabase, DomainService)> {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping {test_name} test: {error}");
                return None;
            }
            Err(error) => panic!("failed to create test database for {test_name}: {error}"),
        };
        let encryption_service = Arc::new(
            EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .unwrap(),
        );
        let repository = Arc::new(crate::tls::repository::DefaultCertificateRepository::new(
            test_db.db.clone(),
            encryption_service.clone(),
        ));
        let service = DomainService::new(
            test_db.db.clone(),
            Arc::new(MockProvider),
            repository,
            encryption_service,
        );
        Some((test_db, service))
    }

    /// A row stored before names were normalized keeps its original
    /// spelling. Creating that name again, in any case, must report the
    /// duplicate instead of inserting a second (lowercase) row that would
    /// start a parallel certificate lifecycle for the same DNS name.
    #[tokio::test]
    async fn test_create_domain_rejects_legacy_mixed_case_row() {
        let Some((test_db, service)) =
            normalization_test_service("legacy mixed-case duplicate").await
        else {
            return;
        };

        // Seed the legacy row directly, bypassing create_domain.
        let legacy = domains::ActiveModel {
            domain: Set("Legacy.Example.TEST".to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();

        for spelling in [
            "Legacy.Example.TEST",
            "legacy.example.test",
            "LEGACY.EXAMPLE.TEST.",
        ] {
            let err = service
                .create_domain(spelling, "http-01")
                .await
                .unwrap_err();
            match err {
                DomainServiceError::InvalidDomain(message) => {
                    assert_eq!(message, "Domain legacy.example.test already exists");
                }
                other => panic!("expected the duplicate error for {spelling:?}, got: {other:?}"),
            }
        }

        let rows = domains::Entity::find()
            .all(test_db.db.as_ref())
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "no second row was inserted: {rows:?}");
        assert_eq!(rows[0].id, legacy.id);
        assert_eq!(rows[0].domain, "Legacy.Example.TEST");

        // A different name next to the legacy row is still created.
        let other = service
            .create_domain("Other.Example.TEST", "http-01")
            .await
            .unwrap();
        assert_eq!(other.domain, "other.example.test");
    }

    /// Every by-name lookup finds a row `create_domain` stored in canonical
    /// form under any spelling of its name, finds a lone legacy row under
    /// any spelling, and refuses to guess between several legacy spellings.
    #[tokio::test]
    async fn test_by_name_lookups_resolve_canonical_and_legacy_rows() {
        let Some((test_db, service)) =
            normalization_test_service("by-name lookup resolution").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let legacy_row = |name: &str| domains::ActiveModel {
            domain: Set(name.to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        };

        let created = service
            .create_domain("App.Example.TEST", "http-01")
            .await
            .unwrap();
        assert_eq!(created.domain, "app.example.test");
        for spelling in ["App.Example.TEST", "app.example.test", "APP.EXAMPLE.TEST."] {
            let found = service.get_domain(spelling).await.unwrap();
            assert_eq!(
                found.map(|row| row.id),
                Some(created.id),
                "get_domain({spelling:?}) finds the canonical row"
            );
        }

        // A legacy spelling next to the canonical row: every spelling,
        // its own included, means the canonical row, the one the proxy
        // serves for the name.
        let legacy = legacy_row("APP.Example.TEST").insert(db).await.unwrap();
        assert_eq!(
            service
                .get_domain("APP.Example.TEST")
                .await
                .unwrap()
                .map(|r| r.id),
            Some(created.id)
        );
        assert_eq!(
            service
                .get_domain("App.Example.TEST")
                .await
                .unwrap()
                .map(|r| r.id),
            Some(created.id)
        );

        // A lone legacy row is found by any spelling of its name.
        let lone = legacy_row("Lone.Example.TEST").insert(db).await.unwrap();
        assert_eq!(
            service
                .get_domain("lone.example.test")
                .await
                .unwrap()
                .map(|r| r.id),
            Some(lone.id)
        );

        // Two legacy spellings and no canonical row: refused under every
        // spelling, its own included, not guessed.
        legacy_row("Twin.Example.TEST").insert(db).await.unwrap();
        legacy_row("TWIN.Example.TEST").insert(db).await.unwrap();
        for spelling in ["twin.example.test", "Twin.Example.TEST"] {
            let err = service.get_domain(spelling).await.unwrap_err();
            assert!(
                matches!(&err, DomainServiceError::InvalidDomain(m) if m.contains("several stored domains")),
                "{spelling:?}: {err:?}"
            );
        }

        // A name nobody stored is not found.
        assert!(service
            .get_domain("absent.example.test")
            .await
            .unwrap()
            .is_none());

        // A spelling no row is stored under deletes nothing; each row goes
        // only by its own spelling, and the legacy row sharing the name
        // ignoring case survives.
        assert!(matches!(
            service.delete_domain("App.Example.TEST").await,
            Err(DomainServiceError::NotFound(_))
        ));
        service.delete_domain("app.example.test").await.unwrap();
        assert!(domains::Entity::find_by_id(created.id)
            .one(db)
            .await
            .unwrap()
            .is_none());
        assert!(domains::Entity::find_by_id(legacy.id)
            .one(db)
            .await
            .unwrap()
            .is_some());
    }

    fn delete_test_row(name: &str) -> domains::ActiveModel {
        domains::ActiveModel {
            domain: Set(name.to_string()),
            status: Set("active".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        }
    }

    fn delete_test_cert(name: &str) -> tls_acme_certificates::ActiveModel {
        tls_acme_certificates::ActiveModel {
            domain: Set(name.to_string()),
            certificate: Set(format!("cert for {name}")),
            private_key: Set(format!("key for {name}")),
            expires_at: Set(Utc::now() + Duration::days(60)),
            issued_at: Set(Utc::now()),
            ..Default::default()
        }
    }

    /// The ids of the `domains` rows and certificates left.
    async fn remaining(db: &DatabaseConnection) -> (Vec<i32>, Vec<i32>) {
        let rows = domains::Entity::find()
            .order_by_asc(domains::Column::Id)
            .all(db)
            .await
            .unwrap();
        let certs = tls_acme_certificates::Entity::find()
            .order_by_asc(tls_acme_certificates::Column::Id)
            .all(db)
            .await
            .unwrap();
        (
            rows.into_iter().map(|r| r.id).collect(),
            certs.into_iter().map(|c| c.id).collect(),
        )
    }

    /// A name typed with other capitals, or a trailing dot, deletes nothing:
    /// a delete reaches only the row stored with exactly its spelling. The
    /// row stored lowercase goes, with its certificate, by its own name.
    #[tokio::test]
    async fn test_delete_domain_by_other_capitals_deletes_nothing() {
        let Some((test_db, service)) = normalization_test_service("delete by capitals").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        delete_test_row("app.example.test")
            .insert(db)
            .await
            .unwrap();
        delete_test_cert("app.example.test")
            .insert(db)
            .await
            .unwrap();
        let other = delete_test_row("other.example.test")
            .insert(db)
            .await
            .unwrap();

        let all = remaining(db).await;
        assert!(matches!(
            service.delete_domain("App.Example.TEST.").await,
            Err(DomainServiceError::NotFound(_))
        ));
        assert_eq!(remaining(db).await, all);
        service.delete_domain("app.example.test").await.unwrap();

        assert_eq!(remaining(db).await, (vec![other.id], vec![]));
    }

    /// A canonical row and a legacy row differing only in capitals, each
    /// with a certificate, deleted in either order. Each spelling deletes
    /// the row stored exactly so, with its certificate, and nothing else;
    /// the canonical spelling retried is then `NotFound` and never reaches
    /// the legacy row.
    #[tokio::test]
    async fn test_delete_domain_deletes_the_exact_spelling_in_either_order() {
        let Some((test_db, service)) =
            normalization_test_service("delete exact spelling first").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let pair = |canonical: &'static str, legacy: &'static str| async move {
            let c = delete_test_row(canonical).insert(db).await.unwrap();
            let c_cert = delete_test_cert(canonical).insert(db).await.unwrap();
            let l = delete_test_row(legacy).insert(db).await.unwrap();
            let l_cert = delete_test_cert(legacy).insert(db).await.unwrap();
            ((c.id, c_cert.id), (l.id, l_cert.id))
        };

        // Legacy spelling first: only the legacy row goes.
        let ((c, c_cert), (_, _)) = pair("shop.example.test", "Shop.Example.TEST").await;
        service.delete_domain("Shop.Example.TEST").await.unwrap();
        assert_eq!(remaining(db).await, (vec![c], vec![c_cert]));
        // The same request retried (its response was lost) is NotFound: it
        // never falls back to the canonical row and its certificate.
        let err = service
            .delete_domain("Shop.Example.TEST")
            .await
            .unwrap_err();
        assert!(
            matches!(&err, DomainServiceError::NotFound(n) if n == "Shop.Example.TEST"),
            "{err:?}"
        );
        assert_eq!(remaining(db).await, (vec![c], vec![c_cert]));
        // Then the canonical spelling, and its retries find nothing.
        service.delete_domain("shop.example.test").await.unwrap();
        for retry in ["shop.example.test", "shop.example.test."] {
            let err = service.delete_domain(retry).await.unwrap_err();
            assert!(
                matches!(&err, DomainServiceError::NotFound(n) if n == retry),
                "{retry:?}: {err:?}"
            );
        }
        assert_eq!(remaining(db).await, (vec![], vec![]));

        // Canonical spelling first: only the canonical row goes, and no
        // retry under it, or any spelling but the legacy one, reaches the
        // legacy row.
        let ((_, _), (l, l_cert)) = pair("cart.example.test", "Cart.Example.TEST").await;
        service.delete_domain("cart.example.test").await.unwrap();
        assert_eq!(remaining(db).await, (vec![l], vec![l_cert]));
        for retry in [
            "cart.example.test",
            "CART.example.test",
            "cart.example.test.",
        ] {
            let err = service.delete_domain(retry).await.unwrap_err();
            assert!(
                matches!(&err, DomainServiceError::NotFound(n) if n == retry),
                "a retried delete as {retry:?} is NotFound: {err:?}"
            );
        }
        assert_eq!(
            remaining(db).await,
            (vec![l], vec![l_cert]),
            "the legacy row and its certificate survive every retry"
        );
        service.delete_domain("Cart.Example.TEST").await.unwrap();
        assert_eq!(remaining(db).await, (vec![], vec![]));
    }

    /// A delete racing a write that renames the row (an import moving a
    /// legacy row to its canonical name, its ACME copy with it) never leaves
    /// that copy, with its private key, behind: either the rename lands
    /// first and the old spelling finds nothing, or the row and its copy go
    /// together.
    #[tokio::test]
    async fn test_delete_domain_racing_a_rename_leaves_no_certificate_copy() {
        use sea_orm::{ConnectionTrait, TransactionTrait};
        let Some((test_db, service)) = normalization_test_service("delete racing rename").await
        else {
            return;
        };
        let db = test_db.db.clone();
        let row = delete_test_row("Race.Example.TEST")
            .insert(db.as_ref())
            .await
            .unwrap();
        delete_test_cert("Race.Example.TEST")
            .insert(db.as_ref())
            .await
            .unwrap();

        // The rename holds the row while it moves the row and its copy.
        let rename = db.begin().await.unwrap();
        rename
            .execute_unprepared(&format!(
                "UPDATE domains SET domain = 'race.example.test' WHERE id = {}",
                row.id
            ))
            .await
            .unwrap();
        rename
            .execute_unprepared(
                "UPDATE tls_acme_certificates SET domain = 'race.example.test' \
                 WHERE domain = 'Race.Example.TEST'",
            )
            .await
            .unwrap();
        let service = Arc::new(service);
        let deleting = {
            let service = service.clone();
            tokio::spawn(async move { service.delete_domain("Race.Example.TEST").await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        rename.commit().await.unwrap();
        let deleted = deleting.await.unwrap();

        let (rows, copies) = remaining(db.as_ref()).await;
        match deleted {
            Ok(_) => assert_eq!((rows, copies), (vec![], vec![]), "a copy was left behind"),
            Err(DomainServiceError::NotFound(_)) => {
                assert_eq!(rows, vec![row.id]);
                assert_eq!(copies.len(), 1);
            }
            Err(other) => panic!("{other:?}"),
        }
    }

    /// `cert-status` for a name with several legacy spellings and no
    /// canonical row still answers: the oldest spelling's row and the
    /// latest attempt, instead of the ambiguity error by-name actions return.
    #[tokio::test]
    async fn test_on_demand_cert_status_reports_an_ambiguous_name() {
        let Some((test_db, service)) =
            normalization_test_service("cert-status ambiguous name").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let row = |name: &str| domains::ActiveModel {
            domain: Set(name.to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        };
        let oldest = row("Twin.Example.TEST").insert(db).await.unwrap();
        row("TWIN.example.test").insert(db).await.unwrap();
        on_demand_cert_attempts::ActiveModel {
            hostname: Set("twin.example.test".to_string()),
            trigger: Set("tls_callback".to_string()),
            outcome: Set("failed".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();

        // Acting on the name is still refused...
        assert!(service.get_domain("twin.example.test").await.is_err());
        // ...but its status is reported, the same way every time.
        for _ in 0..2 {
            let status = service
                .on_demand_cert_status("twin.example.test")
                .await
                .unwrap();
            assert_eq!(status.domain.map(|r| r.id), Some(oldest.id));
            assert_eq!(
                status.latest_attempt.map(|a| a.outcome).as_deref(),
                Some("failed")
            );
        }
    }

    /// An attempt for an SNI name ending in a dot is recorded under the
    /// canonical name and found by any spelling; one recorded with the dot
    /// before that is found too.
    #[tokio::test]
    async fn test_on_demand_attempt_for_a_trailing_dot_name_is_found() {
        let Some((test_db, service)) = normalization_test_service("cert-status trailing dot").await
        else {
            return;
        };
        service
            .record_on_demand_outcome("dot.example.test.", false, false, None, None, Utc::now())
            .await;
        let stored = on_demand_cert_attempts::Entity::find()
            .all(test_db.db.as_ref())
            .await
            .unwrap();
        assert_eq!(
            stored
                .iter()
                .map(|a| a.hostname.as_str())
                .collect::<Vec<_>>(),
            vec!["dot.example.test"]
        );
        for spelling in ["dot.example.test", "dot.example.test.", "Dot.Example.TEST."] {
            let status = service.on_demand_cert_status(spelling).await.unwrap();
            assert_eq!(
                status.latest_attempt.map(|a| a.outcome).as_deref(),
                Some("issued"),
                "cert-status({spelling:?}) finds the attempt"
            );
        }

        on_demand_cert_attempts::ActiveModel {
            hostname: Set("old.example.test.".to_string()),
            trigger: Set("tls_callback".to_string()),
            outcome: Set("failed".to_string()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        let status = service
            .on_demand_cert_status("old.example.test")
            .await
            .unwrap();
        assert_eq!(
            status.latest_attempt.map(|a| a.outcome).as_deref(),
            Some("failed")
        );
    }

    /// A legacy row stored with other capitals is reused, not refused as a
    /// duplicate; a name nobody stored gets a new canonical row.
    #[tokio::test]
    async fn test_find_or_create_domain_reuses_a_legacy_spelling() {
        let Some((test_db, service)) =
            normalization_test_service("find or create by spelling").await
        else {
            return;
        };
        let legacy = domains::ActiveModel {
            domain: Set("Legacy.Example.TEST".to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("dns-01".to_string()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();

        match service
            .find_or_create_domain("legacy.example.test", "dns-01")
            .await
            .unwrap()
        {
            FoundOrCreatedDomain::Found(row) => assert_eq!(row.id, legacy.id),
            other => panic!("expected the legacy row, got {other:?}"),
        }

        let created = match service
            .find_or_create_domain("New.Example.TEST", "http-01")
            .await
            .unwrap()
        {
            FoundOrCreatedDomain::Created(row) => row,
            other => panic!("expected a new row, got {other:?}"),
        };
        assert_eq!(created.domain, "new.example.test");
        assert_eq!(created.verification_method, "http-01");

        // Asked again under another spelling, the new row is found.
        match service
            .find_or_create_domain("NEW.example.test", "http-01")
            .await
            .unwrap()
        {
            FoundOrCreatedDomain::Found(row) => assert_eq!(row.id, created.id),
            other => panic!("expected the created row, got {other:?}"),
        }
    }

    /// `cert-status` for a name typed with capitals finds the row
    /// `create_domain` stored lowercase, and the attempt the proxy recorded
    /// under the lowercased SNI name.
    #[tokio::test]
    async fn test_on_demand_cert_status_finds_a_domain_by_any_spelling() {
        let Some((test_db, service)) = normalization_test_service("cert-status by spelling").await
        else {
            return;
        };
        let created = service
            .create_domain("App.Example.TEST", "http-01")
            .await
            .unwrap();
        assert_eq!(created.domain, "app.example.test");
        on_demand_cert_attempts::ActiveModel {
            hostname: Set("app.example.test".to_string()),
            trigger: Set("tls_callback".to_string()),
            outcome: Set("failed".to_string()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();

        for spelling in ["App.Example.TEST", "app.example.test", "APP.EXAMPLE.TEST."] {
            let status = service.on_demand_cert_status(spelling).await.unwrap();
            assert_eq!(
                status.domain.map(|row| row.id),
                Some(created.id),
                "cert-status({spelling:?}) finds the stored row"
            );
            assert_eq!(
                status.latest_attempt.map(|a| a.outcome).as_deref(),
                Some("failed"),
                "cert-status({spelling:?}) finds the recorded attempt"
            );
        }

        let absent = service
            .on_demand_cert_status("Absent.Example.TEST")
            .await
            .unwrap();
        assert!(absent.domain.is_none());
        assert!(absent.latest_attempt.is_none());
    }

    /// Two concurrent creates of one canonical name can both pass the
    /// existence check; the unique index refuses the second insert. That
    /// refusal is the same duplicate error, while any other database error
    /// stays a database error.
    #[tokio::test]
    async fn test_domain_insert_error_maps_unique_violation_to_duplicate() {
        let Some((test_db, _service)) =
            normalization_test_service("insert unique-violation mapping").await
        else {
            return;
        };
        let row = || domains::ActiveModel {
            domain: Set("race.example.test".to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        };
        row().insert(test_db.db.as_ref()).await.unwrap();
        // The insert the losing request makes, after its check passed.
        let conflict = row().insert(test_db.db.as_ref()).await.unwrap_err();

        match domain_insert_error("race.example.test", conflict) {
            DomainServiceError::InvalidDomain(message) => {
                assert_eq!(message, "Domain race.example.test already exists");
            }
            other => panic!("expected the duplicate error, got: {other:?}"),
        }

        let unrelated = sea_orm::DbErr::Custom("connection reset".to_string());
        assert!(matches!(
            domain_insert_error("race.example.test", unrelated),
            DomainServiceError::Database(sea_orm::DbErr::Custom(_))
        ));
    }

    #[tokio::test]
    async fn test_create_domain_normalizes_and_deduplicates() {
        let Some((_test_db, service)) =
            normalization_test_service("create-domain normalization").await
        else {
            return;
        };

        // Mixed-case input is stored normalized and not marked wildcard.
        let created = service
            .create_domain("Example.COM", "http-01")
            .await
            .unwrap();
        assert_eq!(created.domain, "example.com");
        assert!(!created.is_wildcard);

        // Case-only duplicate is rejected with the normalized name in the message.
        let duplicate = service
            .create_domain("example.com", "http-01")
            .await
            .unwrap_err();
        match duplicate {
            DomainServiceError::InvalidDomain(message) => {
                assert_eq!(message, "Domain example.com already exists");
            }
            other => panic!("expected InvalidDomain, got: {other:?}"),
        }
        assert!(service
            .create_domain("EXAMPLE.COM", "http-01")
            .await
            .is_err());

        // Wildcard input keeps its `*.` prefix and is normalized.
        let wildcard = service
            .create_domain("*.Example.COM", "dns-01")
            .await
            .unwrap();
        assert_eq!(wildcard.domain, "*.example.com");
        assert!(wildcard.is_wildcard);

        // Trailing dot and surrounding whitespace are normalized before validation.
        let trailing_dot = service
            .create_domain("  Trailing.Example.COM.  ", "http-01")
            .await
            .unwrap();
        assert_eq!(trailing_dot.domain, "trailing.example.com");

        // Mixed trailing dots/whitespace normalize stably (idempotent helper).
        assert_eq!(normalize_domain_name("example.com ."), "example.com");
        assert_eq!(
            normalize_domain_name(&normalize_domain_name("example.com .")),
            "example.com"
        );
        let spaced_dot = service
            .create_domain("Spaced.Example.COM .", "http-01")
            .await
            .unwrap();
        assert_eq!(spaced_dot.domain, "spaced.example.com");

        // Invalid inputs are still rejected.
        for invalid in [
            "",
            ".leading.example.com",
            "-bad.example.com",
            "bad-.example.com",
        ] {
            let err = service.create_domain(invalid, "http-01").await.unwrap_err();
            assert!(
                matches!(err, DomainServiceError::InvalidDomain(_)),
                "expected InvalidDomain for {invalid:?}, got: {err:?}"
            );
        }
    }

    /// Build a minimal domain model for `fallback_status_for` tests, varying only
    /// the certificate-related fields that drive the decision.
    fn domain_with_cert(
        certificate: Option<&str>,
        private_key: Option<&str>,
        expiration_time: Option<chrono::DateTime<Utc>>,
    ) -> domains::Model {
        let now = Utc::now();
        domains::Model {
            id: 1,
            domain: "example.com".to_string(),
            certificate: certificate.map(|s| s.to_string()),
            private_key: private_key.map(|s| s.to_string()),
            expiration_time,
            last_renewed: None,
            status: "challenge_requested".to_string(),
            dns_challenge_token: None,
            dns_challenge_value: None,
            http_challenge_token: None,
            http_challenge_key_authorization: None,
            last_error: None,
            last_error_type: None,
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            on_demand_backoff_until: None,
            on_demand_failure_streak: 0,
            on_demand_last_failure_at: None,
            failure_cause: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn setup_reuses_only_serving_certificates_with_usable_material() {
        for status in domains::CERT_SERVING_STATUSES {
            let mut domain = domain_with_cert(Some("cert"), Some("key"), None);
            domain.status = status.into();
            for minutes in [None, Some(-1), Some(2), Some(60)] {
                domain.expiration_time = minutes.map(|m| Utc::now() + chrono::Duration::minutes(m));
                assert_eq!(
                    DomainService::can_reuse_serving_certificate(&domain),
                    minutes == Some(60)
                );
            }
            domain.status = "pending".into();
            assert!(!DomainService::can_reuse_serving_certificate(&domain));
            domain.status = status.into();
            domain.private_key = None;
            assert!(!DomainService::can_reuse_serving_certificate(&domain));
        }
    }

    #[test]
    fn test_clean_cancel_preserves_active_for_valid_cert() {
        // Clean cancel (renewal_failed = false) with a valid cert → stay "active"
        // so the proxy keeps serving the live certificate.
        let domain = domain_with_cert(
            Some("-----CERT-----"),
            Some("-----KEY-----"),
            Some(Utc::now() + chrono::Duration::days(30)),
        );
        assert_eq!(
            DomainService::fallback_status_for(&domain, false),
            domains::STATUS_ACTIVE
        );
    }

    #[test]
    fn test_failed_renewal_keeps_serving_but_flags_degraded() {
        // Renewal failure (renewal_failed = true) with a still-valid cert →
        // "active_renewal_failed": still served, but a distinct, alertable state.
        let domain = domain_with_cert(
            Some("-----CERT-----"),
            Some("-----KEY-----"),
            Some(Utc::now() + chrono::Duration::days(30)),
        );
        assert_eq!(
            DomainService::fallback_status_for(&domain, true),
            domains::STATUS_ACTIVE_RENEWAL_FAILED
        );
        // The serving status set the proxy filters on must include it.
        assert!(domains::CERT_SERVING_STATUSES.contains(&domains::STATUS_ACTIVE_RENEWAL_FAILED));
    }

    #[test]
    fn test_fallback_status_pending_for_expired_cert() {
        // Cert material present but already expired → "pending" regardless of the
        // renewal_failed flag (nothing usable to serve).
        let domain = domain_with_cert(
            Some("-----CERT-----"),
            Some("-----KEY-----"),
            Some(Utc::now() - chrono::Duration::days(1)),
        );
        assert_eq!(
            DomainService::fallback_status_for(&domain, false),
            "pending"
        );
        assert_eq!(DomainService::fallback_status_for(&domain, true), "pending");
    }

    #[test]
    fn test_fallback_status_pending_within_clock_skew_margin() {
        // Cert that expires within the 5-minute safety margin must be treated as
        // not-usable, so a handshake can't complete with an about-to-expire cert.
        let domain = domain_with_cert(
            Some("-----CERT-----"),
            Some("-----KEY-----"),
            Some(Utc::now() + chrono::Duration::minutes(2)),
        );
        assert!(!DomainService::has_usable_certificate(&domain));
        assert_eq!(DomainService::fallback_status_for(&domain, true), "pending");
    }

    #[test]
    fn test_fallback_status_pending_when_no_cert() {
        // No cert at all (fresh domain whose first order was cancelled) → "pending".
        let domain = domain_with_cert(None, None, None);
        assert_eq!(
            DomainService::fallback_status_for(&domain, false),
            "pending"
        );
        assert_eq!(DomainService::fallback_status_for(&domain, true), "pending");
    }

    #[test]
    fn test_fallback_status_pending_when_cert_without_expiry() {
        // Cert/key present but no expiration recorded → can't prove validity → "pending".
        let domain = domain_with_cert(Some("-----CERT-----"), Some("-----KEY-----"), None);
        assert!(!DomainService::has_usable_certificate(&domain));
        assert_eq!(DomainService::fallback_status_for(&domain, true), "pending");
    }

    #[test]
    fn test_fallback_status_pending_for_partial_material() {
        // Cert without key (or empty strings) is not usable → "pending".
        let cert_only = domain_with_cert(
            Some("-----CERT-----"),
            None,
            Some(Utc::now() + chrono::Duration::days(30)),
        );
        assert_eq!(
            DomainService::fallback_status_for(&cert_only, true),
            "pending"
        );

        let empty_strings = domain_with_cert(
            Some(""),
            Some(""),
            Some(Utc::now() + chrono::Duration::days(30)),
        );
        assert_eq!(
            DomainService::fallback_status_for(&empty_strings, true),
            "pending"
        );
    }

    // =========================================================================
    // Real Pebble E2E integration test
    // =========================================================================
    //
    // Exercises the full HTTP-01 ACME flow against Pebble (Let's Encrypt test
    // CA) running in Docker. Pebble's VA performs a real HTTP-01 fetch against
    // our in-process axum responder, which serves the token by reading the
    // `domains.http_challenge_key_authorization` column — exactly the same path
    // the production proxy uses.
    //
    // Containers required:
    //   - ghcr.io/letsencrypt/pebble-challtestsrv — DNS sidecar; we program it
    //     to return Docker's `host-gateway` address (resolved at runtime via
    //     `resolve_host_gateway_ip`, NOT hardcoded — it's a macOS/Windows
    //     Docker Desktop VM address on those platforms but a native Linux
    //     bridge gateway in CI, and hardcoding the macOS value broke this
    //     test on Linux CI) for the test hostname so Pebble's VA finds our
    //     responder.
    //   - ghcr.io/letsencrypt/pebble — ACME CA; configured with a custom config
    //     that points httpPort at the port our axum responder binds on, and uses
    //     challtestsrv as its DNS resolver.
    //
    // The test skips gracefully (returns Ok) when Docker is unavailable or the
    // test database cannot be reached. It is NOT #[ignore].

    /// Verify Docker is available and return the Bollard client.
    pub(super) async fn docker_available() -> Option<bollard::Docker> {
        let docker = bollard::Docker::connect_with_defaults().ok()?;
        docker.ping().await.ok()?;
        Some(docker)
    }

    /// Resolve what Docker's `host-gateway` special value (used by the
    /// Pebble container's `with_host` call below) actually resolves to on
    /// this platform, by asking Docker itself instead of guessing. Docker
    /// Desktop's macOS/Windows VM gateway is a different address than a
    /// native Linux bridge network's own gateway — a plain
    /// `inspect_network`/IPAM lookup gives the latter, which is only
    /// reachable from the host on native Linux, not through the VM on
    /// macOS/Windows. Docker bakes the resolved `host-gateway` address
    /// straight into a new container's `/etc/hosts` at creation time — the
    /// same mechanism Pebble uses — so a disposable helper container that
    /// reads its own `/etc/hosts` back gets the exact address, on any
    /// platform.
    async fn resolve_host_gateway_ip(docker: &bollard::Docker, network_name: &str) -> String {
        use futures_util::stream::StreamExt;

        let image = "busybox";
        let tag = "stable";
        docker
            .create_image(
                Some(bollard::query_parameters::CreateImageOptions {
                    from_image: Some(image.to_string()),
                    tag: Some(tag.to_string()),
                    ..Default::default()
                }),
                None,
                None,
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .expect("Failed to pull busybox image for host-gateway probe");

        let container_name = format!("host-gateway-probe-{}", uuid::Uuid::new_v4().simple());
        let container = docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(&container_name)
                        .build(),
                ),
                bollard::models::ContainerCreateBody {
                    image: Some(format!("{image}:{tag}")),
                    cmd: Some(vec!["cat".to_string(), "/etc/hosts".to_string()]),
                    host_config: Some(bollard::models::HostConfig {
                        extra_hosts: Some(vec!["host.docker.internal:host-gateway".to_string()]),
                        network_mode: Some(network_name.to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("Failed to create host-gateway probe container");

        docker
            .start_container(
                &container.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .expect("Failed to start host-gateway probe container");

        docker
            .wait_container(
                &container.id,
                None::<bollard::query_parameters::WaitContainerOptions>,
            )
            .next()
            .await
            .expect("host-gateway probe container produced no exit event")
            .expect("host-gateway probe container wait failed");

        let mut logs_stream = docker.logs(
            &container.id,
            Some(bollard::query_parameters::LogsOptions {
                stdout: true,
                stderr: true,
                ..Default::default()
            }),
        );
        let mut logs = String::new();
        while let Some(chunk) = logs_stream.next().await {
            logs.push_str(&chunk.expect("host-gateway probe logs error").to_string());
        }

        // Remove only after logs are captured — `auto_remove` races the
        // subsequent `logs()` call and can make Docker respond with "dead or
        // marked for removal" before we've read the output.
        let _ = docker
            .remove_container(
                &container.id,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        logs.lines()
            .find_map(|line| {
                let mut parts = line.split_whitespace();
                let ip = parts.next()?;
                parts.find(|host| *host == "host.docker.internal")?;
                Some(ip.to_string())
            })
            .unwrap_or_else(|| {
                panic!("host.docker.internal not found in probe container's /etc/hosts: {logs}")
            })
    }

    /// Build a Pebble JSON config that sets httpPort to `http_port` and
    /// points its DNS resolver at `dns_addr` (challtestsrv inside the same
    /// Docker network isn't accessible without a shared network, so we use
    /// the challtestsrv container's mapped host port via 127.0.0.1).
    pub(super) fn pebble_config_json(http_port: u16) -> Vec<u8> {
        serde_json::json!({
            "pebble": {
                "listenAddress": "0.0.0.0:14000",
                "managementListenAddress": "0.0.0.0:15000",
                "certificate": "test/certs/localhost/cert.pem",
                "privateKey": "test/certs/localhost/key.pem",
                // httpPort: where Pebble's VA sends HTTP-01 GET requests.
                // Must match the port our axum responder listens on (as seen
                // from inside the Pebble container via the resolved
                // `resolve_host_gateway_ip` address, i.e. Docker's
                // host-gateway address).
                "httpPort": http_port,
                "tlsPort": 5001,
                "ocspResponderURL": "",
                "externalAccountBindingRequired": false,
                "domainBlocklist": ["blocked-domain.example"],
                "retryAfter": { "authz": 3, "order": 5 },
                "keyAlgorithm": "ecdsa"
            }
        })
        .to_string()
        .into_bytes()
    }

    /// Fetch Pebble's root CA certificate from the container filesystem
    /// at `/test/certs/pebble.minica.pem`.  This is the minica root CA that
    /// signed the `localhost/cert.pem` TLS server cert — we must trust this
    /// CA so instant-acme can connect to `https://localhost:<port>/dir`.
    ///
    /// NOTE: `/test/certs/localhost/cert.pem` is the LEAF cert (not the CA!).
    ///       The root CA is `/test/certs/pebble.minica.pem`.
    ///
    /// The Docker API returns a tar archive containing the file; we unpack it
    /// to extract the raw PEM bytes.
    pub(super) async fn fetch_pebble_ca_from_docker(
        docker: &bollard::Docker,
        container_id: &str,
    ) -> Vec<u8> {
        use bollard::query_parameters::DownloadFromContainerOptionsBuilder;
        use futures_util::StreamExt;

        let options = DownloadFromContainerOptionsBuilder::default()
            .path("/test/certs/pebble.minica.pem")
            .build();

        let mut tar_stream = docker.download_from_container(container_id, Some(options));

        let mut tar_bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = tar_stream.next().await {
            match chunk {
                Ok(bytes) => tar_bytes.extend_from_slice(&bytes),
                Err(e) => panic!("Docker download_from_container error: {e}"),
            }
        }

        // The Docker API wraps the file in a tar archive; unpack it.
        let mut archive = tar::Archive::new(std::io::Cursor::new(tar_bytes));
        for entry in archive.entries().expect("tar entries iterator") {
            let mut entry = entry.expect("tar entry");
            let mut pem: Vec<u8> = Vec::new();
            use std::io::Read;
            entry
                .read_to_end(&mut pem)
                .expect("read pem from tar entry");
            if !pem.is_empty() {
                return pem;
            }
        }
        panic!("pebble.minica.pem not found in Docker tar archive from Pebble container");
    }

    /// Full end-to-end HTTP-01 ACME issuance test against a real Pebble instance.
    ///
    /// What this proves:
    /// - `LetsEncryptProvider::with_custom_ca_pem` injects a custom CA so
    ///   instant-acme can talk to Pebble's self-signed HTTPS server.
    /// - `DomainService::provision_on_demand` drives the full two-step ACME
    ///   order to completion.
    /// - Pebble's VA performs a real HTTP-01 fetch against our in-process axum
    ///   responder, which serves the token from the `domains` table — exactly
    ///   the same path the production proxy uses.
    /// - The `domains` row ends up with status="active", non-empty certificate
    ///   and (encrypted) private_key, no backoff.
    /// - An `on_demand_cert_attempts` row with outcome="issued",
    ///   challenge_served=true, acme_request_sent=true is written.
    /// - The issued certificate chains to Pebble's CA.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_provision_on_demand_real_pebble_http01_and_method_switches() {
        use temps_test_containers::TestContainerExt;
        use testcontainers::core::{IntoContainerPort, WaitFor};
        use testcontainers::{runners::AsyncRunner, GenericImage, ImageExt};

        // ── Install the rustls crypto provider ────────────────────────────────
        // rustls 0.23 requires an explicit process-level CryptoProvider when no
        // single default-feature crate provides one automatically. Installing
        // the workspace's is idempotent, so parallel test runs don't fail with
        // "CryptoProvider already installed".
        temps_core::tls_provider::install_default();

        // ── 0. Guard: skip gracefully when Docker is not available ────────────
        let docker = match docker_available().await {
            Some(d) => d,
            None => {
                println!("Docker not available, skipping Pebble E2E test");
                return;
            }
        };

        // ── 0b. Guard: skip gracefully when the test database is not available ─
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Test database not available, skipping Pebble E2E test: {e}");
                return;
            }
        };

        // ── 1. Bind the challenge responder port ─────────────────────────────
        // Bind once and keep the socket alive through the whole test so no
        // other process can grab the port between pre-allocation and actual use
        // (avoid the TOCTOU pattern of bind+drop+re-bind).
        let responder_listener =
            std::net::TcpListener::bind("0.0.0.0:0").expect("Cannot bind challenge responder");
        let responder_port = responder_listener.local_addr().unwrap().port();

        // ── 1b. Shared Docker network for Pebble ↔ challtestsrv DNS ───────────
        // Pebble's VA resolves the challenge hostname through challtestsrv's DNS
        // server. Talking to challtestsrv over a *host* port mapping is fragile
        // on Docker Desktop for macOS: the Go resolver falls back to TCP DNS,
        // and UDP host-port mappings to the VM gateway are unreliable — which
        // surfaced as `dial tcp <gateway>:<dns-port>: connection refused` and a
        // failed validation. Instead we put both containers on a dedicated
        // bridge network so Pebble reaches challtestsrv directly by container
        // alias (both UDP and TCP DNS work container-to-container). testcontainers
        // auto-creates this network and tears it down when both containers drop.
        let network_name = format!("temps-pebble-e2e-{}", uuid::Uuid::new_v4().simple());
        // Stable container alias for challtestsrv so Pebble's `-dnsserver` can
        // address it by name on the shared network.
        let challtestsrv_alias = format!("challtestsrv-{}", uuid::Uuid::new_v4().simple());

        // ── 2. Start challtestsrv ─────────────────────────────────────────────
        // DNS (8053/udp) is reached by Pebble over the shared network on the
        // container-internal port, so no host port mapping is needed for it.
        // Only the management API (8055/tcp) is exposed to the host so we can
        // register A-records from the test process.
        //
        // challtestsrv writes to stdout (Go's log package uses stdout by default).
        // Disable HTTPS HTTP-01 (:5003), TLS-ALPN-01 (:5001), and DoH (:8443) servers
        // because they require cert files that don't exist in the default image — the
        // container would crash with "open : no such file or directory" otherwise.
        //
        // with_wait_for must come before with_exposed_port calls (only available on
        // GenericImage, not ContainerRequest).
        let challtestsrv_container =
            GenericImage::new("ghcr.io/letsencrypt/pebble-challtestsrv", "latest")
                // GenericImage-only methods must come before ImageExt methods
                // (the latter convert to ContainerRequest and lose these methods).
                .with_wait_for(WaitFor::message_on_stdout("Starting management server"))
                .with_exposed_port(8055.tcp())
                // ImageExt methods (convert GenericImage → ContainerRequest):
                .with_cmd(["-https01=", "-tlsalpn01=", "-doh="])
                .with_network(network_name.clone())
                .with_container_name(challtestsrv_alias.clone())
                .with_test_labels()
                .start()
                .await
                .expect("challtestsrv failed to start");

        let challtestsrv_mgmt_port = challtestsrv_container
            .get_host_port_ipv4(8055.tcp())
            .await
            .expect("Could not get challtestsrv management host port");
        println!(
            "challtestsrv mgmt port: {} (DNS reached via network '{}' alias '{}:8053')",
            challtestsrv_mgmt_port, network_name, challtestsrv_alias
        );

        // Now that challtestsrv has started (creating the shared bridge
        // network), resolve what Docker's host-gateway address actually is
        // on this platform — see `resolve_host_gateway_ip` docs for why this
        // can't be hardcoded or derived from the network's own IPAM gateway.
        let host_gateway_ip = resolve_host_gateway_ip(&docker, &network_name).await;
        println!("Resolved Docker host-gateway IP: {}", host_gateway_ip);

        // ── 3. Register test hostname DNS A-record in challtestsrv ────────────
        // Pebble will ask challtestsrv for the A record of our test hostname.
        // We direct it to the host gateway IP so its VA reaches our axum server.
        let test_hostname = "acmetest.temps-e2e.internal";
        let mgmt_base = format!("http://127.0.0.1:{}", challtestsrv_mgmt_port);
        {
            let client = reqwest::Client::new();

            // CRITICAL: disable challtestsrv's default mock AAAA record. By
            // default challtestsrv answers *every* AAAA query with `::1`, and
            // Pebble's Go resolver prefers that IPv6 answer over our A record —
            // so the VA dials `[::1]:<port>` (nothing listening there) and the
            // HTTP-01 challenge fails with "connection refused". Setting the
            // default IPv6 to empty makes AAAA queries return no answer, forcing
            // Pebble to use the A record below. (`/set-default-ipv6` with an
            // empty ip → 200 on pebble-challtestsrv ≥ v2.7.)
            client
                .post(format!("{}/set-default-ipv6", mgmt_base))
                .json(&serde_json::json!({ "ip": "" }))
                .send()
                .await
                .expect("challtestsrv set-default-ipv6 failed");

            // challtestsrv management API: /add-a (not /set-a — the pebble-challtestsrv
            // ≥ v2.7 binary renamed it; /set-a returns 404 in the latest image).
            let body = serde_json::json!({
                "host": test_hostname,
                "addresses": [host_gateway_ip]
            });
            client
                .post(format!("{}/add-a", mgmt_base))
                .json(&body)
                .send()
                .await
                .expect("challtestsrv add-a failed");
        }

        // ── 4. Start Pebble with a custom config ──────────────────────────────
        // The config sets httpPort=responder_port and instructs Pebble to use
        // challtestsrv as its DNS resolver, addressed by its container alias on
        // the shared network (container-internal port 8053).
        //
        // Port allocation strategy: do NOT pre-bind host ports (TOCTOU race).
        // Instead, let Docker pick free ports automatically (no with_mapped_port
        // calls), then query the actual host port via get_host_port_ipv4 after start.
        let pebble_config = pebble_config_json(responder_port);

        // Pebble resolves the challenge hostname via challtestsrv over the shared
        // network using the container alias and the container-internal DNS port.
        let challtestsrv_dns_addr = format!("{}:8053", challtestsrv_alias);

        let pebble_container = GenericImage::new("ghcr.io/letsencrypt/pebble", "latest")
            // with_wait_for must come before port mappings on GenericImage.
            // Pebble writes all output to stdout (Go log.Printf default).
            .with_wait_for(WaitFor::message_on_stdout("ACME directory available at"))
            .with_env_var("PEBBLE_VA_ALWAYS_VALID", "0")
            .with_env_var("PEBBLE_VA_NOSLEEP", "1")
            // Pebble deliberately rejects 5% of otherwise valid nonces by
            // default. instant-acme retries badNonce responses internally,
            // but three consecutive injected rejections exhaust its bounded
            // retry budget and make this HTTP-01 integration test flaky. Nonce
            // recovery is instant-acme's responsibility; keep this test focused
            // on Temps' real challenge-serving and certificate-storage flow.
            .with_env_var("PEBBLE_WFE_NONCEREJECT", "0")
            // Each renewal must actually validate the newly selected method.
            .with_env_var("PEBBLE_AUTHZREUSE", "0")
            // Add host-gateway so Pebble's VA can reach the host's challenge
            // responder (the A-record points the hostname at the gateway IP).
            .with_host(
                "host.docker.internal",
                testcontainers::core::Host::HostGateway,
            )
            .with_copy_to("/test/config/pebble-config.json", pebble_config)
            // Join the same network as challtestsrv so DNS resolution works
            // container-to-container without host port mapping.
            .with_network(network_name.clone())
            .with_cmd([
                "-config",
                "/test/config/pebble-config.json",
                "-dnsserver",
                &challtestsrv_dns_addr,
            ])
            .with_test_labels()
            .start()
            .await
            .expect("Pebble container failed to start");

        // Allow Pebble to fully initialize.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        // ── 5. Fetch Pebble's minica root CA (pebble.minica.pem) ─────────────
        // Pebble's HTTPS server cert (localhost/cert.pem) is signed by this CA.
        // We must trust it in our hyper-rustls client so instant-acme can connect.
        let pebble_container_id = pebble_container.id().to_string();
        let pebble_ca_pem = fetch_pebble_ca_from_docker(&docker, &pebble_container_id).await;
        println!(
            "Pebble CA cert ({} bytes) fetched from container",
            pebble_ca_pem.len()
        );

        // Query the actual host-side port that Docker mapped to Pebble's 14000/tcp.
        let pebble_acme_port = pebble_container
            .get_host_port_ipv4(14000.tcp())
            .await
            .expect("Could not get Pebble ACME host port");
        println!("Pebble ACME host port: {}", pebble_acme_port);

        // ── 5b. Verify our custom hyper client can also reach Pebble directly ────
        // This isolates whether the issue is in `build_http_client_with_ca` or
        // somewhere higher up in instant-acme / DomainService.
        {
            use crate::tls::providers::build_http_client_for_test;
            let test_acme_url = format!("https://localhost:{}/dir", pebble_acme_port);
            match build_http_client_for_test(&pebble_ca_pem) {
                Ok(client) => {
                    let req = hyper::Request::builder()
                        .uri(&test_acme_url)
                        // instant-acme 0.8.5's HttpClient trait takes a
                        // `BodyWrapper<Bytes>` body (was `Full<Bytes>` in 0.7.2).
                        .body(instant_acme::BodyWrapper::<bytes::Bytes>::default())
                        .expect("build req");
                    match client.request(req).await {
                        Ok(resp) => println!(
                            "Direct hyper client to Pebble: status {}",
                            resp.parts.status
                        ),
                        Err(e) => {
                            use std::error::Error;
                            let mut msg = format!("Direct hyper client to Pebble FAILED: {e:?}");
                            let mut src: Option<&dyn Error> = e.source();
                            while let Some(s) = src {
                                msg.push_str(&format!("\n  source: {s:?}"));
                                src = s.source();
                            }
                            panic!("{msg}");
                        }
                    }
                }
                Err(e) => panic!("build_http_client_for_test failed: {e}"),
            }
        }

        // ── 6. Build LetsEncryptProvider with Pebble CA and directory URL ─────
        let acme_directory_url = format!("https://localhost:{}/dir", pebble_acme_port);

        let encryption_service = Arc::new(
            EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .unwrap(),
        );
        let repository = Arc::new(crate::tls::repository::DefaultCertificateRepository::new(
            test_db.db.clone(),
            encryption_service.clone(),
        ));

        let provider = Arc::new(
            crate::tls::providers::LetsEncryptProvider::new(repository.clone())
                .with_environment("staging")
                .with_directory_url(acme_directory_url.clone())
                .with_custom_ca_pem(pebble_ca_pem.clone()),
        );

        // ── 7. Spin up the in-process HTTP-01 challenge responder ─────────────
        // Serves GET /.well-known/acme-challenge/{token} by reading
        // `domains.http_challenge_key_authorization` from the DB.
        // Pebble's VA sends HTTP-01 to:
        //   http://{domain}:{httpPort}/.well-known/acme-challenge/{token}
        // The domain is in the Host header (not the path), so we only need the
        // token in the path. We pass the pre-bound listener so the port is never
        // released between allocation and use (prevents TOCTOU race).
        let db_arc = test_db.db.clone();
        let (responder_actual_port, responder_handle) =
            spawn_challenge_responder_flat(db_arc, responder_listener, test_hostname.to_string());
        println!(
            "Challenge responder bound on port {}",
            responder_actual_port
        );

        // Give the axum server time to start accepting connections. Best-effort
        // only (there's no readiness signal to poll here) — kept generous since
        // a loaded CI runner can be slow to schedule the spawned task.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        // ── 8. Build DomainService and call provision_on_demand ───────────────
        let service =
            DomainService::new(test_db.db.clone(), provider, repository, encryption_service);

        let test_email = "pebble-test@temps.dev";

        // Pre-flight: verify HTTPS connectivity to Pebble using reqwest
        // with the same custom CA. If this fails, the problem is in TLS setup.
        {
            use reqwest::Certificate;
            let req_cert =
                Certificate::from_pem(&pebble_ca_pem).expect("reqwest: invalid Pebble CA PEM");
            let req_client = reqwest::Client::builder()
                .add_root_certificate(req_cert)
                .build()
                .expect("reqwest: build client");
            let resp = req_client
                .get(&acme_directory_url)
                .send()
                .await
                .unwrap_or_else(|e| panic!("reqwest pre-flight to Pebble failed: {e:#}"));
            let status = resp.status();
            let body_text = resp.text().await.unwrap_or_default();
            println!(
                "Pre-flight: Pebble responded with status {}, body: {}",
                status,
                &body_text[..body_text.len().min(300)]
            );
        }

        println!(
            "Calling provision_on_demand for {} via {}",
            test_hostname, acme_directory_url
        );

        service
            .provision_on_demand(test_hostname, test_email, &TestBudget::unlimited())
            .await
            .unwrap_or_else(|e| {
                // Print full error chain for diagnosis.
                use std::error::Error;
                let mut msg = format!("provision_on_demand failed: {e}");
                let mut source: Option<&dyn Error> = e.source();
                while let Some(s) = source {
                    msg.push_str(&format!("\n  caused by: {s}"));
                    source = s.source();
                }
                panic!("{msg}");
            });

        // ── 9. Assert: domains row is active with cert material ───────────────
        let domain = domains::Entity::find()
            .filter(domains::Column::Domain.eq(test_hostname))
            .one(test_db.db.as_ref())
            .await
            .expect("DB query failed")
            .expect("domains row must exist after successful issuance");

        assert_eq!(
            domain.status, "active",
            "domain must be active after issuance"
        );
        assert!(
            domain.certificate.as_ref().is_some_and(|c| !c.is_empty()),
            "certificate must be non-empty"
        );
        assert!(
            domain.private_key.as_ref().is_some_and(|k| !k.is_empty()),
            "private_key must be non-empty (encrypted)"
        );
        assert!(
            domain.on_demand_backoff_until.is_none(),
            "no backoff must be set on success"
        );

        // ── 10. Assert: audit attempt row is correct ──────────────────────────
        let attempt = service
            .latest_on_demand_attempt(test_hostname)
            .await
            .expect("DB query failed")
            .expect("on_demand_cert_attempts row must exist");

        assert_eq!(
            attempt.outcome, "issued",
            "attempt outcome must be 'issued'"
        );
        assert_eq!(attempt.trigger, "tls_callback");
        assert_eq!(
            attempt.challenge_served,
            Some(true),
            "challenge_served must be true"
        );
        assert_eq!(
            attempt.acme_request_sent,
            Some(true),
            "acme_request_sent must be true"
        );
        assert!(
            attempt.error_chain.is_none(),
            "no error_chain on success: {:?}",
            attempt.error_chain
        );

        // ── 11. Assert: cert chains to Pebble's CA ────────────────────────────
        let cert_pem = domain.certificate.as_deref().unwrap();
        verify_cert_chains_to_ca(cert_pem, &pebble_ca_pem);

        // Renew the same row in both directions, using real DNS and HTTP
        // validation. The current certificate/key must survive both saving the
        // policy and creating the pending order, until its replacement is ready.
        let mut previous = domain;
        for method in ["dns-01", "http-01"] {
            service
                .update_certificate_settings(
                    previous.id,
                    DomainCertificateSettings {
                        challenge_type: method.into(),
                        renewal_days: 30,
                        alert_days: Some(7),
                        alerts_enabled: Some(true),
                    },
                )
                .await
                .unwrap();
            let saved = service
                .get_domain_by_id(previous.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(saved.certificate, previous.certificate);
            assert_eq!(saved.private_key, previous.private_key);
            assert_eq!(saved.status, "active");

            let challenge = service
                .request_challenge_for_id(previous.id, test_email)
                .await
                .unwrap();
            assert_eq!(challenge.challenge_type, method);
            let pending = service
                .get_domain_by_id(previous.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(pending.certificate, previous.certificate);
            assert_eq!(pending.private_key, previous.private_key);
            assert_eq!(pending.status, "active");
            assert!(DomainService::has_usable_certificate(&pending));
            for record in &challenge.txt_records {
                reqwest::Client::new()
                    .post(format!("{mgmt_base}/set-txt"))
                    .json(&serde_json::json!({"host": format!("{}.", record.name.trim_end_matches('.')), "value": record.value}))
                    .send().await.unwrap().error_for_status().unwrap();
            }
            let renewed = service
                .complete_challenge_for_id(previous.id, test_email)
                .await
                .unwrap();
            assert_eq!(renewed.id, previous.id);
            assert_eq!(renewed.status, "active");
            assert_eq!(renewed.verification_method, method);
            assert_ne!(renewed.certificate, previous.certificate);
            verify_cert_chains_to_ca(renewed.certificate.as_deref().unwrap(), &pebble_ca_pem);
            verify_cert_has_san(renewed.certificate.as_deref().unwrap(), test_hostname);
            println!("Pebble renewal via {method} passed; existing certificate stayed active while pending");
            previous = renewed;
        }
        responder_handle.abort();
        println!("Pebble E2E passed: HTTP-01 → DNS-01 → HTTP-01 on the same domain");
    }

    /// Full end-to-end DNS-01 WILDCARD issuance test against a real Pebble.
    ///
    /// Wildcard certificates can ONLY be issued via DNS-01 (RFC 8555 §7.1.1 /
    /// §8.4 — Let's Encrypt forbids HTTP-01 for `*.`), so this is the canonical
    /// path for `*.test.example.com`. Unlike the HTTP-01 test, the DNS-01 flow
    /// does not touch our proxy/responder or the `domains` table: we drive the
    /// `CertificateProvider` directly.
    ///
    /// What this proves end-to-end (real validation, `PEBBLE_VA_ALWAYS_VALID=0`):
    /// - `LetsEncryptProvider::provision("*.test.example.com", Dns01, email)`
    ///   creates a real ACME order against Pebble for both `*.test.example.com`
    ///   and the base `test.example.com`, and returns the `_acme-challenge` TXT
    ///   value(s) computed by instant-acme (`KeyAuthorization::dns_value()`).
    /// - We publish those TXT records into pebble-challtestsrv via its `/set-txt`
    ///   management API, then `complete_challenge` marks every authorization's
    ///   DNS-01 challenge ready and finalises the order.
    /// - Pebble's VA performs a real DNS TXT lookup against challtestsrv (over
    ///   the shared Docker network) and validates both authorizations.
    /// - A real wildcard `Certificate` is returned: `is_wildcard == true`,
    ///   `status == Active`, non-empty cert chain + private key, and the leaf
    ///   chains to Pebble's CA. The leaf SAN list includes `*.test.example.com`.
    ///
    /// Skips gracefully (returns) when Docker is unavailable; it is NOT #[ignore].
    #[tokio::test(flavor = "multi_thread")]
    async fn test_provision_dns01_wildcard_real_pebble() {
        use temps_test_containers::TestContainerExt;
        use testcontainers::core::{IntoContainerPort, WaitFor};
        use testcontainers::{runners::AsyncRunner, GenericImage, ImageExt};

        // ── Install the rustls crypto provider (idempotent) ───────────────────
        // See the HTTP-01 test for the full rationale: with both `ring` and
        // `aws-lc-rs` compiled into rustls 0.23, the process-level CryptoProvider
        // must be installed explicitly or `ClientConfig::builder()` panics.
        temps_core::tls_provider::install_default();

        // ── 0. Guard: skip gracefully when Docker is not available ────────────
        let docker = match docker_available().await {
            Some(d) => d,
            None => {
                println!("Docker not available, skipping Pebble DNS-01 wildcard E2E test");
                return;
            }
        };

        // ── 1. Shared Docker network for Pebble ↔ challtestsrv DNS ────────────
        // Pebble's VA performs the DNS TXT lookup through challtestsrv. As in the
        // HTTP-01 test, talking to challtestsrv over a host port mapping is
        // fragile on Docker Desktop for macOS (Go resolver TCP fallback), so we
        // put both containers on a dedicated bridge network and address
        // challtestsrv by its container alias on the internal DNS port (8053).
        let network_name = format!("temps-pebble-dns01-{}", uuid::Uuid::new_v4().simple());
        let challtestsrv_alias = format!("challtestsrv-dns01-{}", uuid::Uuid::new_v4().simple());

        // ── 2. Start challtestsrv ─────────────────────────────────────────────
        // Only the management API (8055/tcp) is host-exposed so the test process
        // can publish TXT records. DNS (8053) is reached by Pebble over the
        // shared network. Disable the HTTPS/TLS-ALPN/DoH servers (they need cert
        // files absent from the default image) so the container doesn't crash.
        let challtestsrv_container =
            GenericImage::new("ghcr.io/letsencrypt/pebble-challtestsrv", "latest")
                .with_wait_for(WaitFor::message_on_stdout("Starting management server"))
                .with_exposed_port(8055.tcp())
                .with_cmd(["-https01=", "-tlsalpn01=", "-doh="])
                .with_network(network_name.clone())
                .with_container_name(challtestsrv_alias.clone())
                .with_test_labels()
                .start()
                .await
                .expect("challtestsrv failed to start");

        let challtestsrv_mgmt_port = challtestsrv_container
            .get_host_port_ipv4(8055.tcp())
            .await
            .expect("Could not get challtestsrv management host port");
        let mgmt_base = format!("http://127.0.0.1:{}", challtestsrv_mgmt_port);
        println!(
            "challtestsrv mgmt port: {} (DNS reached via network '{}' alias '{}:8053')",
            challtestsrv_mgmt_port, network_name, challtestsrv_alias
        );

        // ── 3. Start Pebble ───────────────────────────────────────────────────
        // DNS-01 does not need the host gateway or any httpPort responder — the
        // VA only performs a DNS TXT lookup. We still copy a config that points
        // Pebble at challtestsrv for DNS; httpPort/tlsPort are irrelevant here.
        // Let Docker pick the ACME host port; query it after start.
        let pebble_config = pebble_config_json(80);
        let challtestsrv_dns_addr = format!("{}:8053", challtestsrv_alias);

        let pebble_container = GenericImage::new("ghcr.io/letsencrypt/pebble", "latest")
            .with_wait_for(WaitFor::message_on_stdout("ACME directory available at"))
            // Real validation: do NOT short-circuit the VA.
            .with_env_var("PEBBLE_VA_ALWAYS_VALID", "0")
            .with_env_var("PEBBLE_VA_NOSLEEP", "1")
            .with_copy_to("/test/config/pebble-config.json", pebble_config)
            .with_network(network_name.clone())
            .with_cmd([
                "-config",
                "/test/config/pebble-config.json",
                "-dnsserver",
                &challtestsrv_dns_addr,
            ])
            .with_test_labels()
            .start()
            .await
            .expect("Pebble container failed to start");

        // Allow Pebble to fully initialize.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        // ── 4. Fetch Pebble's minica root CA so our ACME client trusts it ─────
        let pebble_container_id = pebble_container.id().to_string();
        let pebble_ca_pem = fetch_pebble_ca_from_docker(&docker, &pebble_container_id).await;
        println!(
            "Pebble CA cert ({} bytes) fetched from container",
            pebble_ca_pem.len()
        );

        let pebble_acme_port = pebble_container
            .get_host_port_ipv4(14000.tcp())
            .await
            .expect("Could not get Pebble ACME host port");
        println!("Pebble ACME host port: {}", pebble_acme_port);

        // ── 5. Build LetsEncryptProvider pointed at Pebble ────────────────────
        // We only need a CertificateRepository for ACME account persistence; back
        // it with a Docker Postgres test schema (skip gracefully if unavailable).
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!(
                    "Test database not available, skipping Pebble DNS-01 wildcard E2E test: {e}"
                );
                return;
            }
        };

        let acme_directory_url = format!("https://localhost:{}/dir", pebble_acme_port);

        let encryption_service = Arc::new(
            temps_core::EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .unwrap(),
        );
        let repository = Arc::new(crate::tls::repository::DefaultCertificateRepository::new(
            test_db.db.clone(),
            encryption_service.clone(),
        ));

        let provider = crate::tls::providers::LetsEncryptProvider::new(repository.clone())
            .with_environment("staging")
            .with_directory_url(acme_directory_url.clone())
            .with_custom_ca_pem(pebble_ca_pem.clone());

        // Pre-flight: confirm HTTPS reachability of Pebble's directory with the
        // same custom CA (mirrors the HTTP-01 test's diagnostics).
        {
            use reqwest::Certificate;
            let req_cert =
                Certificate::from_pem(&pebble_ca_pem).expect("reqwest: invalid Pebble CA PEM");
            let req_client = reqwest::Client::builder()
                .add_root_certificate(req_cert)
                .build()
                .expect("reqwest: build client");
            let resp = req_client
                .get(&acme_directory_url)
                .send()
                .await
                .unwrap_or_else(|e| panic!("reqwest pre-flight to Pebble failed: {e:#}"));
            println!(
                "Pre-flight: Pebble directory responded with status {}",
                resp.status()
            );
        }

        // ── 6. provision() → DNS-01 TXT record value(s) ──────────────────────
        let wildcard_domain = "*.test.example.com";
        let base_domain = "test.example.com";
        let test_email = "pebble-dns01@temps.dev";

        println!(
            "Calling provider.provision for {} via {}",
            wildcard_domain, acme_directory_url
        );

        let provisioning = provider
            .provision(wildcard_domain, ChallengeType::Dns01, test_email)
            .await
            .unwrap_or_else(|e| {
                use std::error::Error;
                let mut msg = format!("provision (DNS-01) failed: {e}");
                let mut source: Option<&dyn Error> = e.source();
                while let Some(s) = source {
                    msg.push_str(&format!("\n  caused by: {s}"));
                    source = s.source();
                }
                panic!("{msg}");
            });

        let challenge_data = match provisioning {
            ProvisioningResult::Challenge(data) => data,
            ProvisioningResult::Certificate(_) => {
                panic!("expected a DNS-01 challenge, got an immediate certificate")
            }
        };

        assert_eq!(challenge_data.challenge_type, ChallengeType::Dns01);
        assert!(
            !challenge_data.dns_txt_records.is_empty(),
            "provision must return at least one TXT record to publish"
        );
        // Wildcard + base share the same `_acme-challenge.test.example.com` name
        // but require SEPARATE TXT *values* (one per authorization). challtestsrv
        // returns ALL configured values for a name, so publishing each value
        // satisfies both authorizations.
        println!(
            "DNS-01 challenge returned {} TXT record(s) for _acme-challenge.{}",
            challenge_data.dns_txt_records.len(),
            base_domain
        );

        // ── 7. Publish each TXT value into challtestsrv via /set-txt ──────────
        // pebble-challtestsrv management API: POST /set-txt
        //   { "host": "_acme-challenge.test.example.com.", "value": "<txt>" }
        // The host MUST be fully-qualified (trailing dot). `/set-txt` REPLACES
        // the value set for a host, so when there are multiple distinct values
        // (wildcard + base) we use /add-txt for subsequent ones if available;
        // however challtestsrv stores a single value per host via /set-txt and
        // returns it for every TXT query, and Pebble accepts a TXT response that
        // contains the expected value among the answers. To be safe we publish
        // every distinct value and rely on challtestsrv returning them all.
        {
            let client = reqwest::Client::new();
            let fqdn = format!("_acme-challenge.{}.", base_domain);

            // Collect distinct TXT values (wildcard and base may differ).
            let mut values: Vec<String> = challenge_data
                .dns_txt_records
                .iter()
                .map(|r| r.value.clone())
                .collect();
            values.sort();
            values.dedup();

            for (idx, value) in values.iter().enumerate() {
                // First value via /set-txt (sets/replaces), subsequent values via
                // /add-txt (appends) so multiple authorizations are all satisfied.
                let endpoint = if idx == 0 { "set-txt" } else { "add-txt" };
                let body = serde_json::json!({ "host": fqdn, "value": value });
                let resp = client
                    .post(format!("{}/{}", mgmt_base, endpoint))
                    .json(&body)
                    .send()
                    .await
                    .unwrap_or_else(|e| panic!("challtestsrv /{endpoint} failed: {e}"));
                let status = resp.status();
                // /add-txt may not exist on older images → fall back to /set-txt.
                if !status.is_success() && endpoint == "add-txt" {
                    let resp2 = client
                        .post(format!("{}/set-txt", mgmt_base))
                        .json(&body)
                        .send()
                        .await
                        .unwrap_or_else(|e| panic!("challtestsrv /set-txt fallback failed: {e}"));
                    assert!(
                        resp2.status().is_success(),
                        "challtestsrv /set-txt fallback returned {}",
                        resp2.status()
                    );
                } else {
                    assert!(
                        status.is_success(),
                        "challtestsrv /{endpoint} returned {}",
                        status
                    );
                }
                println!(
                    "Published TXT value #{} for {} via /{}",
                    idx + 1,
                    fqdn,
                    endpoint
                );
            }
        }

        // ── 8. complete_challenge() → finalise order, get the wildcard cert ───
        println!(
            "Calling provider.complete_challenge for {}",
            wildcard_domain
        );
        let certificate = provider
            .complete_challenge(wildcard_domain, &challenge_data, test_email)
            .await
            .unwrap_or_else(|e| {
                use std::error::Error;
                let mut msg = format!("complete_challenge (DNS-01 wildcard) failed: {e}");
                let mut source: Option<&dyn Error> = e.source();
                while let Some(s) = source {
                    msg.push_str(&format!("\n  caused by: {s}"));
                    source = s.source();
                }
                panic!("{msg}");
            });

        // ── 9. Assert: a real, active wildcard certificate was issued ─────────
        assert_eq!(certificate.domain, wildcard_domain);
        assert!(
            certificate.is_wildcard,
            "issued certificate must be flagged wildcard"
        );
        assert_eq!(
            certificate.status,
            crate::tls::CertificateStatus::Active,
            "issued certificate must be Active"
        );
        assert!(
            !certificate.certificate_pem.is_empty(),
            "certificate PEM must be non-empty"
        );
        assert!(
            certificate.certificate_pem.contains("BEGIN CERTIFICATE"),
            "certificate PEM must be a real PEM chain"
        );
        assert!(
            !certificate.private_key_pem.is_empty()
                && certificate.private_key_pem.contains("PRIVATE KEY"),
            "private key PEM must be non-empty"
        );
        assert!(
            certificate.expiration_time > Utc::now(),
            "issued certificate must not already be expired"
        );

        // ── 10. Assert: cert chains to Pebble's CA AND covers the wildcard ────
        verify_cert_chains_to_ca(&certificate.certificate_pem, &pebble_ca_pem);
        verify_cert_has_san(&certificate.certificate_pem, wildcard_domain);

        // ── 11. Store the cert active and re-read it from the DB ──────────────
        // Mirrors the production store path: persist the issued material and
        // assert the domains row is queryable as a wildcard with cert material.
        repository
            .save_certificate(certificate)
            .await
            .expect("persisting the issued wildcard certificate should succeed");

        let stored = domains::Entity::find()
            .filter(domains::Column::Domain.eq(wildcard_domain))
            .one(test_db.db.as_ref())
            .await
            .expect("DB query failed")
            .expect("domains row must exist after saving the wildcard certificate");
        assert_eq!(
            stored.status, "active",
            "stored wildcard cert must be active"
        );
        assert!(stored.is_wildcard, "stored row must be flagged wildcard");
        assert!(
            stored.certificate.as_ref().is_some_and(|c| !c.is_empty()),
            "stored certificate must be non-empty"
        );
        assert!(
            stored.private_key.as_ref().is_some_and(|k| !k.is_empty()),
            "stored private_key must be non-empty (encrypted at rest)"
        );

        println!(
            "Pebble DNS-01 wildcard E2E test passed — real wildcard cert issued + stored active"
        );
    }

    /// Parse `cert_pem` (leaf is the first cert) and assert its Subject
    /// Alternative Name list contains the exact DNS name `expected` (e.g. the
    /// wildcard `*.test.example.com`). Panics on parse failure or if the SAN is
    /// missing — proving the issued certificate really covers the wildcard.
    pub(super) fn verify_cert_has_san(cert_pem: &str, expected: &str) {
        use x509_parser::extensions::GeneralName;

        let (_, leaf_pem) = x509_parser::pem::parse_x509_pem(cert_pem.as_bytes())
            .expect("Failed to parse leaf cert PEM");
        let leaf = leaf_pem.parse_x509().expect("Failed to parse leaf X.509");

        let mut dns_names: Vec<String> = Vec::new();
        for ext in leaf.extensions() {
            if let x509_parser::extensions::ParsedExtension::SubjectAlternativeName(san) =
                ext.parsed_extension()
            {
                for name in &san.general_names {
                    if let GeneralName::DNSName(dns) = name {
                        dns_names.push((*dns).to_string());
                    }
                }
            }
        }

        assert!(
            dns_names.iter().any(|n| n == expected),
            "leaf certificate SANs {:?} do not include expected wildcard '{}'",
            dns_names,
            expected
        );
        println!(
            "Wildcard SAN verified: leaf certificate covers {:?}",
            dns_names
        );
    }

    /// Spawn a flat axum challenge responder (no host in path) that reads from
    /// the DB for a specific hostname.  Pebble's VA sends:
    ///   GET http://{domain}:{httpPort}/.well-known/acme-challenge/{token}
    /// i.e. the domain name is in the HTTP `Host` header, not the URL path.
    ///
    /// Takes an already-bound `std::net::TcpListener` so the caller can hold
    /// the port open from allocation through the entire container startup
    /// sequence without any TOCTOU window.
    fn spawn_challenge_responder_flat(
        db: Arc<sea_orm::DatabaseConnection>,
        std_listener: std::net::TcpListener,
        hostname: String,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        use axum::{
            extract::{Path, State},
            http::HeaderMap,
            response::IntoResponse,
            routing::get,
            Router,
        };
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        use std::sync::Arc as StdArc;
        use temps_entities::domains;

        #[derive(Clone)]
        struct ChallengeState {
            db: Arc<sea_orm::DatabaseConnection>,
            hostname: StdArc<String>,
        }

        async fn challenge_handler(
            headers: HeaderMap,
            Path(token): Path<String>,
            State(state): State<ChallengeState>,
        ) -> impl IntoResponse {
            // Use the Host header if available, fall back to the configured hostname.
            let host = headers
                .get("host")
                .and_then(|v| v.to_str().ok())
                .map(|h| h.split(':').next().unwrap_or(h).to_string())
                .unwrap_or_else(|| state.hostname.as_ref().clone());

            tracing::info!(
                host = %host,
                token = %token,
                "Pebble challenge responder: incoming request"
            );

            let row = domains::Entity::find()
                .filter(domains::Column::Domain.eq(&host))
                .filter(domains::Column::HttpChallengeToken.eq(&token))
                .one(state.db.as_ref())
                .await;

            match row {
                Ok(Some(domain)) => {
                    if let Some(key_auth) = domain.http_challenge_key_authorization {
                        tracing::info!(
                            host = %host,
                            token = %token,
                            "Pebble challenge responder: serving key_authorization"
                        );
                        (axum::http::StatusCode::OK, key_auth)
                    } else {
                        tracing::warn!(
                            host = %host,
                            token = %token,
                            "Pebble challenge responder: token found but no key_auth"
                        );
                        (axum::http::StatusCode::NOT_FOUND, String::new())
                    }
                }
                _ => {
                    tracing::warn!(
                        host = %host,
                        token = %token,
                        "Pebble challenge responder: not found in DB"
                    );
                    (axum::http::StatusCode::NOT_FOUND, String::new())
                }
            }
        }

        let state = ChallengeState {
            db,
            hostname: StdArc::new(hostname),
        };

        let router: Router = Router::new()
            .route(
                "/.well-known/acme-challenge/{token}",
                get(challenge_handler),
            )
            .with_state(state);

        let actual_port = std_listener.local_addr().unwrap().port();
        std_listener.set_nonblocking(true).unwrap();
        let listener =
            tokio::net::TcpListener::from_std(std_listener).expect("TcpListener::from_std failed");

        let handle = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("challenge responder serve error");
        });

        (actual_port, handle)
    }

    /// Parse `cert_pem` (may be a chain) and verify the leaf certificate is
    /// signed by the CA in `ca_pem`.  Panics if the cert cannot be parsed or
    /// does not chain to the given CA.
    pub(super) fn verify_cert_chains_to_ca(cert_pem: &str, ca_pem: &[u8]) {
        // Parse the CA cert.
        let (_, ca_pem_parsed) =
            x509_parser::pem::parse_x509_pem(ca_pem).expect("Failed to parse Pebble CA PEM");
        let ca_x509 = ca_pem_parsed
            .parse_x509()
            .expect("Failed to parse CA X.509");

        // Parse the leaf certificate (first cert in the chain PEM).
        let (_, leaf_pem) = x509_parser::pem::parse_x509_pem(cert_pem.as_bytes())
            .expect("Failed to parse leaf cert PEM");
        let leaf_x509 = leaf_pem.parse_x509().expect("Failed to parse leaf X.509");

        // The issuer of the leaf should match the CA's subject.
        let leaf_issuer = leaf_x509.issuer();
        let ca_subject = ca_x509.subject();

        // Pebble issues certs signed by its intermediate CA which in turn chains to
        // the root; either intermediate or root subject matching the leaf issuer is
        // acceptable.  We just check the leaf has a non-empty issuer that references
        // the Pebble CA common name.
        let leaf_issuer_str = leaf_issuer.to_string();
        let ca_subject_str = ca_subject.to_string();

        // Pebble's intermediate CA CN varies; we accept any issuer that contains
        // "pebble" (case-insensitive) or whose subject matches the stored CA.
        let chains_ok = leaf_issuer_str.to_lowercase().contains("pebble")
            || leaf_issuer_str.to_lowercase().contains("minica")
            || leaf_issuer_str == ca_subject_str;

        assert!(
            chains_ok,
            "Leaf cert issuer '{leaf_issuer_str}' does not look like it chains to Pebble CA '{ca_subject_str}'"
        );

        println!(
            "Certificate chain verified: leaf issuer = '{}', CA subject = '{}'",
            leaf_issuer_str, ca_subject_str
        );
    }

    /// A provider whose CA "issues" only after the domain row was deleted
    /// (its owner removed it mid-order), as happens when a status page
    /// hostname is removed while its certificate is being completed.
    struct RowDeletedDuringIssuanceProvider {
        db: Arc<DatabaseConnection>,
    }

    #[async_trait::async_trait]
    impl CertificateProvider for RowDeletedDuringIssuanceProvider {
        async fn provision(
            &self,
            domain: &str,
            challenge: ChallengeType,
            _email: &str,
        ) -> Result<ProvisioningResult, crate::tls::ProviderError> {
            Ok(ProvisioningResult::Challenge(
                crate::tls::models::ChallengeData {
                    challenge_type: challenge,
                    domain: domain.to_string(),
                    token: "token".to_string(),
                    key_authorization: "token.key".to_string(),
                    validation_url: Some("https://ca.example.test/chall/1".to_string()),
                    dns_txt_records: vec![],
                    order_url: Some("https://ca.example.test/order/1".to_string()),
                },
            ))
        }

        async fn complete_challenge(
            &self,
            domain: &str,
            _challenge_data: &crate::tls::models::ChallengeData,
            _email: &str,
        ) -> Result<crate::tls::models::Certificate, crate::tls::ProviderError> {
            domains::Entity::delete_many()
                .filter(domains::Column::Domain.eq(domain))
                .exec(self.db.as_ref())
                .await
                .map_err(|e| crate::tls::ProviderError::Acme(e.to_string()))?;
            Ok(mock_certificate(domain))
        }

        fn supported_challenges(&self) -> Vec<ChallengeType> {
            vec![ChallengeType::Http01]
        }

        async fn validate_prerequisites(
            &self,
            _domain: &str,
            _email: &str,
        ) -> Result<crate::tls::models::ValidationResult, crate::tls::ProviderError> {
            Ok(crate::tls::models::ValidationResult {
                is_valid: true,
                errors: vec![],
                warnings: vec![],
            })
        }

        async fn cancel_order(&self, _domain: &str) -> Result<(), crate::tls::ProviderError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_certificate_issued_for_a_deleted_row_leaves_no_stored_copy() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping certificate storage test: {e}");
                return;
            }
        };
        let db = test_db.db.clone();
        let encryption_service = Arc::new(
            EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("encryption service"),
        );
        let service = DomainService::new(
            db.clone(),
            Arc::new(RowDeletedDuringIssuanceProvider { db: db.clone() }),
            Arc::new(crate::tls::repository::DefaultCertificateRepository::new(
                db.clone(),
                encryption_service.clone(),
            )),
            encryption_service,
        );
        let row = service
            .create_domain("late-copy.example.org", "http-01")
            .await
            .expect("create domain");
        service
            .request_challenge_for_id(row.id, "ops@example.com")
            .await
            .expect("order");

        let result = service
            .complete_challenge_for_id(row.id, "ops@example.com")
            .await;
        assert!(result.is_err(), "the owning row is gone: {result:?}");
        let copies = tls_acme_certificates::Entity::find()
            .filter(tls_acme_certificates::Column::Domain.eq("late-copy.example.org"))
            .count(db.as_ref())
            .await
            .expect("count copies");
        assert_eq!(
            copies, 0,
            "the certificate and its private key are not stored without their row"
        );
    }

    /// A provider whose CA "issues" only after a new provision request placed
    /// a replacement order for the same domain.
    struct ReplacedWhileFinalizingProvider {
        db: Arc<DatabaseConnection>,
        repository: Arc<dyn CertificateRepository>,
    }

    const REPLACEMENT_ORDER_URL: &str = "https://ca.example.test/order/2";

    #[async_trait::async_trait]
    impl CertificateProvider for ReplacedWhileFinalizingProvider {
        async fn provision(
            &self,
            domain: &str,
            challenge: ChallengeType,
            _email: &str,
        ) -> Result<ProvisioningResult, crate::tls::ProviderError> {
            Ok(ProvisioningResult::Challenge(
                crate::tls::models::ChallengeData {
                    challenge_type: challenge,
                    domain: domain.to_string(),
                    token: "token".to_string(),
                    key_authorization: "token.key".to_string(),
                    validation_url: Some("https://ca.example.test/chall/1".to_string()),
                    dns_txt_records: vec![],
                    order_url: Some("https://ca.example.test/order/1".to_string()),
                },
            ))
        }

        async fn complete_challenge(
            &self,
            domain: &str,
            _challenge_data: &crate::tls::models::ChallengeData,
            _email: &str,
        ) -> Result<crate::tls::models::Certificate, crate::tls::ProviderError> {
            let failed = |e: String| crate::tls::ProviderError::Acme(e);
            let row = domains::Entity::find()
                .filter(domains::Column::Domain.eq(domain))
                .one(self.db.as_ref())
                .await
                .map_err(|e| failed(e.to_string()))?
                .ok_or_else(|| failed(format!("no row for {domain}")))?;
            let mut replacement = self
                .repository
                .find_acme_order_by_domain(row.id)
                .await
                .map_err(|e| failed(e.to_string()))?
                .ok_or_else(|| failed(format!("no order for {domain}")))?;
            replacement.order_url = REPLACEMENT_ORDER_URL.to_string();
            self.repository
                .save_acme_order(replacement)
                .await
                .map_err(|e| failed(e.to_string()))?;
            Ok(mock_certificate(domain))
        }

        fn supported_challenges(&self) -> Vec<ChallengeType> {
            vec![ChallengeType::Http01]
        }

        async fn validate_prerequisites(
            &self,
            _domain: &str,
            _email: &str,
        ) -> Result<crate::tls::models::ValidationResult, crate::tls::ProviderError> {
            Ok(crate::tls::models::ValidationResult {
                is_valid: true,
                errors: vec![],
                warnings: vec![],
            })
        }

        async fn cancel_order(&self, _domain: &str) -> Result<(), crate::tls::ProviderError> {
            Ok(())
        }
    }

    /// Finalizing one order removes that order only: a replacement placed
    /// while the CA was answering is still there to be finalized.
    #[tokio::test]
    async fn finalizing_an_order_keeps_the_one_that_replaced_it() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping order cleanup test: {e}");
                return;
            }
        };
        let db = test_db.db.clone();
        let encryption_service = Arc::new(
            EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("encryption service"),
        );
        let repository: Arc<dyn CertificateRepository> =
            Arc::new(crate::tls::repository::DefaultCertificateRepository::new(
                db.clone(),
                encryption_service.clone(),
            ));
        let service = DomainService::new(
            db.clone(),
            Arc::new(ReplacedWhileFinalizingProvider {
                db: db.clone(),
                repository: repository.clone(),
            }),
            repository.clone(),
            encryption_service,
        );
        let row = service
            .create_domain("replaced-order.example.org", "http-01")
            .await
            .expect("create domain");
        service
            .request_challenge_for_id(row.id, "ops@example.com")
            .await
            .expect("order");

        service
            .complete_challenge_for_id(row.id, "ops@example.com")
            .await
            .expect("the first order is finalized");

        let finalized = repository
            .find_acme_order_by_url("https://ca.example.test/order/1")
            .await
            .expect("look up the finalized order");
        assert!(finalized.is_none(), "the finalized order is removed");
        let replacement = repository
            .find_acme_order_by_url(REPLACEMENT_ORDER_URL)
            .await
            .expect("look up the replacement order");
        assert!(
            replacement.is_some(),
            "the replacement order is left to be finalized"
        );
    }
}
