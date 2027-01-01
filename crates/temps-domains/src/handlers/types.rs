// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::address_record::DomainAddressRecordService;
use crate::{CertificateRepository, DomainService, TlsService};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_core::AuditLogger;
use temps_dns::services::DnsProviderService;

use utoipa::ToSchema;

#[derive(Clone)]
pub struct DomainAppState {
    pub tls_service: Arc<TlsService>,
    pub repository: Arc<dyn CertificateRepository>,
    pub domain_service: Arc<DomainService>,
    /// DNS provider service for automatic DNS record setup (optional)
    pub dns_provider_service: Option<Arc<DnsProviderService>>,
    pub audit_service: Arc<dyn AuditLogger>,
    pub telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
    /// Central policy evaluator for sensitive mutations (e.g. deleting a
    /// domain) — challenges with MFA step-up when the acting user has one
    /// enrolled. See [`temps_core::SensitiveActionAuthorizer`].
    pub sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    /// Plans and writes the A/AAAA record an HTTP-01 challenge needs.
    pub address_records: Arc<DomainAddressRecordService>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CreateDomainRequest {
    pub domain: String,
    /// Challenge type for Let's Encrypt validation. Options: "http-01" (default) or "dns-01"
    #[serde(default = "default_challenge_type")]
    pub challenge_type: String,
}

fn default_challenge_type() -> String {
    "http-01".to_string()
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DomainResponse {
    pub id: i32,
    pub domain: String,
    pub status: String,
    pub expiration_time: Option<chrono::DateTime<chrono::Utc>>,
    pub last_renewed: Option<chrono::DateTime<chrono::Utc>>,
    pub dns_challenge_token: Option<String>,
    pub dns_challenge_value: Option<String>,
    pub last_error: Option<String>,
    pub last_error_type: Option<String>,
    pub is_wildcard: bool,
    pub verification_method: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// The PEM-encoded certificate chain (can be displayed in browser or downloaded)
    pub certificate: Option<String>,
    /// On-demand TLS negative-cache deadline (ISO 8601, UTC), when this hostname's
    /// on-demand HTTP-01 issuance is in backoff after a failure (ADR-018 §4).
    /// `None` means no active backoff.
    pub on_demand_backoff_until: Option<chrono::DateTime<chrono::Utc>>,
    /// Why the last certificate attempt failed, when it did: the CA could not
    /// reach the host (`unreachable`), DNS has no usable record
    /// (`dns_lookup`), something other than this server answered
    /// (`upstream_answered`), a rate limit (`rate_limited`), ... `last_error`
    /// keeps the full text. `None` when the domain has not failed since this
    /// was recorded.
    #[serde(default)]
    pub failure_cause: Option<crate::CertFailureCause>,
    /// Set when this domain duplicates another of the same name (they differ
    /// only in case, from before names were stored lowercase): the name it
    /// duplicates, the one that is used. A duplicate is never served,
    /// renewed or issued for; delete it by id. `None` for a domain in use.
    #[serde(default)]
    pub duplicate_of: Option<String>,
    /// The id of the domain this one duplicates, while it exists.
    #[serde(default)]
    pub duplicate_of_id: Option<i32>,
    /// When this domain was set aside as a duplicate.
    #[serde(default)]
    pub superseded_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The spelling this domain had before it was stored lowercase, when it
    /// had another.
    #[serde(default)]
    pub original_domain: Option<String>,
    /// Set when browsers stop accepting the certificate before it expires,
    /// because of the certificate authority that issued it.
    #[serde(default)]
    pub early_distrust: Option<CertificateEarlyDistrust>,
}

/// A certificate browsers refuse before its expiry date.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct CertificateEarlyDistrust {
    /// The certificate authority browsers stop trusting.
    #[schema(example = "WE1 (Google Trust Services)")]
    pub authority: String,
    /// From when browsers refuse the certificate.
    pub at: chrono::DateTime<chrono::Utc>,
}

impl CertificateEarlyDistrust {
    fn of(certificate_pem: &str) -> Option<Self> {
        temps_core::certificate_trust::pem_early_distrust(certificate_pem).map(|distrust| Self {
            authority: distrust.authority,
            at: distrust.at,
        })
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DomainChallengeResponse {
    pub domain: String,
    /// Array of TXT records to add to DNS. For wildcards, multiple records are
    /// required. Empty for an HTTP-01 challenge, which needs none.
    pub txt_records: Vec<TxtRecord>,
    pub status: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DnsCompletionResponse {
    pub domain: String,
    pub status: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct TxtRecord {
    pub name: String,
    pub value: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DomainError {
    pub message: String,
    pub code: String,
    pub details: Option<String>,
}

#[derive(Serialize, Deserialize, ToSchema)]
#[serde(tag = "type")]
pub enum ProvisionResponse {
    #[serde(rename = "error")]
    Error(DomainError),
    #[serde(rename = "complete")]
    Complete(Box<DomainResponse>),
    #[serde(rename = "pending")]
    Pending(DomainChallengeResponse),
}

impl From<temps_entities::domains::Model> for DomainResponse {
    fn from(domain: temps_entities::domains::Model) -> Self {
        // While an HTTP-01 challenge is pending these columns hold its
        // validation and order URLs (see
        // `CertificateRepository::save_http_challenge`), not an error. A
        // failure recorded later keeps the status but writes its own type
        // (`challenge_request`), and stays visible.
        let holds_challenge_urls = domain.status.starts_with("pending_")
            && domain
                .last_error_type
                .as_deref()
                .is_some_and(|kind| kind.starts_with("https://") || kind.starts_with("http://"));
        let duplicate_of = domain
            .superseded_at
            .map(|_| temps_entities::domains::normalize_name(&domain.domain));
        let (last_error, last_error_type) = if holds_challenge_urls {
            (None, None)
        } else {
            (domain.last_error, domain.last_error_type)
        };
        Self {
            id: domain.id,
            domain: domain.domain,
            status: domain.status,
            expiration_time: domain.expiration_time,
            last_renewed: domain.last_renewed,
            dns_challenge_token: domain.dns_challenge_token,
            dns_challenge_value: domain.dns_challenge_value,
            last_error,
            last_error_type,
            is_wildcard: domain.is_wildcard,
            verification_method: domain.verification_method,
            created_at: domain.created_at,
            updated_at: domain.updated_at,
            early_distrust: domain
                .certificate
                .as_deref()
                .and_then(CertificateEarlyDistrust::of),
            certificate: domain.certificate,
            on_demand_backoff_until: domain.on_demand_backoff_until,
            failure_cause: domain
                .failure_cause
                .as_deref()
                .map(crate::CertFailureCause::from_stored),
            duplicate_of,
            duplicate_of_id: domain
                .superseded_by_id
                .filter(|_| domain.superseded_at.is_some()),
            superseded_at: domain.superseded_at,
            original_domain: domain.original_domain,
        }
    }
}

impl From<crate::tls::models::Certificate> for DomainResponse {
    fn from(cert: crate::tls::models::Certificate) -> Self {
        use crate::tls::models::CertificateStatus;

        let status = match cert.status {
            CertificateStatus::Active => "active".to_string(),
            CertificateStatus::Pending => "pending".to_string(),
            CertificateStatus::PendingDns => "pending_dns".to_string(),
            CertificateStatus::PendingValidation => "pending_validation".to_string(),
            CertificateStatus::Failed {
                error: _,
                error_type: _,
            } => "failed".to_string(),
            CertificateStatus::Expired => "expired".to_string(),
        };

        let (last_error, last_error_type) = match cert.status {
            CertificateStatus::Failed { error, error_type } => (Some(error), Some(error_type)),
            _ => (None, None),
        };

        Self {
            id: 0, // Certificate model doesn't have ID, will need to get from database
            domain: cert.domain.clone(),
            status,
            expiration_time: Some(cert.expiration_time),
            last_renewed: cert.last_renewed,
            dns_challenge_token: None, // Will be populated by challenge methods
            dns_challenge_value: None, // Will be populated by challenge methods
            last_error,
            last_error_type,
            is_wildcard: cert.is_wildcard,
            verification_method: cert.verification_method,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            early_distrust: CertificateEarlyDistrust::of(&cert.certificate_pem),
            certificate: Some(cert.certificate_pem),
            // The `Certificate` model carries no on-demand backoff state; that
            // lives on the `domains` row, surfaced via the other `From` impl.
            on_demand_backoff_until: None,
            failure_cause: None,
            // Certificates are read from live rows only.
            duplicate_of: None,
            duplicate_of_id: None,
            superseded_at: None,
            original_domain: None,
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ListDomainsResponse {
    pub domains: Vec<DomainResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct AcmeOrderResponse {
    pub id: i32,
    pub order_url: String,
    pub domain_id: i32,
    pub email: String,
    pub status: String,
    pub identifiers: serde_json::Value,
    pub authorizations: Option<serde_json::Value>,
    pub finalize_url: Option<String>,
    pub certificate_url: Option<String>,
    pub error: Option<String>,
    pub error_type: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Live challenge validation status fetched from Let's Encrypt
    #[serde(skip_serializing_if = "Option::is_none")]
    pub challenge_validation: Option<ChallengeValidationStatus>,
}

/// Result of looking up the ACME order of a domain.
///
/// Having no order is a normal state (the certificate is already issued, or no
/// order has been started yet), so it is reported as `order: null` with a
/// `reason` and a 200 instead of a 404. Only an unknown domain is a 404.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct DomainOrderResponse {
    /// The ACME order, or `null` when the domain has none.
    pub order: Option<AcmeOrderResponse>,
    /// Why there is no order. Present only when `order` is `null`.
    pub reason: Option<String>,
}

impl DomainOrderResponse {
    /// An order exists.
    pub fn with_order(order: AcmeOrderResponse) -> Self {
        Self {
            order: Some(order),
            reason: None,
        }
    }

    /// The domain has no order; explain why from its current `status`.
    pub fn without_order(domain: &str, status: &str) -> Self {
        let reason = if temps_entities::domains::CERT_SERVING_STATUSES.contains(&status) {
            format!(
                "Domain {domain} already has an issued certificate, so no ACME order is pending. \
                 An order is created when the certificate is renewed."
            )
        } else {
            format!(
                "No ACME order has been created for domain {domain} (status: {status}). \
                 Create one to receive the challenge to fulfil."
            )
        };
        Self {
            order: None,
            reason: Some(reason),
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema, Clone)]
pub struct ChallengeValidationStatus {
    /// Challenge type (e.g., "dns-01", "http-01")
    #[serde(rename = "type")]
    pub challenge_type: String,
    /// Challenge validation URL
    pub url: String,
    /// Challenge status (e.g., "pending", "valid", "invalid")
    pub status: String,
    /// When the challenge was validated (if successful)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validated: Option<String>,
    /// Error details if validation failed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ChallengeError>,
    /// Challenge token
    pub token: String,
}

#[derive(Serialize, Deserialize, ToSchema, Clone)]
pub struct ChallengeError {
    /// Error type (e.g., "urn:ietf:params:acme:error:unauthorized")
    #[serde(rename = "type")]
    pub error_type: String,
    /// Human-readable error description
    pub detail: String,
    /// HTTP status code
    pub status: i32,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ListOrdersResponse {
    pub orders: Vec<AcmeOrderResponse>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct HttpChallengeDebugResponse {
    pub domain: String,
    pub challenge_exists: bool,
    pub challenge_token: Option<String>,
    /// The full URL that Let's Encrypt will try to access to validate the challenge
    pub challenge_url: Option<String>,
    /// The ACME validation URL (internal to ACME protocol)
    pub validation_url: Option<String>,
    /// IPv4 addresses the domain points to
    pub dns_a_records: Vec<String>,
    /// IPv6 addresses the domain points to
    pub dns_aaaa_records: Vec<String>,
    /// Any DNS resolution errors
    pub dns_error: Option<String>,
}

impl From<crate::tls::service::HttpChallengeDebugInfo> for HttpChallengeDebugResponse {
    fn from(info: crate::tls::service::HttpChallengeDebugInfo) -> Self {
        Self {
            domain: info.domain,
            challenge_exists: info.challenge_exists,
            challenge_token: info.challenge_token,
            challenge_url: info.challenge_url,
            validation_url: info.validation_url,
            dns_a_records: info.dns_a_records,
            dns_aaaa_records: info.dns_aaaa_records,
            dns_error: info.dns_error,
        }
    }
}

impl From<crate::tls::models::AcmeOrder> for AcmeOrderResponse {
    fn from(order: crate::tls::models::AcmeOrder) -> Self {
        Self {
            id: order.id,
            order_url: order.order_url,
            domain_id: order.domain_id,
            email: order.email,
            status: order.status,
            identifiers: order.identifiers,
            authorizations: order.authorizations,
            finalize_url: order.finalize_url,
            certificate_url: order.certificate_url,
            error: order.error,
            error_type: order.error_type,
            created_at: order.created_at,
            updated_at: order.updated_at,
            expires_at: order.expires_at,
            challenge_validation: None, // Will be populated by fetching from Let's Encrypt
        }
    }
}

// ========================================
// DNS Challenge Auto-Provisioning Types
// ========================================

/// Request to setup DNS challenge records using a configured DNS provider
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetupDnsChallengeRequest {
    /// The ID of the DNS provider to use for creating the TXT records
    pub dns_provider_id: i32,
}

/// Result of a single DNS TXT record creation for ACME challenge
#[derive(Debug, Serialize, ToSchema)]
pub struct DnsChallengeRecordResult {
    /// TXT record name (e.g., "_acme-challenge.example.com")
    #[schema(example = "_acme-challenge.example.com")]
    pub name: String,
    /// TXT record value (the ACME challenge token)
    #[schema(example = "abc123...")]
    pub value: String,
    /// Whether the record was created successfully
    pub success: bool,
    /// Human-readable message about the operation
    pub message: String,
}

/// Response from DNS challenge setup operation
#[derive(Debug, Serialize, ToSchema)]
pub struct SetupDnsChallengeResponse {
    /// Overall success status (true if all records were created)
    pub success: bool,
    /// Number of TXT records that were successfully created
    pub records_created: u32,
    /// Total number of TXT records required for the challenge
    pub total_records: u32,
    /// Results for each individual TXT record
    pub results: Vec<DnsChallengeRecordResult>,
    /// Human-readable summary message
    pub message: String,
}

// ========================================
// On-demand TLS observability types (ADR-018 §5)
// ========================================

/// A single on-demand HTTP-01 issuance attempt from the append-only
/// `on_demand_cert_attempts` audit log. Carries the full forensic detail for one
/// attempt; the current cert state lives on the enclosing row's domain fields.
///
/// Contains no private-key or certificate material — only audit metadata — so it
/// is safe to return without masking.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OnDemandCertAttemptResponse {
    pub id: i32,
    /// SNI hostname that triggered the attempt.
    pub hostname: String,
    /// What triggered the attempt (always `"tls_callback"` today).
    pub trigger: String,
    /// Did the proxy serve the `/.well-known/acme-challenge/` request?
    pub challenge_served: Option<bool>,
    /// Did we reach the Let's Encrypt API?
    pub acme_request_sent: Option<bool>,
    /// HTTP status or ACME error type returned by Let's Encrypt, when known.
    pub acme_response_status: Option<String>,
    /// Final outcome: `"issued"`, `"failed"`, `"skipped_duplicate"`,
    /// `"skipped_gate"`, `"skipped_rate_limit"`, or `"skipped_no_route"`.
    pub outcome: String,
    /// Full `Display` chain of the error (all `source()` levels), when failed.
    pub error_chain: Option<String>,
    /// Coarse error category for UI labelling: `"rate_limited"`, `"dns_failure"`,
    /// `"acme_order_expired"`, `"unreachable"` (the CA could not connect to the
    /// host on port 80), `"challenge_mismatch"` (something answered on port 80,
    /// but not with the challenge token; attempts recorded before
    /// `"unreachable"` existed also used it when the CA could not connect),
    /// `"timeout"`, `"invalid_contact"` (the CA refused the saved ACME contact
    /// email; set a deliverable one in the Let's Encrypt settings or rerun
    /// setup with `--email`), `"internal"`.
    pub error_category: Option<String>,
    /// End-to-end issuance duration in milliseconds (0/None for skipped).
    pub duration_ms: Option<i32>,
    /// When the attempt was recorded (ISO 8601, UTC).
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl From<temps_entities::on_demand_cert_attempts::Model> for OnDemandCertAttemptResponse {
    fn from(m: temps_entities::on_demand_cert_attempts::Model) -> Self {
        Self {
            id: m.id,
            hostname: m.hostname,
            trigger: m.trigger,
            challenge_served: m.challenge_served,
            acme_request_sent: m.acme_request_sent,
            acme_response_status: m.acme_response_status,
            outcome: m.outcome,
            error_chain: m.error_chain,
            error_category: m.error_category,
            duration_ms: m.duration_ms,
            created_at: m.created_at,
        }
    }
}

/// One row of the on-demand certificates list: the most-recent attempt for a
/// hostname plus the current authoritative cert state from its `domains` row.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OnDemandCertRow {
    /// SNI hostname.
    pub hostname: String,
    /// Current cert lifecycle status from the `domains` row, when one exists:
    /// `on_demand_pending`, `on_demand_issuing`, `active`, `on_demand_failed`,
    /// etc. `None` when no `domains` row exists yet for this hostname.
    pub status: Option<String>,
    /// Certificate expiration (ISO 8601, UTC), when an active cert exists.
    pub expiration_time: Option<chrono::DateTime<chrono::Utc>>,
    /// On-demand negative-cache deadline (ISO 8601, UTC), when in backoff.
    pub backoff_until: Option<chrono::DateTime<chrono::Utc>>,
    /// The audit record for the attempt this row represents (newest first in
    /// the list).
    pub attempt: OnDemandCertAttemptResponse,
}

/// Paginated list of on-demand cert attempts (ADR-018 §5 console "Certificates"
/// surface). Joined with current `domains.status`, newest first.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ListOnDemandCertsResponse {
    pub certs: Vec<OnDemandCertRow>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

/// Current on-demand cert status for a single hostname (ADR-018 §5). Backs
/// `GET /domains/by-host/{hostname}/cert-status`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CertStatusResponse {
    /// SNI hostname.
    pub hostname: String,
    /// Current cert lifecycle status from the `domains` row, when one exists.
    pub status: Option<String>,
    /// On-demand negative-cache deadline (ISO 8601, UTC), when in backoff.
    pub backoff_until: Option<chrono::DateTime<chrono::Utc>>,
    /// The most recent on-demand issuance attempt for this hostname, if any.
    pub last_attempt: Option<OnDemandCertAttemptResponse>,
}

/// One row of the standard (non-on-demand) renewal-attempt audit log, backing
/// the domain detail page's renewal timeline.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RenewalAttemptResponse {
    pub id: i32,
    /// `"request_challenge"` | `"complete_challenge"`.
    pub stage: String,
    /// `"http-01"` | `"dns-01"`.
    pub verification_method: String,
    /// `"success"` | `"failed"`.
    pub outcome: String,
    pub error: Option<String>,
    pub error_type: Option<String>,
    /// When the attempt was recorded (ISO 8601, UTC).
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl From<temps_entities::renewal_attempts::Model> for RenewalAttemptResponse {
    fn from(m: temps_entities::renewal_attempts::Model) -> Self {
        Self {
            id: m.id,
            stage: m.stage,
            verification_method: m.verification_method,
            outcome: m.outcome,
            error: m.error,
            error_type: m.error_type,
            created_at: m.created_at,
        }
    }
}

/// Paginated renewal-attempt history for one domain, newest first.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ListRenewalAttemptsResponse {
    pub attempts: Vec<RenewalAttemptResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_lookup_without_order_for_an_issued_certificate_says_so() {
        for status in ["active", "active_renewal_failed"] {
            let response = DomainOrderResponse::without_order("app.example.com", status);
            assert!(response.order.is_none());
            let reason = response.reason.expect("an empty lookup explains itself");
            assert!(reason.contains("app.example.com"));
            assert!(reason.contains("already has an issued certificate"));
        }
    }

    #[test]
    fn order_lookup_without_order_for_a_pending_domain_points_at_creating_one() {
        let response = DomainOrderResponse::without_order("app.example.com", "failed");
        let reason = response.reason.expect("an empty lookup explains itself");
        assert!(reason.contains("No ACME order has been created"));
        assert!(reason.contains("status: failed"));
    }

    #[test]
    fn order_lookup_without_order_serializes_explicit_null_and_reason() {
        let response = DomainOrderResponse::without_order("app.example.com", "active");
        let value = serde_json::to_value(&response).unwrap();
        assert!(value["order"].is_null());
        assert!(value["reason"].is_string());
    }
}

#[cfg(test)]
mod failure_cause_response_tests {
    use super::*;
    use crate::CertFailureCause;

    fn row(failure_cause: Option<&str>) -> temps_entities::domains::Model {
        let now = chrono::Utc::now();
        temps_entities::domains::Model {
            id: 7,
            domain: "app.example.com".to_string(),
            certificate: None,
            private_key: None,
            expiration_time: None,
            last_renewed: None,
            status: "failed".to_string(),
            dns_challenge_token: None,
            dns_challenge_value: None,
            http_challenge_token: None,
            http_challenge_key_authorization: None,
            last_error: Some("Connection refused".to_string()),
            last_error_type: Some("challenge_invalidated".to_string()),
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            on_demand_backoff_until: None,
            on_demand_failure_streak: 0,
            on_demand_last_failure_at: None,
            failure_cause: failure_cause.map(str::to_string),
            superseded_at: None,
            superseded_by_id: None,
            original_domain: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn the_response_carries_the_stored_cause() {
        let response = DomainResponse::from(row(Some("unreachable")));
        assert_eq!(response.failure_cause, Some(CertFailureCause::Unreachable));
        let json = serde_json::to_value(&response).expect("serializes");
        assert_eq!(json["failure_cause"], "unreachable");
    }

    #[test]
    fn a_certificate_browsers_refuse_early_says_from_when_and_why() {
        let _root = temps_core::certificate_trust::testing::trust_the_example_root();
        let response = DomainResponse::from(temps_entities::domains::Model {
            certificate: Some(
                temps_core::certificate_trust::testing::P256_AUTHORITY_CERTIFICATE.to_string(),
            ),
            ..row(None)
        });
        let json = serde_json::to_value(&response).expect("serializes");
        assert_eq!(json["early_distrust"]["authority"], "EX1 (Example Trust)");
        assert_eq!(json["early_distrust"]["at"], "2027-03-15T00:00:00Z");

        let none = serde_json::to_value(DomainResponse::from(row(None))).expect("serializes");
        assert!(none["early_distrust"].is_null());
    }

    #[test]
    fn a_domain_without_a_recorded_cause_has_none() {
        let response = DomainResponse::from(row(None));
        assert_eq!(response.failure_cause, None);
        assert!(serde_json::to_value(&response).expect("serializes")["failure_cause"].is_null());
    }

    #[test]
    fn a_pending_challenge_shows_its_errors_but_not_its_urls() {
        let pending = |error: &str, kind: &str| temps_entities::domains::Model {
            status: "pending_http".to_string(),
            last_error: Some(error.to_string()),
            last_error_type: Some(kind.to_string()),
            ..row(None)
        };
        let started = DomainResponse::from(pending(
            "https://acme.example.test/chall/1",
            "https://acme.example.test/order/1",
        ));
        assert_eq!(started.last_error, None);
        assert_eq!(started.last_error_type, None);

        let failed = DomainResponse::from(pending("Rate limit reached", "challenge_request"));
        assert_eq!(failed.last_error.as_deref(), Some("Rate limit reached"));
        assert_eq!(failed.last_error_type.as_deref(), Some("challenge_request"));

        let settled = DomainResponse::from(row(None));
        assert_eq!(settled.last_error.as_deref(), Some("Connection refused"));
    }

    #[test]
    fn a_cause_written_by_a_newer_temps_reads_as_unknown() {
        let response = DomainResponse::from(row(Some("written_by_a_newer_temps")));
        assert_eq!(response.failure_cause, Some(CertFailureCause::Unknown));
    }
}
