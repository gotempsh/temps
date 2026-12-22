// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Completing a certificate's DNS-01 challenge through the DNS provider in
//! Temps that manages the domain's zone: publish the challenge records, wait
//! until public resolvers see them, validate, then remove the records.
//!
//! Every path that orders a DNS-01 certificate uses it: first issuance and
//! the console's renew (on the order the request just created), the renewal
//! scheduler, and *Make it reachable*. The provider is the one with the most
//! specific verified, auto-managed zone covering the name (walking up from
//! `_acme-challenge.app.example.com` to `example.com`; a `*.` prefix is
//! ignored). When no provider can be used, the order is left for the operator
//! to complete by hand and a [`Dns01ManualReason`] says why.
//!
//! Let's Encrypt validates an order once. Asking before the record is
//! visible spends the order, so validation is only requested after the
//! propagation check passes. Whatever happens after publishing, the records
//! this order published are removed again.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde::Serialize;
use temps_core::{AuditLogger, AuditOperation, DnsAutomationGate};
use temps_dns::errors::DnsError;
use temps_dns::providers::DnsProvider;
use temps_entities::dns_providers;
use tracing::{error, info, warn};

use super::dns01_provider::BoundedDnsProvider;
use super::{
    cleanup_receipt_of, CertificateVersion, ChallengeRequest, DomainLookup, DomainService,
    DomainServiceError,
};
use crate::dns_provider::DnsPropagationChecker;
use crate::handlers::domain_handler::{
    authorize_dns_automation_request, clean_up_dns01_challenge,
    clean_up_dns01_challenge_without_order, publish_dns01_challenge, redact_txt_values,
    supports_exact_txt_cleanup, Dns01Cleanup, DnsAutomationAuthorization, DnsCleanupPlan,
};
use crate::tls::ChallengeType;

/// How long public resolvers get to see a published challenge record.
const PROPAGATION_WAIT_SECS: u32 = 180;
/// How often they are asked meanwhile.
const PROPAGATION_POLL_SECS: u32 = 10;
/// Share of the public resolvers that must see every value, as `temps
/// setup` requires.
const PROPAGATION_MIN_PERCENT: u8 = 50;

/// `renewal_attempts.stage` of an automated DNS-01 attempt's own outcome.
pub(crate) const DNS_AUTOMATION_STAGE: &str = "dns_automation";

/// Where an automated DNS-01 challenge finds the DNS provider for a zone.
#[async_trait]
pub trait Dns01ProviderSource: Send + Sync {
    /// The active provider whose verified zone with automatic DNS on covers
    /// `domain` most specifically, and that zone (canonical, no trailing
    /// dot).
    async fn covering_provider(
        &self,
        domain: &str,
    ) -> Result<Option<(dns_providers::Model, String)>, DnsError>;

    /// The API client for `provider`. It decrypts the credentials, so it is
    /// only called once the change was allowed.
    fn client(&self, provider: &dns_providers::Model) -> Result<Box<dyn DnsProvider>, DnsError>;
}

#[async_trait]
impl Dns01ProviderSource for temps_dns::services::DnsProviderService {
    async fn covering_provider(
        &self,
        domain: &str,
    ) -> Result<Option<(dns_providers::Model, String)>, DnsError> {
        Ok(self
            .find_provider_for_domain(domain)
            .await?
            .map(|(provider, zone)| (provider, zone.domain)))
    }

    fn client(&self, provider: &dns_providers::Model) -> Result<Box<dyn DnsProvider>, DnsError> {
        self.create_provider_instance(provider)
    }
}

/// Whether public resolvers see every value at a challenge record name.
#[async_trait]
pub trait Dns01PropagationCheck: Send + Sync {
    async fn wait_visible(&self, name: &str, values: &[String]) -> bool;
}

/// Asks public resolvers, for up to [`PROPAGATION_WAIT_SECS`].
pub(crate) struct PublicResolvers;

#[async_trait]
impl Dns01PropagationCheck for PublicResolvers {
    async fn wait_visible(&self, name: &str, values: &[String]) -> bool {
        DnsPropagationChecker::new()
            .wait_for_propagation(
                name,
                values,
                PROPAGATION_MIN_PERCENT,
                PROPAGATION_WAIT_SECS,
                PROPAGATION_POLL_SECS,
            )
            .await
            .is_some_and(|result| result.is_propagated)
    }
}

/// Who answers for the DNS change.
#[derive(Clone, Copy)]
pub enum Dns01Policy<'a> {
    /// A run a person started and follows (*Make it reachable*).
    Attended,
    /// Nobody follows it (the renewal scheduler, the background part of a
    /// console request): the automation gate decides, and a missing gate
    /// denies.
    Unattended(Option<&'a dyn DnsAutomationGate>),
}

/// What an automated DNS-01 challenge works with.
pub struct Dns01Automation<'a> {
    pub providers: &'a dyn Dns01ProviderSource,
    pub policy: Dns01Policy<'a>,
    /// Where unattended DNS changes are audit-logged.
    pub audit: Option<&'a dyn AuditLogger>,
    /// Report failed ACME steps as `ssl_certificate_failed` telemetry. The
    /// scheduler reports its outcomes itself.
    pub report_telemetry: bool,
}

/// Why Temps left a DNS-01 order for the operator to complete by hand.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Dns01ManualReason {
    #[error(
        "No active DNS provider in Temps has a verified zone covering {domain} with automatic \
         DNS on, so Temps did not create its DNS-01 TXT records. Add them at your DNS host, or \
         add the zone to a DNS provider in Temps and turn on automatic DNS for it"
    )]
    NoProvider { domain: String },
    #[error(
        "Temps could not find which DNS provider manages {domain}: {detail}. Add the DNS-01 TXT \
         records by hand, or fix the DNS provider setup"
    )]
    ProviderLookup { domain: String, detail: String },
    #[error(
        "The DNS automation policy did not allow DNS provider {provider} to create the DNS-01 \
         TXT records for {domain} in zone {zone} ({reason}). Add them by hand or use Auto-create"
    )]
    NotAuthorized {
        domain: String,
        provider: String,
        zone: String,
        reason: String,
    },
    #[error(
        "DNS provider {provider} could not be used to create the DNS-01 TXT records for \
         {domain}: {detail}. Check its credentials, then add the records by hand or use \
         Auto-create"
    )]
    ProviderUnavailable {
        domain: String,
        provider: String,
        detail: String,
    },
    #[error(
        "DNS provider {provider} ({provider_type}) stores every TXT value at a name as one shared \
         record set, so Temps cannot {why} without risking another challenge's value. Temps \
         created no DNS-01 TXT records for {domain}: add them by hand, then remove them once \
         the certificate is issued"
    )]
    SharedRecordSet {
        domain: String,
        provider: String,
        provider_type: temps_dns::providers::DnsProviderType,
        why: &'static str,
    },
}

impl Dns01ManualReason {
    /// Stable label stored as `renewal_attempts.error_type`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NoProvider { .. } => "no_dns_provider",
            Self::ProviderLookup { .. } => "dns_provider_lookup_failed",
            Self::NotAuthorized { .. } => "dns_automation_denied",
            Self::ProviderUnavailable { .. } => "dns_provider_unavailable",
            Self::SharedRecordSet { .. } => "dns_provider_shared_record_set",
        }
    }
}

/// How an automated DNS-01 attempt ended, when it did not fail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dns01Outcome {
    /// The certificate was issued.
    Issued,
    /// Nothing was published; the order (if one was created) waits for the
    /// operator.
    Manual(Dns01ManualReason),
}

/// Dependencies for DNS-01 automation started from a console request.
#[derive(Clone)]
pub(crate) struct Dns01Wiring {
    pub(crate) providers: Arc<dyn Dns01ProviderSource>,
    pub(crate) gate: Arc<dyn DnsAutomationGate>,
    pub(crate) audit: Arc<dyn AuditLogger>,
}

/// Audit record of an unattended DNS change. The ACME values are proofs of
/// control and are never written.
#[derive(Serialize)]
pub(crate) struct DnsAutomationAudit {
    pub(crate) domain: String,
    pub(crate) zone: String,
    pub(crate) provider_id: i32,
    pub(crate) provider_name: String,
    pub(crate) outcome: String,
    pub(crate) reason: Option<String>,
    #[serde(serialize_with = "serialize_redacted_mutations")]
    pub(crate) mutations: Vec<temps_core::DnsAutomationMutation>,
}

fn serialize_redacted_mutations<S>(
    mutations: &[temps_core::DnsAutomationMutation],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    #[derive(Serialize)]
    struct RedactedMutation<'a> {
        record_type: &'a str,
        name: &'a str,
        value: &'static str,
    }

    mutations
        .iter()
        .map(|mutation| RedactedMutation {
            record_type: &mutation.record_type,
            name: &mutation.name,
            value: "[REDACTED]",
        })
        .collect::<Vec<_>>()
        .serialize(serializer)
}

impl AuditOperation for DnsAutomationAudit {
    fn operation_type(&self) -> String {
        "DNS_AUTOMATION_ACME_DNS01".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        None
    }
    fn ip_address(&self) -> Option<String> {
        None
    }
    fn user_agent(&self) -> &str {
        "temps-dns01-automation"
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// The `(name, value)` TXT records of `order`, when it is a pending DNS-01
/// order Temps has not published records for yet.
fn unpublished_dns01_records(
    order: &crate::tls::models::AcmeOrder,
) -> Option<Vec<(String, String)>> {
    let authorizations = order.authorizations.as_ref()?;
    if order.status != "pending"
        || authorizations.get("challenge_type")?.as_str()? != "dns-01"
        || cleanup_receipt_of(order).is_some()
    {
        return None;
    }
    let records: Vec<(String, String)> = authorizations
        .get("dns_txt_records")?
        .as_array()?
        .iter()
        .filter_map(|record| {
            Some((
                record.get("name")?.as_str()?.to_string(),
                record.get("value")?.as_str()?.to_string(),
            ))
        })
        .collect();
    (!records.is_empty()).then_some(records)
}

impl DomainService {
    /// Let console requests that create a DNS-01 order complete it through
    /// the zone's DNS provider ([`Self::spawn_dns01_order_automation`]).
    pub fn with_dns01_automation(
        mut self,
        providers: Arc<dyn Dns01ProviderSource>,
        gate: Arc<dyn DnsAutomationGate>,
        audit: Arc<dyn AuditLogger>,
    ) -> Self {
        self.dns01_wiring = Some(Dns01Wiring {
            providers,
            gate,
            audit,
        });
        self
    }

    /// Replace the public-resolver propagation check (tests).
    pub fn with_dns01_propagation(mut self, check: Arc<dyn Dns01PropagationCheck>) -> Self {
        self.dns01_propagation = check;
        self
    }

    /// Issue `domain_name`'s certificate over DNS-01 through the DNS provider
    /// in Temps that manages its zone (verified, automatic DNS on, active),
    /// for a run a person follows. The domain must already exist
    /// (`create_domain`).
    pub async fn issue_dns01_through_provider(
        &self,
        domain_name: &str,
        user_email: &str,
        dns_providers: &temps_dns::services::DnsProviderService,
    ) -> Result<(), DomainServiceError> {
        let automation = Dns01Automation {
            providers: dns_providers,
            policy: Dns01Policy::Attended,
            audit: None,
            report_telemetry: true,
        };
        let domain = self.find_domain(DomainLookup::Name(domain_name)).await?;
        match self
            .run_dns01(
                &domain.domain,
                domain.id,
                user_email,
                &automation,
                Start::NewOrder {
                    replacing: CertificateVersion::from(&domain),
                },
            )
            .await?
        {
            Dns01Outcome::Issued => Ok(()),
            Dns01Outcome::Manual(Dns01ManualReason::NoProvider { domain }) => {
                Err(DomainServiceError::Dns01NoProvider { domain })
            }
            Dns01Outcome::Manual(reason) => Err(DomainServiceError::Dns01Provider {
                domain: domain_name.to_string(),
                provider: "for this zone".to_string(),
                detail: reason.to_string(),
            }),
        }
    }

    /// Renew `cert`, as the renewal scheduler read it, over DNS-01 through
    /// its zone's DNS provider, unattended. Without a provider, or once
    /// another certificate took its place, no order is created.
    pub async fn renew_dns01_through_provider(
        &self,
        cert: &crate::tls::models::Certificate,
        user_email: &str,
        automation: &Dns01Automation<'_>,
    ) -> Result<Dns01Outcome, DomainServiceError> {
        let domain = self.find_domain(DomainLookup::Id(cert.id)).await?;
        self.run_dns01(
            &domain.domain,
            domain.id,
            user_email,
            automation,
            Start::NewOrder {
                replacing: cert.into(),
            },
        )
        .await
    }

    /// Complete the pending DNS-01 order of domain `domain_id` whose
    /// challenge token is `order_token` (the one a console request just
    /// created) through its zone's DNS provider. A different order (created
    /// for the domain meanwhile) is left alone.
    pub async fn complete_dns01_order_through_provider(
        &self,
        domain_id: i32,
        order_token: &str,
        user_email: &str,
        automation: &Dns01Automation<'_>,
    ) -> Result<Dns01Outcome, DomainServiceError> {
        let domain = self.find_domain(DomainLookup::Id(domain_id)).await?;
        let order = self
            .repository
            .find_acme_order_by_domain(domain_id)
            .await?
            .ok_or_else(|| {
                DomainServiceError::Challenge(format!(
                    "Domain {} (ID {domain_id}) has no ACME order to complete through its DNS \
                     provider",
                    domain.domain
                ))
            })?;
        if order.token.as_deref() != Some(order_token) {
            return Err(DomainServiceError::Challenge(format!(
                "The ACME order of {} (ID {domain_id}) was replaced by {} before Temps could \
                 publish its DNS-01 records, so Temps left the newer order alone",
                domain.domain, order.order_url
            )));
        }
        let records = unpublished_dns01_records(&order).ok_or_else(|| {
            DomainServiceError::Challenge(format!(
                "The ACME order {} for {} (ID {domain_id}) is not a pending DNS-01 order with \
                 unpublished TXT records, so Temps left it alone",
                order.order_url, domain.domain
            ))
        })?;
        self.run_dns01(
            &domain.domain,
            domain_id,
            user_email,
            automation,
            Start::Existing {
                order_url: order.order_url,
                records,
            },
        )
        .await
    }

    /// Complete domain `domain_id`'s pending DNS-01 order (the one with
    /// challenge token `order_token`) through its zone's
    /// DNS provider in the background, so the console request that created
    /// it answers at once. Returns `false` when DNS-01 automation is not
    /// wired. Every call the task makes is bounded (provider calls, the
    /// propagation wait, the ACME client), so it ends on its own.
    pub fn spawn_dns01_order_automation(
        self: &Arc<Self>,
        domain_id: i32,
        order_token: &str,
        user_email: &str,
    ) -> bool {
        let Some(wiring) = self.dns01_wiring.clone() else {
            return false;
        };
        let service = Arc::clone(self);
        let email = user_email.to_string();
        let order_token = order_token.to_string();
        tokio::spawn(async move {
            let automation = Dns01Automation {
                providers: wiring.providers.as_ref(),
                policy: Dns01Policy::Unattended(Some(wiring.gate.as_ref())),
                audit: Some(wiring.audit.as_ref()),
                report_telemetry: true,
            };
            match service
                .complete_dns01_order_through_provider(domain_id, &order_token, &email, &automation)
                .await
            {
                Ok(Dns01Outcome::Issued) => info!(
                    "Issued the DNS-01 certificate of domain {} through its DNS provider",
                    domain_id
                ),
                // `run_dns01` logged and recorded why.
                Ok(Dns01Outcome::Manual(_)) => {}
                Err(e) => warn!(
                    "Could not complete the DNS-01 order of domain {} through its DNS provider: {}",
                    domain_id, e
                ),
            }
        });
        true
    }

    async fn run_dns01(
        &self,
        domain_name: &str,
        domain_id: i32,
        user_email: &str,
        automation: &Dns01Automation<'_>,
        start: Start,
    ) -> Result<Dns01Outcome, DomainServiceError> {
        let (provider, zone) = match automation.providers.covering_provider(domain_name).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                return Ok(self
                    .fall_back(
                        domain_id,
                        Dns01ManualReason::NoProvider {
                            domain: domain_name.to_string(),
                        },
                    )
                    .await)
            }
            Err(e) => {
                return Ok(self
                    .fall_back(
                        domain_id,
                        Dns01ManualReason::ProviderLookup {
                            domain: domain_name.to_string(),
                            detail: e.to_string(),
                        },
                    )
                    .await)
            }
        };
        info!(
            "Completing the DNS-01 challenge for {} through DNS provider {} (zone {})",
            domain_name, provider.name, zone
        );
        let steps = LiveSteps {
            service: self,
            domain: domain_name,
            domain_id,
            email: user_email,
            provider: &provider,
            zone: &zone,
            automation,
            start,
            client: OnceLock::new(),
            published: OnceLock::new(),
        };
        match issue(&steps).await {
            Ok(Dns01Outcome::Manual(reason)) => Ok(self.fall_back(domain_id, reason).await),
            Ok(Dns01Outcome::Issued) => Ok(Dns01Outcome::Issued),
            Err(e) => {
                // ACME steps record their own failures; these are the
                // provider's and the propagation check's.
                if matches!(
                    e,
                    DomainServiceError::Dns01Provider { .. }
                        | DomainServiceError::Dns01NotVisible { .. }
                        | DomainServiceError::Dns01Receipt { .. }
                ) {
                    self.record_renewal_attempt(
                        domain_id,
                        DNS_AUTOMATION_STAGE,
                        "dns-01",
                        "failed",
                        Some(e.to_string()),
                        Some("dns_automation_failed".to_string()),
                        false,
                    )
                    .await;
                }
                Err(e)
            }
        }
    }

    /// Record why the order is left for the operator, on the domain's
    /// renewal timeline.
    async fn fall_back(&self, domain_id: i32, reason: Dns01ManualReason) -> Dns01Outcome {
        warn!(
            "DNS-01 challenge of domain {} left for manual completion: {}",
            domain_id, reason
        );
        self.record_renewal_attempt(
            domain_id,
            DNS_AUTOMATION_STAGE,
            "dns-01",
            "manual",
            Some(reason.to_string()),
            Some(reason.kind().to_string()),
            false,
        )
        .await;
        Dns01Outcome::Manual(reason)
    }
}

/// Which order the attempt works on.
enum Start {
    /// Create one, for the certificate that is to replace this one.
    NewOrder { replacing: CertificateVersion },
    /// The pending order at `order_url`, already created.
    Existing {
        order_url: String,
        records: Vec<(String, String)>,
    },
}

/// What ordering the certificate returned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Requested {
    /// A still-valid authorization: issued without a challenge.
    Issued,
    /// The `(name, value)` TXT records to publish for the order at
    /// `order_url`, the one this call works on.
    Publish {
        order_url: String,
        records: Vec<(String, String)>,
    },
}

/// One DNS-01 issuance's steps, so their order and the cleanup are tested
/// without a CA or a DNS provider.
#[async_trait]
trait Dns01Steps: Send + Sync {
    async fn request(&self) -> Result<Requested, DomainServiceError>;
    /// Authorize publishing `records` and build the provider client. A
    /// refusal leaves the order for the operator; nothing is published.
    async fn prepare(&self, records: &[(String, String)]) -> Result<(), Dns01ManualReason>;
    /// Every later step acts on `order_url` only: an order created for the
    /// domain meanwhile (a retry from the console or the API) is someone
    /// else's, and is never published to, validated or cleaned up here.
    async fn publish(
        &self,
        order_url: &str,
        records: &[(String, String)],
    ) -> Result<(), DomainServiceError>;
    async fn wait_visible(&self, records: &[(String, String)]) -> Result<(), DomainServiceError>;
    async fn complete(&self, order_url: &str) -> Result<(), DomainServiceError>;
    /// Remove what `order_url` published; failures are logged, never
    /// raised: the outcome of issuing is what the caller needs.
    async fn clean_up(&self, order_url: &str);
}

async fn issue(steps: &dyn Dns01Steps) -> Result<Dns01Outcome, DomainServiceError> {
    let (order_url, records) = match steps.request().await? {
        Requested::Issued => return Ok(Dns01Outcome::Issued),
        Requested::Publish { order_url, records } => (order_url, records),
    };
    if let Err(reason) = steps.prepare(&records).await {
        return Ok(Dns01Outcome::Manual(reason));
    }
    // `publish` records what it is about to create before creating it, so a
    // failure part way still leaves something to remove.
    let validated = async {
        steps.publish(&order_url, &records).await?;
        steps.wait_visible(&records).await?;
        steps.complete(&order_url).await
    }
    .await;
    steps.clean_up(&order_url).await;
    validated.map(|()| Dns01Outcome::Issued)
}

struct LiveSteps<'a> {
    service: &'a DomainService,
    domain: &'a str,
    /// The row this is for: one of the same name created since is another
    /// domain, with its own certificate and orders.
    domain_id: i32,
    email: &'a str,
    provider: &'a dns_providers::Model,
    zone: &'a str,
    automation: &'a Dns01Automation<'a>,
    start: Start,
    /// Built by `prepare`, once the change is allowed.
    client: OnceLock<BoundedDnsProvider>,
    /// What `publish` left in the zone: cancelling the order takes its receipt
    /// along.
    published: OnceLock<DnsCleanupPlan>,
}

impl LiveSteps<'_> {
    async fn order(&self) -> Result<Option<crate::tls::models::AcmeOrder>, DomainServiceError> {
        Ok(self
            .service
            .repository
            .find_acme_order_by_domain(self.domain_id)
            .await?)
    }

    /// The domain's order, while it is still the one at `order_url`.
    async fn this_order(
        &self,
        order_url: &str,
    ) -> Result<Option<crate::tls::models::AcmeOrder>, DomainServiceError> {
        Ok(still_this_order(self.order().await?, order_url))
    }

    /// The order at `order_url` was replaced or cancelled `before` something:
    /// what was asked for since is left alone.
    fn replaced(&self, order_url: &str, before: &str) -> DomainServiceError {
        info!(
            "The ACME order {} for {} (domain ID {}) was replaced or cancelled before {}",
            order_url, self.domain, self.domain_id, before
        );
        DomainServiceError::OrderReplaced {
            domain: self.domain.to_string(),
            domain_id: self.domain_id,
            order_url: order_url.to_string(),
        }
    }

    /// Remove what `publish` left when the order at `order_url` is gone. A
    /// newer order that took over its cleanup receipt (`request_challenge`
    /// moves it) removes the records once it is finalized, and touching them
    /// here would break its challenge. A cancelled order leaves nobody else.
    async fn clean_up_without_order(&self, client: &BoundedDnsProvider, order_url: &str) {
        let Some(published) = self.published.get() else {
            return;
        };
        match clean_up_dns01_challenge_without_order(
            self.domain,
            client,
            self.service.repository.as_ref(),
            order_url,
            self.domain_id,
            published.clone(),
        )
        .await
        {
            Ok(Dns01Cleanup::Nothing) => info!(
                "The ACME order {} for {} was replaced; its DNS-01 records are left to the newer \
                 order's cleanup",
                order_url, self.domain
            ),
            Ok(Dns01Cleanup::Removed(count)) => info!(
                "The ACME order {} for {} was cancelled; removed its {} DNS-01 challenge \
                 record(s) from {}",
                order_url, self.domain, count, self.provider.name
            ),
            Ok(Dns01Cleanup::Incomplete(errors)) => {
                self.report_records_left(order_url, &errors.join("; "))
                    .await
            }
            Ok(Dns01Cleanup::Manual(reason)) => self.report_records_left(order_url, &reason).await,
            Err(e) => self.report_records_left(order_url, &e.to_string()).await,
        }
    }

    /// Nobody follows an unattended run: the renewal history is where the
    /// operator learns a TXT record may remain, whether the certificate was
    /// issued or not.
    async fn report_records_left(&self, order_url: &str, reason: &str) {
        warn!(
            "The DNS-01 challenge records for {} at {} need removing by hand: {}",
            self.domain, self.provider.name, reason
        );
        self.service
            .record_renewal_attempt(
                self.domain_id,
                DNS_AUTOMATION_STAGE,
                "dns-01",
                "manual",
                Some(manual_cleanup_message(
                    &self.provider.name,
                    order_url,
                    reason,
                )),
                Some(MANUAL_DNS_CLEANUP_KIND.to_string()),
                false,
            )
            .await;
    }

    fn client(&self) -> Result<&BoundedDnsProvider, DomainServiceError> {
        self.client
            .get()
            .ok_or_else(|| DomainServiceError::Dns01Provider {
                domain: self.domain.to_string(),
                provider: self.provider.name.clone(),
                detail: "the provider client was not prepared before publishing".to_string(),
            })
    }

    fn unattended(&self) -> bool {
        matches!(self.automation.policy, Dns01Policy::Unattended(_))
    }

    /// Audit-log an unattended change (attended runs are the person's own).
    async fn audit(&self, outcome: &str, reason: Option<String>, records: &[(String, String)]) {
        if !self.unattended() {
            return;
        }
        let audit = DnsAutomationAudit {
            domain: self.domain.to_string(),
            zone: self.zone.to_string(),
            provider_id: self.provider.id,
            provider_name: self.provider.name.clone(),
            outcome: outcome.to_string(),
            reason,
            mutations: mutations(records),
        };
        let Some(logger) = self.automation.audit else {
            warn!(
                "DNS automation audit logger is unavailable; outcome={} for {}",
                audit.outcome, audit.domain
            );
            return;
        };
        if let Err(e) = logger.create_audit_log(&audit).await {
            error!(
                "Failed to persist DNS automation audit event for {}: {}",
                self.domain, e
            );
        }
    }

    fn not_authorized(&self, reason: String) -> Dns01ManualReason {
        Dns01ManualReason::NotAuthorized {
            domain: self.domain.to_string(),
            provider: self.provider.name.clone(),
            zone: self.zone.to_string(),
            reason,
        }
    }
}

fn mutations(records: &[(String, String)]) -> Vec<temps_core::DnsAutomationMutation> {
    records
        .iter()
        .map(|(name, value)| temps_core::DnsAutomationMutation {
            record_type: "TXT".to_string(),
            name: name.clone(),
            value: value.clone(),
        })
        .collect()
}

/// `order` when it is still the one at `order_url`: a replacement is a
/// different order with its own challenge and cleanup receipt.
fn still_this_order(
    order: Option<crate::tls::models::AcmeOrder>,
    order_url: &str,
) -> Option<crate::tls::models::AcmeOrder> {
    order.filter(|order| order.order_url == order_url)
}

#[async_trait]
impl Dns01Steps for LiveSteps<'_> {
    async fn request(&self) -> Result<Requested, DomainServiceError> {
        let replacing = match &self.start {
            Start::Existing { order_url, records } => {
                if self.this_order(order_url).await?.is_none() {
                    return Err(self.replaced(order_url, "Temps could publish its DNS-01 records"));
                }
                return Ok(Requested::Publish {
                    order_url: order_url.clone(),
                    records: records.clone(),
                });
            }
            Start::NewOrder { replacing } => replacing,
        };
        let challenge = self
            .service
            .request_challenge_with(
                DomainLookup::Id(self.domain_id),
                self.email,
                ChallengeRequest {
                    unreported: !self.automation.report_telemetry,
                    challenge: Some(ChallengeType::Dns01),
                    decided: Some(replacing),
                    order_going_out: None,
                },
            )
            .await?;
        if challenge.status == "completed" {
            return Ok(Requested::Issued);
        }
        if challenge.txt_records.is_empty() {
            return Err(DomainServiceError::Challenge(format!(
                "Let's Encrypt returned no DNS-01 TXT record to publish for {}",
                self.domain
            )));
        }
        // The order this request stored.
        let order_url = challenge.order_url.ok_or_else(|| {
            DomainServiceError::Challenge(format!(
                "Let's Encrypt returned a DNS-01 challenge without an order for {}, so Temps \
                 published nothing",
                self.domain
            ))
        })?;
        Ok(Requested::Publish {
            order_url,
            records: challenge
                .txt_records
                .into_iter()
                .map(|r| (r.name, r.value))
                .collect(),
        })
    }

    async fn prepare(&self, records: &[(String, String)]) -> Result<(), Dns01ManualReason> {
        if let Dns01Policy::Unattended(gate) = self.automation.policy {
            let Some(gate) = gate else {
                let reason = "no automation gate is configured".to_string();
                self.audit("denied", Some(reason.clone()), records).await;
                return Err(self.not_authorized(reason));
            };
            let request = temps_core::DnsAutomationRequest {
                purpose: temps_core::DnsAutomationPurpose::AcmeDns01,
                domain: self.domain.to_string(),
                zone: self.zone.to_string(),
                provider_id: self.provider.id,
                provider_name: self.provider.name.clone(),
                mutations: mutations(records),
            };
            match authorize_dns_automation_request(gate, &request, self.provider.id).await {
                DnsAutomationAuthorization::Allowed => {}
                DnsAutomationAuthorization::Denied(reason) => {
                    self.audit("denied", Some(reason.clone()), records).await;
                    return Err(self.not_authorized(reason));
                }
                DnsAutomationAuthorization::AuthorizationError(reason) => {
                    self.audit("authorization_error", Some(reason.clone()), records)
                        .await;
                    return Err(self.not_authorized(reason));
                }
            }
        }
        // Building the client decrypts the credentials: only after the
        // policy allowed this exact provider, zone, domain and records.
        let client = self
            .automation
            .providers
            .client(self.provider)
            .map_err(|e| Dns01ManualReason::ProviderUnavailable {
                domain: self.domain.to_string(),
                provider: self.provider.name.clone(),
                detail: e.to_string(),
            });
        let client = match client {
            Ok(client) => client,
            Err(reason) => {
                self.audit("provider_unavailable", Some(reason.to_string()), records)
                    .await;
                return Err(reason);
            }
        };
        if let Some(why) = shared_record_set_conflict(
            supports_exact_txt_cleanup(client.provider_type()),
            self.unattended(),
            records,
        ) {
            let reason = Dns01ManualReason::SharedRecordSet {
                domain: self.domain.to_string(),
                provider: self.provider.name.clone(),
                provider_type: client.provider_type(),
                why,
            };
            self.audit("unsupported_provider", Some(reason.to_string()), records)
                .await;
            return Err(reason);
        }
        let _ = self
            .client
            .set(BoundedDnsProvider::new(client, &self.provider.name));
        Ok(())
    }

    async fn publish(
        &self,
        order_url: &str,
        records: &[(String, String)],
    ) -> Result<(), DomainServiceError> {
        let client = self.client()?;
        let order = self
            .this_order(order_url)
            .await?
            .ok_or_else(|| self.replaced(order_url, "its DNS-01 record was published"))?;
        let published = publish_dns01_challenge(
            self.domain,
            client,
            self.service.repository.as_ref(),
            order,
            self.provider.id,
            self.zone,
            records,
        )
        .await;
        // A provider's error text may quote the value it was sent; the
        // audit log and the renewal timeline get it without the value.
        let published = match published {
            Ok(published) => published,
            Err(e) => {
                let e = redact_error(e, records);
                self.audit("publish_failed", Some(e.to_string()), records)
                    .await;
                return Err(e);
            }
        };
        let _ = self.published.set(published.receipt);
        if published.created < published.total {
            let error = DomainServiceError::Dns01Provider {
                domain: self.domain.to_string(),
                provider: self.provider.name.clone(),
                detail: redact_values(
                    &format!(
                        "created {} of {} record(s): {}",
                        published.created,
                        published.total,
                        published.failures.join("; ")
                    ),
                    records,
                ),
            };
            self.audit("publish_failed", Some(error.to_string()), records)
                .await;
            return Err(error);
        }
        self.audit("published", None, records).await;
        Ok(())
    }

    async fn wait_visible(&self, records: &[(String, String)]) -> Result<(), DomainServiceError> {
        for (name, values) in by_name(records) {
            if !self
                .service
                .dns01_propagation
                .wait_visible(&name, &values)
                .await
            {
                return Err(DomainServiceError::Dns01NotVisible {
                    domain: self.domain.to_string(),
                    record: name,
                    waited_secs: u64::from(PROPAGATION_WAIT_SECS),
                });
            }
        }
        Ok(())
    }

    async fn complete(&self, order_url: &str) -> Result<(), DomainServiceError> {
        if self.this_order(order_url).await?.is_none() {
            return Err(self.replaced(order_url, "Let's Encrypt was asked to validate it"));
        }
        // Bound to `order_url` again when the order is loaded to submit: a
        // replacement saved in between must not be validated in its place.
        self.service
            .complete_challenge_with(
                DomainLookup::Id(self.domain_id),
                self.email,
                self.automation.report_telemetry,
                Some(order_url),
            )
            .await
            .map(|_| ())
    }

    async fn clean_up(&self, order_url: &str) {
        let Some(client) = self.client.get() else {
            return;
        };
        let order = match self.this_order(order_url).await {
            Ok(Some(order)) => order,
            Ok(None) => return self.clean_up_without_order(client, order_url).await,
            Err(e) => {
                warn!(
                    "Could not read the ACME order for {} to remove its DNS-01 records: {}",
                    self.domain, e
                );
                return;
            }
        };
        match clean_up_dns01_challenge(
            self.domain,
            client,
            self.provider.id,
            self.service.repository.as_ref(),
            order,
        )
        .await
        {
            Ok(Dns01Cleanup::Nothing) => {}
            Ok(Dns01Cleanup::Removed(count)) => info!(
                "Removed {} DNS-01 challenge record(s) for {} from {}",
                count, self.domain, self.provider.name
            ),
            Ok(Dns01Cleanup::Incomplete(errors)) => warn!(
                "Some DNS-01 challenge records for {} are still at {}; the order keeps them for \
                 a retry of finalize: {}",
                self.domain,
                self.provider.name,
                errors.join("; ")
            ),
            Ok(Dns01Cleanup::Manual(reason)) => self.report_records_left(order_url, &reason).await,
            Err(e) => warn!(
                "Could not remove the DNS-01 challenge records for {}: {}",
                self.domain, e
            ),
        }
    }
}

/// `error_type` of the renewal-history entry for records left to remove by
/// hand.
const MANUAL_DNS_CLEANUP_KIND: &str = "manual_dns_cleanup";

/// Renewal-history message for the DNS-01 records of ACME order `order_url`
/// that provider `provider` cannot remove automatically, for `reason`. The
/// domain may have a newer order by the time someone reads it, and the
/// domain's cancel action cancels whichever order is current.
fn manual_cleanup_message(provider: &str, order_url: &str, reason: &str) -> String {
    format!(
        "Manual DNS cleanup required: the DNS-01 challenge records of ACME order {order_url} at \
         {provider} could not be removed automatically ({reason}). Remove them from the zone. \
         Then, only if {order_url} is still the domain's current order, cancel it to clear its \
         retained cleanup receipt."
    )
}

/// `text` with every ACME TXT value in `records` replaced: the values are
/// proofs of control and are never written to logs or history.
fn redact_values(text: &str, records: &[(String, String)]) -> String {
    redact_txt_values(text, records.iter().map(|(_, value)| value.as_str()))
}

/// `error` with its free-text detail passed through [`redact_values`].
fn redact_error(error: DomainServiceError, records: &[(String, String)]) -> DomainServiceError {
    match error {
        DomainServiceError::Dns01Provider {
            domain,
            provider,
            detail,
        } => DomainServiceError::Dns01Provider {
            domain,
            provider,
            detail: redact_values(&detail, records),
        },
        DomainServiceError::Dns01Receipt {
            domain,
            records_may_have_changed,
            detail,
        } => DomainServiceError::Dns01Receipt {
            domain,
            records_may_have_changed,
            detail: redact_values(&detail, records),
        },
        DomainServiceError::Challenge(detail) => {
            DomainServiceError::Challenge(redact_values(&detail, records))
        }
        other => other,
    }
}

/// Why a provider without per-value TXT record IDs cannot take `records`,
/// or `None` when it can. Such a provider (Azure, Google Cloud DNS, Route 53,
/// Namecheap) writes the whole record set at a name: a second value at the
/// same name (a wildcard and its apex) conflicts with the first, and removing
/// one value afterwards could remove a concurrent order's. A person who
/// starts the run is told to remove the records by hand; nobody would see
/// that for an unattended run, which would leave them in the zone.
fn shared_record_set_conflict(
    exact_cleanup: bool,
    unattended: bool,
    records: &[(String, String)],
) -> Option<&'static str> {
    if exact_cleanup {
        return None;
    }
    if by_name(records).values().any(|values| values.len() > 1) {
        return Some("publish two values at one name");
    }
    unattended.then_some("remove the records again once the certificate is issued")
}

/// Every value expected at each record name: a wildcard and its apex share
/// one `_acme-challenge` name with two values.
fn by_name(records: &[(String, String)]) -> BTreeMap<String, Vec<String>> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in records {
        grouped.entry(name.clone()).or_default().push(value.clone());
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<&'static str>>,
        /// The order each step acted on.
        orders: Mutex<Vec<String>>,
        issued_without_challenge: bool,
        fail: Option<&'static str>,
    }

    const ORDER: &str = "https://acme.example/order/1";

    impl Fake {
        fn step(&self, name: &'static str) -> Result<(), DomainServiceError> {
            self.calls.lock().unwrap().push(name);
            if self.fail == Some(name) {
                return Err(DomainServiceError::Challenge(format!("{name} failed")));
            }
            Ok(())
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }

        fn on(&self, order_url: &str) {
            self.orders.lock().unwrap().push(order_url.to_string());
        }
    }

    #[async_trait]
    impl Dns01Steps for Fake {
        async fn request(&self) -> Result<Requested, DomainServiceError> {
            self.step("request")?;
            Ok(if self.issued_without_challenge {
                Requested::Issued
            } else {
                Requested::Publish {
                    order_url: ORDER.into(),
                    records: vec![("_acme-challenge.app.example.com".into(), "token".into())],
                }
            })
        }
        async fn prepare(&self, _: &[(String, String)]) -> Result<(), Dns01ManualReason> {
            self.calls.lock().unwrap().push("prepare");
            if self.fail == Some("prepare") {
                return Err(Dns01ManualReason::NotAuthorized {
                    domain: "app.example.com".into(),
                    provider: "example-dns".into(),
                    zone: "example.com".into(),
                    reason: "automation policy denied the request".into(),
                });
            }
            Ok(())
        }
        async fn publish(
            &self,
            order_url: &str,
            _: &[(String, String)],
        ) -> Result<(), DomainServiceError> {
            self.on(order_url);
            self.step("publish")
        }
        async fn wait_visible(&self, _: &[(String, String)]) -> Result<(), DomainServiceError> {
            self.step("wait_visible")
        }
        async fn complete(&self, order_url: &str) -> Result<(), DomainServiceError> {
            self.on(order_url);
            self.step("complete")
        }
        async fn clean_up(&self, order_url: &str) {
            self.on(order_url);
            self.calls.lock().unwrap().push("clean_up");
        }
    }

    #[tokio::test]
    async fn the_record_is_published_and_seen_before_validation_then_removed() {
        let steps = Fake::default();
        assert_eq!(issue(&steps).await.unwrap(), Dns01Outcome::Issued);
        assert_eq!(
            steps.calls(),
            [
                "request",
                "prepare",
                "publish",
                "wait_visible",
                "complete",
                "clean_up"
            ]
        );
        // Every step acts on the order this call created, never on whichever
        // order the domain has by then.
        assert_eq!(*steps.orders.lock().unwrap(), [ORDER, ORDER, ORDER]);
    }

    fn order(order_url: &str) -> crate::tls::models::AcmeOrder {
        crate::tls::models::AcmeOrder {
            id: 1,
            order_url: order_url.into(),
            domain_id: 7,
            email: "ops@example.com".into(),
            status: "pending".into(),
            identifiers: serde_json::json!([]),
            authorizations: None,
            finalize_url: None,
            certificate_url: None,
            error: None,
            error_type: None,
            token: Some("token".into()),
            key_authorization: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            expires_at: None,
        }
    }

    /// A newer order for the domain (a retry while this call waited for
    /// DNS) is someone else's: its records and receipt are never touched.
    #[test]
    fn a_replacement_order_is_never_taken_for_this_one() {
        assert!(still_this_order(Some(order(ORDER)), ORDER).is_some());
        assert!(still_this_order(Some(order("https://acme.example/order/2")), ORDER).is_none());
        assert!(still_this_order(None, ORDER).is_none());
    }

    #[tokio::test]
    async fn validation_is_never_asked_for_before_the_record_is_visible() {
        let steps = Fake {
            fail: Some("wait_visible"),
            ..Fake::default()
        };
        assert!(issue(&steps).await.is_err());
        assert_eq!(
            steps.calls(),
            ["request", "prepare", "publish", "wait_visible", "clean_up"]
        );
    }

    /// A refused change (policy, provider credentials) publishes nothing and
    /// leaves the order, with the reason, for the operator.
    #[tokio::test]
    async fn a_refused_change_publishes_nothing_and_says_why() {
        let steps = Fake {
            fail: Some("prepare"),
            ..Fake::default()
        };
        let outcome = issue(&steps).await.unwrap();
        assert_eq!(steps.calls(), ["request", "prepare"]);
        let Dns01Outcome::Manual(reason) = outcome else {
            panic!("expected a manual fallback, got {outcome:?}");
        };
        assert_eq!(reason.kind(), "dns_automation_denied");
        assert!(reason.to_string().contains("example-dns"), "{reason}");
    }

    #[tokio::test]
    async fn what_was_published_is_removed_whichever_step_fails() {
        for failing in ["publish", "complete"] {
            let steps = Fake {
                fail: Some(failing),
                ..Fake::default()
            };
            let error = issue(&steps).await.unwrap_err();
            assert!(error.to_string().contains(failing), "{error}");
            assert_eq!(steps.calls().last(), Some(&"clean_up"), "{failing}");
        }
    }

    #[tokio::test]
    async fn nothing_is_published_when_the_order_is_already_valid_or_fails() {
        let steps = Fake {
            issued_without_challenge: true,
            ..Fake::default()
        };
        assert_eq!(issue(&steps).await.unwrap(), Dns01Outcome::Issued);
        assert_eq!(steps.calls(), ["request"]);

        let steps = Fake {
            fail: Some("request"),
            ..Fake::default()
        };
        assert!(issue(&steps).await.is_err());
        assert_eq!(steps.calls(), ["request"]);
    }

    #[test]
    fn dns_automation_audit_redacts_acme_values() {
        let audit = DnsAutomationAudit {
            domain: "example.com".to_string(),
            zone: "example.com".to_string(),
            provider_id: 7,
            provider_name: "production-dns".to_string(),
            outcome: "published".to_string(),
            reason: None,
            mutations: mutations(&[(
                "_acme-challenge.example.com".to_string(),
                "super-secret-acme-token".to_string(),
            )]),
        };

        let serialized = AuditOperation::serialize(&audit).unwrap();

        assert!(!serialized.contains("super-secret-acme-token"));
        assert!(serialized.contains("[REDACTED]"));
        assert!(serialized.contains("_acme-challenge.example.com"));
    }

    fn dns01_order(records: serde_json::Value) -> crate::tls::models::AcmeOrder {
        crate::tls::models::AcmeOrder {
            authorizations: Some(serde_json::json!({
                "challenge_type": "dns-01",
                "dns_txt_records": records,
            })),
            ..order(ORDER)
        }
    }

    #[test]
    fn a_pending_wildcard_order_yields_both_records() {
        let order = dns01_order(serde_json::json!([
            {"name": "_acme-challenge.preview.example.com", "value": "a"},
            {"name": "_acme-challenge.preview.example.com", "value": "b"},
        ]));
        assert_eq!(
            unpublished_dns01_records(&order),
            Some(vec![
                (
                    "_acme-challenge.preview.example.com".to_string(),
                    "a".to_string()
                ),
                (
                    "_acme-challenge.preview.example.com".to_string(),
                    "b".to_string()
                ),
            ])
        );
    }

    /// Orders that are not Temps' to automate are left alone: someone used
    /// Auto-create already (a cleanup receipt), it is no longer pending, it
    /// is HTTP-01, or it carries nothing to publish.
    #[test]
    fn orders_that_are_not_ours_to_automate_are_skipped() {
        let records = serde_json::json!([{"name": "_acme-challenge.example.com", "value": "a"}]);
        let mut published = dns01_order(records.clone());
        published
            .authorizations
            .as_mut()
            .and_then(serde_json::Value::as_object_mut)
            .unwrap()
            .insert(
                crate::tls::models::DNS_CLEANUP_PLAN_KEY.to_string(),
                serde_json::json!({}),
            );
        let finished = crate::tls::models::AcmeOrder {
            status: "valid".into(),
            ..dns01_order(records.clone())
        };
        let http = crate::tls::models::AcmeOrder {
            authorizations: Some(serde_json::json!({"challenge_type": "http-01"})),
            ..order(ORDER)
        };
        let empty = dns01_order(serde_json::json!([]));
        for (label, order) in [
            ("published", published),
            ("finished", finished),
            ("http", http),
            ("empty", empty),
        ] {
            assert_eq!(unpublished_dns01_records(&order), None, "{label}");
        }
    }

    #[test]
    fn every_fallback_names_the_domain_and_has_a_stable_kind() {
        let domain = "*.preview.example.com".to_string();
        let reasons = [
            (
                Dns01ManualReason::NoProvider {
                    domain: domain.clone(),
                },
                "no_dns_provider",
            ),
            (
                Dns01ManualReason::ProviderLookup {
                    domain: domain.clone(),
                    detail: "two providers claim zone example.com".into(),
                },
                "dns_provider_lookup_failed",
            ),
            (
                Dns01ManualReason::NotAuthorized {
                    domain: domain.clone(),
                    provider: "example-dns".into(),
                    zone: "example.com".into(),
                    reason: "automation policy denied the request".into(),
                },
                "dns_automation_denied",
            ),
            (
                Dns01ManualReason::ProviderUnavailable {
                    domain: domain.clone(),
                    provider: "example-dns".into(),
                    detail: "Decryption error: bad key".into(),
                },
                "dns_provider_unavailable",
            ),
            (
                Dns01ManualReason::SharedRecordSet {
                    domain: domain.clone(),
                    provider: "example-dns".into(),
                    provider_type: temps_dns::providers::DnsProviderType::Azure,
                    why: "publish two values at one name",
                },
                "dns_provider_shared_record_set",
            ),
        ];
        for (reason, kind) in reasons {
            assert_eq!(reason.kind(), kind);
            assert!(reason.to_string().contains(&domain), "{reason}");
        }
    }

    /// A provider error quoting the value it was sent reaches the audit log
    /// and the renewal timeline without it.
    #[test]
    fn provider_failures_never_carry_the_challenge_value() {
        let records = vec![
            (
                "_acme-challenge.example.com".to_string(),
                "synthetic-proof-value-1".to_string(),
            ),
            (
                "_acme-challenge.example.com".to_string(),
                "synthetic-proof-value-2".to_string(),
            ),
        ];
        let error = redact_error(
            DomainServiceError::Dns01Receipt {
                domain: "*.example.com".into(),
                records_may_have_changed: true,
                detail: "provider rejected TXT \"synthetic-proof-value-1\" and \
                         synthetic-proof-value-2: quota"
                    .into(),
            },
            &records,
        );
        let text = error.to_string();
        assert!(!text.contains("synthetic-proof-value"), "{text}");
        assert!(
            text.contains("[REDACTED]") && text.contains("quota"),
            "{text}"
        );
        assert!(text.contains("*.example.com"), "{text}");
        assert!(matches!(
            error,
            DomainServiceError::Dns01Receipt {
                records_may_have_changed: true,
                ..
            }
        ));
    }

    /// A provider that stores TXT values as one record set at a name can
    /// take neither a wildcard's two values nor an unattended run's records
    /// (nobody would remove them); a person may still publish one value.
    #[test]
    fn a_shared_record_set_provider_is_refused_where_it_would_leave_records() {
        let wildcard = vec![
            ("_acme-challenge.example.com".to_string(), "a".to_string()),
            ("_acme-challenge.example.com".to_string(), "b".to_string()),
        ];
        let single = vec![(
            "_acme-challenge.app.example.com".to_string(),
            "a".to_string(),
        )];

        assert_eq!(
            shared_record_set_conflict(false, false, &wildcard),
            Some("publish two values at one name")
        );
        assert!(shared_record_set_conflict(false, true, &wildcard).is_some());
        assert!(shared_record_set_conflict(false, true, &single).is_some());
        assert_eq!(shared_record_set_conflict(false, false, &single), None);
        // Per-value record IDs: always fine.
        assert_eq!(shared_record_set_conflict(true, true, &wildcard), None);
    }

    /// The automation's provider lookup ignores the wildcard label and walks
    /// up from the name to the managed zone, returned canonical.
    #[tokio::test]
    async fn the_zone_provider_of_a_wildcard_is_found_by_walking_up() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        use temps_entities::dns_managed_domains;

        let now = chrono::Utc::now();
        let provider = dns_providers::Model {
            id: 3,
            name: "example-dns".into(),
            provider_type: "cloudflare".into(),
            credentials: "not-used".into(),
            is_active: true,
            description: None,
            last_used_at: None,
            last_error: None,
            record_scope: None,
            created_at: now,
            updated_at: now,
        };
        let zone = dns_managed_domains::Model {
            id: 9,
            provider_id: 3,
            domain: "Example.COM.".into(),
            zone_id: None,
            auto_manage: true,
            proxied_by_default: false,
            verified: true,
            verified_at: Some(now),
            verification_error: None,
            generated_hostname_mode: "standard".into(),
            sync_generated_records: false,
            zone_access_ok: Some(true),
            zone_access_error: None,
            created_at: now,
            updated_at: now,
        };
        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![(zone, Some(provider))]])
                .into_connection(),
        );
        let service = temps_dns::services::DnsProviderService::new(
            db.clone(),
            std::sync::Arc::new(temps_core::EncryptionService::new_from_password(
                "zone-walk",
            )),
        );

        let (found, zone) =
            Dns01ProviderSource::covering_provider(&service, "*.preview.example.com")
                .await
                .unwrap()
                .expect("the parent zone covers the wildcard");

        assert_eq!(found.id, 3);
        assert_eq!(zone, "example.com");
        drop(service);
        let log = std::sync::Arc::try_unwrap(db)
            .expect("test must release the database connection")
            .into_transaction_log();
        let values = format!("{:?}", log[0].statements()[0].values);
        for candidate in ["\"preview.example.com\"", "\"example.com\""] {
            assert!(values.contains(candidate), "{candidate} not in {values}");
        }
        assert!(!values.contains("*."), "{values}");
    }

    #[test]
    fn a_wildcard_and_its_apex_are_awaited_under_one_name() {
        let grouped = by_name(&[
            ("_acme-challenge.example.com".into(), "a".into()),
            ("_acme-challenge.example.com".into(), "b".into()),
            ("_acme-challenge.other.example.com".into(), "c".into()),
        ]);
        assert_eq!(
            grouped.get("_acme-challenge.example.com"),
            Some(&vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(grouped.len(), 2);
    }
}
