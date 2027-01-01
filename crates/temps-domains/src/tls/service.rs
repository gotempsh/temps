// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use anyhow::Result;
use chrono::Utc;
use hickory_resolver::config::{
    LookupIpStrategy, ResolveHosts, ResolverConfig, ResolverOpts, CLOUDFLARE,
};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::Resolver;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::sync::{Arc, OnceLock};
use temps_core::AuditLogger;
use temps_monitoring::alarm_service::{AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};
use tracing::{error, info, warn};

use super::errors::{BuilderError, TlsError};
use super::models::*;
use super::providers::CertificateProvider;
use super::repository::CertificateRepository;

/// Type alias for the Tokio-based DNS resolver
type TokioResolver = Resolver<TokioRuntimeProvider>;

fn certificate_policy_due(
    expires_at: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
    renewal_days: i32,
    alert_days: i32,
    alerts_enabled: bool,
) -> (bool, bool) {
    // Instance preferences can contain any i32. Compare durations instead of
    // adding an unchecked window to a DateTime, which can overflow and stop
    // the entire renewal scheduler.
    let remaining = expires_at.signed_duration_since(now);
    (
        remaining <= chrono::Duration::days(i64::from(renewal_days)),
        alerts_enabled && remaining <= chrono::Duration::days(i64::from(alert_days)),
    )
}

/// The sandbox and port a preview hostname (`ws-<16 hex>-<port>.…`) names.
fn preview_of_hostname(hostname: &str) -> Option<(String, u16)> {
    let (label, _) = hostname.split_once('.')?;
    let (id, port) = label.strip_prefix("ws-")?.rsplit_once('-')?;
    let is_id = id.len() == 16 && id.chars().all(|c| c.is_ascii_hexdigit());
    let port = port.parse().ok().filter(|port| *port != 0)?;
    is_id.then(|| (format!("sbx_{}", id.to_ascii_lowercase()), port))
}

/// Even a large configured window must not immediately renew a fresh certificate.
/// Cap it at one third of the time browsers accept it for (renew after two
/// thirds elapsed).
fn certificate_renewal_window(cert: &Certificate, configured_days: i32) -> chrono::Duration {
    let accepted_until = cert.accepted_until();
    let configured = chrono::Duration::days(i64::from(configured_days));
    let issued = x509_parser::pem::parse_x509_pem(cert.certificate_pem.as_bytes())
        .ok()
        .and_then(|(_, pem)| {
            pem.parse_x509().ok().and_then(|x509| {
                chrono::DateTime::from_timestamp(x509.validity().not_before.timestamp(), 0)
            })
        })
        .or(cert.last_renewed);
    match issued {
        Some(issued) if issued < accepted_until => configured.min((accepted_until - issued) / 3),
        _ => configured,
    }
}

pub struct TlsService {
    repository: Arc<dyn CertificateRepository>,
    cert_provider: Arc<dyn CertificateProvider>,
    resolver: Arc<TokioResolver>,
    /// Set post-construction via `set_alarm_service` once all plugins have
    /// registered — `DomainsPlugin` registers before `MonitoringPlugin`, so
    /// `AlarmService` isn't available yet during `register_services`.
    alarm_service: OnceLock<Arc<AlarmService>>,
    config_service: Option<Arc<temps_config::ConfigService>>,
    db: Option<Arc<temps_database::DbConnection>>,
    /// Domain service used to drive the order-based ACME flow during background
    /// renewals. When present, HTTP-01 auto-renewals persist an `acme_orders` row
    /// (and set the domain to `challenge_requested`) so a renewal that fails to
    /// validate immediately is recoverable from the certificate management UI via
    /// the "Verify & finalize" action, instead of silently expiring.
    domain_service: Option<Arc<crate::DomainService>>,
    /// DNS provider service used to auto-publish the `_acme-challenge` TXT record
    /// during background DNS-01 renewals when the certificate's base domain has an
    /// `auto_manage`-enabled `dns_managed_domains` row. When absent, or when no
    /// provider manages the domain, DNS-01 renewals fall back to the manual
    /// "add this TXT record yourself" notification.
    dns_provider_service: Option<Arc<temps_dns::services::DnsProviderService>>,
    /// Fail-closed authorization gate for unattended DNS mutations. Human
    /// provider management is governed independently by API permissions.
    dns_automation_gate: Option<Arc<dyn temps_core::DnsAutomationGate>>,
    audit_logger: Option<Arc<dyn AuditLogger>>,
}

impl TlsService {
    pub fn new(
        repository: Arc<dyn CertificateRepository>,
        cert_provider: Arc<dyn CertificateProvider>,
    ) -> Result<Self, BuilderError> {
        // Create a cached DNS resolver
        let mut options = ResolverOpts::default();
        options.cache_size = 256;
        options.use_hosts_file = ResolveHosts::Never;
        options.edns0 = true;
        options.ip_strategy = LookupIpStrategy::Ipv4Only;
        options.try_tcp_on_error = true;

        // The config is static; building can still fail while loading the
        // resolver's TLS roots, so surface that instead of panicking.
        let resolver = Arc::new(
            Resolver::builder_with_config(
                ResolverConfig::udp_and_tcp(&CLOUDFLARE),
                TokioRuntimeProvider::default(),
            )
            .with_options(options)
            .build()
            .map_err(|e| BuilderError::DnsResolver {
                reason: e.to_string(),
            })?,
        );

        Ok(Self {
            repository,
            cert_provider,
            resolver,
            alarm_service: OnceLock::new(),
            config_service: None,
            db: None,
            domain_service: None,
            dns_provider_service: None,
            dns_automation_gate: None,
            audit_logger: None,
        })
    }

    /// Wire the `AlarmService` after construction. Idempotent — only the
    /// first call takes effect. Called from `DomainsPlugin::initialize_plugin_services`,
    /// which runs only after every plugin (including Monitoring) has finished
    /// `register_services`.
    pub fn set_alarm_service(&self, alarm_service: Arc<AlarmService>) {
        let _ = self.alarm_service.set(alarm_service);
    }

    pub fn with_config_service(mut self, config_service: Arc<temps_config::ConfigService>) -> Self {
        self.config_service = Some(config_service);
        self
    }

    pub fn with_db(mut self, db: Arc<temps_database::DbConnection>) -> Self {
        self.db = Some(db);
        self
    }

    pub fn with_dns_provider_service(
        mut self,
        dns_provider_service: Arc<temps_dns::services::DnsProviderService>,
    ) -> Self {
        self.dns_provider_service = Some(dns_provider_service);
        self
    }

    pub fn with_dns_automation_gate(
        mut self,
        dns_automation_gate: Arc<dyn temps_core::DnsAutomationGate>,
    ) -> Self {
        self.dns_automation_gate = Some(dns_automation_gate);
        self
    }

    pub fn with_audit_logger(mut self, audit_logger: Arc<dyn AuditLogger>) -> Self {
        self.audit_logger = Some(audit_logger);
        self
    }

    pub fn with_domain_service(mut self, domain_service: Arc<crate::DomainService>) -> Self {
        self.domain_service = Some(domain_service);
        self
    }

    // Certificate provisioning
    pub async fn provision_certificate(
        &self,
        domain: &str,
        email: &str,
    ) -> Result<Certificate, TlsError> {
        // An ACME account requires a real contact email. There is no fallback
        // (see `get_acme_email`): refuse to provision rather than register an
        // account with an empty/placeholder contact that Let's Encrypt rejects.
        if email.trim().is_empty() {
            return Err(TlsError::Configuration(format!(
                "no Let's Encrypt contact email configured; set letsencrypt.email before \
                 provisioning a certificate for {domain}"
            )));
        }

        // Wildcard domains require DNS-01 challenge
        if domain.starts_with("*.") {
            info!(
                "Provisioning wildcard certificate for domain: {} using DNS-01 challenge with email: {}",
                domain, email
            );
            return self.initiate_dns_challenge(domain, email).await;
        }

        info!(
            "Provisioning certificate for domain: {} using HTTP-01 challenge with email: {}",
            domain, email
        );
        self.initiate_http_challenge(domain, email).await
    }

    async fn initiate_http_challenge(
        &self,
        domain: &str,
        email: &str,
    ) -> Result<Certificate, TlsError> {
        info!(
            "Initiating HTTP-01 challenge for {} with email: {}",
            domain, email
        );

        match self
            .cert_provider
            .provision(domain, ChallengeType::Http01, email)
            .await?
        {
            ProvisioningResult::Challenge(challenge_data) => {
                // Save challenge data for the HTTP server to serve
                let http_challenge = HttpChallengeData {
                    domain: domain.to_string(),
                    token: challenge_data.token.clone(),
                    key_authorization: challenge_data.key_authorization.clone(),
                    validation_url: challenge_data.validation_url.clone(),
                    order_url: challenge_data.order_url.clone(),
                    created_at: Utc::now(),
                };

                self.repository.save_http_challenge(http_challenge).await?;

                info!("HTTP-01 challenge saved for domain: {}. Challenge will be served at /.well-known/acme-challenge/{}",
                      domain, challenge_data.token);

                // The challenge is now ready to be validated by the ACME server
                // It will access /.well-known/acme-challenge/{token} and expect key_authorization
                Err(TlsError::ManualActionRequired(format!(
                    "HTTP-01 challenge initiated for {}. The challenge token is available at /.well-known/acme-challenge/{}",
                    domain, challenge_data.token
                )))
            }
            ProvisioningResult::Certificate(cert) => {
                let saved_cert = self.repository.save_certificate(cert).await?;
                info!("Certificate immediately available for {}", domain);
                Ok(saved_cert)
            }
        }
    }

    async fn initiate_dns_challenge(
        &self,
        domain: &str,
        email: &str,
    ) -> Result<Certificate, TlsError> {
        info!(
            "Initiating DNS-01 challenge for {} with email: {}",
            domain, email
        );

        match self
            .cert_provider
            .provision(domain, ChallengeType::Dns01, email)
            .await?
        {
            ProvisioningResult::Challenge(challenge_data) => {
                // For DNS-01, user needs to add TXT records manually
                let txt_records_info = challenge_data
                    .dns_txt_records
                    .iter()
                    .map(|r| format!("{} = {}", r.name, r.value))
                    .collect::<Vec<_>>()
                    .join(", ");

                info!(
                    "DNS-01 challenge initiated for domain: {}. Add TXT record(s): {}",
                    domain, txt_records_info
                );

                // Save the challenge data to the database for later completion
                // We store it as an HTTP challenge record for simplicity, but it's a DNS challenge
                let dns_challenge = HttpChallengeData {
                    domain: domain.to_string(),
                    token: challenge_data.token.clone(),
                    key_authorization: challenge_data.key_authorization.clone(),
                    validation_url: challenge_data.validation_url.clone(),
                    order_url: challenge_data.order_url.clone(),
                    created_at: Utc::now(),
                };

                self.repository.save_http_challenge(dns_challenge).await?;

                // Return an error indicating manual action is required
                Err(TlsError::ManualActionRequired(format!(
                    "DNS-01 challenge initiated for {}. Add TXT record(s): {}",
                    domain, txt_records_info
                )))
            }
            ProvisioningResult::Certificate(cert) => {
                let saved_cert = self.repository.save_certificate(cert).await?;
                info!("Certificate immediately available for {}", domain);
                Ok(saved_cert)
            }
        }
    }

    pub async fn complete_http_challenge(
        &self,
        domain: &str,
        email: &str,
    ) -> Result<Certificate, TlsError> {
        info!(
            "Completing HTTP-01 challenge for {} with email: {}",
            domain, email
        );

        let challenge_data = self
            .repository
            .find_http_challenge(domain)
            .await?
            .ok_or_else(|| TlsError::NotFound(format!("No HTTP challenge found for {}", domain)))?;

        // Complete the challenge
        let challenge = ChallengeData {
            challenge_type: ChallengeType::Http01,
            domain: domain.to_string(),
            token: challenge_data.token,
            key_authorization: challenge_data.key_authorization,
            validation_url: challenge_data.validation_url,
            dns_txt_records: vec![],
            order_url: challenge_data.order_url,
        };

        let cert = self
            .cert_provider
            .complete_challenge(domain, &challenge, email)
            .await?;
        let saved_cert = self.repository.save_certificate(cert).await?;

        // Clean up challenge data
        self.repository.delete_http_challenge(domain).await?;

        info!("HTTP-01 challenge completed for {}", domain);
        Ok(saved_cert)
    }

    // Certificate retrieval
    pub async fn get_certificate(&self, domain: &str) -> Result<Option<Certificate>, TlsError> {
        self.repository
            .find_certificate(domain)
            .await
            .map_err(Into::into)
    }

    pub async fn get_certificate_for_sni(
        &self,
        sni: &str,
    ) -> Result<
        Option<(
            Vec<CertificateDer<'static>>,
            PrivateKeyDer<'static>,
            String,
            String,
        )>,
        TlsError,
    > {
        match self.repository.find_certificate_for_sni(sni).await? {
            Some(cert) if !cert.certificate_pem.is_empty() && !cert.private_key_pem.is_empty() => {
                let cert_chain = load_certs(cert.certificate_pem.as_bytes())?;
                let private_key = load_private_key(cert.private_key_pem.as_bytes())?;
                Ok(Some((
                    cert_chain,
                    private_key,
                    cert.certificate_pem,
                    cert.private_key_pem,
                )))
            }
            _ => Ok(None),
        }
    }

    pub async fn list_certificates(
        &self,
        filter: CertificateFilter,
    ) -> Result<Vec<Certificate>, TlsError> {
        self.repository
            .list_certificates(filter)
            .await
            .map_err(Into::into)
    }

    // Certificate renewal
    pub async fn needs_renewal(&self, domain: &str) -> Result<bool, TlsError> {
        match self.repository.find_certificate(domain).await? {
            Some(cert) => Ok(cert.needs_renewal()),
            None => Ok(true), // No certificate means it needs to be provisioned
        }
    }

    pub async fn renew_certificate(
        &self,
        domain: &str,
        email: &str,
    ) -> Result<Certificate, TlsError> {
        info!(
            "Renewing certificate for domain: {} with email: {}",
            domain, email
        );
        self.provision_certificate(domain, email).await
    }

    pub async fn renew_expiring_certificates(&self, email: &str) -> Result<(), TlsError> {
        let expiring = self.repository.find_expiring_certificates(30).await?;
        let mut errors = Vec::new();

        for cert in expiring {
            if let Err(e) = self.renew_certificate(&cert.domain, email).await {
                error!("Failed to renew certificate for {}: {}", cert.domain, e);
                errors.push(format!("{}: {}", cert.domain, e));
            }
        }

        if !errors.is_empty() {
            return Err(TlsError::Operation(format!(
                "Failed to renew certificates: {}",
                errors.join(", ")
            )));
        }

        Ok(())
    }

    /// Check and automatically renew expiring certificates
    /// - HTTP-01 certificates: Auto-renew
    /// - DNS-01 certificates: Auto-renew with a managing provider, otherwise alert.
    ///
    /// The argument is the renewal default; saved per-domain windows override it.
    /// Expiry alerts independently use instance preferences and domain overrides.
    pub async fn check_and_renew_certificates(
        &self,
        renewal_threshold_days: i32,
    ) -> Result<RenewalReport, TlsError> {
        let (report, _) = self.check(renewal_threshold_days, false).await?;
        Ok(report)
    }

    /// The certificates in `batch` that were issued for the preview of a
    /// sandbox destroyed since. Nothing answers at those names again (an id is
    /// never reused), so renewing one spends the certificate authority's
    /// limit, and an alert about one asks for something nobody can use.
    ///
    /// A certificate belongs here only when Temps itself allowed that port
    /// (`sandbox_preview_hosts`) and its name is the preview's own, on the
    /// domain previews use now. Another domain may have a name that looks the
    /// same. A failed read skips none of them.
    async fn destroyed_preview_certificates(
        &self,
        batch: &[Certificate],
    ) -> std::collections::HashSet<i32> {
        use sea_orm::{
            ColumnTrait, EntityTrait, JoinType, QueryFilter, QuerySelect, RelationTrait,
        };
        use temps_entities::{sandbox_preview_hosts as hosts, sandboxes};

        let mut previews: Vec<(&Certificate, String, u16)> = batch
            .iter()
            .filter_map(|cert| {
                let (public_id, port) = preview_of_hostname(&cert.domain)?;
                Some((cert, public_id, port))
            })
            .collect();
        let (false, Some(db), Some(config)) = (previews.is_empty(), &self.db, &self.config_service)
        else {
            return Default::default();
        };
        let base = match config.get_settings().await {
            Ok(settings) => temps_core::public_hostname::base_domain(&settings.preview_domain),
            Err(error) => {
                warn!(
                    %error,
                    previews = previews.len(),
                    "Could not read the preview domain; renewing the certificates of destroyed \
                     sandboxes as usual"
                );
                return Default::default();
            }
        };
        previews.retain(|(cert, id, port)| {
            temps_core::public_hostname::sandbox_preview_hostname(id, *port, &base)
                .eq_ignore_ascii_case(&cert.domain)
        });
        let destroyed: Result<Vec<(String, i32)>, _> = hosts::Entity::find()
            .select_only()
            .column(sandboxes::Column::PublicId)
            .column(hosts::Column::Port)
            .join(JoinType::InnerJoin, hosts::Relation::Sandbox.def())
            .filter(sandboxes::Column::Status.eq("destroyed"))
            .filter(sandboxes::Column::PublicId.is_in(previews.iter().map(|(_, id, _)| id)))
            .into_tuple()
            .all(db.as_ref())
            .await;
        match destroyed {
            Ok(destroyed) => previews
                .into_iter()
                .filter(|(_, id, port)| {
                    destroyed
                        .iter()
                        .any(|(i, p)| i == id && *p == i32::from(*port))
                })
                .map(|(cert, _, _)| cert.id)
                .collect(),
            Err(error) => {
                warn!(
                    %error,
                    previews = previews.len(),
                    "Could not check which preview certificates belong to destroyed sandboxes; \
                     renewing them as usual"
                );
                Default::default()
            }
        }
    }

    /// The check, or with `only_lost_keys` the part of it for certificates that
    /// cannot be served. Also returns whether replacing one of those failed.
    async fn check(
        &self,
        renewal_threshold_days: i32,
        only_lost_keys: bool,
    ) -> Result<(RenewalReport, bool), TlsError> {
        // Read instance preferences once per cycle. A read failure must not silently
        // replace configured alert choices with defaults.
        let preferences = if let Some(db) = &self.db {
            match temps_notifications::NotificationPreferencesService::new(db.clone())
                .get_preferences()
                .await
            {
                Ok(preferences) => preferences,
                Err(error) => {
                    error!("Failed to load certificate alert preferences; renewals continue with inherited expiry alerts suppressed: {error}");
                    temps_notifications::NotificationPreferences {
                        ssl_expiration_enabled: false,
                        ..Default::default()
                    }
                }
            }
        } else {
            temps_notifications::NotificationPreferences::default()
        };
        let mut report = RenewalReport {
            renewed_verification_methods: Vec::new(),
            total_checked: 0,
            auto_renewed: Vec::new(),
            renewal_failed: Vec::new(),
            manual_action_needed: Vec::new(),
        };

        let mut lost_key_failed = false;
        let mut after_id = -1;
        loop {
            let batch = self
                .repository
                .expiring_certificate_page(
                    if self.db.is_some() {
                        90
                    } else {
                        renewal_threshold_days
                    },
                    after_id,
                )
                .await?;
            if batch.is_empty() {
                break;
            }
            after_id = batch.iter().map(|cert| cert.id).max().unwrap_or(after_id);
            report.total_checked += batch.len();
            let policies = if let Some(db) = &self.db {
                use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
                use temps_entities::domain_certificate_settings as policy;
                policy::Entity::find()
                    .filter(policy::Column::DomainId.is_in(batch.iter().map(|c| c.id)))
                    .all(db.as_ref())
                    .await
                    .map_err(|e| {
                        TlsError::Operation(format!(
                            "Failed to load certificate renewal policies: {e}"
                        ))
                    })?
                    .into_iter()
                    .map(|p| (p.domain_id, p))
                    .collect::<std::collections::HashMap<_, _>>()
            } else {
                std::collections::HashMap::new()
            };
            let unused = self.destroyed_preview_certificates(&batch).await;
            let due = batch
                .iter()
                .filter(|cert| !unused.contains(&cert.id))
                .filter(|cert| !only_lost_keys || cert.has_lost_its_key());
            for stored_cert in due {
                let mut cert = stored_cert.clone();
                let policy = policies.get(&cert.id);
                if let Some(policy) = policy.filter(|_| cert.verification_method != "manual") {
                    cert.verification_method = policy.challenge_type.clone();
                }
                let renewal_days = policy.map_or(renewal_threshold_days, |p| p.renewal_days);
                let alert_days = policy
                    .and_then(|p| p.alert_days)
                    .unwrap_or(preferences.ssl_days_before_expiration);
                let alerts_enabled = policy
                    .and_then(|p| p.alerts_enabled)
                    .unwrap_or(preferences.ssl_expiration_enabled);
                let now = Utc::now();
                // Browsers can stop accepting a certificate before it expires.
                let accepted_until = cert.accepted_until();
                // One without its private key cannot be served, however long it
                // is valid.
                let has_no_key = cert.has_lost_its_key();
                let failed_before = report.renewal_failed.len();
                let (renew_due, alert_due) = certificate_policy_due(
                    accepted_until,
                    now,
                    renewal_days,
                    alert_days,
                    alerts_enabled,
                );
                let automatic_renewal_due = has_no_key
                    || accepted_until.signed_duration_since(now)
                        <= certificate_renewal_window(&cert, renewal_days);
                if !renew_due && !has_no_key {
                    if alert_due {
                        self.send_manual_renewal_notification(&cert).await;
                    }
                    continue;
                }

                // ADR-041 §7a step (a): map known aliases to correct dispatch paths.
                //
                // `generate_certificate_from_order` hardcoded `"acme"` on every cert it
                // produced, and `save_certificate`'s upsert included VerificationMethod,
                // so every provision/renewal could overwrite a correctly-set `"http-01"`
                // row with `"acme"`. Those rows were silently never renewed.
                //
                // "acme" and "http" → HTTP-01 renewal (the challenge type for every
                //   non-DNS issuance before step (b) of §7a landed).
                // "manual" → manual-renewal notification (an actionable "renew this
                //   yourself" prompt, NOT TlsRenewalFailed — the cert was deliberately
                //   not ACME-issued and the operator knows it).
                //
                // After step (b)'s backfill migration these aliases will no longer appear
                // in the database; step (c) (shipped after that migration) makes a truly
                // unknown value produce a RenewalFailure + Critical alarm. For now, an
                // unrecognized value continues to warn so it is visible in logs without
                // triggering false alarms on instances that have not yet run the backfill.
                let effective_method = match cert.verification_method.as_str() {
                    "http-01" | "acme" | "http" => "http-01",
                    "dns-01" => "dns-01",
                    "manual" => "manual",
                    other => {
                        warn!(
                            domain = %cert.domain,
                            verification_method = %other,
                            "Unknown verification method — certificate will not be renewed until \
                             the method is corrected. Run the ADR-041 backfill migration to map \
                             known aliases to http-01."
                        );
                        continue;
                    }
                };

                match effective_method {
                    "http-01" => {
                        if automatic_renewal_due {
                            self.handle_http01_renewal(&cert, &mut report).await;
                        } else if alert_due {
                            self.send_manual_renewal_notification(&cert).await;
                        }
                    }
                    "dns-01" => {
                        self.handle_dns01_notification(
                            &cert,
                            &mut report,
                            alert_due || has_no_key,
                            automatic_renewal_due,
                        )
                        .await;
                    }
                    "manual" if alert_due || has_no_key => {
                        // Manual-renewal notification: TlsCertExpiring (escalating to
                        // Critical inside 7 days), not TlsRenewalFailed. The certificate
                        // was not ACME-issued; the operator must renew it themselves.
                        self.send_manual_renewal_notification(&cert).await;
                        report.manual_action_needed.push(ManualRenewalNeeded {
                            domain: cert.domain.clone(),
                            expires_at: accepted_until,
                            days_remaining: (accepted_until - now).num_days(),
                        });
                    }
                    "manual" => {}
                    _ => unreachable!("matched from a fixed set above"),
                }
                lost_key_failed |= has_no_key && report.renewal_failed.len() > failed_before;
            }
        }

        // Send summary notification
        self.send_renewal_summary(&report).await;

        Ok((report, lost_key_failed))
    }

    /// Get the ACME contact email from `letsencrypt.email` settings.
    ///
    /// `letsencrypt.email` is the single source of truth — there is NO fallback
    /// to the first user's email or a placeholder address. Those fallbacks
    /// produced invalid ACME contacts (e.g. the `system@localhost` system user),
    /// which Let's Encrypt rejects, so issuance failed silently. Returns empty
    /// when no email is configured; callers must treat empty as "no contact
    /// configured" and skip/abort issuance rather than provision with a bogus
    /// address.
    async fn get_acme_email(&self) -> String {
        if let Some(config_service) = &self.config_service {
            if let Ok(settings) = config_service.get_settings().await {
                if let Some(email) = settings.letsencrypt.email {
                    let email = email.trim().to_string();
                    if !email.is_empty() {
                        return email;
                    }
                }
            }
        }

        String::new()
    }

    async fn handle_http01_renewal(&self, cert: &Certificate, report: &mut RenewalReport) {
        let days_remaining = cert.days_until_expiry();
        info!(
            "🔄 Auto-renewing HTTP-01 certificate for {} (status={:?}, expires in {} days)",
            cert.domain, cert.status, days_remaining
        );

        let email = self.get_acme_email().await;

        // Prefer the order-based flow so a renewal that doesn't validate immediately
        // leaves a recoverable ACME order in the UI (see `domain_service` field docs).
        // Fall back to the legacy http_challenges path only when no DomainService is
        // wired in (e.g. unit tests that construct TlsService directly).
        if let Some(domain_service) = self.domain_service.clone() {
            self.handle_http01_renewal_order_based(cert, &email, &domain_service, report)
                .await;
            return;
        }

        // Step 1: Initiate the ACME order and HTTP-01 challenge
        // provision_certificate returns ManualActionRequired error when challenge is initiated,
        // which is expected behavior for the provisioning step
        match self.provision_certificate(&cert.domain, &email).await {
            Ok(_new_cert) => {
                // Certificate was immediately available (shouldn't happen for renewals, but handle it)
                info!("✅ Successfully renewed certificate for {}", cert.domain);
                report.auto_renewed.push(cert.domain.clone());
                report
                    .renewed_verification_methods
                    .push(cert.verification_method.clone());
                return;
            }
            Err(TlsError::ManualActionRequired(_)) => {
                // This is expected - challenge has been initiated and saved
                info!(
                    "HTTP-01 challenge initiated for {}, waiting for validation...",
                    cert.domain
                );
            }
            Err(e) => {
                error!("❌ Failed to initiate renewal for {}: {}", cert.domain, e);
                report.renewal_failed.push(RenewalFailure {
                    domain: cert.domain.clone(),
                    error: e.to_string(),
                    verification_method: cert.verification_method.clone(),
                });
                self.send_renewal_failure_notification(
                    &cert.domain,
                    &e.to_string(),
                    &cert.verification_method,
                )
                .await;
                return;
            }
        }

        // Step 2: Wait for the ACME server to validate the challenge
        // The proxy automatically serves the challenge token at /.well-known/acme-challenge/{token}
        // Let's Encrypt typically validates within a few seconds
        info!(
            "Waiting for Let's Encrypt to validate HTTP-01 challenge for {}...",
            cert.domain
        );
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        // Step 3: Complete the challenge and obtain the certificate
        match self.complete_http_challenge(&cert.domain, &email).await {
            Ok(_new_cert) => {
                info!("✅ Successfully renewed certificate for {}", cert.domain);
                report.auto_renewed.push(cert.domain.clone());
                report
                    .renewed_verification_methods
                    .push(cert.verification_method.clone());
            }
            Err(e) => {
                error!("❌ Failed to complete renewal for {}: {}", cert.domain, e);
                report.renewal_failed.push(RenewalFailure {
                    domain: cert.domain.clone(),
                    error: e.to_string(),
                    verification_method: cert.verification_method.clone(),
                });
                self.send_renewal_failure_notification(
                    &cert.domain,
                    &e.to_string(),
                    &cert.verification_method,
                )
                .await;
            }
        }
    }

    /// Whether renewing `cert` ended with `error` only because someone else
    /// got there first since the scheduler read it: another certificate is
    /// installed, or a newer order replaced the renewal's. Nothing failed
    /// then, and nobody needs to act.
    async fn renewal_overtaken(
        domain_service: &Arc<crate::DomainService>,
        cert: &Certificate,
        error: &crate::DomainServiceError,
    ) -> bool {
        let overtaken = matches!(
            error,
            crate::DomainServiceError::NewerCertificateKept { .. }
                | crate::DomainServiceError::NewerOrderKept { .. }
                | crate::DomainServiceError::OrderReplaced { .. }
        ) || domain_service.replaced_since(cert).await;
        if overtaken {
            info!(
                "Renewal of {} (domain ID {}) left as it is: {}",
                cert.domain, cert.id, error
            );
        }
        overtaken
    }

    /// Order-based HTTP-01 auto-renewal. Mirrors the manual `renew_domain` handler:
    /// `request_challenge` creates and persists a fresh ACME order (so the UI can act on
    /// it), then `complete_challenge` accepts the challenge and finalizes. The proxy
    /// already serves the HTTP-01 token, so no user action is required for the happy path.
    /// On failure the order is left in place for a later manual "Verify & finalize" retry.
    async fn handle_http01_renewal_order_based(
        &self,
        cert: &Certificate,
        email: &str,
        domain_service: &Arc<crate::DomainService>,
        report: &mut RenewalReport,
    ) {
        // Step 1: Persist a new ACME order while keeping any usable certificate active.
        let challenge = match domain_service
            .request_renewal(cert, email, ChallengeType::Http01)
            .await
        {
            Ok(challenge) => challenge,
            Err(e) if Self::renewal_overtaken(domain_service, cert, &e).await => return,
            Err(e) => {
                error!("❌ Failed to initiate renewal for {}: {}", cert.domain, e);
                report.renewal_failed.push(RenewalFailure {
                    domain: cert.domain.clone(),
                    error: e.to_string(),
                    verification_method: cert.verification_method.clone(),
                });
                self.send_renewal_failure_notification(
                    &cert.domain,
                    &e.to_string(),
                    &cert.verification_method,
                )
                .await;
                return;
            }
        };

        // A cached/valid authorization can yield a certificate immediately.
        if challenge.status == "completed" {
            info!("✅ Successfully renewed certificate for {}", cert.domain);
            report.auto_renewed.push(cert.domain.clone());
            report
                .renewed_verification_methods
                .push(cert.verification_method.clone());
            return;
        }

        // Step 2: Give Let's Encrypt a moment to validate the served HTTP-01 token.
        info!(
            "Waiting for Let's Encrypt to validate HTTP-01 challenge for {}...",
            cert.domain
        );
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        // Step 3: Accept the challenge and finalize the persisted order.
        match domain_service
            .complete_renewal(cert, &challenge, email)
            .await
        {
            Err(e) if Self::renewal_overtaken(domain_service, cert, &e).await => {}
            Ok(_renewed) => {
                info!("✅ Successfully renewed certificate for {}", cert.domain);
                report.auto_renewed.push(cert.domain.clone());
                report
                    .renewed_verification_methods
                    .push(cert.verification_method.clone());
            }
            Err(e) => {
                // The order remains persisted (pending) and recoverable from the UI.
                error!(
                    "❌ Failed to complete renewal for {} (order left pending for manual retry): {}",
                    cert.domain, e
                );
                report.renewal_failed.push(RenewalFailure {
                    domain: cert.domain.clone(),
                    error: e.to_string(),
                    verification_method: cert.verification_method.clone(),
                });
                self.send_renewal_failure_notification(
                    &cert.domain,
                    &e.to_string(),
                    &cert.verification_method,
                )
                .await;
            }
        }
    }

    /// DNS-01 certificates auto-renew when a DNS provider manages the domain's zone
    /// (`dns_managed_domains.auto_manage = true`); otherwise they fall back to the
    /// "add this TXT record yourself" manual notification.
    async fn handle_dns01_notification(
        &self,
        cert: &Certificate,
        report: &mut RenewalReport,
        alert_due: bool,
        automatic_renewal_due: bool,
    ) {
        if let (true, Some(domain_service), Some(dns_provider_service)) = (
            automatic_renewal_due,
            self.domain_service.clone(),
            self.dns_provider_service.clone(),
        ) {
            if self
                .try_dns01_renewal_with_provider(
                    cert,
                    &domain_service,
                    &dns_provider_service,
                    report,
                )
                .await
            {
                return;
            }
        }

        if !alert_due {
            return;
        }
        let accepted_until = cert.accepted_until();
        let days_remaining = (accepted_until - Utc::now()).num_days();

        info!(
            "⚠️  DNS-01 certificate for {} needs manual renewal (accepted for {} more days)",
            cert.domain, days_remaining
        );

        report.manual_action_needed.push(ManualRenewalNeeded {
            domain: cert.domain.clone(),
            expires_at: accepted_until,
            days_remaining,
        });

        // Send notification to user
        self.send_manual_renewal_notification(cert).await;
    }

    /// DNS-01 auto-renewal through the DNS provider whose verified,
    /// `auto_manage` zone covers the certificate's domain
    /// (`DomainService::renew_dns01_through_provider`): a fresh ACME order,
    /// its `_acme-challenge` TXT record(s) published through the provider,
    /// a wait until public resolvers see them, validation, then the records
    /// removed again. The automation gate authorizes each unattended change.
    ///
    /// Returns `true` once the attempt ran (success or failure is recorded on
    /// `report`) so the caller does not also send the manual-renewal
    /// notification. Returns `false` when no provider can be used (none
    /// covers the zone, the policy refused, the credentials are unusable):
    /// the reason is on the domain's renewal timeline and the caller falls
    /// back to the manual flow.
    async fn try_dns01_renewal_with_provider(
        &self,
        cert: &Certificate,
        domain_service: &Arc<crate::DomainService>,
        dns_provider_service: &Arc<temps_dns::services::DnsProviderService>,
        report: &mut RenewalReport,
    ) -> bool {
        let email = self.get_acme_email().await;
        let automation = crate::Dns01Automation {
            providers: dns_provider_service.as_ref(),
            policy: crate::Dns01Policy::Unattended(self.dns_automation_gate.as_deref()),
            audit: self.audit_logger.as_deref(),
            report_telemetry: false,
        };
        match domain_service
            .renew_dns01_through_provider(cert, &email, &automation)
            .await
        {
            Err(e) if Self::renewal_overtaken(domain_service, cert, &e).await => true,
            Ok(crate::Dns01Outcome::Issued) => {
                info!("✅ Successfully renewed certificate for {}", cert.domain);
                report.auto_renewed.push(cert.domain.clone());
                report
                    .renewed_verification_methods
                    .push(cert.verification_method.clone());
                true
            }
            Ok(crate::Dns01Outcome::Manual(reason)) => {
                info!(
                    "DNS-01 certificate for {} cannot renew through a DNS provider: {}",
                    cert.domain, reason
                );
                false
            }
            Err(e) => {
                error!("❌ DNS-01 renewal for {} failed: {}", cert.domain, e);
                report.renewal_failed.push(RenewalFailure {
                    domain: cert.domain.clone(),
                    error: e.to_string(),
                    verification_method: cert.verification_method.clone(),
                });
                self.send_renewal_failure_notification(
                    &cert.domain,
                    &e.to_string(),
                    &cert.verification_method,
                )
                .await;
                true
            }
        }
    }

    async fn send_renewal_summary(&self, report: &RenewalReport) {
        if report.total_checked == 0 {
            return;
        }

        let Some(alarm_service) = self.alarm_service.get() else {
            return;
        };

        // Only fire an alarm when the cycle produced something actionable —
        // an all-green summary isn't worth persisting as an alarm.
        if report.renewal_failed.is_empty() && report.manual_action_needed.is_empty() {
            return;
        }

        let mut message = format!(
            "Certificate Renewal Report\n\nTotal Checked: {}\n",
            report.total_checked
        );

        if !report.auto_renewed.is_empty() {
            message.push_str(&format!(
                "\n✅ Auto-Renewed ({}):\n",
                report.auto_renewed.len()
            ));
            for domain in &report.auto_renewed {
                message.push_str(&format!("  • {}\n", domain));
            }
        }

        if !report.renewal_failed.is_empty() {
            message.push_str(&format!(
                "\n❌ Renewal Failed ({}):\n",
                report.renewal_failed.len()
            ));
            for failure in &report.renewal_failed {
                message.push_str(&format!("  • {}: {}\n", failure.domain, failure.error));
            }
        }

        if !report.manual_action_needed.is_empty() {
            message.push_str(&format!(
                "\n⚠️  Manual Renewal Needed ({}):\n",
                report.manual_action_needed.len()
            ));
            for manual in &report.manual_action_needed {
                message.push_str(&format!("  • {} ({})\n", manual.domain, manual.deadline()));
            }
        }

        // Renewal cycles run on a schedule shared across every domain on the
        // host, so this fires as a single system-wide alarm (no per-domain
        // scope column exists on `alarms`) — same known limitation as the
        // disk-space monitor's cooldown bucket.
        let request = FireAlarmRequest {
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::TlsRenewalFailed,
            severity: if report.renewal_failed.is_empty() {
                AlarmSeverity::Warning
            } else {
                AlarmSeverity::Critical
            },
            title: "Certificate Renewal Report".to_string(),
            message,
            metadata: Some(serde_json::json!({
                "auto_renewed": report.auto_renewed.len(),
                "failed": report.renewal_failed.len(),
                "manual_needed": report.manual_action_needed.len(),
            })),
        };

        match alarm_service.fire_alarm(request).await {
            Ok(_) => {}
            Err(e) => error!("Failed to fire renewal summary alarm: {}", e),
        }
    }

    async fn send_renewal_failure_notification(
        &self,
        domain: &str,
        error: &str,
        verification_method: &str,
    ) {
        let Some(alarm_service) = self.alarm_service.get() else {
            return;
        };

        let request = FireAlarmRequest {
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::TlsRenewalFailed,
            severity: AlarmSeverity::Critical,
            title: format!("Certificate Renewal Failed: {}", domain),
            message: format!(
                "Failed to automatically renew certificate for {}.\n\nError: {}\n\nPlease renew this certificate manually in the Temps dashboard.",
                domain, error
            ),
            metadata: Some(serde_json::json!({
                "domain": domain,
                "error": error,
                "verification_method": verification_method,
            })),
        };

        if let Err(e) = alarm_service.fire_alarm(request).await {
            error!("Failed to fire renewal failure alarm: {}", e);
        }
    }

    async fn send_manual_renewal_notification(&self, cert: &Certificate) {
        let Some(alarm_service) = self.alarm_service.get() else {
            return;
        };

        let distrust = cert.early_distrust();
        let accepted_until = cert.accepted_until();
        let days_remaining = (accepted_until - Utc::now()).num_days();

        let cert_type = if cert.is_wildcard {
            "wildcard certificate"
        } else {
            "certificate"
        };

        let request = FireAlarmRequest {
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::TlsCertExpiring,
            severity: if days_remaining <= 7 || cert.has_lost_its_key() {
                AlarmSeverity::Critical
            } else if days_remaining <= 14 {
                AlarmSeverity::Warning
            } else {
                AlarmSeverity::Info
            },
            title: format!("Action Required: Renew Certificate for {}", cert.domain),
            message: if cert.has_lost_its_key() {
                lost_key_message(cert, cert_type)
            } else if let Some(distrust) = &distrust {
                early_distrust_message(cert, cert_type, distrust, Utc::now())
            } else {
                format!(
                "Your {} for {} will expire in {} days.\n\nOpen Temps Dashboard → Domains → {} to check renewal status. {} Your current certificate remains active during renewal.",
                cert_type,
                cert.domain,
                days_remaining,
                cert.domain,
                match cert.verification_method.as_str() {
                    "dns-01" => "For manual DNS validation, start renewal, publish the displayed TXT records, then verify and finalize.",
                    "manual" => "Upload a replacement certificate before expiry.",
                    _ => "Check the automatic renewal schedule and any failed attempts; renew now if needed.",
                }
                )
            },
            metadata: Some(serde_json::json!({
                "domain": cert.domain,
                "expires_at": cert.expiration_time.to_rfc3339(),
                "accepted_until": accepted_until.to_rfc3339(),
                "distrusted_authority": distrust.map(|distrust| distrust.authority),
                "days_remaining": days_remaining,
                "verification_method": cert.verification_method,
                "is_wildcard": cert.is_wildcard,
            })),
        };

        if let Err(e) = alarm_service.fire_alarm(request).await {
            error!("Failed to fire manual renewal alarm: {}", e);
        }
    }

    // Queue integration
    pub async fn request_certificate_provisioning(&self, domain: &str) -> Result<(), TlsError> {
        info!("Requesting certificate provisioning for domain: {}", domain);

        // self.queue_service
        //     .send(Job::ProvisionCertificate(ProvisionCertificateJob {
        //         domain: domain.to_string(),
        //     }))
        //     .await
        //     .map_err(|e| TlsError::Operation(format!("Failed to launch provision job: {}", e)))?;

        Ok(())
    }

    pub async fn request_certificate_renewal(&self, domain: &str) -> Result<(), TlsError> {
        info!("Requesting certificate renewal for domain: {}", domain);

        // self.queue_service
        //     .send(Job::RenewCertificate(RenewCertificateJob {
        //         domain: domain.to_string(),
        //     }))
        //     .await
        //     .map_err(|e| TlsError::Operation(format!("Failed to launch renewal job: {}", e)))?;

        Ok(())
    }

    // Helper methods for HTTP challenges
    pub async fn get_http_challenge(
        &self,
        domain: &str,
    ) -> Result<Option<HttpChallengeData>, TlsError> {
        self.repository
            .find_http_challenge(domain)
            .await
            .map_err(Into::into)
    }

    /// Get HTTP challenge debug information including DNS resolution
    pub async fn get_http_challenge_debug(
        &self,
        domain: &str,
    ) -> Result<HttpChallengeDebugInfo, TlsError> {
        // Get challenge data
        let challenge = self.repository.find_http_challenge(domain).await?;

        // Perform DNS resolution
        let dns_info = self.resolve_domain_info(domain).await;

        Ok(HttpChallengeDebugInfo {
            domain: domain.to_string(),
            challenge_exists: challenge.is_some(),
            challenge_token: challenge.as_ref().map(|c| c.token.clone()),
            challenge_url: challenge
                .as_ref()
                .map(|c| format!("http://{}/.well-known/acme-challenge/{}", domain, c.token)),
            validation_url: challenge.as_ref().and_then(|c| c.validation_url.clone()),
            dns_a_records: dns_info.a_records,
            dns_aaaa_records: dns_info.aaaa_records,
            dns_error: dns_info.error,
        })
    }

    /// Resolve domain DNS information
    async fn resolve_domain_info(&self, domain: &str) -> DnsInfo {
        use hickory_resolver::proto::rr::{RData, RecordType};

        let mut a_records = Vec::new();
        let mut aaaa_records = Vec::new();
        let mut error = None;

        // Try IPv4 lookup. The generic `lookup` returns a `Lookup`; pull the
        // A rdata out of each answer record (hickory 0.26).
        match self.resolver.lookup(domain, RecordType::A).await {
            Ok(lookup) => {
                a_records = lookup
                    .answers()
                    .iter()
                    .filter_map(|record| match &record.data {
                        RData::A(a) => Some(a.0.to_string()),
                        _ => None,
                    })
                    .collect();
            }
            Err(e) => {
                error = Some(format!("IPv4 lookup failed: {}", e));
            }
        }

        // Try IPv6 lookup (if IPv4 succeeded or failed, we still try IPv6)
        match self.resolver.lookup(domain, RecordType::AAAA).await {
            Ok(lookup) => {
                aaaa_records = lookup
                    .answers()
                    .iter()
                    .filter_map(|record| match &record.data {
                        RData::AAAA(aaaa) => Some(aaaa.0.to_string()),
                        _ => None,
                    })
                    .collect();
            }
            Err(e) => {
                if let Some(ipv4_error) = error.take() {
                    error = Some(format!("{}, IPv6 lookup failed: {}", ipv4_error, e));
                }
            }
        }

        DnsInfo {
            a_records,
            aaaa_records,
            error,
        }
    }

    /// Fetch live challenge validation status from Let's Encrypt
    /// This retrieves the current state of the ACME challenge directly from the server
    pub async fn get_live_challenge_status(
        &self,
        order_url: &str,
        email: &str,
    ) -> Result<Option<serde_json::Value>, TlsError> {
        use super::providers::LetsEncryptProvider;

        // The cert_provider is Arc<dyn CertificateProvider>, we need to downcast to LetsEncryptProvider
        // to access the get_challenge_status method
        let provider_any = &self.cert_provider as &dyn std::any::Any;

        if let Some(lets_encrypt_provider) = provider_any.downcast_ref::<LetsEncryptProvider>() {
            lets_encrypt_provider
                .get_challenge_status(order_url, email)
                .await
                .map_err(TlsError::Provider)
        } else {
            // If it's not a LetsEncryptProvider, we can't fetch challenge status
            Ok(None)
        }
    }

    /// Start the certificate renewal scheduler
    ///
    /// This runs continuously, checking for expiring certificates once per day at 3:00 AM.
    /// - HTTP-01 certificates: Auto-renewed
    /// - DNS-01 certificates: Notification sent for manual renewal
    ///
    /// The scheduler will continue running until the cancellation token is triggered.
    pub async fn start_certificate_renewal_scheduler(
        &self,
        cancellation_token: tokio_util::sync::CancellationToken,
        telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
    ) -> Result<(), TlsError> {
        use chrono::Timelike;
        use tokio::time;

        info!("Starting certificate renewal scheduler");

        let mut only_lost_keys = false;
        let mut failures = 0;
        loop {
            // Asked before the check: what is decided meanwhile is not missed.
            let waits_for_key = self.waits_for_key().await;
            let failed = self.checked(only_lost_keys, telemetry.as_ref()).await;
            failures = if failed { failures + 1 } else { 0 };
            let now = chrono::Utc::now();

            // Calculate time until next 3:00 AM UTC
            let today_3am = now.date_naive().and_time(chrono::NaiveTime::MIN).and_utc()
                + chrono::Duration::hours(3);
            let next_run = if now.hour() >= 3 {
                // Next 3 AM is tomorrow
                today_3am + chrono::Duration::days(1)
            } else {
                // Next 3 AM is today
                today_3am
            };

            let sleep_duration = next_run - now;
            let sleep_secs = sleep_duration.num_seconds().max(0) as u64;

            info!(
                "Next certificate renewal check scheduled for {} (in {} hours)",
                next_run.format("%Y-%m-%d %H:%M:%S UTC"),
                sleep_duration.num_hours()
            );

            let retry = retry_lost_keys_after(failures);
            tokio::select! {
                _ = time::sleep(time::Duration::from_secs(sleep_secs)) => {
                    info!("Running scheduled certificate renewal check");
                    only_lost_keys = false;
                }
                _ = time::sleep(retry.unwrap_or_default()), if retry.is_some() => {
                    info!("Trying again to replace the certificates that cannot be served");
                    only_lost_keys = true;
                }
                _ = self.encryption_key_recorded(), if waits_for_key => {
                    info!("The encryption key is on record: replacing the certificates it does not open");
                    only_lost_keys = true;
                }
                _ = cancellation_token.cancelled() => {
                    info!("Certificate renewal scheduler shutting down");
                    return Ok(());
                }
            }
        }
    }

    /// One check of the scheduler. Returns whether a certificate that cannot be
    /// served could not be replaced, so that it is worth to try again soon.
    async fn checked(
        &self,
        only_lost_keys: bool,
        telemetry: &dyn temps_core::telemetry::TelemetryReporter,
    ) -> bool {
        match self.check(30, only_lost_keys).await {
            Ok((report, failed)) => {
                for event in renewal_telemetry_events(&report) {
                    telemetry.report(event);
                }
                info!(
                    "Certificate renewal check: {} checked, {} renewed, {} failed, {} manual",
                    report.total_checked,
                    report.auto_renewed.len(),
                    report.renewal_failed.len(),
                    report.manual_action_needed.len()
                );
                failed
            }
            Err(e) => {
                error!("Certificate renewal check failed: {}", e);
                false
            }
        }
    }

    async fn waits_for_key(&self) -> bool {
        self.repository.waits_for_key().await.unwrap_or_else(|e| {
            error!(
                "Could not read whether the encryption key is recorded: {}",
                e
            );
            true
        })
    }

    /// Waits until this server's encryption key is on record: then nothing opens a
    /// private key any more that it does not. One small query a minute, and none
    /// once a key is recorded.
    async fn encryption_key_recorded(&self) {
        loop {
            tokio::time::sleep(KEY_INTERVAL).await;
            if !self.waits_for_key().await {
                return;
            }
        }
    }
}

/// For a certificate that Temps cannot replace on its own.
fn lost_key_message(cert: &Certificate, cert_type: &str) -> String {
    format!(
        "Your {} for {} cannot be served, so the domain is offline over HTTPS. Its private key \
         was encrypted with another encryption key than this server's, and Temps cannot replace \
         it on its own.\n\nOpen Temps Dashboard → Domains → {}. {}",
        cert_type,
        cert.domain,
        cert.domain,
        match cert.verification_method.as_str() {
            "dns-01" =>
                "Start renewal, publish the displayed TXT records, then verify and finalize.",
            _ => "Upload the certificate and its private key again.",
        }
    )
}

/// For a certificate browsers stop accepting before it expires.
fn early_distrust_message(
    cert: &Certificate,
    cert_type: &str,
    distrust: &temps_core::certificate_trust::EarlyDistrust,
    now: temps_core::UtcDateTime,
) -> String {
    let expires = cert.expiration_time.format("%-d %B %Y");
    let domain = &cert.domain;
    let state = if cert.expiration_time <= now {
        format!(
            "Your {cert_type} for {domain} expired on {expires}, and browsers refused it before."
        )
    } else if distrust.in_force(now) {
        format!(
            "Browsers refuse your {cert_type} for {domain}, although it does not expire until \
             {expires}."
        )
    } else {
        format!(
            "Browsers will refuse your {cert_type} for {domain}, although it does not expire \
             until {expires}."
        )
    };
    format!(
        "{state} It was issued under {}, whose P-256 key Chrome, Edge, Firefox and Safari no \
         longer accept in a certificate authority from {}.\n\nOpen Temps Dashboard → Domains → \
         {domain}. {}",
        distrust.authority,
        distrust.at.format("%-d %B %Y"),
        match cert.verification_method.as_str() {
            "dns-01" =>
                "Start renewal, publish the displayed TXT records, then verify and finalize.",
            "manual" =>
                "Renew it there to replace it with one from Let's Encrypt, or import a \
                 replacement from an authority without a P-256 key.",
            _ => "Temps replaces it when it renews; renew now to replace it earlier.",
        }
    )
}

const KEY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// When to try again to replace certificates that cannot be served, after
/// `failures` checks in a row that could not. Their sites are offline, so not only
/// the next night; but a certificate authority counts failed attempts (Let's
/// Encrypt allows five an hour for a name), so after a few it is once a night.
fn retry_lost_keys_after(failures: u32) -> Option<std::time::Duration> {
    let minutes = match failures {
        1 => 15,
        2 => 60,
        3 => 240,
        _ => return None,
    };
    Some(std::time::Duration::from_secs(minutes * 60))
}

/// Anonymous telemetry for one automatic renewal pass: one
/// `ssl_certificate_issued` per renewed certificate and one
/// `ssl_certificate_failed` per failure. The scheduler is the only reporter
/// for automatic renewals: it calls `DomainService`'s unreported challenge
/// methods, so failures before an ACME order exists are counted too and none
/// are counted twice. Domain names and error messages stay on the instance;
/// failures carry only a fixed code.
fn renewal_telemetry_events(report: &RenewalReport) -> Vec<temps_core::telemetry::TelemetryEvent> {
    use crate::domain_service::verification_method_label;
    use temps_core::telemetry::{TelemetryEvent, TelemetryEventKind};

    let renewed = (0..report.auto_renewed.len()).map(|i| {
        let method = report
            .renewed_verification_methods
            .get(i)
            .map_or("unknown", |raw| verification_method_label(raw));
        TelemetryEvent::new(TelemetryEventKind::SslCertificateIssued)
            .with("success", true)
            .with("verification_method", method)
            .with("renewal", true)
            .with("automatic", true)
    });
    let failed = report.renewal_failed.iter().map(|failure| {
        TelemetryEvent::new(TelemetryEventKind::SslCertificateFailed)
            .with("stage", "renewal")
            .with(
                "verification_method",
                verification_method_label(&failure.verification_method),
            )
            .with("renewal", true)
            .with("automatic", true)
            .with_failure_from_message(&failure.error)
    });
    renewed.chain(failed).collect()
}

#[derive(Debug)]
struct DnsInfo {
    a_records: Vec<String>,
    aaaa_records: Vec<String>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HttpChallengeDebugInfo {
    pub domain: String,
    pub challenge_exists: bool,
    pub challenge_token: Option<String>,
    pub challenge_url: Option<String>,
    pub validation_url: Option<String>,
    pub dns_a_records: Vec<String>,
    pub dns_aaaa_records: Vec<String>,
    pub dns_error: Option<String>,
}

// Builder pattern
pub struct TlsServiceBuilder {
    repository: Option<Arc<dyn CertificateRepository>>,
    cert_provider: Option<Arc<dyn CertificateProvider>>,
}

impl Default for TlsServiceBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl TlsServiceBuilder {
    pub fn new() -> Self {
        Self {
            repository: None,
            cert_provider: None,
        }
    }

    pub fn with_repository(mut self, repo: Arc<dyn CertificateRepository>) -> Self {
        self.repository = Some(repo);
        self
    }

    pub fn with_cert_provider(mut self, provider: Arc<dyn CertificateProvider>) -> Self {
        self.cert_provider = Some(provider);
        self
    }

    pub fn build(self) -> Result<TlsService, BuilderError> {
        TlsService::new(
            self.repository.ok_or(BuilderError::MissingRepository)?,
            self.cert_provider.ok_or(BuilderError::MissingProvider)?,
        )
    }
}

// Helper functions
fn load_certs(contents: &[u8]) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    rustls_pemfile::certs(&mut std::io::BufReader::new(contents))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| TlsError::Internal(format!("Failed to load certificates: {}", e)))
}

fn load_private_key(content: &[u8]) -> Result<PrivateKeyDer<'static>, TlsError> {
    let mut reader = std::io::BufReader::new(content);

    loop {
        match rustls_pemfile::read_one(&mut reader)
            .map_err(|e| TlsError::Internal(format!("Failed to parse private key: {}", e)))?
        {
            Some(rustls_pemfile::Item::Pkcs1Key(key)) => return Ok(key.into()),
            Some(rustls_pemfile::Item::Pkcs8Key(key)) => return Ok(key.into()),
            Some(rustls_pemfile::Item::Sec1Key(key)) => return Ok(key.into()),
            None => break,
            _ => {}
        }
    }
    Err(TlsError::Internal("No valid private key found".to_string()))
}

#[cfg(test)]
mod tests {
    /// Its private key was sealed with another encryption key, so it cannot be
    /// served although it is valid for long.
    #[tokio::test]
    async fn a_fresh_certificate_without_its_private_key_is_renewed() {
        let renewals = |private_key_pem: &str| {
            let mut cert = expiring_cert("unreadable.example.test", "http-01");
            cert.last_renewed = Some(Utc::now());
            cert.expiration_time = Utc::now() + chrono::Duration::days(89);
            cert.private_key_pem = private_key_pem.to_string();
            async move {
                let repo = Arc::new(MockCertificateRepository::new());
                repo.save_certificate(cert).await.unwrap();
                let report = TlsService::new(repo, Arc::new(MockCertificateProvider::new()))
                    .unwrap()
                    .check_and_renew_certificates(90)
                    .await
                    .unwrap();
                report.auto_renewed.len() + report.renewal_failed.len()
            }
        };
        assert_eq!(renewals("key").await, 0);
        assert_eq!(renewals("").await, 1);
    }

    /// One Temps cannot replace on its own is reported at once: its site is offline.
    #[tokio::test]
    async fn a_certificate_nobody_can_serve_is_reported_when_temps_cannot_replace_it() {
        for method in ["manual", "dns-01"] {
            for (private_key_pem, expected) in [("key", 0), ("", 1)] {
                let mut cert = expiring_cert("offline.example.test", method);
                cert.expiration_time = Utc::now() + chrono::Duration::days(80);
                cert.private_key_pem = private_key_pem.to_string();
                let repo = Arc::new(MockCertificateRepository::new());
                repo.save_certificate(cert.clone()).await.unwrap();
                let report = TlsService::new(repo, Arc::new(MockCertificateProvider::new()))
                    .unwrap()
                    .check_and_renew_certificates(90)
                    .await
                    .unwrap();
                assert_eq!(report.manual_action_needed.len(), expected, "{method}");
                let message = lost_key_message(&cert, "certificate");
                assert!(message.contains("offline over HTTPS"), "{message}");
                assert!(!message.contains("remains active"), "{message}");
            }
        }
    }

    #[derive(Default)]
    struct Attempts(std::sync::atomic::AtomicUsize);

    impl temps_core::telemetry::TelemetryReporter for Attempts {
        fn is_enabled(&self) -> bool {
            true
        }

        fn report(&self, _event: temps_core::telemetry::TelemetryEvent) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Nobody waits for the next night while a site is offline: neither after a
    /// failed attempt, nor for a decision about the encryption key.
    #[tokio::test(start_paused = true)]
    async fn a_certificate_nobody_can_serve_is_tried_again_soon() {
        use std::sync::atomic::Ordering;
        let repo = Arc::new(MockCertificateRepository::new());
        repo.waits_for_key.store(true, Ordering::SeqCst);
        // Without an address for the account each attempt fails.
        let service =
            TlsService::new(repo.clone(), Arc::new(MockCertificateProvider::new())).unwrap();
        let attempts = Arc::new(Attempts::default());
        let stop = tokio_util::sync::CancellationToken::new();
        let scheduler = {
            let (stop, attempts) = (stop.clone(), attempts.clone());
            tokio::spawn(async move {
                service
                    .start_certificate_renewal_scheduler(stop, attempts)
                    .await
            })
        };
        let minutes =
            |minutes: u64| tokio::time::sleep(std::time::Duration::from_secs(minutes * 60 + 1));
        let count = || attempts.0.load(Ordering::SeqCst);
        minutes(1).await;
        assert_eq!(count(), 0, "it opens, as far as anybody knows");

        // An administrator keeps the key, so this one is lost.
        let mut cert = expiring_cert("offline.example.test", "http-01");
        cert.expiration_time = Utc::now() + chrono::Duration::days(80);
        cert.private_key_pem.clear();
        repo.save_certificate(cert).await.unwrap();
        repo.waits_for_key.store(false, Ordering::SeqCst);
        minutes(2).await;
        assert_eq!(count(), 1);
        minutes(16).await;
        assert_eq!(count(), 2);

        stop.cancel();
        scheduler.await.unwrap().unwrap();
    }

    /// An authority counts failed attempts.
    #[test]
    fn a_few_attempts_follow_a_failed_one() {
        let minutes = |failures| retry_lost_keys_after(failures).map(|wait| wait.as_secs() / 60);
        let waits: Vec<_> = (0..6).map(minutes).collect();
        assert_eq!(waits, [None, Some(15), Some(60), Some(240), None, None]);
    }

    #[tokio::test]
    async fn oversized_renewal_window_skips_fresh_certificates_on_daily_checks() {
        for age in 1..=5 {
            let repo = Arc::new(MockCertificateRepository::new());
            let provider = Arc::new(MockCertificateProvider::new());
            let mut cert = expiring_cert("fresh.example.test", "http-01");
            cert.last_renewed = Some(Utc::now() - chrono::Duration::days(age));
            cert.expiration_time = cert.last_renewed.unwrap() + chrono::Duration::days(90);
            repo.save_certificate(cert).await.unwrap();
            let report = TlsService::new(repo, provider)
                .unwrap()
                .check_and_renew_certificates(90)
                .await
                .unwrap();
            assert_eq!(report.total_checked, 1);
            assert!(report.auto_renewed.is_empty());
            assert!(
                report.renewal_failed.is_empty(),
                "fresh cert must not attempt ACME issuance"
            );
        }
    }

    #[test]
    fn renewal_window_does_not_reissue_fresh_certificates() {
        let now = Utc::now();
        for lifetime in [90, 60, 30] {
            let mut cert = expiring_cert("renewal.example.test", "http-01");
            cert.last_renewed = Some(now);
            cert.expiration_time = now + chrono::Duration::days(lifetime);
            let window = certificate_renewal_window(&cert, 90);
            assert_eq!(window, chrono::Duration::days(lifetime / 3));
            assert!(cert.expiration_time - (now + chrono::Duration::days(1)) > window);
            assert!(
                cert.expiration_time - (now + chrono::Duration::days(lifetime * 2 / 3)) <= window
            );
            assert_eq!(
                certificate_renewal_window(&cert, 7),
                chrono::Duration::days(7)
            );
        }
    }

    #[test]
    fn renewal_window_uses_leaf_validity_when_renewal_timestamp_is_missing() {
        let issued = time::OffsetDateTime::now_utc();
        let mut params =
            rcgen::CertificateParams::new(vec!["validity.example.test".into()]).unwrap();
        params.not_before = issued;
        params.not_after = issued + time::Duration::days(60);
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let pem = params.self_signed(&key).unwrap().pem();
        let mut cert = expiring_cert("validity.example.test", "http-01");
        cert.certificate_pem = pem;
        cert.last_renewed = None;
        cert.expiration_time =
            chrono::DateTime::from_timestamp(params.not_after.unix_timestamp(), 0).unwrap();
        assert_eq!(
            certificate_renewal_window(&cert, 90),
            chrono::Duration::days(20)
        );
    }

    #[test]
    fn regression_certificate_policy_handles_extreme_thresholds() {
        let now = chrono::Utc::now();
        let expires = now + chrono::Duration::days(10);
        for (days, due) in [(i32::MIN, false), (-1, false), (90, true), (i32::MAX, true)] {
            assert_eq!(
                super::certificate_policy_due(expires, now, days, days, true),
                (due, due)
            );
            assert_eq!(
                super::certificate_policy_due(expires, now, 30, days, false),
                (true, false)
            );
        }
    }

    #[tokio::test]
    async fn saving_manual_certificate_settings_preserves_manual_renewal() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping manual certificate policy test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        let db = test_db.db.clone();
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repo = Arc::new(DefaultCertificateRepository::new(
            db.clone(),
            encryption.clone(),
        ));
        let provider = Arc::new(MockCertificateProvider::new());
        let domains =
            crate::DomainService::new(db.clone(), provider.clone(), repo.clone(), encryption);
        repo.save_certificate(expiring_cert("manual-policy.example.test", "manual"))
            .await
            .unwrap();
        let domain = domains
            .get_domain("manual-policy.example.test")
            .await
            .unwrap()
            .unwrap();
        let before = domain.clone();
        let response = domains
            .certificate_settings_response(domain.id)
            .await
            .unwrap();
        assert_eq!(
            response.renewal_mode,
            crate::domain_service::CertificateRenewalMode::Manual
        );
        let json = serde_json::to_value(response).unwrap();
        assert_eq!(json["renewal_mode"], "manual");
        assert_eq!(json["challenge_type"], "http-01");
        let mut settings = domains.certificate_settings(domain.id).await.unwrap();
        settings.renewal_days = 20;
        settings.alert_days = Some(15);
        settings.alerts_enabled = Some(true);
        domains
            .update_certificate_settings(domain.id, settings.clone())
            .await
            .unwrap();
        assert_eq!(
            domains.get_domain_by_id(domain.id).await.unwrap().unwrap(),
            before
        );
        assert_eq!(
            domains.certificate_settings(domain.id).await.unwrap(),
            settings
        );
        assert_eq!(settings.challenge_type, "http-01");
        assert_eq!(
            domains
                .certificate_settings_response(domain.id)
                .await
                .unwrap()
                .renewal_mode,
            crate::domain_service::CertificateRenewalMode::Manual
        );

        let service = TlsService::new(repo, provider).unwrap().with_db(db);
        let report = service.check_and_renew_certificates(30).await.unwrap();
        assert_eq!(report.total_checked, 1);
        assert_eq!(report.manual_action_needed.len(), 1);
        assert_eq!(
            report.manual_action_needed[0].domain,
            "manual-policy.example.test"
        );
        assert!(report.auto_renewed.is_empty());
        assert!(report.renewal_failed.is_empty());
    }

    #[test]
    fn certificate_policy_separates_renewal_from_expiry_alerts() {
        let now = chrono::Utc::now();
        for (days, expected) in [
            (31, (false, false)),
            (30, (true, false)),
            (15, (true, false)),
            (7, (true, true)),
            (0, (true, true)),
            (-1, (true, true)),
        ] {
            assert_eq!(
                super::certificate_policy_due(now + chrono::Duration::days(days), now, 30, 7, true),
                expected
            );
        }
        assert_eq!(
            super::certificate_policy_due(now, now, 30, 7, false),
            (true, false)
        );
        assert_eq!(
            super::certificate_policy_due(now + chrono::Duration::days(20), now, 15, 30, true),
            (false, true)
        );
    }

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Mutex;

    #[test]
    fn renewal_telemetry_reports_outcomes_without_domains_or_messages() {
        let report = RenewalReport {
            renewed_verification_methods: vec!["dns-01".to_string()],
            total_checked: 3,
            auto_renewed: vec!["shop.example.com".to_string()],
            renewal_failed: vec![
                RenewalFailure {
                    domain: "api.example.com".to_string(),
                    error: "urn:ietf:params:acme:error:rateLimited: too many certificates"
                        .to_string(),
                    verification_method: "http-01".to_string(),
                },
                // Fails before an ACME order exists; still a renewal failure.
                RenewalFailure {
                    domain: "www.example.com".to_string(),
                    error: "No ACME order found for domain: www.example.com".to_string(),
                    verification_method: "http-01".to_string(),
                },
            ],
            manual_action_needed: vec![],
        };

        let events = renewal_telemetry_events(&report);

        assert_eq!(events.len(), 3);
        assert_eq!(events[0].event_type, "ssl_certificate_issued");
        assert_eq!(events[0].properties["verification_method"], "dns-01");
        assert_eq!(events[0].properties["renewal"], true);
        assert_eq!(events[0].properties["automatic"], true);
        assert_eq!(events[1].event_type, "ssl_certificate_failed");
        assert_eq!(events[1].properties["failure_code"], "rate_limited");
        assert_eq!(events[1].properties["verification_method"], "http-01");
        assert_eq!(events[2].event_type, "ssl_certificate_failed");
        assert_eq!(events[2].properties["failure_code"], "not_found");

        // Legacy aliases and unexpected column values map to fixed labels.
        let legacy = RenewalReport {
            renewed_verification_methods: Vec::new(),
            total_checked: 1,
            auto_renewed: vec![],
            renewal_failed: vec![RenewalFailure {
                domain: "legacy.example.com".to_string(),
                error: "timed out".to_string(),
                verification_method: "operator-typed value".to_string(),
            }],
            manual_action_needed: vec![],
        };
        assert_eq!(
            renewal_telemetry_events(&legacy)[0].properties["verification_method"],
            "unknown"
        );
        let serialized = serde_json::to_string(&events).unwrap();
        assert!(!serialized.contains("example.com"));
        assert!(!serialized.contains("too many certificates"));
    }

    #[test]
    fn renewal_telemetry_is_empty_when_nothing_was_due() {
        let report = RenewalReport {
            renewed_verification_methods: Vec::new(),
            total_checked: 0,
            auto_renewed: vec![],
            renewal_failed: vec![],
            manual_action_needed: vec![],
        };
        assert!(renewal_telemetry_events(&report).is_empty());
    }

    #[derive(Default)]
    struct DenyingDnsAutomationGate {
        requests: Mutex<Vec<temps_core::DnsAutomationRequest>>,
    }

    #[async_trait::async_trait]
    impl temps_core::DnsAutomationGate for DenyingDnsAutomationGate {
        async fn authorize(
            &self,
            request: &temps_core::DnsAutomationRequest,
        ) -> Result<temps_core::DnsAutomationDecision, temps_core::DnsAutomationError> {
            self.requests.lock().unwrap().push(request.clone());
            Ok(temps_core::DnsAutomationDecision::Deny {
                reason: "scheduler principal lacks dns:automation:write".to_string(),
            })
        }
    }

    struct ErroringDnsAutomationGate;

    #[async_trait::async_trait]
    impl temps_core::DnsAutomationGate for ErroringDnsAutomationGate {
        async fn authorize(
            &self,
            request: &temps_core::DnsAutomationRequest,
        ) -> Result<temps_core::DnsAutomationDecision, temps_core::DnsAutomationError> {
            Err(temps_core::DnsAutomationError::policy_evaluation_failed(
                request,
                "policy store offline",
            ))
        }
    }

    struct AllowingDnsAutomationGate;

    #[async_trait::async_trait]
    impl temps_core::DnsAutomationGate for AllowingDnsAutomationGate {
        async fn authorize(
            &self,
            _request: &temps_core::DnsAutomationRequest,
        ) -> Result<temps_core::DnsAutomationDecision, temps_core::DnsAutomationError> {
            Ok(temps_core::DnsAutomationDecision::Allow)
        }
    }

    #[derive(Default)]
    struct RecordingAuditLogger {
        operations: Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.operations
                .lock()
                .unwrap()
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

    /// Public resolvers stand-in: every published record is visible at once.
    /// Records which names were awaited and with how many values.
    #[derive(Default)]
    struct VisibleAtOnce {
        awaited: Mutex<Vec<(String, usize)>>,
    }

    #[async_trait::async_trait]
    impl crate::Dns01PropagationCheck for VisibleAtOnce {
        async fn wait_visible(&self, name: &str, values: &[String]) -> bool {
            self.awaited
                .lock()
                .unwrap()
                .push((name.to_string(), values.len()));
            true
        }
    }

    /// A database, the fake CA and the services a DNS-01 renewal needs.
    struct DnsAutomationFixture {
        _test_db: TestDatabase,
        db: Arc<sea_orm::DatabaseConnection>,
        repository: Arc<DefaultCertificateRepository>,
        certificate_provider: Arc<DnsRenewalCertificateProvider>,
        propagation: Arc<VisibleAtOnce>,
        dns_provider_service: Arc<temps_dns::services::DnsProviderService>,
        config_service: Arc<temps_config::ConfigService>,
        config_dir: std::path::PathBuf,
    }

    impl DnsAutomationFixture {
        async fn new(label: &str) -> Option<Self> {
            use sea_orm::{ActiveModelTrait, ActiveValue::Set};
            let test_db = match TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    eprintln!("Docker unavailable; skipping DNS-01 automation test: {error}");
                    return None;
                }
                Err(error) => panic!("failed to create test database: {error}"),
            };
            let db = test_db.db.clone();
            let encryption = Arc::new(temps_core::EncryptionService::new_from_password(label));
            let mut app_settings = temps_config::AppSettings::default();
            app_settings.letsencrypt.email = Some("acme@example.com".to_string());
            temps_entities::settings::ActiveModel {
                id: Set(1),
                data: Set(serde_json::to_value(app_settings).unwrap()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert ACME settings");
            let config_dir =
                std::env::temp_dir().join(format!("temps-{label}-config-{}", uuid::Uuid::new_v4()));
            let config_service = Arc::new(temps_config::ConfigService::new(
                Arc::new(dns_renewal_test_server_config(config_dir.clone())),
                db.clone(),
            ));
            Some(Self {
                repository: Arc::new(DefaultCertificateRepository::new(
                    db.clone(),
                    encryption.clone(),
                )),
                certificate_provider: Arc::new(DnsRenewalCertificateProvider {
                    completion_calls: AtomicUsize::new(0),
                }),
                propagation: Arc::new(VisibleAtOnce::default()),
                dns_provider_service: Arc::new(temps_dns::services::DnsProviderService::new(
                    db.clone(),
                    encryption,
                )),
                config_service,
                config_dir,
                db,
                _test_db: test_db,
            })
        }

        fn domain_service(&self) -> crate::DomainService {
            crate::DomainService::new(
                self.db.clone(),
                self.certificate_provider.clone(),
                self.repository.clone(),
                Arc::new(temps_core::EncryptionService::new_from_password("unused")),
            )
            .with_dns01_propagation(self.propagation.clone())
        }

        /// A Pebble DNS provider whose verified, auto-managed zone is `zone`.
        async fn add_zone(&self, zone: &str, management_url: String) {
            use sea_orm::{ActiveModelTrait, ActiveValue::Set};
            use temps_dns::providers::{DnsProviderType, PebbleCredentials, ProviderCredentials};
            use temps_dns::services::{AddManagedDomainRequest, CreateProviderRequest};
            let provider = self
                .dns_provider_service
                .create(CreateProviderRequest {
                    name: "example-dns".to_string(),
                    provider_type: DnsProviderType::Pebble,
                    credentials: ProviderCredentials::Pebble(PebbleCredentials { management_url }),
                    description: None,
                    record_scope: Vec::new(),
                })
                .await
                .expect("create provider");
            let managed = self
                .dns_provider_service
                .add_managed_domain(
                    provider.id,
                    AddManagedDomainRequest {
                        domain: zone.to_string(),
                        auto_manage: true,
                        proxied_by_default: false,
                        generated_hostname_mode: None,
                        sync_generated_records: false,
                    },
                )
                .await
                .expect("add managed zone");
            let mut managed: temps_entities::dns_managed_domains::ActiveModel = managed.into();
            managed.verified = Set(true);
            managed
                .update(self.db.as_ref())
                .await
                .expect("verify managed zone");
        }

        /// The domain's DNS-01 certificate, about to expire.
        async fn expiring_certificate(&self, domain_id: i32, domain: &str) {
            self.repository
                .save_certificate(Certificate {
                    id: domain_id,
                    domain: domain.to_string(),
                    certificate_pem: "old-certificate".to_string(),
                    private_key_pem: "old-private-key".to_string(),
                    expiration_time: chrono::Utc::now() + chrono::Duration::days(14),
                    last_renewed: None,
                    is_wildcard: domain.starts_with("*."),
                    verification_method: "dns-01".to_string(),
                    status: CertificateStatus::Active,
                })
                .await
                .expect("persist expiring DNS-01 certificate");
        }
    }

    impl Drop for DnsAutomationFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.config_dir);
        }
    }

    /// The policy slot as startup leaves it when no plugin claims it.
    fn default_policy_slot() -> Arc<temps_core::DnsAutomationGateSlot> {
        let slot = Arc::new(temps_core::DnsAutomationGateSlot::new());
        assert!(slot.install_default());
        slot
    }

    /// A Pebble challtestsrv management API that accepts every call.
    async fn pebble_dns_server() -> wiremock::MockServer {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    /// `(path, host, value)` of every call the DNS server received, in order.
    async fn pebble_calls(server: &wiremock::MockServer) -> Vec<(String, String, Option<String>)> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|request| {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).unwrap_or_default();
                (
                    request.url.path().to_string(),
                    body["host"].as_str().unwrap_or_default().to_string(),
                    body["value"].as_str().map(str::to_string),
                )
            })
            .collect()
    }

    /// Both values of a wildcard order were published, then removed after
    /// validation.
    fn assert_published_then_removed(calls: &[(String, String, Option<String>)], host: &str) {
        let published: Vec<_> = calls
            .iter()
            .filter(|(path, _, _)| path == "/set-txt")
            .map(|(_, name, value)| (name.as_str(), value.as_deref()))
            .collect();
        assert_eq!(
            published,
            [
                (host, Some("secret-acme-proof")),
                (host, Some("secret-acme-proof-apex"))
            ],
            "{calls:?}"
        );
        let last_publish = calls
            .iter()
            .rposition(|(path, _, _)| path == "/set-txt")
            .unwrap();
        assert!(
            calls[last_publish..]
                .iter()
                .any(|(path, name, _)| path == "/clear-txt" && name == host),
            "the published records were not removed: {calls:?}"
        );
    }

    struct DnsRenewalCertificateProvider {
        completion_calls: AtomicUsize,
    }

    fn dns_renewal_test_server_config(data_dir: std::path::PathBuf) -> temps_config::ServerConfig {
        temps_config::ServerConfig {
            address: "127.0.0.1:0".to_string(),
            database_url: "postgres://unused".to_string(),
            tls_address: None,
            console_address: "127.0.0.1:0".to_string(),
            console_admin_address: None,
            console_ingress_address: None,
            admin_allowed_ips: vec![],
            admin_allowed_hosts: vec![],
            admin_trust_forwarded_for: false,
            data_dir,
            auth_secret: "test-secret".to_string(),
            encryption_key: "test-key".to_string(),
            api_base_url: "/api".to_string(),
            postgres_max_connections: None,
            postgres_min_connections: None,
            postgres_connect_timeout_secs: None,
            postgres_acquire_timeout_secs: None,
            postgres_idle_timeout_secs: None,
            postgres_max_lifetime_secs: None,
            clickhouse_url: None,
            clickhouse_database: None,
            clickhouse_user: None,
            clickhouse_password: None,
            docker_extra_networks: vec![],
        }
    }

    #[async_trait::async_trait]
    impl CertificateProvider for DnsRenewalCertificateProvider {
        async fn provision(
            &self,
            domain: &str,
            challenge: ChallengeType,
            _email: &str,
        ) -> Result<ProvisioningResult, ProviderError> {
            assert_eq!(challenge, ChallengeType::Dns01);
            // A wildcard order authorizes the wildcard and its apex: two
            // values under one `_acme-challenge` name, as Let's Encrypt does.
            let base = domain.trim_start_matches("*.");
            let mut values = vec!["secret-acme-proof"];
            if domain.starts_with("*.") {
                values.push("secret-acme-proof-apex");
            }
            Ok(ProvisioningResult::Challenge(ChallengeData {
                challenge_type: ChallengeType::Dns01,
                domain: domain.to_string(),
                token: "order-token".to_string(),
                key_authorization: "key-authorization".to_string(),
                validation_url: Some("https://acme.test/challenge/1".to_string()),
                dns_txt_records: values
                    .into_iter()
                    .map(|value| crate::tls::models::DnsTxtRecord {
                        name: format!("_acme-challenge.{base}"),
                        value: value.to_string(),
                        validation_url: "https://acme.test/challenge/1".to_string(),
                    })
                    .collect(),
                // One order per domain, as a CA would issue.
                order_url: Some(format!("https://acme.test/order/{domain}")),
            }))
        }

        async fn complete_challenge(
            &self,
            domain: &str,
            _challenge_data: &ChallengeData,
            _email: &str,
        ) -> Result<Certificate, ProviderError> {
            self.completion_calls.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(Certificate {
                id: 1,
                domain: domain.to_string(),
                certificate_pem: "certificate".to_string(),
                private_key_pem: "private-key".to_string(),
                expiration_time: chrono::Utc::now() + chrono::Duration::days(90),
                last_renewed: Some(chrono::Utc::now()),
                is_wildcard: false,
                verification_method: "dns-01".to_string(),
                status: CertificateStatus::Active,
            })
        }

        fn supported_challenges(&self) -> Vec<ChallengeType> {
            vec![ChallengeType::Dns01]
        }

        async fn validate_prerequisites(
            &self,
            _domain: &str,
            _email: &str,
        ) -> Result<ValidationResult, ProviderError> {
            Ok(ValidationResult {
                is_valid: true,
                errors: vec![],
                warnings: vec![],
            })
        }

        async fn cancel_order(&self, _domain: &str) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    /// Regression: a `LETSENCRYPT_MODE=staging` left in the environment used
    /// to be re-applied on every start once an admin set the environment back
    /// to `production` (the default), silently switching issuance to the
    /// untrusted staging CA.
    #[tokio::test]
    async fn letsencrypt_mode_is_migrated_once_and_never_overrides_the_admin_again() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping LETSENCRYPT_MODE migration test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        let config_service = temps_config::ConfigService::new(
            Arc::new(dns_renewal_test_server_config(std::env::temp_dir().join(
                format!("temps-letsencrypt-mode-{}", uuid::Uuid::new_v4()),
            ))),
            test_db.db.clone(),
        );
        let audit = RecordingAuditLogger::default();
        let boot = || {
            crate::tls::providers::migrate_letsencrypt_mode(
                Some("staging".to_string()),
                &config_service,
                &audit,
            )
        };
        let environment = || async {
            config_service
                .get_settings()
                .await
                .expect("settings")
                .letsencrypt
                .environment
        };
        let migration_records = || {
            audit
                .operations
                .lock()
                .unwrap()
                .iter()
                .filter(|(operation, _)| operation == "SETTING_MIGRATED_FROM_ENV")
                .count()
        };

        // First start: the variable is persisted once and audited.
        boot().await;
        assert_eq!(environment().await, "staging");
        assert_eq!(migration_records(), 1);

        // The admin switches back to production, the default value.
        config_service
            .update_letsencrypt_settings(|letsencrypt| {
                letsencrypt.environment = "production".to_string()
            })
            .await
            .expect("admin chooses production");

        // Later starts with the variable still set keep the admin's choice.
        boot().await;
        boot().await;
        assert_eq!(environment().await, "production");
        assert_eq!(migration_records(), 1);
    }

    #[tokio::test]
    #[serial_test::serial(dns_renewal_db)]
    async fn test_dns01_renewal_policy_failures_precede_provider_credential_decryption() {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        use temps_config::AppSettings;
        use temps_entities::{dns_managed_domains, dns_providers, settings};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping DNS policy ordering test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        let db = test_db.db.clone();
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "dns-policy-ordering-test",
        ));
        // The DNS-01 flow reads back the order it created, so the repository
        // must store it.
        let repository = Arc::new(DefaultCertificateRepository::new(
            db.clone(),
            encryption.clone(),
        ));
        let certificate_provider = Arc::new(DnsRenewalCertificateProvider {
            completion_calls: AtomicUsize::new(0),
        });
        let domain_service = Arc::new(crate::DomainService::new(
            db.clone(),
            certificate_provider.clone(),
            repository.clone(),
            encryption.clone(),
        ));
        let dns_provider_service = Arc::new(temps_dns::services::DnsProviderService::new(
            db.clone(),
            encryption.clone(),
        ));
        let mut app_settings = AppSettings::default();
        app_settings.letsencrypt.email = Some("acme@example.com".to_string());
        settings::ActiveModel {
            id: Set(1),
            data: Set(serde_json::to_value(app_settings).unwrap()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert ACME settings");
        let config_dir = std::env::temp_dir().join(format!(
            "temps-dns-policy-ordering-config-{}",
            uuid::Uuid::new_v4()
        ));
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(dns_renewal_test_server_config(config_dir)),
            db.clone(),
        ));

        struct PolicyCase {
            label: &'static str,
            gate: Option<Arc<dyn temps_core::DnsAutomationGate>>,
            expected_reason: &'static str,
        }
        let cases = [
            PolicyCase {
                label: "missing",
                gate: None,
                expected_reason: "no automation gate is configured",
            },
            PolicyCase {
                label: "denied",
                gate: Some(Arc::new(DenyingDnsAutomationGate::default())),
                expected_reason: "automation policy denied the request",
            },
            PolicyCase {
                label: "error",
                gate: Some(Arc::new(ErroringDnsAutomationGate)),
                expected_reason: "automation policy evaluation failed",
            },
        ];

        for PolicyCase {
            label,
            gate,
            expected_reason,
        } in cases
        {
            let zone = format!("{label}.example.com");
            let domain = format!("app.{zone}");
            let persisted_domain = domain_service
                .create_domain(&domain, "dns-01")
                .await
                .expect("create DNS-01 domain for policy-ordering case");
            let provider = dns_providers::ActiveModel {
                name: Set(format!("{label}-provider")),
                provider_type: Set("cloudflare".to_string()),
                // A policy-ordering regression tries to decrypt this and fails
                // before it can produce the expected policy/manual outcome.
                credentials: Set("not-valid-ciphertext".to_string()),
                is_active: Set(true),
                description: Set(None),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert active provider");
            dns_managed_domains::ActiveModel {
                provider_id: Set(provider.id),
                domain: Set(zone),
                auto_manage: Set(true),
                verified: Set(true),
                generated_hostname_mode: Set("standard".to_string()),
                sync_generated_records: Set(false),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert eligible managed zone");

            let audit = Arc::new(RecordingAuditLogger::default());
            let mut service = TlsService::new(repository.clone(), certificate_provider.clone())
                .unwrap()
                .with_config_service(config_service.clone())
                .with_domain_service(domain_service.clone())
                .with_dns_provider_service(dns_provider_service.clone())
                .with_audit_logger(audit.clone());
            if let Some(gate) = gate {
                service = service.with_dns_automation_gate(gate);
            }
            let certificate = Certificate {
                id: persisted_domain.id,
                domain: domain.clone(),
                certificate_pem: "old-certificate".to_string(),
                private_key_pem: "old-private-key".to_string(),
                expiration_time: chrono::Utc::now() + chrono::Duration::days(7),
                last_renewed: None,
                is_wildcard: false,
                verification_method: "dns-01".to_string(),
                status: CertificateStatus::Active,
            };
            let mut report = RenewalReport {
                renewed_verification_methods: Vec::new(),
                total_checked: 1,
                auto_renewed: vec![],
                renewal_failed: vec![],
                manual_action_needed: vec![],
            };

            service
                .handle_dns01_notification(&certificate, &mut report, true, true)
                .await;

            assert_eq!(report.manual_action_needed.len(), 1, "case {label}");
            assert_eq!(
                report.manual_action_needed[0].domain, domain,
                "case {label}"
            );
            let operations = audit.operations.lock().unwrap();
            assert_eq!(operations.len(), 1, "case {label}");
            assert!(operations[0].1.contains(expected_reason), "case {label}");
        }
    }

    #[tokio::test]
    #[serial_test::serial(dns_renewal_db)]
    async fn test_check_and_renew_certificates_dns01_denied_gate_falls_back_to_manual_action() {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        use temps_config::AppSettings;
        use temps_dns::providers::{CloudflareCredentials, DnsProviderType, ProviderCredentials};
        use temps_dns::services::{
            AddManagedDomainRequest, CreateProviderRequest, DnsProviderService,
        };
        use temps_entities::{dns_managed_domains, settings};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping DNS renewal regression test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        let db = test_db.db.clone();
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "dns-renewal-test",
        ));
        let repository = Arc::new(DefaultCertificateRepository::new(
            db.clone(),
            encryption.clone(),
        ));
        let certificate_provider = Arc::new(DnsRenewalCertificateProvider {
            completion_calls: AtomicUsize::new(0),
        });
        let domain_service = Arc::new(crate::DomainService::new(
            db.clone(),
            certificate_provider.clone(),
            repository.clone(),
            encryption.clone(),
        ));
        let domain = domain_service
            .create_domain("app.example.com", "dns-01")
            .await
            .expect("create renewal domain");

        let mut app_settings = AppSettings::default();
        app_settings.letsencrypt.email = Some("acme@example.com".to_string());
        settings::ActiveModel {
            id: Set(1),
            data: Set(serde_json::to_value(app_settings).unwrap()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert ACME settings");

        let config_dir =
            std::env::temp_dir().join(format!("temps-dns-renewal-config-{}", uuid::Uuid::new_v4()));
        let server_config = dns_renewal_test_server_config(config_dir.clone());
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            db.clone(),
        ));

        let dns_provider_service =
            Arc::new(DnsProviderService::new(db.clone(), encryption.clone()));
        let provider = dns_provider_service
            .create(CreateProviderRequest {
                name: "production-dns".to_string(),
                provider_type: DnsProviderType::Cloudflare,
                credentials: ProviderCredentials::Cloudflare(CloudflareCredentials {
                    api_token: "test-token".to_string(),
                    account_id: None,
                }),
                description: None,
                record_scope: Vec::new(),
            })
            .await
            .expect("create provider");
        let managed = dns_provider_service
            .add_managed_domain(
                provider.id,
                AddManagedDomainRequest {
                    domain: "example.com".to_string(),
                    auto_manage: true,
                    proxied_by_default: false,
                    generated_hostname_mode: None,
                    sync_generated_records: false,
                },
            )
            .await
            .expect("add managed zone");
        let mut managed_active: dns_managed_domains::ActiveModel = managed.into();
        managed_active.verified = Set(true);
        managed_active
            .update(db.as_ref())
            .await
            .expect("verify managed zone");

        let gate = Arc::new(DenyingDnsAutomationGate::default());
        let audit = Arc::new(RecordingAuditLogger::default());
        let service = TlsService::new(repository.clone(), certificate_provider.clone())
            .unwrap()
            .with_config_service(config_service)
            .with_domain_service(domain_service.clone())
            .with_dns_provider_service(dns_provider_service.clone())
            .with_dns_automation_gate(gate.clone())
            .with_audit_logger(audit.clone());
        let certificate = Certificate {
            id: domain.id,
            domain: domain.domain,
            certificate_pem: "old-certificate".to_string(),
            private_key_pem: "old-private-key".to_string(),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(7),
            last_renewed: None,
            is_wildcard: false,
            verification_method: "dns-01".to_string(),
            status: CertificateStatus::Active,
        };
        repository
            .save_certificate(certificate)
            .await
            .expect("persist expiring DNS-01 certificate");

        let report = service
            .check_and_renew_certificates(30)
            .await
            .expect("run scheduled certificate renewal");

        assert_eq!(report.total_checked, 1);
        assert!(report.auto_renewed.is_empty());
        assert!(report.renewal_failed.is_empty());
        assert_eq!(report.manual_action_needed.len(), 1);
        assert_eq!(report.manual_action_needed[0].domain, "app.example.com");
        assert_eq!(
            certificate_provider
                .completion_calls
                .load(AtomicOrdering::SeqCst),
            0
        );
        let pending_order = repository
            .find_acme_order_by_domain(domain.id)
            .await
            .expect("query pending order")
            .expect("challenge request must remain recoverable");
        assert_eq!(pending_order.status, "pending");

        let requests = gate.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].domain, "app.example.com");
        assert_eq!(requests[0].zone, "example.com");
        assert_eq!(requests[0].provider_id, provider.id);
        assert_eq!(requests[0].mutations[0].value, "secret-acme-proof");
        drop(requests);

        let operations = audit.operations.lock().unwrap();
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0].0, "DNS_AUTOMATION_ACME_DNS01");
        assert!(operations[0].1.contains("\"outcome\":\"denied\""));
        assert!(operations[0]
            .1
            .contains("automation policy denied the request"));
        assert!(operations[0].1.contains("[REDACTED]"));
        assert!(!operations[0].1.contains("secret-acme-proof"));

        let _ = std::fs::remove_dir_all(config_dir);
    }

    #[tokio::test]
    #[serial_test::serial(dns_renewal_db)]
    async fn test_try_dns01_renewal_with_provider_publishes_and_finalizes_certificate() {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        use temps_config::AppSettings;
        use temps_dns::providers::{DnsProviderType, PebbleCredentials, ProviderCredentials};
        use temps_dns::services::{
            AddManagedDomainRequest, CreateProviderRequest, DnsProviderService,
        };
        use temps_entities::{dns_managed_domains, settings};
        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping DNS renewal regression test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        let dns_server = MockServer::start().await;
        // Only to remove the published record after validation: values
        // already at the name (another order's) are left alone.
        Mock::given(method("POST"))
            .and(path("/clear-txt"))
            .and(body_json(serde_json::json!({
                "host": "_acme-challenge.app.example.com."
            })))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&dns_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/set-txt"))
            .and(body_json(serde_json::json!({
                "host": "_acme-challenge.app.example.com.",
                "value": "secret-acme-proof"
            })))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&dns_server)
            .await;

        let db = test_db.db.clone();
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "dns-renewal-success-test",
        ));
        let repository = Arc::new(DefaultCertificateRepository::new(
            db.clone(),
            encryption.clone(),
        ));
        let certificate_provider = Arc::new(DnsRenewalCertificateProvider {
            completion_calls: AtomicUsize::new(0),
        });
        let domain_service = Arc::new(
            crate::DomainService::new(
                db.clone(),
                certificate_provider.clone(),
                repository.clone(),
                encryption.clone(),
            )
            .with_dns01_propagation(Arc::new(VisibleAtOnce::default())),
        );
        let domain = domain_service
            .create_domain("app.example.com", "dns-01")
            .await
            .expect("create renewal domain");

        let mut app_settings = AppSettings::default();
        app_settings.letsencrypt.email = Some("acme@example.com".to_string());
        settings::ActiveModel {
            id: Set(1),
            data: Set(serde_json::to_value(app_settings).unwrap()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert ACME settings");
        let config_dir = std::env::temp_dir().join(format!(
            "temps-dns-renewal-success-config-{}",
            uuid::Uuid::new_v4()
        ));
        let server_config = dns_renewal_test_server_config(config_dir.clone());
        let config_service = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config),
            db.clone(),
        ));

        let dns_provider_service =
            Arc::new(DnsProviderService::new(db.clone(), encryption.clone()));
        let provider = dns_provider_service
            .create(CreateProviderRequest {
                name: "pebble-dns".to_string(),
                provider_type: DnsProviderType::Pebble,
                credentials: ProviderCredentials::Pebble(PebbleCredentials {
                    management_url: dns_server.uri(),
                }),
                description: None,
                record_scope: Vec::new(),
            })
            .await
            .expect("create provider");
        let managed = dns_provider_service
            .add_managed_domain(
                provider.id,
                AddManagedDomainRequest {
                    domain: "example.com".to_string(),
                    auto_manage: true,
                    proxied_by_default: false,
                    generated_hostname_mode: None,
                    sync_generated_records: false,
                },
            )
            .await
            .expect("add managed zone");
        let mut managed_active: dns_managed_domains::ActiveModel = managed.into();
        managed_active.verified = Set(true);
        managed_active
            .update(db.as_ref())
            .await
            .expect("verify managed zone");

        let audit = Arc::new(RecordingAuditLogger::default());
        let service = TlsService::new(repository, certificate_provider.clone())
            .unwrap()
            .with_config_service(config_service)
            .with_dns_automation_gate(Arc::new(AllowingDnsAutomationGate))
            .with_audit_logger(audit.clone());
        let certificate = Certificate {
            id: domain.id,
            domain: domain.domain,
            certificate_pem: "old-certificate".to_string(),
            private_key_pem: "old-private-key".to_string(),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(7),
            last_renewed: None,
            is_wildcard: false,
            verification_method: "dns-01".to_string(),
            status: CertificateStatus::Active,
        };
        std::env::set_var("TEMPS_ALLOW_PEBBLE_PROVIDER", "1");
        let task = tokio::spawn(async move {
            let mut report = RenewalReport {
                renewed_verification_methods: Vec::new(),
                total_checked: 1,
                auto_renewed: vec![],
                renewal_failed: vec![],
                manual_action_needed: vec![],
            };
            let handled = service
                .try_dns01_renewal_with_provider(
                    &certificate,
                    &domain_service,
                    &dns_provider_service,
                    &mut report,
                )
                .await;
            (handled, report)
        });
        let (handled, report) = task.await.expect("renewal task");
        std::env::remove_var("TEMPS_ALLOW_PEBBLE_PROVIDER");

        assert!(handled);
        assert_eq!(report.auto_renewed, vec!["app.example.com"]);
        assert!(report.renewal_failed.is_empty());
        assert!(report.manual_action_needed.is_empty());
        assert_eq!(
            certificate_provider
                .completion_calls
                .load(AtomicOrdering::SeqCst),
            1
        );
        let operations = audit.operations.lock().unwrap();
        assert_eq!(operations.len(), 1);
        assert!(operations[0].1.contains("\"outcome\":\"published\""));
        assert!(operations[0].1.contains("[REDACTED]"));
        assert!(!operations[0].1.contains("secret-acme-proof"));

        let _ = std::fs::remove_dir_all(config_dir);
    }

    /// Places another order for the domain while its records propagate.
    struct ReplacedWhilePropagating {
        repository: Arc<DefaultCertificateRepository>,
        domain_id: i32,
    }

    #[async_trait::async_trait]
    impl crate::Dns01PropagationCheck for ReplacedWhilePropagating {
        async fn wait_visible(&self, _name: &str, _values: &[String]) -> bool {
            let mut order = self
                .repository
                .find_acme_order_by_domain(self.domain_id)
                .await
                .expect("read the order")
                .expect("the renewal's order");
            order.order_url = "https://acme.test/order/an-operators".to_string();
            order.created_at = chrono::Utc::now() + chrono::Duration::seconds(1);
            self.repository
                .save_acme_order(order)
                .await
                .expect("the operator's order");
            true
        }
    }

    /// An operator orders the certificate anew while its scheduled renewal
    /// waits for DNS. The renewal leaves that order alone and is not a
    /// failure: nobody has to be alerted.
    #[tokio::test]
    #[serial_test::serial(dns_renewal_db)]
    async fn a_dns_renewal_replaced_while_it_waits_is_no_failure() {
        let Some(fixture) = DnsAutomationFixture::new("dns01-replaced-renewal").await else {
            return;
        };
        let dns_server = pebble_dns_server().await;
        fixture.add_zone("example.com", dns_server.uri()).await;
        let name = "replaced.example.com";
        let domain_id = fixture
            .domain_service()
            .create_domain(name, "dns-01")
            .await
            .expect("create domain")
            .id;
        fixture.expiring_certificate(domain_id, name).await;
        let domain_service =
            fixture
                .domain_service()
                .with_dns01_propagation(Arc::new(ReplacedWhilePropagating {
                    repository: fixture.repository.clone(),
                    domain_id,
                }));
        let service = TlsService::new(
            fixture.repository.clone(),
            fixture.certificate_provider.clone(),
        )
        .unwrap()
        .with_config_service(fixture.config_service.clone())
        .with_domain_service(Arc::new(domain_service))
        .with_dns_provider_service(fixture.dns_provider_service.clone())
        .with_dns_automation_gate(default_policy_slot());

        std::env::set_var("TEMPS_ALLOW_PEBBLE_PROVIDER", "1");
        let report = service.check_and_renew_certificates(30).await;
        std::env::remove_var("TEMPS_ALLOW_PEBBLE_PROVIDER");
        let report = report.expect("run scheduled certificate renewal");

        assert_eq!(report.total_checked, 1);
        assert!(report.renewal_failed.is_empty(), "{report:?}");
        assert!(report.auto_renewed.is_empty(), "{report:?}");
        assert!(report.manual_action_needed.is_empty(), "{report:?}");
        assert_eq!(
            fixture
                .certificate_provider
                .completion_calls
                .load(AtomicOrdering::SeqCst),
            0,
            "the operator's order is not submitted"
        );
        assert!(
            !pebble_calls(&dns_server).await.is_empty(),
            "the renewal had published its records"
        );
        let order = fixture
            .repository
            .find_acme_order_by_domain(domain_id)
            .await
            .expect("read the order")
            .expect("the operator's order");
        assert_eq!(order.order_url, "https://acme.test/order/an-operators");
        assert_eq!(order.status, "pending");
    }

    /// Regression: a wildcard DNS-01 certificate whose zone a DNS provider
    /// manages was never renewed through it, because the production gate
    /// slot (claimed by no plugin) denied every unattended change. The order
    /// waited on the console for a person to click Auto-create.
    #[tokio::test]
    #[serial_test::serial(dns_renewal_db)]
    async fn test_scheduled_wildcard_renewal_publishes_through_the_zone_provider() {
        let Some(fixture) = DnsAutomationFixture::new("dns01-wildcard-renewal").await else {
            return;
        };
        let dns_server = pebble_dns_server().await;
        // Two labels above the wildcard: the lookup walks up to the zone.
        fixture.add_zone("example.com", dns_server.uri()).await;
        let domain_service = Arc::new(fixture.domain_service());
        let domain = domain_service
            .create_domain("*.preview.example.com", "dns-01")
            .await
            .expect("create wildcard domain");
        fixture
            .expiring_certificate(domain.id, "*.preview.example.com")
            .await;
        let audit = Arc::new(RecordingAuditLogger::default());
        let service = TlsService::new(
            fixture.repository.clone(),
            fixture.certificate_provider.clone(),
        )
        .unwrap()
        .with_config_service(fixture.config_service.clone())
        .with_domain_service(domain_service.clone())
        .with_dns_provider_service(fixture.dns_provider_service.clone())
        // What startup leaves in the slot when no policy plugin claims it.
        .with_dns_automation_gate(default_policy_slot())
        .with_audit_logger(audit.clone());

        std::env::set_var("TEMPS_ALLOW_PEBBLE_PROVIDER", "1");
        let report = service.check_and_renew_certificates(30).await;
        std::env::remove_var("TEMPS_ALLOW_PEBBLE_PROVIDER");
        let report = report.expect("run scheduled certificate renewal");

        assert_eq!(report.auto_renewed, vec!["*.preview.example.com"]);
        assert!(report.manual_action_needed.is_empty(), "{report:?}");
        assert!(report.renewal_failed.is_empty(), "{report:?}");
        assert_eq!(
            fixture
                .certificate_provider
                .completion_calls
                .load(AtomicOrdering::SeqCst),
            1
        );
        assert_published_then_removed(
            &pebble_calls(&dns_server).await,
            "_acme-challenge.preview.example.com.",
        );
        // Validation waited until both values were visible under one name.
        assert_eq!(
            *fixture.propagation.awaited.lock().unwrap(),
            [("_acme-challenge.preview.example.com".to_string(), 2)]
        );
        let operations = audit.operations.lock().unwrap();
        assert_eq!(operations.len(), 1);
        assert!(operations[0].1.contains("\"outcome\":\"published\""));
        assert!(operations[0].1.contains("\"zone\":\"example.com\""));
        assert!(!operations[0].1.contains("secret-acme-proof"));
    }

    /// Without a provider for the zone the scheduler creates no order, falls
    /// back to the manual notification, and says why on the domain's
    /// renewal timeline.
    #[tokio::test]
    #[serial_test::serial(dns_renewal_db)]
    async fn test_scheduled_dns01_renewal_without_a_zone_provider_records_why() {
        let Some(fixture) = DnsAutomationFixture::new("dns01-no-provider").await else {
            return;
        };
        let dns_server = pebble_dns_server().await;
        // A provider for another zone must not be picked.
        fixture.add_zone("example.org", dns_server.uri()).await;
        let domain_service = Arc::new(fixture.domain_service());
        let domain = domain_service
            .create_domain("*.preview.example.com", "dns-01")
            .await
            .expect("create wildcard domain");
        fixture
            .expiring_certificate(domain.id, "*.preview.example.com")
            .await;
        let service = TlsService::new(
            fixture.repository.clone(),
            fixture.certificate_provider.clone(),
        )
        .unwrap()
        .with_config_service(fixture.config_service.clone())
        .with_domain_service(domain_service.clone())
        .with_dns_provider_service(fixture.dns_provider_service.clone())
        .with_dns_automation_gate(default_policy_slot());

        let report = service
            .check_and_renew_certificates(30)
            .await
            .expect("run scheduled certificate renewal");

        assert!(report.auto_renewed.is_empty());
        assert_eq!(report.manual_action_needed.len(), 1);
        assert!(pebble_calls(&dns_server).await.is_empty());
        assert!(fixture
            .repository
            .find_acme_order_by_domain(domain.id)
            .await
            .expect("query order")
            .is_none());
        let (attempts, _) = domain_service
            .list_renewal_attempts(domain.id, 1, 20)
            .await
            .expect("list renewal attempts");
        let attempt = attempts
            .iter()
            .find(|attempt| attempt.stage == "dns_automation")
            .expect("the fallback reason is recorded");
        assert_eq!(attempt.outcome, "manual");
        assert_eq!(attempt.error_type.as_deref(), Some("no_dns_provider"));
        let error = attempt.error.as_deref().unwrap_or_default();
        assert!(error.contains("*.preview.example.com"), "{error}");
        assert!(error.contains("automatic DNS"), "{error}");
    }

    /// First issuance and the console's renew create the order in the
    /// request; Temps then completes that order through the zone's provider
    /// instead of leaving it for Auto-create.
    #[tokio::test]
    #[serial_test::serial(dns_renewal_db)]
    async fn test_console_dns01_order_completes_through_the_zone_provider() {
        let Some(fixture) = DnsAutomationFixture::new("dns01-console-order").await else {
            return;
        };
        let dns_server = pebble_dns_server().await;
        fixture.add_zone("example.com", dns_server.uri()).await;
        let audit = Arc::new(RecordingAuditLogger::default());
        let gate = default_policy_slot();
        let domain_service = fixture.domain_service();
        let domain = domain_service
            .create_domain("*.preview.example.com", "dns-01")
            .await
            .expect("create wildcard domain");
        let challenge = domain_service
            .request_challenge("*.preview.example.com", "acme@example.com")
            .await
            .expect("create the order, as the console does");
        assert_eq!(challenge.status, "pending");
        let automation = crate::Dns01Automation {
            providers: fixture.dns_provider_service.as_ref(),
            policy: crate::Dns01Policy::Unattended(Some(gate.as_ref())),
            audit: Some(audit.as_ref()),
            report_telemetry: false,
        };

        std::env::set_var("TEMPS_ALLOW_PEBBLE_PROVIDER", "1");
        // A task started for an order that was replaced since leaves the
        // domain's current order alone.
        let stale = domain_service
            .complete_dns01_order_through_provider(
                domain.id,
                "token-of-a-replaced-order",
                "acme@example.com",
                &automation,
            )
            .await;
        let outcome = domain_service
            .complete_dns01_order_through_provider(
                domain.id,
                &challenge.token,
                "acme@example.com",
                &automation,
            )
            .await;
        std::env::remove_var("TEMPS_ALLOW_PEBBLE_PROVIDER");

        let stale = stale.expect_err("another order's task must not publish");
        assert!(stale.to_string().contains("replaced"), "{stale}");

        assert_eq!(
            outcome.expect("complete the order"),
            crate::Dns01Outcome::Issued
        );
        assert_published_then_removed(
            &pebble_calls(&dns_server).await,
            "_acme-challenge.preview.example.com.",
        );
        let renewed = domain_service
            .get_domain("*.preview.example.com")
            .await
            .expect("read domain")
            .expect("domain exists");
        assert_eq!(renewed.status, "active");
        assert_eq!(audit.operations.lock().unwrap().len(), 1);
    }

    /// A create the provider may have applied without saying so leaves a TXT
    /// record only a person can remove. Nobody follows the background run,
    /// so the domain's renewal timeline says so.
    #[tokio::test]
    #[serial_test::serial(dns_renewal_db)]
    async fn test_console_dns01_order_records_manual_dns_cleanup_in_history() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let Some(fixture) = DnsAutomationFixture::new("dns01-manual-cleanup").await else {
            return;
        };
        let dns_server = MockServer::start().await;
        // The create fails without saying whether it was applied.
        Mock::given(method("POST"))
            .and(path("/set-txt"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&dns_server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&dns_server)
            .await;
        fixture.add_zone("example.com", dns_server.uri()).await;
        let gate = default_policy_slot();
        let domain_service = fixture.domain_service();
        let domain = domain_service
            .create_domain("*.preview.example.com", "dns-01")
            .await
            .expect("create wildcard domain");
        let challenge = domain_service
            .request_challenge("*.preview.example.com", "acme@example.com")
            .await
            .expect("create the order, as the console does");
        let audit = Arc::new(RecordingAuditLogger::default());
        let automation = crate::Dns01Automation {
            providers: fixture.dns_provider_service.as_ref(),
            policy: crate::Dns01Policy::Unattended(Some(gate.as_ref())),
            audit: Some(audit.as_ref()),
            report_telemetry: false,
        };

        std::env::set_var("TEMPS_ALLOW_PEBBLE_PROVIDER", "1");
        let outcome = domain_service
            .complete_dns01_order_through_provider(
                domain.id,
                &challenge.token,
                "acme@example.com",
                &automation,
            )
            .await;
        std::env::remove_var("TEMPS_ALLOW_PEBBLE_PROVIDER");

        assert!(outcome.is_err(), "publishing failed: {outcome:?}");
        assert_eq!(
            fixture
                .certificate_provider
                .completion_calls
                .load(AtomicOrdering::SeqCst),
            0
        );
        let (attempts, _) = domain_service
            .list_renewal_attempts(domain.id, 1, 20)
            .await
            .expect("list renewal attempts");
        let manual = attempts
            .iter()
            .find(|attempt| attempt.error_type.as_deref() == Some("manual_dns_cleanup"))
            .unwrap_or_else(|| panic!("manual cleanup is recorded: {attempts:?}"));
        assert_eq!(manual.stage, "dns_automation");
        assert_eq!(manual.outcome, "manual");
        let error = manual.error.as_deref().unwrap_or_default();
        assert!(error.contains("Manual DNS cleanup required"), "{error}");
        // It names the order that left the records: the domain may have a
        // newer one by the time someone reads it.
        let order_url = fixture
            .repository
            .find_acme_order_by_domain(domain.id)
            .await
            .expect("query order")
            .expect("the order keeps its receipt")
            .order_url;
        assert!(error.contains(&order_url), "{error}");
        assert!(error.contains("only if"), "{error}");
        assert!(!error.contains("secret-acme-proof"), "{error}");
        // The failed publish keeps its own entry.
        assert!(attempts.iter().any(|attempt| attempt.outcome == "failed"
            && attempt.error_type.as_deref() == Some("dns_automation_failed")));
    }
    use crate::tls::errors::ProviderError;
    use crate::tls::models::{
        Certificate, CertificateFilter, CertificateStatus, ChallengeData, ChallengeType,
        DnsChallengeData, ProvisioningResult, ValidationResult,
    };
    use crate::tls::providers::CertificateProvider;
    use crate::tls::repository::test_utils::MockCertificateRepository;
    use crate::tls::repository::DefaultCertificateRepository;
    use temps_test_utils::TestDatabase;

    #[tokio::test]
    async fn test_builder_pattern() {
        // Create mock components
        let provider = Arc::new(MockCertificateProvider::new());

        // For now, we'll just test that the builder requires all components
        let result_missing_repo = TlsServiceBuilder::new()
            .with_cert_provider(provider.clone())
            .build();
        assert!(result_missing_repo.is_err());

        // Test successful build requires all components
        // Note: We can't fully test the builder without proper mocks for ConfigService
        // which requires a database connection. This would be better tested in integration tests.
    }

    // Mock implementations for testing
    struct MockCertificateProvider;

    impl MockCertificateProvider {
        fn new() -> Self {
            Self
        }
    }

    #[async_trait::async_trait]
    impl CertificateProvider for MockCertificateProvider {
        async fn provision(
            &self,
            domain: &str,
            _challenge: ChallengeType,
            _email: &str,
        ) -> Result<ProvisioningResult, ProviderError> {
            Ok(ProvisioningResult::Certificate(Certificate {
                id: 1,
                domain: domain.to_string(),
                certificate_pem: "mock cert".to_string(),
                private_key_pem: "mock key".to_string(),
                expiration_time: chrono::Utc::now() + chrono::Duration::days(90),
                last_renewed: None,
                is_wildcard: domain.starts_with("*."),
                verification_method: "http-01".to_string(),
                status: CertificateStatus::Active,
            }))
        }

        async fn complete_challenge(
            &self,
            _domain: &str,
            _challenge_data: &ChallengeData,
            _email: &str,
        ) -> Result<Certificate, ProviderError> {
            Ok(Certificate {
                id: 1,
                domain: _domain.to_string(),
                certificate_pem: "completed cert".to_string(),
                private_key_pem: "completed key".to_string(),
                expiration_time: chrono::Utc::now() + chrono::Duration::days(90),
                last_renewed: None,
                is_wildcard: _domain.starts_with("*."),
                verification_method: "http-01".to_string(),
                status: CertificateStatus::Active,
            })
        }

        fn supported_challenges(&self) -> Vec<ChallengeType> {
            vec![ChallengeType::Http01]
        }

        async fn validate_prerequisites(
            &self,
            _domain: &str,
            _email: &str,
        ) -> Result<ValidationResult, ProviderError> {
            Ok(ValidationResult {
                is_valid: true,
                errors: vec![],
                warnings: vec![],
            })
        }

        async fn cancel_order(&self, _domain: &str) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_builder_missing_components() {
        let result = TlsServiceBuilder::new().build();
        assert!(matches!(result, Err(BuilderError::MissingRepository)));
    }

    #[tokio::test]
    async fn test_provision_certificate_http01() {
        let provider = Arc::new(MockCertificateProvider::new());

        // Note: Can't create full service without ConfigService
        // But we can test the provider directly
        let result = provider
            .provision(
                "test.example.com",
                ChallengeType::Http01,
                "test@example.com",
            )
            .await;
        assert!(result.is_ok());

        match result.unwrap() {
            ProvisioningResult::Certificate(cert) => {
                assert_eq!(cert.domain, "test.example.com");
                assert_eq!(cert.verification_method, "http-01");
            }
            _ => panic!("Expected certificate result"),
        }
    }

    #[tokio::test]
    async fn test_certificate_expiry_check() {
        let mut cert = Certificate {
            id: 1,
            domain: "example.com".to_string(),
            certificate_pem: "cert".to_string(),
            private_key_pem: "key".to_string(),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(10),
            last_renewed: None,
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            status: CertificateStatus::Active,
        };

        // Should need renewal (less than 30 days)
        assert!(cert.needs_renewal());
        assert!(!cert.is_expired());

        // Test expired cert
        cert.expiration_time = chrono::Utc::now() - chrono::Duration::days(1);
        assert!(cert.is_expired());
        assert!(cert.needs_renewal());
    }

    #[tokio::test]
    async fn test_repository_certificate_lifecycle() {
        let repo = MockCertificateRepository::new();

        let cert = Certificate {
            id: 1,
            domain: "lifecycle.example.com".to_string(),
            certificate_pem: "cert_pem".to_string(),
            private_key_pem: "key_pem".to_string(),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(90),
            last_renewed: Some(chrono::Utc::now()),
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            status: CertificateStatus::Active,
        };

        // Save certificate
        let saved = repo.save_certificate(cert.clone()).await.unwrap();
        assert_eq!(saved.domain, cert.domain);

        // Find certificate
        let found = repo.find_certificate(&cert.domain).await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().domain, cert.domain);

        // Update status
        repo.update_certificate_status(&cert.domain, CertificateStatus::Expired)
            .await
            .unwrap();

        // Verify status updated
        let updated = repo.find_certificate(&cert.domain).await.unwrap().unwrap();
        assert!(matches!(updated.status, CertificateStatus::Expired));
    }

    #[tokio::test]
    async fn test_dns_challenge_data_storage() {
        let repo = MockCertificateRepository::new();

        let challenge = DnsChallengeData {
            domain: "dns.example.com".to_string(),
            txt_record_name: "_acme-challenge.dns.example.com".to_string(),
            txt_record_value: "challenge_value_123".to_string(),
            order_url: Some("https://acme.example.com/order/123".to_string()),
            created_at: chrono::Utc::now(),
        };

        // Save DNS challenge
        repo.save_dns_challenge(challenge.clone()).await.unwrap();

        // Find DNS challenge
        let found = repo.find_dns_challenge(&challenge.domain).await.unwrap();
        assert!(found.is_some());

        let found_challenge = found.unwrap();
        assert_eq!(found_challenge.txt_record_value, challenge.txt_record_value);
        assert_eq!(found_challenge.txt_record_name, challenge.txt_record_name);
    }

    #[tokio::test]
    async fn test_wildcard_certificate_detection() {
        let wildcard_cert = Certificate {
            id: 1,
            domain: "*.example.com".to_string(),
            certificate_pem: "cert".to_string(),
            private_key_pem: "key".to_string(),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(90),
            last_renewed: None,
            is_wildcard: true,
            verification_method: "http-01".to_string(),
            status: CertificateStatus::Active,
        };

        assert!(wildcard_cert.is_wildcard);
        assert!(wildcard_cert.domain.starts_with("*."));

        let regular_cert = Certificate {
            id: 1,
            domain: "www.example.com".to_string(),
            certificate_pem: "cert".to_string(),
            private_key_pem: "key".to_string(),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(90),
            last_renewed: None,
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            status: CertificateStatus::Active,
        };

        assert!(!regular_cert.is_wildcard);
        assert!(!regular_cert.domain.starts_with("*."));
    }

    #[tokio::test]
    async fn test_provider_validation() {
        let provider = MockCertificateProvider::new();

        // Test validation
        let result = provider
            .validate_prerequisites("test.example.com", "test@example.com")
            .await
            .unwrap();
        assert!(result.is_valid);
        assert!(result.errors.is_empty());
        assert!(result.warnings.is_empty());

        // Test supported challenges
        let challenges = provider.supported_challenges();
        assert_eq!(challenges.len(), 1);
        assert!(challenges.contains(&ChallengeType::Http01));
    }

    #[tokio::test]
    async fn test_tls_service_with_real_database() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));

        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));
        let provider = Arc::new(MockCertificateProvider::new());

        let service = TlsService::new(repo.clone(), provider).unwrap();

        // Test provisioning a certificate
        let cert = service
            .provision_certificate("test.example.com", "test@example.com")
            .await;
        assert!(cert.is_ok());

        let cert = cert.unwrap();
        assert_eq!(cert.domain, "test.example.com");

        // Test finding the certificate
        let found = service.get_certificate("test.example.com").await;
        assert!(found.is_ok());
        assert!(found.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_certificate_renewal_with_database() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));

        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));

        // Create a certificate that needs renewal
        let cert = Certificate {
            id: 1,
            domain: "renew.example.com".to_string(),
            certificate_pem: "old cert".to_string(),
            private_key_pem: "old key".to_string(),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(15), // Needs renewal
            last_renewed: None,
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            status: CertificateStatus::Active,
        };

        // Save it
        let saved = repo.save_certificate(cert.clone()).await.unwrap();
        assert!(saved.needs_renewal());

        // Create service and renew
        let provider = Arc::new(MockCertificateProvider::new());

        let service = TlsService::new(repo.clone(), provider).unwrap();

        let renewed = service
            .renew_certificate("renew.example.com", "test@example.com")
            .await;
        assert!(renewed.is_ok());

        // Check that the certificate was updated
        let updated = repo
            .find_certificate("renew.example.com")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.certificate_pem, "mock cert"); // From MockCertificateProvider
    }

    #[tokio::test]
    async fn test_dns_challenge_flow_with_database() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));

        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));

        // Save DNS challenge data
        let challenge = DnsChallengeData {
            domain: "dns.example.com".to_string(),
            txt_record_name: "_acme-challenge.dns.example.com".to_string(),
            txt_record_value: "challenge123".to_string(),
            order_url: Some("https://acme.test/order/123".to_string()),
            created_at: chrono::Utc::now(),
        };

        repo.save_dns_challenge(challenge.clone()).await.unwrap();

        // Find it
        let found = repo.find_dns_challenge("dns.example.com").await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().txt_record_value, "challenge123");

        // Delete it
        repo.delete_dns_challenge("dns.example.com").await.unwrap();

        // Verify it's gone
        let not_found = repo.find_dns_challenge("dns.example.com").await.unwrap();
        assert!(not_found.is_none());
    }

    #[tokio::test]
    async fn test_list_certificates_with_filters() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));

        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));

        // Add multiple certificates with different statuses
        let active_cert = Certificate {
            id: 1,
            domain: "active.example.com".to_string(),
            certificate_pem: "cert".to_string(),
            private_key_pem: "key".to_string(),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(60),
            last_renewed: None,
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            status: CertificateStatus::Active,
        };

        let expired_cert = Certificate {
            id: 2,
            domain: "expired.example.com".to_string(),
            certificate_pem: "cert".to_string(),
            private_key_pem: "key".to_string(),
            expiration_time: chrono::Utc::now() - chrono::Duration::days(1),
            last_renewed: None,
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            status: CertificateStatus::Expired,
        };

        let wildcard_cert = Certificate {
            id: 3,
            domain: "*.wildcard.example.com".to_string(),
            certificate_pem: "cert".to_string(),
            private_key_pem: "key".to_string(),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(90),
            last_renewed: None,
            is_wildcard: true,
            verification_method: "http-01".to_string(),
            status: CertificateStatus::Active,
        };

        repo.save_certificate(active_cert).await.unwrap();
        repo.save_certificate(expired_cert).await.unwrap();
        repo.save_certificate(wildcard_cert).await.unwrap();

        // Test filter by status
        let filter = CertificateFilter {
            status: Some(CertificateStatus::Active),
            ..Default::default()
        };

        let active_certs = repo.list_certificates(filter).await.unwrap();
        assert_eq!(active_certs.len(), 2); // active and wildcard

        // Test filter by wildcard
        let filter = CertificateFilter {
            is_wildcard: Some(true),
            ..Default::default()
        };

        let wildcard_certs = repo.list_certificates(filter).await.unwrap();
        assert_eq!(wildcard_certs.len(), 1);
        assert_eq!(wildcard_certs[0].domain, "*.wildcard.example.com");

        // Test filter by expiring soon (includes already expired)
        let filter = CertificateFilter {
            expiring_within_days: Some(30),
            ..Default::default()
        };

        let expiring_certs = repo.list_certificates(filter).await.unwrap();
        assert_eq!(expiring_certs.len(), 1); // The expired cert is included
        assert_eq!(expiring_certs[0].domain, "expired.example.com");
    }

    #[tokio::test]
    async fn test_acme_account_storage() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));

        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));

        use crate::tls::models::AcmeAccount;

        let account = AcmeAccount {
            email: "test_acme_account@example.com".to_string(),
            environment: "staging".to_string(),
            credentials: r#"{"id":"test123","key":"secret"}"#.to_string(),
            created_at: chrono::Utc::now(),
        };

        // Save account
        repo.save_acme_account(account.clone()).await.unwrap();

        // Find account
        let found = repo
            .find_acme_account("test_acme_account@example.com", "staging")
            .await
            .unwrap();
        assert!(found.is_some());

        let found_account = found.unwrap();
        assert_eq!(found_account.email, "test_acme_account@example.com");
        assert_eq!(found_account.environment, "staging");
        assert!(found_account.credentials.contains("test123"));
    }

    #[tokio::test]
    async fn test_certificate_status_transitions() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));

        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));

        // Create a pending certificate
        let cert = Certificate {
            id: 1,
            domain: "status.example.com".to_string(),
            certificate_pem: String::new(),
            private_key_pem: String::new(),
            expiration_time: chrono::Utc::now(),
            last_renewed: None,
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            status: CertificateStatus::Pending,
        };

        repo.save_certificate(cert).await.unwrap();

        // Transition to PendingDns
        repo.update_certificate_status("status.example.com", CertificateStatus::PendingDns)
            .await
            .unwrap();

        let cert = repo
            .find_certificate("status.example.com")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(cert.status, CertificateStatus::PendingDns));

        // Transition to Active
        repo.update_certificate_status("status.example.com", CertificateStatus::Active)
            .await
            .unwrap();

        let cert = repo
            .find_certificate("status.example.com")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(cert.status, CertificateStatus::Active));

        // Transition to Failed
        repo.update_certificate_status(
            "status.example.com",
            CertificateStatus::Failed {
                error: "Test error".to_string(),
                error_type: "TestType".to_string(),
            },
        )
        .await
        .unwrap();

        let cert = repo
            .find_certificate("status.example.com")
            .await
            .unwrap()
            .unwrap();
        match cert.status {
            CertificateStatus::Failed { error, error_type } => {
                assert_eq!(error, "Test error");
                assert_eq!(error_type, "TestType");
            }
            _ => panic!("Expected Failed status"),
        }
    }

    // ============================================================================
    // Pebble Integration Tests (require Docker)
    // ============================================================================

    use crate::tls::providers::LetsEncryptProvider;
    use temps_test_containers::TestContainerExt;
    use testcontainers::{runners::AsyncRunner, GenericImage, ImageExt};

    /// Test HTTP-01 challenge flow with Pebble ACME server
    /// Requires Docker to be running
    ///
    /// Note: This test is ignored by default because it requires additional setup:
    /// 1. Pebble uses self-signed certificates that instant-acme cannot validate
    /// 2. To run this test, you need to configure system trust for Pebble's CA cert
    /// 3. Or modify instant-acme to skip TLS verification (not recommended)
    ///
    /// For full integration testing with real validation:
    /// 1. Start pebble-challtestsrv for DNS resolution
    /// 2. Run an HTTP server on port 80 serving .well-known/acme-challenge/<token>
    /// 3. Configure DNS to resolve test domains to the challenge server
    ///
    /// To run: cargo test --lib -p temps-domains test_http01_with_pebble -- --ignored
    #[tokio::test]
    #[ignore = "manual: needs Pebble's CA trusted by the host; not run in CI"]
    async fn test_http01_with_pebble() {
        // Start Pebble container with validation always passing (for testing)
        let container = GenericImage::new("letsencrypt/pebble", "latest")
            .with_env_var("PEBBLE_VA_ALWAYS_VALID", "1")
            .with_env_var("PEBBLE_VA_NOSLEEP", "1")
            .with_test_labels()
            .start()
            .await
            .expect("Failed to start Pebble container");

        // Get the mapped port for ACME endpoint
        let acme_port = container
            .get_host_port_ipv4(14000)
            .await
            .expect("Failed to get Pebble port");

        // Wait for Pebble to be ready
        tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;

        // Setup test environment
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));

        // Configure provider to use Pebble
        std::env::set_var(
            "ACME_DIRECTORY_URL",
            format!("https://localhost:{}/dir", acme_port),
        );

        let provider = Arc::new(LetsEncryptProvider::new(repo.clone()));

        let test_domain = "test.example.com";
        let test_email = "test@example.com";

        // Step 1: Provision - initiates HTTP-01 challenge
        let result = provider
            .provision(test_domain, ChallengeType::Http01, test_email)
            .await;

        assert!(
            result.is_ok(),
            "Provision should succeed: {:?}",
            result.as_ref().err()
        );
        let challenge_data = match result.unwrap() {
            ProvisioningResult::Challenge(challenge) => {
                assert_eq!(challenge.challenge_type, ChallengeType::Http01);
                assert!(!challenge.token.is_empty());
                assert!(!challenge.key_authorization.is_empty());
                challenge
            }
            _ => panic!("Expected challenge result"),
        };

        // Step 2: Complete challenge - in real scenario, the token would be served via HTTP
        // For testing with PEBBLE_VA_ALWAYS_VALID=1, Pebble will accept without checking
        let cert_result = provider
            .complete_challenge(test_domain, &challenge_data, test_email)
            .await;

        assert!(cert_result.is_ok(), "Challenge completion should succeed");
        let certificate = cert_result.unwrap();

        // Verify certificate was issued
        assert_eq!(certificate.domain, test_domain);
        assert!(!certificate.certificate_pem.is_empty());
        assert!(!certificate.private_key_pem.is_empty());
        assert_eq!(certificate.status, CertificateStatus::Active);
        assert_eq!(certificate.verification_method, "http-01");

        // Cleanup
        std::mem::drop(container);
        println!("✅ HTTP-01 Pebble integration test passed!");
        println!("   - Certificate issued for: {}", test_domain);
        println!("   - Status: {:?}", certificate.status);
    }

    /// Test DNS-01 challenge for wildcard domains with Pebble
    /// Requires Docker to be running
    ///
    /// Note: This test is ignored by default because it requires additional setup:
    /// 1. Pebble uses self-signed certificates that instant-acme cannot validate
    /// 2. For full DNS validation testing, you need pebble-challtestsrv
    ///
    /// To run: cargo test --lib -p temps-domains test_dns01_wildcard_with_pebble -- --ignored
    #[tokio::test]
    #[ignore = "manual: needs Pebble's CA trusted by the host; not run in CI"]
    async fn test_dns01_wildcard_with_pebble() {
        // Start Pebble container with validation always passing
        let container = GenericImage::new("letsencrypt/pebble", "latest")
            .with_env_var("PEBBLE_VA_ALWAYS_VALID", "1")
            .with_env_var("PEBBLE_VA_NOSLEEP", "1")
            .with_test_labels()
            .start()
            .await
            .expect("Failed to start Pebble container");

        let acme_port = container
            .get_host_port_ipv4(14000)
            .await
            .expect("Failed to get Pebble port");

        tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;

        // Setup
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));

        std::env::set_var(
            "ACME_DIRECTORY_URL",
            format!("https://localhost:{}/dir", acme_port),
        );

        let provider = Arc::new(LetsEncryptProvider::new(repo));

        let wildcard_domain = "*.wildcard.example.com";
        let test_email = "test@example.com";

        // Step 1: Provision wildcard certificate (must use DNS-01)
        let result = provider
            .provision(wildcard_domain, ChallengeType::Dns01, test_email)
            .await;

        assert!(result.is_ok(), "Provision should succeed");
        let challenge_data = match result.unwrap() {
            ProvisioningResult::Challenge(challenge) => {
                assert_eq!(challenge.challenge_type, ChallengeType::Dns01);
                assert!(!challenge.dns_txt_records.is_empty());

                // Verify DNS TXT record format
                for record in &challenge.dns_txt_records {
                    assert!(record.name.starts_with("_acme-challenge."));
                    assert!(!record.value.is_empty());
                }
                challenge
            }
            _ => panic!("Expected challenge result"),
        };

        // Step 2: Complete challenge - in real scenario, DNS TXT records would be published
        // For testing with PEBBLE_VA_ALWAYS_VALID=1, Pebble will accept without checking
        let cert_result = provider
            .complete_challenge(wildcard_domain, &challenge_data, test_email)
            .await;

        assert!(cert_result.is_ok(), "Challenge completion should succeed");
        let certificate = cert_result.unwrap();

        // Verify wildcard certificate was issued
        assert_eq!(certificate.domain, wildcard_domain);
        assert!(!certificate.certificate_pem.is_empty());
        assert!(!certificate.private_key_pem.is_empty());
        assert_eq!(certificate.status, CertificateStatus::Active);
        assert_eq!(certificate.verification_method, "dns-01");
        assert!(certificate.is_wildcard);

        // Cleanup
        std::mem::drop(container);
        println!("✅ DNS-01 wildcard Pebble integration test passed!");
        println!("   - Wildcard certificate issued for: {}", wildcard_domain);
        println!("   - Status: {:?}", certificate.status);
    }

    /// Test that HTTP-01 is rejected for wildcard domains
    /// Requires Docker to be running
    ///
    /// Validates that the provider correctly rejects HTTP-01 challenges for wildcard domains
    /// since RFC 8555 requires DNS-01 for wildcards.
    ///
    /// Note: This test is ignored by default because it requires Pebble CA certificate trust setup.
    /// To run: cargo test --lib -p temps-domains test_http01_rejected_for_wildcard_with_pebble -- --ignored
    #[tokio::test]
    #[ignore = "manual: needs Pebble's CA trusted by the host; not run in CI"]
    async fn test_http01_rejected_for_wildcard_with_pebble() {
        let container = GenericImage::new("letsencrypt/pebble", "latest")
            .with_env_var("PEBBLE_VA_ALWAYS_VALID", "1")
            .with_env_var("PEBBLE_VA_NOSLEEP", "1")
            .with_test_labels()
            .start()
            .await
            .expect("Failed to start Pebble container");

        let acme_port = container
            .get_host_port_ipv4(14000)
            .await
            .expect("Failed to get Pebble port");

        tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;

        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));

        std::env::set_var(
            "ACME_DIRECTORY_URL",
            format!("https://localhost:{}/dir", acme_port),
        );

        let provider = Arc::new(LetsEncryptProvider::new(repo));

        let wildcard_domain = "*.blocked.example.com";
        let test_email = "test@example.com";

        // Try HTTP-01 with wildcard (should be rejected by our validation)
        let result = provider
            .provision(wildcard_domain, ChallengeType::Http01, test_email)
            .await;

        assert!(result.is_err(), "HTTP-01 should be rejected for wildcards");
        let error = result.unwrap_err();
        let error_msg = error.to_string();
        assert!(
            error_msg.contains("wildcard") || error_msg.contains("DNS-01"),
            "Error should mention wildcard or DNS-01, got: {}",
            error_msg
        );

        std::mem::drop(container);
        println!("✅ HTTP-01 wildcard rejection test passed!");
        println!("   - Correctly rejected HTTP-01 for wildcard domain");
    }

    /// Test certificate expiration and renewal detection
    #[tokio::test]
    async fn test_certificate_expiration_and_renewal() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));
        let provider = Arc::new(MockCertificateProvider::new());
        let service = TlsService::new(repo.clone(), provider).unwrap();

        // Create certificate expiring soon
        let expiring_cert = Certificate {
            id: 1,
            domain: "expiring.example.com".to_string(),
            certificate_pem: "cert".to_string(),
            private_key_pem: "key".to_string(),
            expiration_time: chrono::Utc::now() + chrono::Duration::days(15),
            last_renewed: None,
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            status: CertificateStatus::Active,
        };

        repo.save_certificate(expiring_cert.clone()).await.unwrap();

        // Check if renewal is needed
        let needs_renewal = service.needs_renewal(&expiring_cert.domain).await.unwrap();
        assert!(needs_renewal, "Certificate should need renewal");

        // Find expiring certificates
        let expiring = repo.find_expiring_certificates(30).await.unwrap();
        assert_eq!(expiring.len(), 1);
        assert_eq!(expiring[0].domain, "expiring.example.com");

        println!("✅ Certificate expiration detection test passed!");
    }

    /// Test ACME account persistence across sessions
    #[tokio::test]
    async fn test_acme_account_persistence() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));

        let account = AcmeAccount {
            email: "persist@example.com".to_string(),
            environment: "staging".to_string(),
            credentials: r#"{"id":"account123","key":"secret"}"#.to_string(),
            created_at: chrono::Utc::now(),
        };

        // Save account
        repo.save_acme_account(account.clone()).await.unwrap();

        // Retrieve account
        let retrieved = repo
            .find_acme_account("persist@example.com", "staging")
            .await
            .unwrap()
            .expect("Account should exist");

        assert_eq!(retrieved.email, account.email);
        assert_eq!(retrieved.environment, account.environment);
        assert!(retrieved.credentials.contains("account123"));

        // Different environment should not exist
        let not_found = repo
            .find_acme_account("persist@example.com", "production")
            .await
            .unwrap();
        assert!(not_found.is_none());

        println!("✅ ACME account persistence test passed!");
    }

    fn test_server_config() -> Arc<temps_config::ServerConfig> {
        Arc::new(
            temps_config::ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgres://test:test@localhost/test".to_string(),
                None,
                None,
            )
            .expect("failed to build test ServerConfig"),
        )
    }

    /// Regression test for the auto-renewal bug: `TlsService` built without
    /// `.with_config_service(...)` always resolves an empty ACME contact email
    /// (`get_acme_email` returns `String::new()`), so every background renewal
    /// failed with "User email is required for Let's Encrypt certificate
    /// provisioning" even when an operator had configured `letsencrypt.email`.
    #[tokio::test]
    async fn test_get_acme_email_reads_configured_letsencrypt_email() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repo = Arc::new(DefaultCertificateRepository::new(
            db.clone(),
            encryption_service,
        ));
        let provider = Arc::new(MockCertificateProvider::new());

        let config_service = Arc::new(temps_config::ConfigService::new(test_server_config(), db));
        config_service
            .update_settings(temps_config::AppSettings {
                letsencrypt: temps_config::LetsEncryptSettings {
                    email: Some("ops@example.com".to_string()),
                    environment: "production".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();

        let service = TlsService::new(repo, provider)
            .unwrap()
            .with_config_service(config_service.clone());

        assert_eq!(service.get_acme_email().await, "ops@example.com");
    }

    /// Without a wired `config_service` (the pre-fix state), the ACME contact
    /// email must be empty, not a placeholder -- callers use emptiness to
    /// refuse issuance rather than register a bogus contact.
    #[tokio::test]
    async fn test_get_acme_email_empty_without_config_service() {
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repo = Arc::new(DefaultCertificateRepository::new(db, encryption_service));
        let provider = Arc::new(MockCertificateProvider::new());

        let service = TlsService::new(repo, provider).unwrap();

        assert_eq!(service.get_acme_email().await, "");
    }

    // ── ADR-041 §7a: Renewal dispatch alias tests ─────────────────────────────
    //
    // These tests verify that the alias mapping in `check_and_renew_certificates`
    // routes each `verification_method` value to the correct renewal path. They
    // use only `MockCertificateRepository` and `MockCertificateProvider` — no
    // real ACME server, real database, or network I/O.
    //
    // The setup intentionally wires no `config_service` so `get_acme_email()`
    // returns "". With an empty email, `provision_certificate` returns
    // `Err(TlsError::Configuration(...))`, causing the HTTP-01 path to push the
    // cert to `renewal_failed`. This is exactly what distinguishes it from the
    // `manual` path (→ `manual_action_needed`) and the unknown-method path
    // (→ silently skipped, nothing in any report field).

    fn expiring_cert(domain: &str, verification_method: &str) -> Certificate {
        Certificate {
            id: 1,
            domain: domain.to_string(),
            certificate_pem: "test-cert-pem".to_string(),
            private_key_pem: "test-key-pem".to_string(),
            // 10 days → within the 30-day renewal threshold
            expiration_time: chrono::Utc::now() + chrono::Duration::days(10),
            last_renewed: None,
            is_wildcard: false,
            verification_method: verification_method.to_string(),
            status: CertificateStatus::Active,
        }
    }

    /// Valid until 2028, under an authority browsers stop trusting on
    /// 15 March 2027.
    fn distrusted_cert(id: i32, domain: &str, verification_method: &str) -> Certificate {
        Certificate {
            id,
            certificate_pem: temps_core::certificate_trust::testing::P256_AUTHORITY_CERTIFICATE
                .to_string(),
            expiration_time: "2028-01-01T00:00:00Z".parse().unwrap(),
            ..expiring_cert(domain, verification_method)
        }
    }

    /// What browsers are about to refuse is renewed, or reported when only
    /// somebody can replace it, by the date they refuse it. The neighbours
    /// are left alone: only their authority differs.
    #[tokio::test]
    async fn a_certificate_browsers_refuse_early_is_renewed_before_that_date() {
        let _root = temps_core::certificate_trust::testing::trust_the_example_root();
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
        use temps_entities::notification_preferences;
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping early renewal test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        let db = test_db.db.clone();
        // The day before the date, whenever this runs.
        let refused_at: temps_core::UtcDateTime = "2027-03-15T00:00:00Z".parse().unwrap();
        let window = i32::try_from((refused_at - Utc::now()).num_days().max(0) + 1).unwrap();
        let preferences = temps_notifications::NotificationPreferences {
            ssl_days_before_expiration: window,
            ..Default::default()
        };
        notification_preferences::Entity::delete_many()
            .exec(db.as_ref())
            .await
            .unwrap();
        notification_preferences::ActiveModel {
            preferences: Set(serde_json::to_string(&preferences).unwrap()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let repo = Arc::new(MockCertificateRepository::new());
        for (id, domain, method) in [
            (1, "renewed.example.com", "http-01"),
            (2, "uploaded.example.com", "manual"),
        ] {
            let refused = Certificate {
                expiration_time: Utc::now() + chrono::Duration::days(2000),
                ..distrusted_cert(id, domain, method)
            };
            let neighbour = Certificate {
                id: id + 10,
                domain: format!("neighbour-{domain}"),
                certificate_pem: "test-cert-pem".to_string(),
                ..refused.clone()
            };
            repo.save_certificate(refused).await.unwrap();
            repo.save_certificate(neighbour).await.unwrap();
        }
        let service = TlsService::new(repo, Arc::new(MockCertificateProvider::new()))
            .unwrap()
            .with_db(db);
        let report = service.check_and_renew_certificates(window).await.unwrap();

        // No ACME email is configured, so the one that was tried failed.
        let tried: Vec<_> = report
            .renewal_failed
            .iter()
            .map(|failure| failure.domain.as_str())
            .collect();
        assert_eq!(tried, ["renewed.example.com"]);
        let reported: Vec<_> = report
            .manual_action_needed
            .iter()
            .map(|needed| (needed.domain.as_str(), needed.expires_at))
            .collect();
        assert_eq!(reported, [("uploaded.example.com", refused_at)]);
    }

    /// Renewing starts a third of the accepted lifetime ahead, not of the
    /// printed one.
    #[test]
    fn the_renewal_window_counts_the_time_browsers_accept_it() {
        let _root = temps_core::certificate_trust::testing::trust_the_example_root();
        let cert = distrusted_cert(1, "shop.example.com", "http-01");
        // 1 January 2020 to 15 March 2027 is 2630 days.
        assert_eq!(
            certificate_renewal_window(&cert, 10_000),
            chrono::Duration::days(2630) / 3
        );
    }

    #[test]
    fn the_alert_says_why_a_valid_certificate_is_refused() {
        let _root = temps_core::certificate_trust::testing::trust_the_example_root();
        let message = |method: &str, day: &str| {
            let cert = distrusted_cert(1, "shop.example.com", method);
            let distrust = cert.early_distrust().expect("refused early");
            let now = format!("{day}T12:00:00Z").parse().unwrap();
            early_distrust_message(&cert, "certificate", &distrust, now)
        };
        for (day, begins) in [
            ("2027-03-14", "Browsers will refuse your certificate"),
            ("2027-03-15", "Browsers refuse your certificate"),
            (
                "2028-01-02",
                "Your certificate for shop.example.com expired on 1 January 2028,",
            ),
        ] {
            let said = message("manual", day);
            assert!(said.starts_with(begins), "{day}: {said}");
            assert_eq!(
                said.contains("does not expire"),
                day != "2028-01-02",
                "{said}"
            );
        }
        let uploaded = message("manual", "2027-01-01");
        for part in [
            "shop.example.com",
            "EX1 (Example Trust)",
            "15 March 2027",
            "1 January 2028",
            "import a replacement",
        ] {
            assert!(uploaded.contains(part), "{part}: {uploaded}");
        }
        assert!(message("dns-01", "2027-01-01").contains("TXT records"));
    }

    #[tokio::test]
    async fn malformed_alert_preferences_do_not_stop_renewal() {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
        use temps_entities::notification_preferences;
        let test_db = TestDatabase::with_migrations().await.unwrap();
        let db = test_db.db.clone();
        notification_preferences::Entity::delete_many()
            .exec(db.as_ref())
            .await
            .unwrap();
        notification_preferences::ActiveModel {
            preferences: Set("invalid-json".into()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let repo = Arc::new(MockCertificateRepository::new());
        repo.save_certificate(expiring_cert("renew.example.test", "http-01"))
            .await
            .unwrap();
        let service = TlsService::new(repo, Arc::new(MockCertificateProvider::new()))
            .unwrap()
            .with_db(db.clone());
        let report = service.check_and_renew_certificates(30).await.unwrap();
        assert_eq!(report.total_checked, 1);
        assert_eq!(
            report.renewal_failed.len(),
            1,
            "renewal must be attempted despite malformed preferences"
        );

        let repo = Arc::new(MockCertificateRepository::new());
        repo.save_certificate(expiring_cert("manual.example.test", "manual"))
            .await
            .unwrap();
        let service = TlsService::new(repo, Arc::new(MockCertificateProvider::new()))
            .unwrap()
            .with_db(db.clone());
        assert!(service
            .check_and_renew_certificates(30)
            .await
            .unwrap()
            .manual_action_needed
            .is_empty());
    }

    /// A `verification_method` of `"acme"` is a legacy alias produced by the old
    /// code path. ADR-041 §7a maps it to HTTP-01. The test confirms it dispatches
    /// to the HTTP-01 renewal branch (evidenced by the cert appearing in
    /// `renewal_failed`, not in `manual_action_needed`) and never in a
    /// "no match, silently ignored" state.
    #[tokio::test]
    async fn renewal_dispatch_acme_alias_routes_to_http01_path() {
        let repo = Arc::new(MockCertificateRepository::new());
        let provider = Arc::new(MockCertificateProvider::new());

        // Seed with a cert using the legacy "acme" verification_method.
        repo.save_certificate(expiring_cert("acme-alias.example.com", "acme"))
            .await
            .unwrap();

        // No config_service → empty ACME email → provision_certificate returns
        // Err(TlsError::Configuration), so the HTTP-01 handler pushes the domain
        // into renewal_failed (proves it took the HTTP-01 path, not manual).
        let service = TlsService::new(repo, provider).unwrap();
        let report = service
            .check_and_renew_certificates(30)
            .await
            .expect("renewal check must not return a hard error");

        assert_eq!(report.total_checked, 1);
        // Went to the HTTP-01 path → landed in renewal_failed (no ACME email).
        assert_eq!(
            report.renewal_failed.len(),
            1,
            "\"acme\" alias must dispatch to the HTTP-01 path, not be silently skipped"
        );
        assert_eq!(report.renewal_failed[0].domain, "acme-alias.example.com");
        // Critically: did NOT go to the manual path.
        assert!(
            report.manual_action_needed.is_empty(),
            "\"acme\" alias must NOT dispatch to the manual-renewal path"
        );
    }

    #[test]
    fn a_preview_hostname_names_its_sandbox_and_port() {
        assert_eq!(
            preview_of_hostname("ws-0123456789abcdef-3000.example.com"),
            Some(("sbx_0123456789abcdef".to_string(), 3000))
        );
        for other in [
            "shop.example.com",
            "ws-0123456789abcdef.example.com",
            "ws-0123456789abcdef-0.example.com",
            "ws-0123456789abcdef-70000.example.com",
            "ws-0123456789abcde-3000.example.com",
            "ws-0123456789abcdef-3000",
        ] {
            assert_eq!(preview_of_hostname(other), None, "{other}");
        }
    }

    /// The preview certificate of a destroyed sandbox is left to expire. The
    /// neighbours are renewed: a live sandbox's, and those whose name only
    /// looks like the destroyed sandbox's preview (a port Temps never allowed,
    /// or the same label on a domain previews are not served at).
    #[tokio::test]
    async fn the_preview_certificate_of_a_destroyed_sandbox_is_not_renewed() {
        use sea_orm::{ActiveModelTrait, ConnectionTrait};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping preview renewal test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        test_db
            .db
            .execute_unprepared(
                "INSERT INTO sandboxes (id, public_id, name, status) VALUES \
                 (9101, 'sbx_00000000000000aa', 'gone', 'destroyed'), \
                 (9102, 'sbx_00000000000000bb', 'live', 'running'); \
                 INSERT INTO sandbox_preview_hosts (sandbox_id, port) VALUES \
                 (9101, 3000), (9102, 3000);",
            )
            .await
            .expect("seed sandboxes");
        let app_settings = temps_config::AppSettings {
            preview_domain: "*.example.com".to_string(),
            ..Default::default()
        };
        temps_entities::settings::ActiveModel {
            id: sea_orm::ActiveValue::Set(1),
            data: sea_orm::ActiveValue::Set(app_settings.to_json()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("seed settings");
        let config_dir =
            std::env::temp_dir().join(format!("temps-preview-renewal-{}", uuid::Uuid::new_v4()));
        let config = Arc::new(temps_config::ConfigService::new(
            Arc::new(dns_renewal_test_server_config(config_dir.clone())),
            test_db.db.clone(),
        ));
        let repo = Arc::new(MockCertificateRepository::new());
        for (id, host) in [
            (1, "ws-00000000000000aa-3000.example.com"),
            (2, "ws-00000000000000bb-3000.example.com"),
            (3, "ws-00000000000000aa-4000.example.com"),
            (4, "ws-00000000000000aa-3000.example.net"),
        ] {
            let mut cert = expiring_cert(host, "http-01");
            cert.id = id;
            repo.save_certificate(cert).await.unwrap();
        }
        let service = TlsService::new(repo, Arc::new(MockCertificateProvider::new()))
            .unwrap()
            .with_db(test_db.db.clone())
            .with_config_service(config);
        let report = service.check_and_renew_certificates(30).await.unwrap();

        let _ = std::fs::remove_dir_all(config_dir);

        // No ACME email is configured, so each one that was tried failed.
        let mut tried: Vec<_> = report
            .renewal_failed
            .iter()
            .map(|failure| failure.domain.as_str())
            .collect();
        tried.sort_unstable();
        assert_eq!(
            tried,
            [
                "ws-00000000000000aa-3000.example.net",
                "ws-00000000000000aa-4000.example.com",
                "ws-00000000000000bb-3000.example.com"
            ]
        );
    }

    /// A `verification_method` of `"manual"` must dispatch to
    /// `send_manual_renewal_notification` and produce a `ManualRenewalNeeded`
    /// entry, never `RenewalFailure`. Without an alarm_service wired, the
    /// notification is a no-op, but the report entry is always written.
    #[tokio::test]
    async fn renewal_dispatch_manual_method_routes_to_manual_notification_path() {
        let repo = Arc::new(MockCertificateRepository::new());
        let provider = Arc::new(MockCertificateProvider::new());

        repo.save_certificate(expiring_cert("manual.example.com", "manual"))
            .await
            .unwrap();

        let service = TlsService::new(repo, provider).unwrap();
        let report = service
            .check_and_renew_certificates(30)
            .await
            .expect("renewal check must not return a hard error");

        assert_eq!(report.total_checked, 1);
        // Went to the manual path.
        assert_eq!(
            report.manual_action_needed.len(),
            1,
            "\"manual\" method must dispatch to the manual-renewal notification path"
        );
        assert_eq!(report.manual_action_needed[0].domain, "manual.example.com");
        // Did NOT go to the HTTP-01 or DNS-01 renewal paths.
        assert!(
            report.renewal_failed.is_empty(),
            "\"manual\" method must NOT produce a RenewalFailure"
        );
        assert!(
            report.auto_renewed.is_empty(),
            "\"manual\" method must NOT auto-renew"
        );
    }

    /// A genuinely unrecognized `verification_method` (not any alias) must be
    /// logged and skipped — it must NOT end up in `renewal_failed` (which would
    /// fire a false alarm) and must NOT end up in `manual_action_needed`.
    /// Confirms that step (c) of the §7a sequencing (warn + continue) survived
    /// the alias-fix refactor.
    #[tokio::test]
    async fn renewal_dispatch_unknown_method_is_skipped_not_alarmed() {
        let repo = Arc::new(MockCertificateRepository::new());
        let provider = Arc::new(MockCertificateProvider::new());

        repo.save_certificate(expiring_cert(
            "unknown.example.com",
            "completely-unknown-method",
        ))
        .await
        .unwrap();

        let service = TlsService::new(repo, provider).unwrap();
        let report = service
            .check_and_renew_certificates(30)
            .await
            .expect("renewal check must not return a hard error");

        assert_eq!(report.total_checked, 1);
        // The cert was skipped (warn + continue) — nothing in any report bucket.
        assert!(
            report.renewal_failed.is_empty(),
            "an unknown method must not produce a RenewalFailure (false alarm)"
        );
        assert!(
            report.manual_action_needed.is_empty(),
            "an unknown method must not dispatch to the manual-renewal path"
        );
        assert!(
            report.auto_renewed.is_empty(),
            "an unknown method must not be auto-renewed"
        );
    }
}
