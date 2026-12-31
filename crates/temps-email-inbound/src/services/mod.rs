// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Business logic for receiving email.

mod health;
mod ingest;
mod mailbox;
mod probe;
mod recovery;
mod retention;
mod setup;
mod stats;

pub use health::{CheckStatus, HealthCheck, HealthReport, HealthSection, HealthService};
pub use ingest::{IngestOutcome, IngestQueue, IngestService, MAX_RECEIPT_ATTEMPTS};
pub use mailbox::{
    normalize_pagination, AddressFilter, AddressInput, AddressUpdate, MailboxService,
    MessageFilter, MessageSummary, MessageWithAttachments,
};
pub use probe::{ProbeService, ProbeState, ProbeStatus};
pub use recovery::{RecoveryService, RecoveryStatus};
pub use retention::RetentionService;
#[cfg(test)]
pub(crate) use setup::bucket_policy;
pub use setup::{
    ManualRule, PlannedChange, RuleSetPlan, SetupOutcome, SetupPlan, SetupService,
    DEFAULT_RETENTION_DAYS, IAM_POLICY,
};
pub use stats::{
    DailyCount, InboundStats, InboundStatsService, SenderCount, StatsFilter, VerdictCounts,
    VerdictFilter, DEFAULT_STATS_DAYS, MAX_STATS_DAYS,
};

use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use temps_email::ProviderService;
use temps_entities::{email_inbound_domains, email_providers};

use crate::aws::{InboundAws, SdkInboundAws};
use crate::error::InboundError;

/// Rule set Temps creates (and owns) when the account has none active.
pub const TEMPS_RULE_SET: &str = "temps-inbound";

/// Start of every receipt rule name Temps writes (see [`ResourceNames`]).
pub const RULE_NAME_PREFIX: &str = "temps-inbound-";

/// Local-part prefix of round-trip probe addresses. Mail to these is never
/// stored, logged as unrouted or announced.
pub const PROBE_PREFIX: &str = "temps-probe-";

/// Key prefix of every object SES writes for Temps' rule.
pub const OBJECT_PREFIX: &str = "mail/";

/// Path of the public SNS endpoint for receipt notifications.
pub const INBOUND_WEBHOOK_PATH: &str = "/api/t/webhook/ses-inbound";

/// Builds the AWS client for a provider. Tests substitute a fake.
#[async_trait]
pub trait AwsFactory: Send + Sync {
    /// A client for `provider`'s credentials in `region`. Resources a
    /// receiving domain owns live in the region it was set up in
    /// (`email_inbound_domains.region`), which can differ from the
    /// provider's current region.
    async fn for_provider(
        &self,
        provider: &email_providers::Model,
        region: &str,
    ) -> Result<Arc<dyn InboundAws>, InboundError>;
}

/// [`AwsFactory`] over the provider's stored, encrypted SES credentials.
pub struct SdkAwsFactory {
    provider_service: Arc<ProviderService>,
}

impl SdkAwsFactory {
    pub fn new(provider_service: Arc<ProviderService>) -> Self {
        Self { provider_service }
    }
}

#[async_trait]
impl AwsFactory for SdkAwsFactory {
    async fn for_provider(
        &self,
        provider: &email_providers::Model,
        region: &str,
    ) -> Result<Arc<dyn InboundAws>, InboundError> {
        let credentials = self
            .provider_service
            .ses_credentials(provider)
            .map_err(|source| InboundError::Email {
                provider_id: provider.id,
                source,
            })?;
        Ok(Arc::new(SdkInboundAws::new(&credentials, region).await))
    }
}

/// The email provider `provider_id`. Only a provider that does not exist is
/// `ProviderNotFound`; a database failure stays `Database`, which ingest
/// retries, instead of reading as a deleted provider and abandoning mail SES
/// was already told was accepted.
pub(crate) async fn load_provider(
    provider_service: &temps_email::ProviderService,
    provider_id: i32,
) -> Result<email_providers::Model, InboundError> {
    provider_service
        .get(provider_id)
        .await
        .map_err(|error| provider_error(provider_id, error))
}

fn provider_error(provider_id: i32, error: temps_email::EmailError) -> InboundError {
    match error {
        temps_email::EmailError::ProviderNotFound(_) => {
            InboundError::ProviderNotFound { provider_id }
        }
        temps_email::EmailError::Database(db) => InboundError::Database(db),
        source => InboundError::Email {
            provider_id,
            source,
        },
    }
}

/// MX lookup, behind a trait so tests do not depend on public DNS.
#[async_trait]
pub trait MxResolver: Send + Sync {
    /// MX hosts, most preferred first, without trailing dots. `Err` when the
    /// lookup itself failed (not for "no MX records").
    async fn mx_hosts(&self, domain: &str) -> Result<Vec<String>, String>;
}

pub struct DnsMxResolver;

#[async_trait]
impl MxResolver for DnsMxResolver {
    async fn mx_hosts(&self, domain: &str) -> Result<Vec<String>, String> {
        let records = temps_email::services::lookup_mx(domain).await;
        match records.error {
            Some(error) => Err(error),
            None => Ok(records.hosts),
        }
    }
}

/// The MX target that delivers a domain's mail to SES in `region`.
pub fn ses_inbound_mx_host(region: &str) -> String {
    format!("inbound-smtp.{region}.amazonaws.com")
}

/// Resource names for one receiving domain. Derived from the email domain's
/// ID and name, so a re-run of setup finds the same resources.
///
/// The ID alone is not enough: two Temps installations can share an AWS
/// account and region, and both have an email domain 1. The short hash of
/// the domain name keeps their topics, rules and buckets apart (receiving
/// the same domain from two installations cannot work anyway: SES delivers
/// each recipient through one rule).
pub struct ResourceNames {
    pub topic: String,
    pub rule: String,
}

impl ResourceNames {
    pub fn for_domain(email_domain_id: i32, domain: &str) -> Self {
        let tag = domain_tag(domain);
        Self {
            topic: format!("temps-email-inbound-{email_domain_id}-{tag}"),
            rule: format!("{RULE_NAME_PREFIX}{email_domain_id}-{tag}"),
        }
    }

    /// One bucket per receiving domain, so each has its own expiration rule.
    /// S3 bucket names are global; the account ID makes this one unique.
    /// At most 61 characters for a 12-digit account, a 14-character region
    /// and the largest ID, within S3's 63.
    pub fn bucket(account_id: &str, region: &str, email_domain_id: i32, domain: &str) -> String {
        format!(
            "temps-inbound-{account_id}-{region}-{email_domain_id}-{}",
            domain_tag(domain)
        )
    }
}

/// Eight hex digits identifying `domain` (FNV-1a, stable across releases
/// and platforms, unlike the standard library's hasher).
fn domain_tag(domain: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in domain.trim().to_ascii_lowercase().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

/// Why AWS could not deliver to `url`, or `None` if it looks reachable.
///
/// SNS only delivers to an endpoint on the public internet. A private
/// address or a plain-HTTP URL means received mail would never arrive, so
/// setup refuses to start and the health check fails with this reason.
pub fn unreachable_reason(url: &str) -> Option<String> {
    let fix = "Set a public HTTPS URL for this instance in Settings, or put Temps behind a \
               tunnel or domain AWS can reach";
    let parsed = match url::Url::parse(url) {
        Ok(parsed) => parsed,
        Err(error) => {
            return Some(format!(
                "The public URL '{url}' is not a URL ({error}). {fix}"
            ))
        }
    };
    if parsed.scheme() != "https" {
        return Some(format!(
            "AWS SNS delivers received mail only to HTTPS endpoints, and this instance's public \
             URL is {url}. {fix}"
        ));
    }
    let private = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => !is_public_ip(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => !is_public_ip(IpAddr::V6(ip)),
        Some(url::Host::Domain(host)) => {
            let host = host.to_ascii_lowercase();
            host == "localhost"
                || [
                    ".localhost",
                    ".local",
                    ".internal",
                    ".lan",
                    ".home.arpa",
                    ".test",
                ]
                .iter()
                .any(|suffix| host.ends_with(suffix))
                || !host.contains('.')
        }
        None => true,
    };
    private.then(|| {
        format!(
            "AWS cannot reach this Temps instance at {url}, so received mail cannot arrive. {fix}"
        )
    })
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || (a == 100 && (64..128).contains(&b)))
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

/// The inbound webhook URL for an instance public URL.
pub fn inbound_webhook_url(public_url: &str) -> String {
    format!("{}{INBOUND_WEBHOOK_PATH}", public_url.trim_end_matches('/'))
}

/// `status` values of `email_inbound_domains`.
pub mod status {
    pub const PENDING: &str = "pending";
    pub const AWAITING_RULE: &str = "awaiting_rule";
    /// The rule exists but an earlier rule stops evaluation before it;
    /// `last_error` says which rule and how to fix it.
    pub const RULE_BLOCKED: &str = "rule_blocked";
    pub const ACTIVE: &str = "active";
}

/// Whether a domain row has finished setup and receives mail.
pub fn is_active(domain: &email_inbound_domains::Model) -> bool {
    domain.status == status::ACTIVE
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_https_urls_are_reachable() {
        assert_eq!(unreachable_reason("https://temps.example.com"), None);
        assert_eq!(unreachable_reason("https://203.0.113.0.nip.io"), None);
        assert_eq!(unreachable_reason("https://8.8.8.8"), None);
    }

    #[test]
    fn private_or_plain_http_urls_name_the_url_and_the_fix() {
        for url in [
            "http://temps.example.com",
            "https://localhost:8080",
            "https://10.0.0.5",
            "https://192.168.1.20",
            "https://100.64.1.1",
            "https://[::1]",
            "https://[fd00::1]",
            "https://temps.local",
            "https://temps.internal",
            "https://myhost",
            "not a url",
        ] {
            let reason = unreachable_reason(url).unwrap_or_else(|| panic!("{url} passed"));
            assert!(reason.contains("Settings"), "{url}: {reason}");
        }
        assert!(unreachable_reason("https://10.0.0.5")
            .unwrap()
            .contains("https://10.0.0.5"));
    }

    #[test]
    fn names_are_stable_and_bucket_names_are_valid() {
        let names = ResourceNames::for_domain(42, "in.example.com");
        let again = ResourceNames::for_domain(42, " IN.Example.com ");
        assert_eq!(names.topic, again.topic);
        assert!(names.topic.starts_with("temps-email-inbound-42-"));
        assert!(names.rule.starts_with("temps-inbound-42-"));
        assert_eq!(names.rule.len(), "temps-inbound-42-".len() + 8);
        // Another installation's domain 42 gets other names.
        let other = ResourceNames::for_domain(42, "in.example.org");
        assert_ne!(names.topic, other.topic);
        assert_ne!(names.rule, other.rule);
        let bucket = ResourceNames::bucket("123456789012", "eu-central-1", 42, "in.example.com");
        assert!(bucket.starts_with("temps-inbound-123456789012-eu-central-1-42-"));
        assert_ne!(
            bucket,
            ResourceNames::bucket("123456789012", "eu-central-1", 42, "in.example.org")
        );
        let longest =
            ResourceNames::bucket("123456789012", "ap-southeast-4", i32::MAX, "x.example.com");
        assert!(longest.len() <= 63, "{longest}");
        assert!(bucket
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
        assert_eq!(
            inbound_webhook_url("https://temps.example.com/"),
            "https://temps.example.com/api/t/webhook/ses-inbound"
        );
    }
}
