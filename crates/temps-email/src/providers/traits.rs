// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Email provider trait definitions

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::attachments::EmailAttachment;
use crate::errors::EmailError;

/// Supported email provider types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum EmailProviderType {
    /// Amazon Simple Email Service
    Ses,
    /// Scaleway Transactional Email
    Scaleway,
    /// Generic SMTP relay (AWS SES SMTP, Sendgrid, Mailgun, Postmark, self-hosted, …)
    Smtp,
}

impl std::fmt::Display for EmailProviderType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EmailProviderType::Ses => write!(f, "ses"),
            EmailProviderType::Scaleway => write!(f, "scaleway"),
            EmailProviderType::Smtp => write!(f, "smtp"),
        }
    }
}

impl EmailProviderType {
    /// Whether verifying a domain with this provider proves that whoever
    /// registered it controls the domain: the provider checks DNS records only
    /// the domain's owner can publish. An SMTP relay has no such check, so
    /// Temps reports its domains verified on trust.
    pub fn verification_proves_domain_control(self) -> bool {
        match self {
            EmailProviderType::Ses | EmailProviderType::Scaleway => true,
            EmailProviderType::Smtp => false,
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Result<Self, EmailError> {
        match s.to_lowercase().as_str() {
            "ses" | "aws_ses" | "aws-ses" => Ok(EmailProviderType::Ses),
            "scaleway" | "scw" => Ok(EmailProviderType::Scaleway),
            "smtp" => Ok(EmailProviderType::Smtp),
            _ => Err(EmailError::InvalidProviderType(s.to_string())),
        }
    }
}

/// Whether an answer with HTTP `status` that Temps could not take as a success
/// leaves open that the provider took the email. Only a 4xx refuses it. An error
/// inside the provider, or a gateway in front of it, can come after it took the
/// email, and none of them says which (503 neither). A success whose body was
/// cut or unreadable most likely did.
pub(super) fn answer_leaves_acceptance_open(status: u16) -> bool {
    !(400..500).contains(&status)
}

/// DNS record verification status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum DnsRecordStatus {
    /// Record not yet checked
    #[default]
    Unknown,
    /// Record is properly configured
    Verified,
    /// Record is pending verification
    Pending,
    /// Record verification failed
    Failed,
}

/// DNS record for domain verification
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DnsRecord {
    /// Record type: TXT, CNAME, MX
    #[schema(example = "TXT")]
    pub record_type: String,
    /// DNS record name (host)
    #[schema(example = "temps._domainkey.example.com")]
    pub name: String,
    /// DNS record value
    #[schema(example = "v=DKIM1; k=rsa; p=MIGfMA0GCSqGSIb3...")]
    pub value: String,
    /// Priority (for MX records)
    #[schema(example = "10")]
    pub priority: Option<u16>,
    /// Verification status of this specific record
    #[serde(default)]
    pub status: DnsRecordStatus,
}

/// Domain identity with required DNS records
/// Supports "split architecture" where:
/// - Root domain is verified for DKIM (allows sending FROM @domain.com)
/// - Subdomain (e.g., send.domain.com) is used for MAIL FROM/Return-Path (handles bounces)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainIdentity {
    /// Provider-specific identity ID
    pub provider_identity_id: String,
    /// SPF record for the MAIL FROM subdomain (e.g., send.domain.com)
    pub spf_record: Option<DnsRecord>,
    /// DKIM records for the root domain (allows sending FROM root)
    pub dkim_records: Vec<DnsRecord>,
    /// DKIM selector
    pub dkim_selector: Option<String>,
    /// MX record for the MAIL FROM subdomain (handles bounces)
    pub mx_record: Option<DnsRecord>,
    /// MAIL FROM subdomain (e.g., "send" for send.domain.com)
    /// When set, enables split architecture: send FROM root, bounces TO subdomain
    #[serde(default)]
    pub mail_from_subdomain: Option<String>,
}

/// Detailed domain identity info with verification status for each record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainIdentityDetails {
    /// Overall verification status
    pub overall_status: VerificationStatus,
    /// SPF record with verification status (on MAIL FROM subdomain)
    pub spf_record: Option<DnsRecord>,
    /// DKIM records with verification status (on root domain)
    pub dkim_records: Vec<DnsRecord>,
    /// MX record with verification status (on MAIL FROM subdomain)
    pub mx_record: Option<DnsRecord>,
    /// MAIL FROM subdomain (e.g., "send" for send.domain.com)
    #[serde(default)]
    pub mail_from_subdomain: Option<String>,
    /// Whether this provider manages DNS-based sender authentication records
    /// (SPF/DKIM) for this identity at all. `false` for providers like SMTP
    /// that have no domain-management API and no records to probe — for
    /// those, an empty `spf_record`/`dkim_records` means "not applicable",
    /// not "not yet configured", so the required-record verification gate
    /// must not require them. Defaults to `true` so providers that do manage
    /// records (Scaleway, SES) are unaffected without listing the field.
    #[serde(default = "DomainIdentityDetails::default_manages_dns_records")]
    pub manages_dns_records: bool,
}

impl DomainIdentityDetails {
    fn default_manages_dns_records() -> bool {
        true
    }
}

/// Domain verification status
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum VerificationStatus {
    /// Verification not yet started
    NotStarted,
    /// Verification in progress
    Pending,
    /// Domain successfully verified
    Verified,
    /// Verification failed
    Failed(String),
    /// Previously verified but DNS records no longer valid
    TemporaryFailure,
}

impl std::fmt::Display for VerificationStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerificationStatus::NotStarted => write!(f, "not_started"),
            VerificationStatus::Pending => write!(f, "pending"),
            VerificationStatus::Verified => write!(f, "verified"),
            VerificationStatus::Failed(_) => write!(f, "failed"),
            VerificationStatus::TemporaryFailure => write!(f, "temporary_failure"),
        }
    }
}

/// Request to send an email
#[derive(Debug, Clone)]
pub struct SendEmailRequest {
    /// Sender email address
    pub from: String,
    /// Sender display name (optional)
    pub from_name: Option<String>,
    /// Recipient email addresses
    pub to: Vec<String>,
    /// CC recipients
    pub cc: Option<Vec<String>>,
    /// BCC recipients
    pub bcc: Option<Vec<String>>,
    /// Reply-to address
    pub reply_to: Option<String>,
    /// Email subject
    pub subject: String,
    /// HTML body content
    pub html: Option<String>,
    /// Plain text body content
    pub text: Option<String>,
    /// Custom headers
    pub headers: Option<std::collections::HashMap<String, String>>,
    /// Message id this email answers, with its angle brackets
    pub in_reply_to: Option<String>,
    /// Message ids of the conversation, oldest first, with angle brackets
    pub references: Option<Vec<String>>,
    /// Attached files
    pub attachments: Vec<EmailAttachment>,
}

impl SendEmailRequest {
    /// Every header this email adds, for a provider that takes them as a
    /// list: the reply headers, then the caller's `X-Temps-*` ones. Refused
    /// for `provider` when a custom header is not allowed.
    pub(crate) fn header_list(&self, provider: &str) -> Result<Vec<(String, String)>, EmailError> {
        let custom = crate::custom_headers::for_api(self.headers.as_ref()).ok_or_else(|| {
            EmailError::SendFailed {
                provider: provider.to_string(),
                retryable: false,
                may_have_accepted: false,
                message: "A custom header is not allowed; only single-line X-Temps-* metadata \
                          headers are accepted"
                    .to_string(),
            }
        })?;
        Ok(self
            .reply_headers()
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .chain(custom)
            .collect())
    }

    /// The `In-Reply-To` and `References` headers this email carries.
    pub(crate) fn reply_headers(&self) -> Vec<(&'static str, String)> {
        let references = self
            .references
            .as_deref()
            .and_then(crate::threading::references_value);
        [
            ("In-Reply-To", self.in_reply_to.clone()),
            ("References", references),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| (name, value)))
        .collect()
    }
}

/// Response from sending an email
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendEmailResponse {
    /// Provider's message ID
    pub message_id: String,
}

/// Default MAIL FROM subdomain used for split architecture
pub const DEFAULT_MAIL_FROM_SUBDOMAIN: &str = "send";

/// Summary of a domain identity already registered on the provider's side,
/// returned by `list_identities` for populating an "import existing domain"
/// picker.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProviderDomainIdentity {
    /// The domain name as registered with the provider
    pub domain: String,
    /// Provider-internal identity identifier (e.g. Scaleway's domain UUID;
    /// SES uses the domain name itself)
    pub provider_identity_id: String,
    /// The provider's current verification status for this domain
    pub status: VerificationStatus,
}

/// Email provider trait for abstracting different email services
#[async_trait]
pub trait EmailProvider: Send + Sync {
    /// Register a domain with automatic split architecture (Resend-like):
    /// - Root domain gets DKIM records (enables sending FROM @domain.com)
    /// - `send.{domain}` subdomain gets SPF/MX records for bounces
    ///
    /// The user only needs to add the returned DNS records - they can then
    /// send emails from @domain.com without knowing about the internal architecture.
    async fn create_identity(&self, domain: &str) -> Result<DomainIdentity, EmailError>;

    /// Verify domain DNS configuration.
    ///
    /// `provider_identity_id` is the provider's internal UUID for the domain
    /// (e.g. Scaleway's domain UUID stored in `email_domains.provider_identity_id`).
    /// Providers that key off the domain name (SES, SMTP) may ignore it.
    async fn verify_identity(
        &self,
        domain: &str,
        provider_identity_id: Option<&str>,
    ) -> Result<VerificationStatus, EmailError>;

    /// Get detailed identity info with per-record verification status.
    ///
    /// `provider_identity_id` is the provider's internal UUID for the domain.
    /// Providers that key off the domain name (SES, SMTP) may ignore it.
    async fn get_identity_details(
        &self,
        domain: &str,
        provider_identity_id: Option<&str>,
    ) -> Result<DomainIdentityDetails, EmailError>;

    /// Delete domain identity.
    ///
    /// `provider_identity_id` is the provider's internal UUID for the domain.
    /// Providers that key off the domain name (SES, SMTP) may ignore it.
    async fn delete_identity(
        &self,
        domain: &str,
        provider_identity_id: Option<&str>,
    ) -> Result<(), EmailError>;

    /// Send an email
    async fn send(&self, email: &SendEmailRequest) -> Result<SendEmailResponse, EmailError>;

    /// Get the provider type
    fn provider_type(&self) -> EmailProviderType;

    /// List domain identities already registered on the provider's side, to
    /// populate an "import existing domain" picker instead of requiring the
    /// operator to type the domain name (and, for Scaleway, its internal
    /// UUID) by hand.
    ///
    /// Returns `Err(EmailError::UnsupportedOperation { .. })` for providers
    /// with no domain-management API to list against (SMTP) — callers must
    /// treat that as "this provider type can never support the picker", not
    /// a transient failure worth retrying, and fall back to manual entry.
    async fn list_identities(&self) -> Result<Vec<ProviderDomainIdentity>, EmailError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_provider_type_from_str() {
        assert_eq!(
            EmailProviderType::from_str("ses").unwrap(),
            EmailProviderType::Ses
        );
        assert_eq!(
            EmailProviderType::from_str("SES").unwrap(),
            EmailProviderType::Ses
        );
        assert_eq!(
            EmailProviderType::from_str("aws_ses").unwrap(),
            EmailProviderType::Ses
        );
        assert_eq!(
            EmailProviderType::from_str("scaleway").unwrap(),
            EmailProviderType::Scaleway
        );
        assert_eq!(
            EmailProviderType::from_str("scw").unwrap(),
            EmailProviderType::Scaleway
        );
        assert_eq!(
            EmailProviderType::from_str("smtp").unwrap(),
            EmailProviderType::Smtp
        );
        assert_eq!(
            EmailProviderType::from_str("SMTP").unwrap(),
            EmailProviderType::Smtp
        );
        assert!(EmailProviderType::from_str("invalid").is_err());
    }

    #[test]
    fn test_provider_type_display() {
        assert_eq!(EmailProviderType::Ses.to_string(), "ses");
        assert_eq!(EmailProviderType::Scaleway.to_string(), "scaleway");
        assert_eq!(EmailProviderType::Smtp.to_string(), "smtp");
    }

    #[test]
    fn test_verification_status_display() {
        assert_eq!(VerificationStatus::NotStarted.to_string(), "not_started");
        assert_eq!(VerificationStatus::Pending.to_string(), "pending");
        assert_eq!(VerificationStatus::Verified.to_string(), "verified");
        assert_eq!(
            VerificationStatus::Failed("test".to_string()).to_string(),
            "failed"
        );
        assert_eq!(
            VerificationStatus::TemporaryFailure.to_string(),
            "temporary_failure"
        );
    }
}
