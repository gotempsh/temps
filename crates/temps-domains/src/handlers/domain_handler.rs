// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::types::{
    AcmeOrderResponse, CertStatusResponse, ChallengeError, ChallengeValidationStatus,
    CreateDomainRequest, DnsChallengeRecordResult, DnsCompletionResponse, DomainAppState,
    DomainChallengeResponse, DomainError, DomainOrderResponse, DomainResponse,
    HttpChallengeDebugResponse, ListDomainsResponse, ListOnDemandCertsResponse, ListOrdersResponse,
    ListRenewalAttemptsResponse, OnDemandCertAttemptResponse, OnDemandCertRow, ProvisionResponse,
    RenewalAttemptResponse, SetupDnsChallengeRequest, SetupDnsChallengeResponse, TxtRecord,
};
use crate::domain_service::{
    normalize_domain_name, CertificateRenewalMode, DomainCertificateSettings,
    DomainCertificateSettingsResponse, DomainSort, DomainSortDirection,
};
use crate::tls::models::DNS_CLEANUP_PLAN_KEY;
use crate::tls::repository::ConditionalOrderWrite;
use crate::tls::{ProviderError, RepositoryError, TlsError};
use crate::DomainServiceError;
use temps_auth::{permission_guard, require_sensitive_action, RequireAuth};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::{Problem, ProblemDetails};
use temps_core::SensitiveAction;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, post},
    Json, Router,
};
use std::sync::Arc;
use tracing::{debug, error, info, warn};
use utoipa::OpenApi;

// ========================================
// Audit Types
// ========================================

#[derive(Debug, Clone, serde::Serialize)]
struct DomainAudit {
    context: AuditContext,
    domain: String,
    action: String,
}

/// Exact provider records created by `setup-dns`. Values are retained inside
/// the already-private ACME order so finalization removes only this order's
/// challenges, never a concurrent wildcard/base-domain sibling record that
/// happens to share the same `_acme-challenge` name.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct DnsCleanupPlan {
    provider_id: i32,
    zone: String,
    records: Vec<DnsCleanupRecord>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct DnsCleanupRecord {
    name: String,
    value: String,
    record_id: String,
}

#[derive(Debug)]
struct DnsSetupOutcome {
    results: Vec<DnsChallengeRecordResult>,
    records_created: u32,
    cleanup_records: Vec<DnsCleanupRecord>,
    /// What this run's creates may have written (acknowledged or not), apart
    /// from the receipt entries it carried over: a provider that derives
    /// record IDs from the value (PowerDNS) can hand back an ID the earlier
    /// receipt already named.
    created: Vec<DnsCleanupRecord>,
}

#[derive(Debug)]
struct DnsCleanupOutcome {
    deleted: u32,
    errors: Vec<DnsCleanupError>,
    remaining_records: Vec<DnsCleanupRecord>,
    /// Records with no provider record ID: their create had an unknown outcome
    /// (it failed or timed out after the provider may have applied it, or the
    /// run stopped right after saving its intent). A matching value at their
    /// name does not prove this order published it, so they are never deleted
    /// automatically; they stay in the receipt for manual removal.
    unconfirmed: Vec<DnsCleanupRecord>,
}

/// Why an order's DNS cleanup receipt was not written.
#[derive(Debug, thiserror::Error)]
enum ReceiptWriteError {
    #[error(
        "ACME order {order_url} (domain ID {domain_id}) no longer exists; it was cancelled or \
         replaced, so its DNS cleanup receipt was not saved"
    )]
    OrderGone { order_url: String, domain_id: i32 },
    #[error(
        "the DNS cleanup receipt of ACME order {order_url} (domain ID {domain_id}) changed after \
         this run read it (a concurrent DNS setup or cleanup saved its own), so this run's copy \
         was not written over it"
    )]
    Changed { order_url: String, domain_id: i32 },
    #[error(transparent)]
    Repository(#[from] RepositoryError),
}

#[async_trait::async_trait]
trait DnsCleanupReceiptStore: Send + Sync {
    /// Save `order`'s authorizations (its status is never written). With
    /// `expected`, only while the stored authorizations still equal it.
    async fn save_cleanup_order(
        &self,
        order: crate::tls::models::AcmeOrder,
        expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError>;
    /// Delete `order`; with `expected`, only while its stored authorizations
    /// still equal it. An order already gone is not an error.
    async fn delete_cleanup_order(
        &self,
        order: &crate::tls::models::AcmeOrder,
        expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError>;
    /// The ACME order domain `domain_id` has now, if any.
    async fn current_domain_order(
        &self,
        domain_id: i32,
    ) -> Result<Option<crate::tls::models::AcmeOrder>, RepositoryError>;
}

#[async_trait::async_trait]
impl<T> DnsCleanupReceiptStore for T
where
    T: crate::CertificateRepository + Send + Sync + ?Sized,
{
    /// Updates the order in place. An order that no longer exists was
    /// cancelled or replaced meanwhile and is not recreated: a receipt would
    /// bring a cancelled order back as pending.
    async fn save_cleanup_order(
        &self,
        order: crate::tls::models::AcmeOrder,
        expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        let written = self
            .update_acme_order_authorizations(&order.order_url, expected, order.authorizations)
            .await?;
        conditional_write_result(written, order.order_url, order.domain_id)
    }

    async fn delete_cleanup_order(
        &self,
        order: &crate::tls::models::AcmeOrder,
        expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        let Some(expected) = expected else {
            return Ok(self.delete_acme_order(&order.order_url).await?);
        };
        match self
            .delete_acme_order_if_unchanged(&order.order_url, expected)
            .await?
        {
            ConditionalOrderWrite::Applied | ConditionalOrderWrite::Missing => Ok(()),
            ConditionalOrderWrite::Changed => Err(ReceiptWriteError::Changed {
                order_url: order.order_url.clone(),
                domain_id: order.domain_id,
            }),
        }
    }

    async fn current_domain_order(
        &self,
        domain_id: i32,
    ) -> Result<Option<crate::tls::models::AcmeOrder>, RepositoryError> {
        self.find_acme_order_by_domain(domain_id).await
    }
}

fn conditional_write_result(
    written: ConditionalOrderWrite,
    order_url: String,
    domain_id: i32,
) -> Result<(), ReceiptWriteError> {
    match written {
        ConditionalOrderWrite::Applied => Ok(()),
        ConditionalOrderWrite::Missing => Err(ReceiptWriteError::OrderGone {
            order_url,
            domain_id,
        }),
        ConditionalOrderWrite::Changed => Err(ReceiptWriteError::Changed {
            order_url,
            domain_id,
        }),
    }
}

#[derive(Debug)]
enum DnsCleanupResolution {
    Complete { deleted: u32 },
    Pending { errors: Vec<DnsCleanupError> },
    Manual { reason: DnsCleanupError },
}

#[derive(Debug, thiserror::Error)]
enum DnsCleanupProgressError {
    #[error("failed to serialize remaining DNS cleanup receipt: {source}")]
    Serialize {
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to save remaining DNS cleanup receipt: {source}")]
    Save {
        #[source]
        source: ReceiptWriteError,
    },
    #[error("failed to clear completed DNS cleanup receipt: {source}")]
    Delete {
        #[source]
        source: ReceiptWriteError,
    },
}

#[derive(Debug, thiserror::Error)]
enum DnsSetupProgressError {
    #[error("failed to serialize pre-mutation DNS cleanup intent: {source}")]
    IntentSerialize {
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to read the order's DNS cleanup receipt before changing DNS: {source}")]
    ReceiptDecode {
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to save pre-mutation DNS cleanup intent: {source}")]
    IntentSave {
        #[source]
        source: ReceiptWriteError,
    },
    #[error(
        "DNS records were changed but exact cleanup receipts could not be serialized: {source}"
    )]
    ReceiptSerialize {
        #[source]
        source: serde_json::Error,
    },
    #[error("DNS records were changed but exact cleanup receipts could not be saved: {source}")]
    ReceiptSave {
        #[source]
        source: ReceiptWriteError,
    },
    /// The order was cancelled (or replaced by one whose receipt does not
    /// name them) while its records were being created, so no order can
    /// keep their receipt: the ones with a provider ID were deleted again,
    /// the rest (`left`) need removing by hand.
    #[error(
        "ACME order {order_url} (domain ID {domain_id}) was cancelled or replaced while its \
         DNS-01 records were being created; {removed} record(s) were removed again and {left} \
         with an unknown outcome or a failed removal may remain in the zone"
    )]
    OrderCancelled {
        order_url: String,
        domain_id: i32,
        removed: u32,
        left: usize,
    },
    /// The order can no longer be finalized: a certificate was imported for
    /// the domain, or the CA invalidated it, maybe while its records were
    /// being created.
    #[error(
        "ACME order {order_url} (domain ID {domain_id}) can no longer be finalized ({reason}), \
         so its DNS-01 records {records}"
    )]
    OrderEnded {
        order_url: String,
        domain_id: i32,
        /// It ended by issuing its certificate.
        issued: bool,
        reason: String,
        records: EndedOrderRecords,
    },
    /// A newer order replaced it while its records were being created, and
    /// lists them for its own cleanup now.
    #[error(
        "ACME order {order_url} (domain ID {domain_id}) was replaced while its DNS-01 records \
         were being created; the order that replaced it removes them"
    )]
    OrderReplaced { order_url: String, domain_id: i32 },
    /// The provider was asked to create the records and the order lists what
    /// it may have created, but whether it can still be finalized is not known.
    #[error(
        "{created} of {asked} DNS-01 record(s) of ACME order {order_url} (domain ID {domain_id}) \
         are published and recorded, but the order could not be read again to see whether it is \
         still open: {source}"
    )]
    OrderUnread {
        order_url: String,
        domain_id: i32,
        created: u32,
        asked: usize,
        #[source]
        source: RepositoryError,
    },
}

/// What became of the DNS-01 records of an order that ended before or while
/// they were being created.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
enum EndedOrderRecords {
    #[error("were not created")]
    NotCreated,
    #[error("were removed again")]
    Removed,
    /// The order's receipt still names them.
    #[error("may remain in the zone: {why}")]
    Left { why: String },
}

/// Why `order` can no longer be finalized, when it cannot.
fn order_ended(order: &crate::tls::models::AcmeOrder) -> Option<String> {
    (!temps_entities::acme_orders::is_open(&order.status)).then(|| {
        order
            .error
            .clone()
            .unwrap_or_else(|| format!("it is '{}'", order.status))
    })
}

impl DnsSetupProgressError {
    /// The error for callers, about domain `domain`.
    fn into_domain_error(self, domain: &str) -> DomainServiceError {
        let records_may_have_changed = self.records_may_have_changed();
        match self {
            Self::OrderEnded {
                order_url,
                domain_id,
                issued: true,
                records,
                ..
            } => DomainServiceError::OrderAlreadyIssued {
                domain: domain.to_string(),
                domain_id,
                order_url,
                cleanup_left: records != EndedOrderRecords::Removed,
                records: records.to_string(),
            },
            Self::OrderEnded {
                order_url,
                domain_id,
                issued: false,
                reason,
                records,
            } => DomainServiceError::ChallengeInvalidated {
                domain: domain.to_string(),
                domain_id,
                order_url,
                detail: format!("{reason}; its DNS-01 records {records}"),
            },
            Self::OrderReplaced {
                order_url,
                domain_id,
            }
            | Self::OrderCancelled {
                order_url,
                domain_id,
                left: 0,
                ..
            }
            | Self::IntentSave {
                source:
                    ReceiptWriteError::OrderGone {
                        order_url,
                        domain_id,
                    },
            } => DomainServiceError::OrderReplaced {
                domain: domain.to_string(),
                domain_id,
                order_url,
            },
            other => DomainServiceError::Dns01Receipt {
                domain: domain.to_string(),
                records_may_have_changed,
                detail: other.to_string(),
            },
        }
    }

    /// Whether the order is over (replaced, cancelled, finalized or ended),
    /// with nothing of it left that no order lists: the caller is told so,
    /// not that something failed.
    fn order_is_over(&self) -> bool {
        matches!(
            self,
            Self::OrderEnded { .. }
                | Self::OrderReplaced { .. }
                | Self::OrderCancelled { left: 0, .. }
                | Self::IntentSave {
                    source: ReceiptWriteError::OrderGone { .. }
                }
        )
    }

    /// Whether the provider was asked to create the records of an order that
    /// is over.
    fn changed_dns(&self) -> bool {
        match self {
            Self::OrderEnded { records, .. } => *records != EndedOrderRecords::NotCreated,
            Self::OrderReplaced { .. } | Self::OrderCancelled { .. } => true,
            _ => false,
        }
    }

    fn records_may_have_changed(&self) -> bool {
        match self {
            Self::ReceiptSerialize { .. }
            | Self::ReceiptSave { .. }
            | Self::OrderReplaced { .. }
            | Self::OrderUnread { .. } => true,
            Self::OrderCancelled { left, .. } => *left > 0,
            Self::OrderEnded { records, .. } => matches!(records, EndedOrderRecords::Left { .. }),
            Self::ReceiptDecode { .. } | Self::IntentSerialize { .. } | Self::IntentSave { .. } => {
                false
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum DnsCleanupError {
    #[error(
        "DNS provider '{provider}' represents TXT values as a shared record set; automatic ACME cleanup was skipped to preserve concurrent challenge values"
    )]
    SharedRecordSet {
        provider: temps_dns::providers::DnsProviderType,
    },
    #[error(
        "DNS cleanup receipt for TXT record '{name}' in zone '{zone}' has no provider record ID (its create had an unknown outcome); automatic deletion is unsafe, remove it manually"
    )]
    MissingRecordId { zone: String, name: String },
    /// Carries no provider record ID: some providers (PowerDNS) build it
    /// from the TXT value. `detail` is the provider's error with the value
    /// redacted.
    #[error("Failed to delete ACME TXT record '{name}' in DNS zone '{zone}': {detail}")]
    DeleteRecord {
        zone: String,
        name: String,
        detail: String,
    },
    /// Nothing is lost: the newer receipt still names whatever this run
    /// did not get to, and deleting an already deleted record is a no-op.
    #[error("DNS cleanup was not recorded: {source}; retry cleanup later")]
    ReceiptChanged {
        #[source]
        source: ReceiptWriteError,
    },
}

impl AuditOperation for DomainAudit {
    fn operation_type(&self) -> String {
        self.action.clone()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

// Convert TlsError to Problem for consistent error handling
impl From<TlsError> for Problem {
    fn from(error: TlsError) -> Self {
        match error {
            TlsError::Repository(e) => Problem::from(e),
            TlsError::Provider(e) => Problem::from(e),
            TlsError::Dns(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("DNS Error")
                .detail(msg)
                .build(),
            TlsError::Validation(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Validation Error")
                .detail(msg)
                .build(),
            TlsError::NotFound(msg) => ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("Resource Not Found")
                .detail(msg)
                .build(),
            TlsError::Expired(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Certificate Expired")
                .detail(msg)
                .build(),
            TlsError::ManualActionRequired(msg) => ErrorBuilder::new(StatusCode::ACCEPTED)
                .title("Manual Action Required")
                .detail(msg)
                .build(),
            TlsError::Operation(msg) => ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Operation Error")
                .detail(msg)
                .build(),
            TlsError::Configuration(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Configuration Error")
                .detail(msg)
                .build(),
            TlsError::Internal(msg) => ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Internal Server Error")
                .detail(msg)
                .build(),
        }
    }
}

// Convert RepositoryError to Problem
impl From<RepositoryError> for Problem {
    fn from(error: RepositoryError) -> Self {
        match error {
            RepositoryError::Database(msg) => ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Database Error")
                .detail(msg)
                .build(),
            RepositoryError::NotFound(msg) => ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("Resource Not Found")
                .detail(msg)
                .build(),
            RepositoryError::DuplicateEntry(msg) => ErrorBuilder::new(StatusCode::CONFLICT)
                .title("Duplicate Entry")
                .detail(msg)
                .build(),
            RepositoryError::InvalidData(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Invalid Data")
                .detail(msg)
                .build(),
            RepositoryError::Connection(msg) => {
                ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .title("Database Connection Error")
                    .detail(msg)
                    .build()
            }
            RepositoryError::Internal(msg) => ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Internal Error")
                .detail(msg)
                .build(),
        }
    }
}

// Convert ProviderError to Problem
impl From<ProviderError> for Problem {
    fn from(error: ProviderError) -> Self {
        match error {
            ProviderError::Acme(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("ACME Error")
                .detail(msg)
                .build(),
            ProviderError::CertificateGeneration(msg) => {
                ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .title("Certificate Generation Error")
                    .detail(msg)
                    .build()
            }
            ProviderError::ChallengeFailed(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Challenge Failed")
                .detail(msg)
                .build(),
            error @ ProviderError::ChallengeInvalidated { .. } => {
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .title("ACME Challenge No Longer Valid")
                    .detail(error.to_string())
                    .build()
            }
            ProviderError::ValidationFailed(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Validation Failed")
                .detail(msg)
                .build(),
            ProviderError::UnsupportedChallenge(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Unsupported Challenge Type")
                .detail(msg)
                .build(),
            ProviderError::Network(msg) => ErrorBuilder::new(StatusCode::BAD_GATEWAY)
                .title("Network Error")
                .detail(msg)
                .build(),
            ProviderError::Configuration(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Configuration Error")
                .detail(msg)
                .build(),
            ProviderError::Internal(msg) => ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Internal Provider Error")
                .detail(msg)
                .build(),
        }
    }
}

// Convert DomainServiceError to Problem
impl From<DomainServiceError> for Problem {
    fn from(error: DomainServiceError) -> Self {
        match error {
            DomainServiceError::Database(e) => ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Database Error")
                .detail(e.to_string())
                .build(),
            DomainServiceError::NotFound(msg) => ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("Resource Not Found")
                .detail(msg)
                .build(),
            DomainServiceError::InvalidDomain(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Invalid Domain")
                .detail(msg)
                .build(),
            DomainServiceError::AlreadyExists { domain } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .title("Invalid Domain")
                    .detail(format!("Domain {domain} already exists"))
                    .build()
            }
            DomainServiceError::Challenge(msg) => ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Challenge Error")
                .detail(msg)
                .build(),
            error @ DomainServiceError::NotAscii { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .title("Domain Name Is Not ASCII")
                    .detail(error.to_string())
                    .build()
            }
            DomainServiceError::NameHasDuplicates { ref rows, .. } => {
                let detail = error.to_string();
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .type_("https://temps.sh/probs/domain-name-has-duplicates")
                    .title("Domain Name Has Duplicates")
                    .detail(detail)
                    .value("rows", rows)
                    .build()
            }
            error @ DomainServiceError::Superseded { .. } => {
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .title("Duplicate Domain")
                    .detail(error.to_string())
                    .build()
            }
            error @ DomainServiceError::ChallengeInvalidated { .. } => {
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .title("ACME Challenge No Longer Valid")
                    .detail(error.to_string())
                    .build()
            }
            error @ DomainServiceError::OrderAlreadyIssued { .. } => {
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .title("ACME Order Already Issued")
                    .detail(error.to_string())
                    .build()
            }
            error @ DomainServiceError::NewerCertificateKept { .. } => {
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .title("Newer Certificate Kept")
                    .detail(error.to_string())
                    .build()
            }
            error @ DomainServiceError::NewerOrderKept { .. } => {
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .title("Newer ACME Order Kept")
                    .detail(error.to_string())
                    .build()
            }
            error @ DomainServiceError::OrderReplaced { .. } => {
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .title("ACME Order Replaced")
                    .detail(error.to_string())
                    .build()
            }
            DomainServiceError::Tls(e) => Problem::from(e),
            DomainServiceError::Provider(e) => Problem::from(e),
            DomainServiceError::Repository(e) => Problem::from(e),
            DomainServiceError::Internal(msg) => {
                ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .title("Internal Server Error")
                    .detail(msg)
                    .build()
            }
            error @ DomainServiceError::OnDemandOrderCapReached { .. } => {
                ErrorBuilder::new(StatusCode::TOO_MANY_REQUESTS)
                    .title("On-demand TLS Order Cap Reached")
                    .detail(error.to_string())
                    .build()
            }
            error @ DomainServiceError::OnDemandBackoffActive { .. } => {
                ErrorBuilder::new(StatusCode::TOO_MANY_REQUESTS)
                    .title("On-demand TLS Backing Off")
                    .detail(error.to_string())
                    .build()
            }
            DomainServiceError::OnDemandRateLimited {
                hostname, detail, ..
            } => ErrorBuilder::new(StatusCode::TOO_MANY_REQUESTS)
                .title("Let's Encrypt Rate Limit Reached")
                .detail(format!(
                    "On-demand TLS for {hostname} was rate limited by Let's Encrypt: {detail}"
                ))
                .build(),
            DomainServiceError::OnDemandIssuanceFailed {
                hostname,
                category,
                error_chain,
                ..
            } => ErrorBuilder::new(StatusCode::BAD_GATEWAY)
                .title("On-demand TLS Issuance Failed")
                .detail(format!(
                    "On-demand TLS issuance for {hostname} failed ({category}): {error_chain}"
                ))
                .build(),
            error @ DomainServiceError::Dns01NoProvider { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .title("No DNS Provider Manages This Domain")
                    .detail(error.to_string())
                    .build()
            }
            error @ DomainServiceError::Dns01Provider { .. } => {
                ErrorBuilder::new(StatusCode::BAD_GATEWAY)
                    .title("DNS Provider Could Not Publish the Challenge")
                    .detail(error.to_string())
                    .build()
            }
            error @ DomainServiceError::Dns01NotVisible { .. } => {
                ErrorBuilder::new(StatusCode::GATEWAY_TIMEOUT)
                    .title("DNS Challenge Not Visible Yet")
                    .detail(error.to_string())
                    .build()
            }
            error @ DomainServiceError::Dns01Receipt { .. } => {
                ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .title("DNS Challenge Receipt Not Saved")
                    .detail(error.to_string())
                    .build()
            }
            DomainServiceError::CertificateAlreadyActive(hostname) => {
                // This is a no-op success path, not an error that should reach
                // HTTP handlers. Map to 200 OK conceptually, but if it somehow
                // surfaces here, return 409 Conflict as a safe fallback.
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .title("Certificate Already Active")
                    .detail(format!(
                        "Domain {hostname} already has an active certificate"
                    ))
                    .build()
            }
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_certificate_settings,
        update_certificate_settings,
        create_domain,
        get_domain_by_id,
        get_domain_by_host,
        provision_domain,
        check_domain_status,
        delete_domain,
        delete_domain_by_id,
        finalize_order,
        list_domains,
        renew_domain,
        list_renewal_attempts,
        get_challenge_token,
        create_or_recreate_order,
        cancel_domain_order,
        get_domain_order,
        list_orders,
        get_http_challenge_debug,
        setup_dns_challenge,
        super::address_record::get_address_record_plan,
        super::address_record::create_address_record,
        list_on_demand_certs,
        get_on_demand_cert_status
    ),
    components(
        schemas(
            ProblemDetails,
            DomainCertificateSettings,
            DomainCertificateSettingsResponse,
            CertificateRenewalMode,
            CreateDomainRequest,
            DomainResponse,
            crate::CertFailureCause,
            DomainChallengeResponse,
            DnsCompletionResponse,
            TxtRecord,
            ProvisionResponse,
            ListDomainsResponse,
            DomainError,
            AcmeOrderResponse,
            DomainOrderResponse,
            ListOrdersResponse,
            HttpChallengeDebugResponse,
            ChallengeValidationStatus,
            ChallengeError,
            SetupDnsChallengeRequest,
            SetupDnsChallengeResponse,
            DnsChallengeRecordResult,
            ListOnDemandCertsResponse,
            OnDemandCertRow,
            OnDemandCertAttemptResponse,
            CertStatusResponse,
            ListRenewalAttemptsResponse,
            RenewalAttemptResponse,
            super::address_record::CreateAddressRecordRequest,
            crate::address_record::AddressRecordPlan,
            crate::address_record::AddressRecordAvailability,
            crate::address_record::AddressRecordProvider,
            crate::address_record::AddressRecordProxy,
            crate::address_record::AddressRecordCreated
        )
    ),
    info(
        title = "Domains API",
        description = "API endpoints for domain and SSL certificate management. \
        Handles domain registration, SSL provisioning, DNS challenges, and certificate renewal.",
        version = "1.0.0"
    ),
    tags(
        (name = "Domains", description = "Domain management endpoints")
    )
)]
pub struct DomainApiDoc;

/// Create a new domain
///
/// Creates a new domain and automatically requests a Let's Encrypt challenge.
/// You can specify the challenge type (HTTP-01 or DNS-01) in the request.
///
/// - **HTTP-01**: Validates domain ownership by placing a file on your web server at `/.well-known/acme-challenge/`
/// - **DNS-01**: Validates domain ownership by adding a TXT record to your DNS (required for wildcard domains)
#[utoipa::path(
    post,
    path = "/domains",
    request_body = CreateDomainRequest,
    responses(
        (status = 201, description = "Domain created successfully", body = DomainResponse),
        (status = 400, description = "Invalid input"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn create_domain(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateDomainRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsCreate);

    // Validate that the user has an email configured
    // Deployment tokens are not allowed as we need a user email for Let's Encrypt
    let user = auth.require_user().map_err(|msg| {
        ErrorBuilder::new(StatusCode::FORBIDDEN)
            .title("User Required")
            .detail(msg)
            .build()
    })?;
    let user_email = &user.email;
    if user_email.is_empty() {
        return Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Email Required")
            .detail("Your account must have a valid email address to provision SSL certificates with Let's Encrypt")
            .build());
    }

    let domain_name = normalize_domain_name(&request.domain);

    info!(
        "Creating new domain: {} with challenge type: {} for user: {}",
        domain_name, request.challenge_type, user_email
    );

    // Step 1: Create the domain in the database
    let domain = app_state
        .domain_service
        .create_domain(&domain_name, &request.challenge_type)
        .await
        .map_err(|e| {
            error!("Failed to create domain {}: {}", domain_name, e);
            e
        })?;

    // Use the canonical name stored on the row for every post-create lookup
    // and audit entry so mixed-case/spacing input can never diverge from it.
    let domain_name = domain.domain.clone();

    info!(
        "Domain created successfully: {} with ID: {}",
        domain_name, domain.id
    );

    // Audit log
    let audit = DomainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain: domain_name.clone(),
        action: "DOMAIN_CREATED".to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    // Step 2: Automatically request challenge for the domain, by its id: the
    // name may be someone else's row by now, deleted and added again.
    match app_state
        .domain_service
        .request_challenge_for_id(domain.id, user_email)
        .await
    {
        Ok(challenge_data) => {
            info!(
                "Challenge automatically requested for domain: {}. Challenge type: {}",
                domain_name, challenge_data.challenge_type
            );
            start_dns01_automation(&app_state, domain.id, &challenge_data, user_email);

            // Get updated domain with challenge information
            let updated_domain = app_state
                .domain_service
                .get_domain_by_id(domain.id)
                .await
                .map_err(|e| {
                    error!("Failed to get updated domain {}: {}", domain_name, e);
                    e
                })?
                // Just created, so only a concurrent delete can make this miss.
                .ok_or_else(|| DomainServiceError::NotFound(domain_name.clone()))?;

            Ok((
                StatusCode::CREATED,
                Json(DomainResponse::from(updated_domain)),
            ))
        }
        Err(e) => {
            error!(
                "Failed to request challenge for domain {}: {}",
                domain_name, e
            );
            // Domain is still created, just challenge failed
            info!(
                "Domain {} created but challenge request failed - can be retried later",
                domain_name
            );
            // `request_challenge` stored the failure (`last_error`,
            // `failure_cause`) on the row after `domain` was read; answer with
            // the stored row so the caller sees why, not a bare `pending`.
            // A failed re-read falls back to the row as created.
            let stored = match app_state.domain_service.get_domain_by_id(domain.id).await {
                Ok(Some(stored)) => stored,
                Ok(None) => domain,
                Err(read_err) => {
                    warn!(
                        "Failed to re-read domain {} (ID {}) after its challenge request failed: {}",
                        domain_name, domain.id, read_err
                    );
                    domain
                }
            };
            Ok((StatusCode::CREATED, Json(DomainResponse::from(stored))))
        }
    }
}

/// Complete a just-created DNS-01 order through the zone's DNS provider in
/// the background (publish, wait for propagation, validate, clean up). When
/// no provider can be used the order stays for manual setup and the reason
/// lands on the domain's renewal timeline.
fn start_dns01_automation(
    app_state: &DomainAppState,
    domain_id: i32,
    challenge: &crate::domain_service::ChallengeData,
    user_email: &str,
) {
    if challenge.challenge_type != "dns-01" || challenge.status != "pending" {
        return;
    }
    if !app_state.domain_service.spawn_dns01_order_automation(
        domain_id,
        &challenge.token,
        user_email,
    ) {
        debug!(
            "DNS-01 automation is not wired; domain {} waits for its TXT records to be set by hand",
            domain_id
        );
    }
}

/// Get domain by ID
#[utoipa::path(
    get,
    path = "/domains/{domain}",
    responses(
        (status = 200, description = "Domain retrieved successfully", body = DomainResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain" = i32, Path, description = "Domain ID")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_domain_by_id(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Path(domain_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    info!(
        "Getting domain by ID: {} for user: {}",
        domain_id,
        auth.user_id()
    );

    let domain = app_state
        .domain_service
        .get_domain_by_id(domain_id)
        .await
        .map_err(|e| {
            error!("Failed to get domain by ID {}: {}", domain_id, e);
            e
        })?
        .ok_or_else(|| {
            ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("Domain not found")
                .detail(format!("Domain with ID {} not found", domain_id))
                .build()
        })?;

    info!(
        "Domain retrieved successfully. ID: {}, Domain: {}",
        domain_id, domain.domain
    );

    Ok((StatusCode::OK, Json(DomainResponse::from(domain))))
}

/// Get domain details by hostname
#[utoipa::path(
    get,
    path = "/domains/by-host/{hostname}",
    responses(
        (status = 200, description = "Domain details retrieved successfully", body = DomainResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("hostname" = String, Path, description = "Domain hostname")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_domain_by_host(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Path(hostname): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    info!(
        "Getting domain by hostname: {} for user: {}",
        hostname,
        auth.user_id()
    );

    let domain = app_state
        .domain_service
        .get_domain(&hostname)
        .await
        .map_err(|e| {
            error!("Failed to get domain by hostname {}: {}", hostname, e);
            e
        })?
        .ok_or_else(|| {
            ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("Domain not found")
                .detail(format!("Domain {} not found", hostname))
                .build()
        })?;

    info!(
        "Domain retrieved successfully by hostname. Hostname: {}",
        hostname
    );

    Ok((StatusCode::OK, Json(DomainResponse::from(domain))))
}

/// Provision a domain certificate
#[utoipa::path(
    post,
    path = "/domains/{domain}/provision",
    responses(
        (status = 200, description = "Certificate provisioned (`type: complete`), or provisioning failed (`type: error`)", body = ProvisionResponse),
        (status = 202, description = "HTTP-01 challenge started and waiting for validation (`type: pending`). Finalize the domain's order to validate it and issue the certificate", body = ProvisionResponse),
        (status = 400, description = "Bad request - account email or challenge is invalid"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Domain permission denied or a user account is required"),
        (status = 404, description = "Domain not found"),
        (status = 409, description = "DNS cleanup-aware order must use the finalize endpoint"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain" = String, Path, description = "Domain name")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn provision_domain(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(domain): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsWrite);

    // Validate that the user has an email configured
    // Deployment tokens are not allowed as we need a user email for Let's Encrypt
    let user = auth.require_user().map_err(|msg| {
        ErrorBuilder::new(StatusCode::FORBIDDEN)
            .title("User Required")
            .detail(msg)
            .build()
    })?;
    let user_email = &user.email;
    if user_email.is_empty() {
        return Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Email Required")
            .detail("Your account must have a valid email address to provision SSL certificates with Let's Encrypt")
            .build());
    }

    // Look up the domain to check the stored verification method
    let domain_model = app_state
        .domain_service
        .get_domain(&domain)
        .await
        .map_err(|e| {
            error!("Failed to get domain {}: {}", domain, e);
            e
        })?
        .ok_or_else(|| {
            ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("Domain not found")
                .detail(format!("Domain {} not found", domain))
                .build()
        })?;

    let pending_order = app_state
        .repository
        .find_acme_order_by_domain(domain_model.id)
        .await?;
    let order_method = pending_order.as_ref().and_then(unsettled_order_method);
    let method = match order_method {
        Some(method) => method.to_owned(),
        None => {
            app_state
                .domain_service
                .certificate_settings_for(&domain_model)
                .await?
                .challenge_type
        }
    };
    if method == "dns-01" {
        if let Some(order) = pending_order {
            match dns_provision_requires_cleanup_aware_finalize(&order) {
                Ok(true) => {
                    return Err(ErrorBuilder::new(StatusCode::CONFLICT)
                        .title("DNS Cleanup-Aware Finalization Required")
                        .detail(format!(
                            "Domain {} has automated DNS cleanup receipts. Finalize it with `temps domain order finalize --domain-id {}` so certificate issuance and DNS cleanup complete together.",
                            domain, domain_model.id
                        ))
                        .build());
                }
                Ok(false) => {}
                Err(source) => {
                    return Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .title("Invalid DNS Cleanup Metadata")
                        .detail(format!(
                            "Cannot read persisted DNS cleanup metadata for domain {} (ID {}): {}",
                            domain, domain_model.id, source
                        ))
                        .build());
                }
            }
        }
        info!(
            "Starting DNS-01 challenge provisioning for domain: {} for user: {}",
            domain,
            auth.user_id()
        );

        // Try to complete the DNS-01 challenge (assumes TXT records are already set)
        let result = app_state
            .domain_service
            .complete_challenge(&domain, user_email)
            .await;

        let result = match result {
            Ok(certificate) => {
                info!(
                    "Certificate successfully provisioned via DNS-01 for {}",
                    domain
                );
                app_state.telemetry.report(
                    temps_core::telemetry::TelemetryEvent::new(
                        temps_core::telemetry::TelemetryEventKind::SslCertificateIssued,
                    )
                    .with("success", true)
                    .with(
                        "verification_method",
                        crate::domain_service::verification_method_label(
                            &certificate.verification_method,
                        ),
                    )
                    .with("is_wildcard", certificate.is_wildcard),
                );
                Ok((
                    StatusCode::OK,
                    Json(ProvisionResponse::Complete(Box::new(DomainResponse::from(
                        certificate,
                    )))),
                ))
            }
            Err(e) => {
                error!(
                    "Failed to provision certificate via DNS-01 for {}: {}",
                    domain, e
                );
                Ok((
                    StatusCode::OK,
                    Json(ProvisionResponse::Error(DomainError {
                        message: e.to_string(),
                        code: "PROVISION_FAILED".to_string(),
                        details: Some("DNS-01 challenge provisioning failed. Ensure TXT records are set correctly.".to_string()),
                    })),
                ))
            }
        };

        // Audit log
        let audit = DomainAudit {
            context: AuditContext {
                user_id: auth.user_id(),
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            domain: domain.clone(),
            action: "DOMAIN_PROVISIONED".to_string(),
        };
        if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log: {}", e);
        }

        return result;
    }

    // HTTP-01 flow (default)
    info!(
        "Starting HTTP-01 challenge provisioning for domain: {} for user: {}",
        domain,
        auth.user_id()
    );

    // The order goes through `DomainService`, which stores it in
    // `acme_orders` as a renewal's is: finalizing it (`POST
    // /domains/{id}/order/finalize`, the console's "Verify & finalize") reads
    // that row. `TlsService::provision_certificate` kept the challenge alone,
    // which nothing could finish.
    let result = match app_state
        .domain_service
        .request_challenge(&domain, user_email)
        .await
    {
        // Issued at once (the CA still held a valid authorization).
        Ok(challenge) if challenge.status == "completed" => {
            let issued = app_state
                .domain_service
                .get_domain(&domain)
                .await?
                .ok_or_else(|| {
                    ErrorBuilder::new(StatusCode::NOT_FOUND)
                        .title("Domain not found")
                        .detail(format!(
                            "Domain {} was removed while its certificate was issued",
                            domain
                        ))
                        .build()
                })?;
            info!("Certificate successfully provisioned for {}", domain);
            app_state.telemetry.report(
                temps_core::telemetry::TelemetryEvent::new(
                    temps_core::telemetry::TelemetryEventKind::SslCertificateIssued,
                )
                .with("success", true)
                .with(
                    "verification_method",
                    crate::domain_service::verification_method_label(&issued.verification_method),
                )
                .with("is_wildcard", issued.is_wildcard),
            );
            Ok((
                StatusCode::OK,
                Json(ProvisionResponse::Complete(Box::new(DomainResponse::from(
                    issued,
                )))),
            ))
        }
        // The challenge is started and the CA has yet to validate it: the
        // normal answer to a first call. The proxy serves an HTTP-01 token,
        // so there is nothing to add to DNS; an order that went out as DNS-01
        // (its settings changed meanwhile) lists its TXT records.
        Ok(challenge) => {
            info!(
                "{} challenge pending for {}; finalize its order once the CA can reach it",
                challenge.challenge_type, domain
            );
            let status = if challenge.challenge_type == "http-01" {
                "challenge_requested".to_string()
            } else {
                challenge.status
            };
            let challenge_response = DomainChallengeResponse {
                domain: challenge.domain,
                txt_records: challenge
                    .txt_records
                    .into_iter()
                    .map(|record| TxtRecord {
                        name: record.name,
                        value: record.value,
                    })
                    .collect(),
                status,
            };
            Ok((
                StatusCode::ACCEPTED,
                Json(ProvisionResponse::Pending(challenge_response)),
            ))
        }
        // `DomainService` recorded the failure on the domain and reported
        // its `ssl_certificate_failed` event.
        Err(e) => {
            error!("Failed to provision certificate for {}: {}", domain, e);
            Ok((
                StatusCode::OK,
                Json(ProvisionResponse::Error(DomainError {
                    message: e.to_string(),
                    code: "PROVISION_FAILED".to_string(),
                    details: Some("HTTP challenge provisioning failed".to_string()),
                })),
            ))
        }
    };

    // Audit log
    let audit = DomainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain: domain.clone(),
        action: "DOMAIN_PROVISIONED".to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    result
}

/// Check domain status
#[utoipa::path(
    get,
    path = "/domains/{domain}/status",
    responses(
        (status = 200, description = "Domain status retrieved successfully", body = DomainResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain" = i32, Path, description = "Domain ID")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn check_domain_status(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Path(domain): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    info!(
        "Checking status for domain ID: {} for user: {}",
        domain,
        auth.user_id()
    );

    // Look the row up by primary key, as `get_domain_by_id` does. Listing
    // certificates and matching on the converted `id` never matched: a
    // certificate has no id, so the conversion reports 0.
    let domain_db = app_state
        .domain_service
        .get_domain_by_id(domain)
        .await
        .map_err(|e| {
            error!("Failed to get status for domain ID {}: {}", domain, e);
            e
        })?;
    let domain_db = domain_status_response(domain, domain_db)?;

    info!(
        "Domain status retrieved successfully. ID: {}, Domain: {}, Status: {}",
        domain, domain_db.domain, domain_db.status
    );

    Ok((StatusCode::OK, Json(domain_db)))
}

/// The status payload for the domain row with primary key `domain_id`, or the
/// 404 that names the id when the row does not exist.
fn domain_status_response(
    domain_id: i32,
    domain: Option<temps_entities::domains::Model>,
) -> Result<DomainResponse, Problem> {
    domain.map(DomainResponse::from).ok_or_else(|| {
        ErrorBuilder::new(StatusCode::NOT_FOUND)
            .title("Domain not found")
            .detail(format!("Domain with ID {} not found", domain_id))
            .build()
    })
}

/// Finalize ACME order for a domain
///
/// Finalizes the ACME order by completing the challenge validation and requesting the certificate.
/// This should be called after the challenge has been set up (DNS record added or HTTP token served).
#[utoipa::path(
    post,
    path = "/domains/{domain_id}/order/finalize",
    responses(
        (status = 200, description = "Order finalized successfully", body = DomainResponse),
        (status = 400, description = "Bad request - account email or ACME order is invalid"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Domain or DNS provider permission denied"),
        (status = 404, description = "Domain or order not found"),
        (status = 409, description = "The ACME challenge was invalidated and cannot be retried (start a new order with POST /domains/{domain_id}/order), or the order was replaced or cancelled by another request, or another certificate was stored for the domain meanwhile and kept, or the certificate was issued but DNS cleanup requires operator action, or the domain is a duplicate of the live domain of its name"),
        (status = 502, description = "Certificate issued but DNS provider cleanup failed"),
        (status = 503, description = "Certificate issued but DNS provider service is unavailable"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain_id" = i32, Path, description = "Domain ID")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn finalize_order(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(domain_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsWrite);

    // Validate that the user has an email configured
    // Deployment tokens are not allowed as we need a user email for Let's Encrypt
    let user = auth.require_user().map_err(|msg| {
        ErrorBuilder::new(StatusCode::FORBIDDEN)
            .title("User Required")
            .detail(msg)
            .build()
    })?;
    let user_email = &user.email;
    if user_email.is_empty() {
        return Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Email Required")
            .detail("Your account must have a valid email address to provision SSL certificates with Let's Encrypt")
            .build());
    }

    // Exactly this row: a duplicate of the live row of its name is refused
    // (409) before anything changes.
    let domain_model = app_state
        .domain_service
        .live_domain_by_id(domain_id)
        .await
        .map_err(|e| {
            error!("Failed to get domain by ID {}: {}", domain_id, e);
            e
        })?;

    let domain_name = domain_model.domain.clone();
    let cleanup_order = {
        // A setup in progress has not saved its records' IDs yet.
        let publishing = lock_dns_setup(domain_id).await;
        let order = app_state
            .repository
            .find_acme_order_by_domain(domain_id)
            .await?;
        drop(publishing);
        match order {
            Some(order) => match load_dns_cleanup_plan(&order) {
                Ok(Some(plan)) => Some((order, plan)),
                Ok(None) => None,
                Err(source) => {
                    return Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .title("Invalid DNS Cleanup Metadata")
                        .detail(format!(
                            "Cannot read persisted DNS cleanup metadata for domain {} (ID {}): {}",
                            domain_name, domain_id, source
                        ))
                        .build())
                }
            },
            None => None,
        }
    };
    // Finalization normally needs only domain access. A persisted cleanup plan
    // turns it into an external DNS mutation, so require the same DNS provider
    // permission that setup-dns required when the plan was created.
    ensure_dns_cleanup_permission(&auth, cleanup_order.is_some())?;
    info!(
        "Finalizing order for domain: {} (ID: {}) for user: {}",
        domain_name, domain_id, user_email
    );

    // A previous call may have issued the certificate but left the cleanup
    // receipt for retry after a transient provider failure. Do not submit the
    // already-finalized ACME order again in that case.
    let domain = if should_retry_dns_cleanup_without_issuance(
        cleanup_order
            .as_ref()
            .map(|(order, _)| order.status.as_str()),
    ) {
        info!(
            "Retrying pending ACME DNS cleanup for already-active domain {} (ID {})",
            domain_name, domain_id
        );
        domain_model
    } else {
        app_state
            .domain_service
            .complete_challenge_for_id(domain_id, user_email)
            .await
            .map_err(|e| {
                error!("Failed to finalize order for domain {}: {}", domain_name, e);
                e
            })?
    };

    info!("Order finalized successfully for domain: {}", domain.domain);

    let mut cleanup_problem = None;
    let mut cleanup_audit_action = "DOMAIN_ORDER_FINALIZED";
    if let Some((mut order, plan)) = cleanup_order {
        // This snapshot predates issuance. Preserve the committed completed state
        // if partial cleanup saves the remaining receipt back to the order.
        order.status = "valid".to_string();
        match app_state.dns_provider_service.as_ref() {
            Some(dns_provider_service) => match dns_provider_service.get(plan.provider_id).await {
                Ok(provider) if provider.is_active => {
                    match dns_provider_service.create_provider_instance(&provider) {
                        Ok(provider_instance) => {
                            match execute_dns_cleanup(
                                provider_instance.as_ref(),
                                app_state.repository.as_ref(),
                                order,
                                plan,
                            )
                            .await
                            {
                                Ok(DnsCleanupResolution::Complete { deleted }) => {
                                    cleanup_audit_action =
                                        "DOMAIN_ORDER_FINALIZED_DNS_CLEANUP_COMPLETE";
                                    info!(
                                        "Removed {} ACME DNS TXT record(s) for domain {} after certificate issuance",
                                        deleted, domain_name
                                    );
                                }
                                Ok(DnsCleanupResolution::Pending { errors }) => {
                                    for cleanup_error in errors {
                                        warn!(
                                            "ACME DNS cleanup was incomplete for domain {} (ID {}): {}",
                                            domain_name, domain_id, cleanup_error
                                        );
                                    }
                                    cleanup_problem = Some(
                                        ErrorBuilder::new(StatusCode::BAD_GATEWAY)
                                            .title("Certificate Issued; DNS Cleanup Pending")
                                            .detail(format!(
                                                "The certificate for domain {} was issued, but one or more ACME TXT records could not be removed. Retry finalization to complete cleanup.",
                                                domain_name
                                            ))
                                            .build(),
                                    );
                                    cleanup_audit_action =
                                        "DOMAIN_ORDER_FINALIZED_DNS_CLEANUP_PENDING";
                                }
                                Ok(DnsCleanupResolution::Manual {
                                    reason: DnsCleanupError::SharedRecordSet { provider },
                                }) => {
                                    warn!(
                                        "Automatic ACME DNS cleanup is unsafe for provider {} on domain {} (ID {}); manual cleanup is required",
                                        provider, domain_name, domain_id
                                    );
                                    cleanup_problem = Some(
                                        ErrorBuilder::new(StatusCode::CONFLICT)
                                            .title("Certificate Issued; Manual DNS Cleanup Required")
                                            .detail(format!(
                                                "The certificate for domain {} was issued, but provider {} cannot safely delete one TXT value from a shared record set. Inspect this order's DNS challenge values, remove them manually, then cancel the order to clear its retained cleanup receipt.",
                                                domain_name, provider
                                            ))
                                            .build(),
                                    );
                                    cleanup_audit_action =
                                        "DOMAIN_ORDER_FINALIZED_MANUAL_DNS_CLEANUP";
                                }
                                Ok(DnsCleanupResolution::Manual {
                                    reason: DnsCleanupError::MissingRecordId { zone, name },
                                }) => {
                                    warn!(
                                        "Automatic ACME DNS cleanup lacks a provider record ID for {} in zone {} on domain {} (ID {}); manual cleanup is required",
                                        name, zone, domain_name, domain_id
                                    );
                                    cleanup_problem = Some(
                                        ErrorBuilder::new(StatusCode::CONFLICT)
                                            .title("Certificate Issued; Manual DNS Cleanup Required")
                                            .detail(format!(
                                                "The certificate for domain {} was issued, but an exact provider record ID was not available. Inspect this order's DNS challenge values, remove them manually, then cancel the order to clear its retained cleanup receipt.",
                                                domain_name
                                            ))
                                            .build(),
                                    );
                                    cleanup_audit_action =
                                        "DOMAIN_ORDER_FINALIZED_MANUAL_DNS_CLEANUP";
                                }
                                Ok(DnsCleanupResolution::Manual { reason }) => {
                                    warn!(
                                        "ACME DNS cleanup failed for domain {} (ID {}): {}",
                                        domain_name, domain_id, reason
                                    );
                                    cleanup_problem = Some(
                                        ErrorBuilder::new(StatusCode::BAD_GATEWAY)
                                            .title("Certificate Issued; DNS Cleanup Pending")
                                            .detail(format!(
                                                "The certificate for domain {} was issued, but ACME TXT cleanup failed. Retry finalization to complete cleanup.",
                                                domain_name
                                            ))
                                            .build(),
                                    );
                                    cleanup_audit_action =
                                        "DOMAIN_ORDER_FINALIZED_DNS_CLEANUP_PENDING";
                                }
                                Err(source) => {
                                    warn!(
                                        "DNS cleanup progress could not be persisted for domain {} (ID {}): {}",
                                        domain_name, domain_id, source
                                    );
                                    cleanup_problem = Some(
                                        ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                                            .title("Certificate Issued; DNS Cleanup Progress Pending")
                                            .detail(format!(
                                                "The certificate for domain {} was issued, but cleanup progress could not be saved. Retry finalization; already-absent provider records are handled safely.",
                                                domain_name
                                            ))
                                            .build(),
                                    );
                                    cleanup_audit_action =
                                        "DOMAIN_ORDER_FINALIZED_DNS_CLEANUP_PROGRESS_PENDING";
                                }
                            }
                        }
                        Err(source) => {
                            warn!(
                                "Could not initialize DNS provider {} to clean ACME records for domain {} (ID {}): {}",
                                plan.provider_id, domain_name, domain_id, source
                            );
                            cleanup_problem = Some(
                                ErrorBuilder::new(StatusCode::BAD_GATEWAY)
                                    .title("Certificate Issued; DNS Cleanup Pending")
                                    .detail(format!(
                                        "The certificate for domain {} was issued, but its DNS provider could not be initialized. Retry finalization to complete cleanup.",
                                        domain_name
                                    ))
                                    .build(),
                            );
                            cleanup_audit_action = "DOMAIN_ORDER_FINALIZED_DNS_CLEANUP_PENDING";
                        }
                    }
                }
                Ok(_) => {
                    warn!(
                        "DNS provider {} is inactive; ACME TXT records for domain {} (ID {}) were not removed",
                        plan.provider_id, domain_name, domain_id
                    );
                    cleanup_problem = Some(
                        ErrorBuilder::new(StatusCode::CONFLICT)
                            .title("Certificate Issued; DNS Cleanup Pending")
                            .detail(format!(
                                "The certificate for domain {} was issued, but DNS provider {} is inactive. Reactivate it and retry finalization to complete cleanup.",
                                domain_name, plan.provider_id
                            ))
                            .build(),
                    );
                    cleanup_audit_action = "DOMAIN_ORDER_FINALIZED_DNS_CLEANUP_PENDING";
                }
                Err(source) => {
                    warn!(
                        "Could not load DNS provider {} to clean ACME records for domain {} (ID {}): {}",
                        plan.provider_id, domain_name, domain_id, source
                    );
                    cleanup_problem = Some(
                        ErrorBuilder::new(StatusCode::BAD_GATEWAY)
                            .title("Certificate Issued; DNS Cleanup Pending")
                            .detail(format!(
                                "The certificate for domain {} was issued, but DNS provider {} could not be loaded. Retry finalization to complete cleanup.",
                                domain_name, plan.provider_id
                            ))
                            .build(),
                    );
                    cleanup_audit_action = "DOMAIN_ORDER_FINALIZED_DNS_CLEANUP_PENDING";
                }
            },
            None => {
                warn!(
                    "DNS provider service is unavailable; ACME TXT records for domain {} (ID {}) were not removed",
                    domain_name, domain_id
                );
                cleanup_problem = Some(
                    ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
                        .title("Certificate Issued; DNS Cleanup Pending")
                        .detail(format!(
                            "The certificate for domain {} was issued, but the DNS provider service is unavailable. Retry finalization to complete cleanup.",
                            domain_name
                        ))
                        .build(),
                );
                cleanup_audit_action = "DOMAIN_ORDER_FINALIZED_DNS_CLEANUP_PENDING";
            }
        }
    }

    app_state.telemetry.report(
        temps_core::telemetry::TelemetryEvent::new(
            temps_core::telemetry::TelemetryEventKind::SslCertificateIssued,
        )
        .with("success", true)
        .with(
            "verification_method",
            crate::domain_service::verification_method_label(&domain.verification_method),
        )
        .with("is_wildcard", domain.is_wildcard),
    );

    // Audit log
    let audit = DomainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain: domain_name,
        action: cleanup_audit_action.to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    if let Some(problem) = cleanup_problem {
        return Err(problem);
    }

    Ok((StatusCode::OK, Json(DomainResponse::from(domain))))
}

fn should_retry_dns_cleanup_without_issuance(order_status: Option<&str>) -> bool {
    // A serving certificate says nothing about whether this renewal issued.
    // Only the receipt on a successfully finalized order permits cleanup alone.
    order_status == Some("valid")
}

fn unsettled_order_method(order: &crate::tls::models::AcmeOrder) -> Option<&str> {
    if matches!(
        order.status.as_str(),
        "valid" | "cancelled" | "invalid" | "expired" | "revoked" | "deactivated"
    ) {
        return None;
    }
    order
        .authorizations
        .as_ref()?
        .get("challenge_type")?
        .as_str()
}

fn dns_provision_requires_cleanup_aware_finalize(
    order: &crate::tls::models::AcmeOrder,
) -> Result<bool, serde_json::Error> {
    load_dns_cleanup_plan(order).map(|plan| plan.is_some())
}

fn ensure_dns_cleanup_permission(
    auth: &temps_auth::AuthContext,
    cleanup_required: bool,
) -> Result<(), Problem> {
    if cleanup_required {
        permission_guard!(auth, DnsProvidersWrite);
    }
    Ok(())
}

/// Cancel ACME order for a domain
///
/// Cancels the current ACME order for a domain and clears all challenge data.
/// This allows you to start over with a new order if the previous one failed or got stuck.
#[utoipa::path(
    delete,
    path = "/domains/{domain_id}/order",
    responses(
        (status = 200, description = "Order cancelled successfully", body = DomainResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain not found"),
        (status = 409, description = "The domain is a duplicate of the live domain of its name; act on the live row or delete this duplicate", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain_id" = i32, Path, description = "Domain ID")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn cancel_domain_order(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(domain_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsWrite);

    // Exactly this row: a duplicate of the live row of its name is refused
    // (409) before anything changes.
    let domain_model = app_state
        .domain_service
        .live_domain_by_id(domain_id)
        .await
        .map_err(|e| {
            error!("Failed to get domain by ID {}: {}", domain_id, e);
            e
        })?;

    let domain_name = domain_model.domain.clone();
    info!(
        "Cancelling order for domain: {} (ID: {})",
        domain_name, domain_id
    );

    let domain = app_state
        .domain_service
        .cancel_order_for_id(domain_id)
        .await
        .map_err(|e| {
            error!("Failed to cancel order for domain {}: {}", domain_name, e);
            e
        })?;

    info!("Order cancelled successfully for domain: {}", domain.domain);

    // Audit log
    let audit = DomainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain: domain_name,
        action: "DOMAIN_ORDER_CANCELLED".to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok((StatusCode::OK, Json(DomainResponse::from(domain))))
}

/// Delete a domain
#[utoipa::path(
    delete,
    path = "/domains/{domain}",
    responses(
        (status = 204, description = "Domain deleted successfully"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain not found"),
        (status = 409, description = "Duplicates share this name; nothing was deleted. The problem lists every row (`rows`: id, domain, status, live); delete the one you mean by id", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain" = String, Path, description = "Domain name")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn delete_domain(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(domain): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsDelete);
    require_sensitive_action(
        app_state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::DeleteDomain {
            domain: domain.clone(),
        },
    )
    .await?;

    info!("Deleting domain: {} for user: {}", domain, auth.user_id());

    app_state
        .domain_service
        .delete_domain(&domain)
        .await
        .map_err(|e| {
            error!("Failed to delete domain {}: {}", domain, e);
            e
        })?;

    info!("Domain {} deleted successfully", domain);

    // Audit log
    let audit = DomainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain: domain.clone(),
        action: "DOMAIN_DELETED".to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Delete a domain by id: the way to remove a duplicate set aside for
/// another domain of the same name, which no name reaches.
#[utoipa::path(
    delete,
    path = "/domains/by-id/{domain_id}",
    responses(
        (status = 204, description = "Domain deleted successfully"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Domain not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain_id" = i32, Path, description = "Domain id")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn delete_domain_by_id(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(domain_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsDelete);
    let row = app_state
        .domain_service
        .get_domain_by_id(domain_id)
        .await?
        .ok_or_else(|| DomainServiceError::NotFound(format!("domain id {domain_id}")))?;
    require_sensitive_action(
        app_state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::DeleteDomain {
            domain: row.domain.clone(),
        },
    )
    .await?;

    let deleted = app_state
        .domain_service
        .delete_domain_by_id(domain_id)
        .await
        .map_err(|e| {
            error!("Failed to delete domain {}: {}", domain_id, e);
            e
        })?;

    let audit = DomainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain: deleted.domain.clone(),
        action: "DOMAIN_DELETED".to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for listing domains
#[derive(Debug, Clone, serde::Deserialize, utoipa::IntoParams)]
pub struct ListDomainsParams {
    /// Page number (1-indexed)
    #[param(example = 1)]
    pub page: Option<u64>,
    /// Number of items per page (max 100)
    #[param(example = 20)]
    pub page_size: Option<u64>,
    /// Search domains by name (substring match)
    #[param(example = "example.com")]
    pub search: Option<String>,
    /// Sort column (defaults to created_at)
    #[param(inline)]
    #[serde(default)]
    pub sort_by: DomainSort,
    /// Sort direction (defaults to desc). Unknown expiration dates always sort last.
    #[param(inline)]
    #[serde(default)]
    pub sort_order: DomainSortDirection,
}

impl ListDomainsParams {
    pub fn normalize(&self) -> (u64, u64) {
        let page = temps_core::pagination::clamp_page(self.page);
        let page_size = self.page_size.unwrap_or(20).clamp(1, 100);
        (page, page_size)
    }
}

/// List all domains
#[utoipa::path(
    get,
    path = "/domains",
    responses(
        (status = 200, description = "Domains retrieved successfully", body = ListDomainsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ListDomainsParams,
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn list_domains(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Query(params): Query<ListDomainsParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    let (page, page_size) = params.normalize();

    debug!("Listing domains for user: {}", auth.user_id());

    let (domains, total) = app_state
        .domain_service
        .list_domains_with_total(
            page,
            page_size,
            params.search.as_deref(),
            params.sort_by,
            params.sort_order,
        )
        .await
        .map_err(|e| {
            error!("Failed to list domains: {}", e);
            e
        })?;

    let domain_responses: Vec<DomainResponse> =
        domains.into_iter().map(DomainResponse::from).collect();

    debug!(
        "Domains retrieved successfully. Count: {}, Total: {}",
        domain_responses.len(),
        total
    );

    Ok((
        StatusCode::OK,
        Json(ListDomainsResponse {
            domains: domain_responses,
            total,
            page,
            page_size,
        }),
    ))
}

/// Renew domain certificate
///
/// For HTTP-01 domains: Automatically renews the certificate
/// For DNS-01 domains (wildcards): Creates a new ACME order and returns challenge data
#[utoipa::path(
    post,
    path = "/domains/{domain}/renew",
    responses(
        (status = 200, description = "Certificate renewal initiated", body = ProvisionResponse),
        (status = 202, description = "DNS challenge created - manual action required", body = DomainChallengeResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain not found"),
        (status = 409, description = "The renewal's order was invalidated, or replaced or cancelled by another request, or another certificate or order for the domain was stored meanwhile and kept", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain" = String, Path, description = "Domain name")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn renew_domain(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(domain): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsWrite);

    // Validate that the user has an email configured
    // Deployment tokens are not allowed as we need a user email for Let's Encrypt
    let user = auth.require_user().map_err(|msg| {
        ErrorBuilder::new(StatusCode::FORBIDDEN)
            .title("User Required")
            .detail(msg)
            .build()
    })?;
    let user_email = &user.email;
    if user_email.is_empty() {
        return Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Email Required")
            .detail("Your account must have a valid email address to provision SSL certificates with Let's Encrypt")
            .build());
    }

    info!(
        "Renewing certificate for domain: {} for user: {}",
        domain,
        auth.user_id()
    );

    // Audit log
    let audit = DomainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain: domain.clone(),
        action: "DOMAIN_RENEWED".to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    // Dispatch using the order we actually created: settings can change while
    // this request is in flight, and the pending order remains authoritative.
    let challenge_data = app_state
        .domain_service
        .request_challenge(&domain, user_email)
        .await?;
    if challenge_data.challenge_type == "dns-01" {
        if challenge_data.status == "pending" {
            match app_state.domain_service.get_domain(&domain).await {
                Ok(Some(row)) => {
                    start_dns01_automation(&app_state, row.id, &challenge_data, user_email)
                }
                Ok(None) => warn!(
                    "Domain {} disappeared after its renewal order was created; its DNS-01 \
                     records are left for manual setup",
                    domain
                ),
                Err(e) => warn!(
                    "Could not re-read domain {} to complete its DNS-01 renewal through its DNS \
                     provider: {}",
                    domain, e
                ),
            }
        }
        // Convert to response
        let txt_records = challenge_data
            .txt_records
            .into_iter()
            .map(|record| TxtRecord {
                name: record.name,
                value: record.value,
            })
            .collect();

        let challenge_response = DomainChallengeResponse {
            domain: challenge_data.domain,
            txt_records,
            status: challenge_data.status,
        };

        info!(
            "Renewal order created for DNS-01 domain: {}. Temps completes it through the zone's \
             DNS provider when one manages it; otherwise the TXT records are set by hand.",
            domain
        );

        // Return 202 Accepted with challenge data
        return Ok((StatusCode::ACCEPTED, Json(challenge_response)).into_response());
    }

    // For HTTP-01 domains, renew via the order-based flow so the renewal is visible
    // and recoverable in the certificate management UI.
    //
    // We deliberately do NOT use `tls_service.renew_certificate` here: that path stores
    // challenge state in the standalone `http_challenges` table and never writes an
    // `acme_orders` row, so a renewal that needs validation leaves the domain stuck in
    // `challenge_requested` with no order for the UI to act on (no "Verify & finalize"
    // action). Instead we mirror the DNS-01 flow:
    //   1. `request_challenge` creates a fresh ACME order, persists its challenge data in
    //      `acme_orders.authorizations`, and sets the domain to `challenge_requested`.
    //   2. HTTP-01 needs no user action — the proxy already serves the token at
    //      `/.well-known/acme-challenge/{token}` — so we immediately attempt
    //      `complete_challenge` to accept the challenge and finalize.
    // If that immediate finalize fails (e.g. DNS not yet pointed here, or Let's Encrypt
    // validation is still propagating), the order is left in place so the user can retry
    // via the "Verify & finalize" action instead of being stranded.
    info!(
        "HTTP-01 domain {} - creating new ACME order for renewal",
        domain
    );

    // If the certificate was issued immediately (cached/valid authorization), we're done.
    if challenge_data.status == "completed" {
        info!(
            "Certificate renewed immediately for HTTP-01 domain: {}",
            domain
        );
        if let Some(renewed) = app_state.domain_service.get_domain(&domain).await? {
            app_state.telemetry.report(
                temps_core::telemetry::TelemetryEvent::new(
                    temps_core::telemetry::TelemetryEventKind::SslCertificateIssued,
                )
                .with("success", true)
                .with(
                    "verification_method",
                    crate::domain_service::verification_method_label(&renewed.verification_method),
                )
                .with("is_wildcard", renewed.is_wildcard),
            );
            return Ok((
                StatusCode::OK,
                Json(ProvisionResponse::Complete(Box::new(DomainResponse::from(
                    renewed,
                )))),
            )
                .into_response());
        }
    }

    // Accept the challenge and finalize the order. HTTP-01 requires no manual step.
    match app_state
        .domain_service
        .complete_requested(&challenge_data, user_email)
        .await
    {
        Ok(renewed) => {
            info!(
                "Certificate successfully renewed for HTTP-01 domain: {}",
                domain
            );
            app_state.telemetry.report(
                temps_core::telemetry::TelemetryEvent::new(
                    temps_core::telemetry::TelemetryEventKind::SslCertificateIssued,
                )
                .with("success", true)
                .with(
                    "verification_method",
                    crate::domain_service::verification_method_label(&renewed.verification_method),
                )
                .with("is_wildcard", renewed.is_wildcard),
            );
            Ok((
                StatusCode::OK,
                Json(ProvisionResponse::Complete(Box::new(DomainResponse::from(
                    renewed,
                )))),
            )
                .into_response())
        }
        // The CA invalidated the order, or another request replaced or
        // cancelled it or stored a newer certificate, while the CA was
        // answering: no order of this renewal is left to retry.
        Err(e) if e.leaves_nothing_to_retry() => {
            warn!("Renewal of {} left no order to retry: {}", domain, e);
            Err(e.into())
        }
        Err(e) => {
            // Validation did not pass on the first attempt. The ACME order is still
            // pending and persisted, so surface it as a recoverable pending state rather
            // than a hard failure — the user can retry via "Verify & finalize".
            warn!(
                "Immediate HTTP-01 finalize failed for {}, leaving order pending for retry: {}",
                domain, e
            );

            let txt_records = challenge_data
                .txt_records
                .into_iter()
                .map(|record| TxtRecord {
                    name: record.name,
                    value: record.value,
                })
                .collect();

            let challenge_response = DomainChallengeResponse {
                domain: challenge_data.domain,
                txt_records,
                status: "challenge_requested".to_string(),
            };

            Ok((
                StatusCode::ACCEPTED,
                Json(ProvisionResponse::Pending(challenge_response)),
            )
                .into_response())
        }
    }
}

/// Query parameters for listing renewal attempts.
#[derive(Debug, Clone, serde::Deserialize, utoipa::IntoParams)]
pub struct ListRenewalAttemptsParams {
    /// Page number (1-indexed)
    #[param(example = 1)]
    pub page: Option<u64>,
    /// Number of items per page (max 100)
    #[param(example = 20)]
    pub page_size: Option<u64>,
}

impl ListRenewalAttemptsParams {
    pub fn normalize(&self) -> (u64, u64) {
        let page = temps_core::pagination::clamp_page(self.page);
        let page_size = self.page_size.unwrap_or(20).clamp(1, 100);
        (page, page_size)
    }
}

/// List certificate renewal attempts for a domain
///
/// Returns rows from the append-only `renewal_attempts` audit log, newest
/// first: every `request_challenge` (order creation) and `complete_challenge`
/// (order finalization) attempt for this domain, successful or failed, with
/// the full error detail. Backs the domain detail page's renewal timeline —
/// `domains.last_error` only ever holds the MOST RECENT failure, so this is
/// the only way to see the history behind it.
#[utoipa::path(
    get,
    path = "/domains/{domain}/renewal-attempts",
    responses(
        (status = 200, description = "Renewal attempts retrieved successfully", body = ListRenewalAttemptsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain" = String, Path, description = "Domain name"),
        ListRenewalAttemptsParams,
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn list_renewal_attempts(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Path(domain): Path<String>,
    Query(params): Query<ListRenewalAttemptsParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    let (page, page_size) = params.normalize();

    debug!(
        "Listing renewal attempts for domain {} (page={}, page_size={}) for user: {}",
        domain,
        page,
        page_size,
        auth.user_id()
    );

    let domain_model = app_state
        .domain_service
        .get_domain(&domain)
        .await
        .map_err(|e| {
            error!("Failed to get domain {}: {}", domain, e);
            e
        })?
        .ok_or_else(|| {
            ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("Domain not found")
                .detail(format!("Domain {} not found", domain))
                .build()
        })?;

    let (rows, total) = app_state
        .domain_service
        .list_renewal_attempts(domain_model.id, page, page_size)
        .await
        .map_err(|e| {
            error!(
                "Failed to list renewal attempts for domain {}: {}",
                domain, e
            );
            e
        })?;

    let attempts: Vec<RenewalAttemptResponse> =
        rows.into_iter().map(RenewalAttemptResponse::from).collect();

    Ok((
        StatusCode::OK,
        Json(ListRenewalAttemptsResponse {
            attempts,
            total,
            page,
            page_size,
        }),
    ))
}

/// Get domain challenge details
#[utoipa::path(
    get,
    path = "/domains/{domain}/challenge",
    responses(
        (status = 200, description = "Challenge details retrieved successfully", body = DomainChallengeResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain or challenge not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain" = String, Path, description = "Domain name")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_domain_challenge(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Path(domain): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    debug!(
        "Getting challenge for domain: {} for user: {}",
        domain,
        auth.user_id()
    );

    // Get the challenge status from the domain service
    match app_state.domain_service.get_challenge_status(&domain).await {
        Ok(Some(challenge_data)) => {
            // Convert internal DnsTxtRecord to API TxtRecord
            let txt_records = challenge_data
                .txt_records
                .into_iter()
                .map(|record| TxtRecord {
                    name: record.name,
                    value: record.value,
                })
                .collect();

            let challenge_response = DomainChallengeResponse {
                domain: challenge_data.domain,
                txt_records,
                status: challenge_data.status,
            };

            debug!(
                "DNS challenge retrieved successfully for domain: {}",
                domain
            );
            Ok((StatusCode::OK, Json(challenge_response)))
        }
        Ok(None) => Err(ErrorBuilder::new(StatusCode::NOT_FOUND)
            .title("Challenge not found")
            .detail(format!(
                "No active DNS challenge found for domain {}",
                domain
            ))
            .build()),
        Err(e) => {
            error!("Failed to get challenge for domain {}: {}", domain, e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get challenge")
                .detail(e.to_string())
                .build())
        }
    }
}

/// Get DNS completion status for a domain
#[utoipa::path(
    get,
    path = "/domains/{domain}/dns-completion",
    responses(
        (status = 200, description = "DNS completion status retrieved successfully", body = DnsCompletionResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain" = String, Path, description = "Domain name")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_dns_completion(
    RequireAuth(auth): RequireAuth,
    State(_app_state): State<Arc<DomainAppState>>,
    Path(domain): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    debug!(
        "Getting DNS completion for domain: {} for user: {}",
        domain,
        auth.user_id()
    );

    // Note: This method may not exist in TlsService, you may need to implement it
    // or use an alternative approach
    let completion = DnsCompletionResponse {
        domain: domain.clone(),
        status: "pending".to_string(),
    };

    debug!(
        "DNS completion retrieved successfully for domain: {}",
        domain
    );

    Ok((StatusCode::OK, Json(completion)))
}

/// Get challenge token for a domain (returns plain text token)
#[utoipa::path(
    get,
    path = "/domains/{domain}/challenge-token",
    responses(
        (status = 200, description = "Challenge token retrieved successfully", body = String),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Challenge not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain" = String, Path, description = "Domain name")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_challenge_token(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Path(domain): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    info!(
        "Getting challenge token for domain: {} for user: {}",
        domain,
        auth.user_id()
    );

    // Get the DNS challenge data from the repository
    match app_state.repository.find_dns_challenge(&domain).await {
        Ok(Some(challenge_data)) => {
            info!(
                "Challenge token retrieved successfully for domain: {}",
                domain
            );
            Ok((
                StatusCode::OK,
                [("content-type", "text/plain")],
                challenge_data.txt_record_value,
            ))
        }
        Ok(None) => Err(ErrorBuilder::new(StatusCode::NOT_FOUND)
            .title("Challenge not found")
            .detail(format!(
                "No active DNS challenge found for domain {}",
                domain
            ))
            .build()),
        Err(e) => {
            error!("Failed to get challenge token for domain {}: {}", domain, e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get challenge token")
                .detail(e.to_string())
                .build())
        }
    }
}

/// Create or recreate ACME order for a domain
///
/// Creates a new ACME order with Let's Encrypt for the specified domain.
/// If an order already exists, you should cancel it first using the cancel-order endpoint.
/// Returns the challenge details that need to be fulfilled (DNS record or HTTP token).
#[utoipa::path(
    post,
    path = "/domains/{domain_id}/order",
    responses(
        (status = 200, description = "Order created successfully", body = DomainChallengeResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain not found"),
        (status = 409, description = "The domain is a duplicate of the live domain of its name; act on the live row or delete this duplicate. Or another certificate or order was stored for the domain while this order was being placed, and kept", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain_id" = i32, Path, description = "Domain ID")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn create_or_recreate_order(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(domain_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsWrite);

    // Validate that the user has an email configured
    // Deployment tokens are not allowed as we need a user email for Let's Encrypt
    let user = auth.require_user().map_err(|msg| {
        ErrorBuilder::new(StatusCode::FORBIDDEN)
            .title("User Required")
            .detail(msg)
            .build()
    })?;
    let user_email = &user.email;
    if user_email.is_empty() {
        return Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Email Required")
            .detail("Your account must have a valid email address to provision SSL certificates with Let's Encrypt")
            .build());
    }

    // Exactly this row: a duplicate of the live row of its name is refused
    // (409) before anything changes.
    let domain_model = app_state
        .domain_service
        .live_domain_by_id(domain_id)
        .await
        .map_err(|e| {
            error!("Failed to get domain by ID {}: {}", domain_id, e);
            e
        })?;

    let domain_name = domain_model.domain.clone();
    info!(
        "Creating ACME order for domain: {} (ID: {}) for user: {}",
        domain_name, domain_id, user_email
    );

    // Request challenge from Let's Encrypt
    let challenge_data = app_state
        .domain_service
        .request_challenge_for_id(domain_id, user_email)
        .await
        .map_err(|e| {
            error!("Failed to create order for domain {}: {}", domain_name, e);
            e
        })?;

    // Convert internal DnsTxtRecord to API TxtRecord
    let txt_records = challenge_data
        .txt_records
        .into_iter()
        .map(|record| TxtRecord {
            name: record.name,
            value: record.value,
        })
        .collect();

    let challenge_response = DomainChallengeResponse {
        domain: challenge_data.domain,
        txt_records,
        status: challenge_data.status,
    };

    info!(
        "Order created successfully for domain: {}. Challenge type: {}",
        domain_name, challenge_data.challenge_type
    );

    // Audit log
    let audit = DomainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain: domain_name,
        action: "DOMAIN_ORDER_CREATED".to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok((StatusCode::OK, Json(challenge_response)))
}

/// Get ACME order for a domain
///
/// A domain without an ACME order (for example once its certificate is active)
/// answers 200 with `order: null` and a `reason`; only an unknown domain is a 404.
#[utoipa::path(
    get,
    path = "/domains/{domain_id}/order",
    responses(
        (status = 200, description = "Order lookup result; `order` is null when the domain has no ACME order", body = DomainOrderResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Domain not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain_id" = i32, Path, description = "Domain ID")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_domain_order(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Path(domain_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    info!("Getting ACME order for domain ID: {}", domain_id);

    let domain = app_state
        .domain_service
        .get_domain_by_id(domain_id)
        .await?
        .ok_or_else(|| {
            ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("Domain not found")
                .detail(format!("Domain with ID {} not found", domain_id))
                .build()
        })?;

    let Some(order) = app_state
        .repository
        .find_acme_order_by_domain(domain_id)
        .await?
    else {
        return Ok((
            StatusCode::OK,
            Json(DomainOrderResponse::without_order(
                &domain.domain,
                &domain.status,
            )),
        ));
    };

    // Convert order to response
    let mut response = AcmeOrderResponse::from(order.clone());

    // Fetch live challenge validation status from Let's Encrypt
    if let Ok(Some(challenge_json)) = app_state
        .tls_service
        .get_live_challenge_status(&order.order_url, &order.email)
        .await
    {
        // Convert JSON to ChallengeValidationStatus
        if let Ok(challenge_status) =
            serde_json::from_value::<ChallengeValidationStatus>(challenge_json)
        {
            response.challenge_validation = Some(challenge_status);
        }
    }

    Ok((
        StatusCode::OK,
        Json(DomainOrderResponse::with_order(response)),
    ))
}

/// List all ACME orders
#[utoipa::path(
    get,
    path = "/orders",
    responses(
        (status = 200, description = "Orders retrieved successfully", body = ListOrdersResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    params(
        temps_core::PaginationParams,
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn list_orders(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Query(pagination): Query<temps_core::PaginationParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    let (page, page_size) = pagination.normalize();

    info!("Listing all ACME orders for user: {}", auth.user_id());

    let acme_orders = app_state
        .repository
        .list_all_orders_paginated(page, page_size)
        .await
        .map_err(|e| {
            temps_core::problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Failed to list orders")
                .with_detail(e.to_string())
        })?;

    let orders: Vec<AcmeOrderResponse> = acme_orders
        .into_iter()
        .map(AcmeOrderResponse::from)
        .collect();

    Ok((StatusCode::OK, Json(ListOrdersResponse { orders })))
}

/// Get HTTP challenge debug information
///
/// Returns detailed debug information for HTTP-01 challenge including:
/// - Whether a challenge exists for the domain
/// - The challenge token and URL that Let's Encrypt will access
/// - DNS resolution information showing where the domain currently points
///
/// This is useful for debugging why HTTP-01 challenges fail.
#[utoipa::path(
    get,
    path = "/domains/{domain}/http-challenge-debug",
    responses(
        (status = 200, description = "Debug information retrieved successfully", body = HttpChallengeDebugResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain" = String, Path, description = "Domain name")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_http_challenge_debug(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Path(domain): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    info!(
        "Getting HTTP challenge debug info for domain: {} for user: {}",
        domain,
        auth.user_id()
    );

    let debug_info = app_state
        .tls_service
        .get_http_challenge_debug(&domain)
        .await
        .map_err(|e| {
            error!(
                "Failed to get HTTP challenge debug info for {}: {}",
                domain, e
            );
            e
        })?;

    info!("HTTP challenge debug info retrieved for domain: {}", domain);

    Ok((
        StatusCode::OK,
        Json(HttpChallengeDebugResponse::from(debug_info)),
    ))
}

/// Setup DNS challenge records automatically using a DNS provider
///
/// This endpoint automatically creates the required DNS TXT records for ACME DNS-01 challenge
/// validation using a configured DNS provider. The domain must have an active DNS challenge
/// pending (created via POST /domains/{id}/order with dns-01 challenge type).
///
/// This is similar to how email domain DNS records are auto-provisioned.
#[utoipa::path(
    post,
    path = "/domains/{domain_id}/setup-dns",
    request_body = SetupDnsChallengeRequest,
    responses(
        (status = 200, description = "DNS records created successfully", body = SetupDnsChallengeResponse),
        (status = 400, description = "Bad request - DNS provider not configured or no challenge pending"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Domain or DNS provider not found"),
        (status = 409, description = "Ambiguous managed DNS zone, the order can no longer be finalized, or the domain is a duplicate of the live domain of its name"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("domain_id" = i32, Path, description = "Domain ID")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn setup_dns_challenge(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(domain_id): Path<i32>,
    Json(request): Json<SetupDnsChallengeRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsWrite);
    permission_guard!(auth, DnsProvidersWrite);

    // Check if DNS provider service is available
    let dns_provider_service = app_state.dns_provider_service.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("DNS Provider Service Not Configured")
            .detail("DNS provider service is not configured on this server")
            .build()
    })?;

    // Exactly this row; a duplicate's leftover order is never published.
    let domain = app_state
        .domain_service
        .live_domain_by_id(domain_id)
        .await
        .map_err(|e| {
            error!("Failed to get domain by ID {}: {}", domain_id, e);
            e
        })?;

    // Get the ACME order with challenge data
    let order = app_state
        .repository
        .find_acme_order_by_domain(domain_id)
        .await?
        .ok_or_else(|| {
            ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("No Challenge Pending")
                .detail(format!(
                    "No ACME order found for domain {}. Please create an order first using POST /domains/{}/order",
                    domain.domain, domain_id
                ))
                .build()
        })?;

    if order
        .authorizations
        .as_ref()
        .and_then(|a| a.get("challenge_type"))
        .and_then(|v| v.as_str())
        .unwrap_or(&domain.verification_method)
        != "dns-01"
    {
        return Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Invalid Challenge Type")
            .detail(format!(
                "The pending order for {} is not a DNS-01 challenge",
                domain.domain
            ))
            .build());
    }

    // Extract DNS TXT records from the order's authorizations
    let authorizations = order.authorizations.clone().unwrap_or_default();
    let dns_txt_records: Vec<(String, String)> = if let Some(records_json) = authorizations
        .get("dns_txt_records")
        .and_then(|v| v.as_array())
    {
        records_json
            .iter()
            .filter_map(|rec| {
                let name = rec["name"].as_str()?.to_string();
                let value = rec["value"].as_str()?.to_string();
                Some((name, value))
            })
            .collect()
    } else {
        vec![]
    };

    if dns_txt_records.is_empty() {
        return Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("No DNS Records Found")
            .detail("No DNS TXT records found in the challenge. The order may not have been created correctly.")
            .build());
    }

    // Get the DNS provider
    let dns_provider = dns_provider_service
        .get(request.dns_provider_id)
        .await
        .map_err(|e| {
            error!("Failed to get DNS provider: {}", e);
            ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("DNS Provider Not Found")
                .detail(format!(
                    "DNS provider with ID {} not found",
                    request.dns_provider_id
                ))
                .build()
        })?;

    // This governance check intentionally precedes zone lookup and provider-client
    // construction, which decrypts credentials and can initiate external calls.
    ensure_dns_provider_active(&dns_provider, &domain.domain, domain_id)?;

    let managed_domain = dns_provider_service
        .find_verified_zone_for_provider(request.dns_provider_id, &domain.domain)
        .await
        .map_err(|e| {
            error!(
                "Failed to find a verified DNS zone for domain {} and provider {}: {}",
                domain.domain, request.dns_provider_id, e
            );
            match e {
                temps_dns::errors::DnsError::AmbiguousManagedDomain { .. } => {
                    ErrorBuilder::new(StatusCode::CONFLICT)
                        .title("Ambiguous Managed DNS Zone")
                        .detail(format!(
                            "Multiple verified managed DNS zones match domain {} for provider {}. Remove the duplicate managed-domain entries and retry.",
                            domain.domain, request.dns_provider_id
                        ))
                        .build()
                }
                _ => ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .title("DNS Zone Lookup Failed")
                    .detail(format!(
                        "Failed to verify that DNS provider {} manages domain {}",
                        request.dns_provider_id, domain.domain
                    ))
                    .build(),
            }
        })?
        .ok_or_else(|| {
            ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("DNS Provider Does Not Manage Domain")
                .detail(format!(
                    "DNS provider {} has no verified zone covering domain {}",
                    request.dns_provider_id, domain.domain
                ))
                .build()
        })?;

    // Create DNS provider instance
    let provider_instance = dns_provider_service
        .create_provider_instance(&dns_provider)
        .map_err(|e| {
            error!("Failed to create DNS provider instance: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("DNS Provider Error")
                .detail(format!("Failed to initialize DNS provider: {}", e))
                .build()
        })?;

    let authoritative_zone = managed_domain.domain;

    info!(
        "Setting up {} DNS TXT record(s) for {} using provider {}",
        dns_txt_records.len(),
        domain.domain,
        dns_provider.name
    );

    let setup_outcome = match execute_dns_setup(
        provider_instance.as_ref(),
        app_state.repository.as_ref(),
        order,
        request.dns_provider_id,
        &authoritative_zone,
        &dns_txt_records,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(source) if source.order_is_over() => {
            warn!(
                "DNS challenge setup refused for domain {} (ID {}): {}",
                domain.domain, domain_id, source
            );
            if source.changed_dns() {
                let audit = DomainAudit {
                    context: AuditContext {
                        user_id: auth.user_id(),
                        ip_address: Some(metadata.ip_address.clone()),
                        user_agent: metadata.user_agent.clone(),
                    },
                    domain: domain.domain.clone(),
                    action: "DNS_CHALLENGE_SETUP_ORDER_ENDED".to_string(),
                };
                if let Err(audit_error) = app_state.audit_service.create_audit_log(&audit).await {
                    error!(
                        "Failed to create DNS setup failure audit log: {}",
                        audit_error
                    );
                }
            }
            return Err(Problem::from(source.into_domain_error(&domain.domain)));
        }
        Err(source) if source.records_may_have_changed() => {
            error!(
                "DNS records may have changed for domain {} (ID {}), but the setup could not be confirmed: {}",
                domain.domain, domain_id, source
            );
            let audit = DomainAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                domain: domain.domain.clone(),
                action: "DNS_CHALLENGE_SETUP_RECEIPT_UPDATE_FAILED".to_string(),
            };
            if let Err(audit_error) = app_state.audit_service.create_audit_log(&audit).await {
                error!(
                    "Failed to create DNS setup failure audit log: {}",
                    audit_error
                );
            }
            if let DnsSetupProgressError::OrderUnread { created, asked, .. } = &source {
                return Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .title("DNS Challenge Setup Not Confirmed")
                    .detail(format!(
                        "{created} of {asked} DNS challenge record(s) of domain {} (ID {domain_id}) are published, and its order lists what cleanup has to remove, but the order could not be read again. Check that it is still pending before you finalize it or set up the DNS challenge again.",
                        domain.domain
                    ))
                    .build());
            }
            return Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("DNS Records Created; Cleanup Receipt Update Failed")
                .detail(format!(
                    "DNS challenge records may have been created for domain {} (ID {}), but their exact provider IDs could not be saved. The original cleanup intent was retained; inspect the order and DNS provider before retrying.",
                    domain.domain, domain_id
                ))
                .build());
        }
        Err(source) => {
            error!(
                "DNS cleanup intent could not be persisted for domain {} (ID {}): {}",
                domain.domain, domain_id, source
            );
            return Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("DNS Cleanup Intent Persistence Failed")
                .detail(format!(
                    "DNS records were not changed because cleanup intent could not be saved for domain {} (ID {}).",
                    domain.domain, domain_id
                ))
                .build());
        }
    };
    let DnsSetupOutcome {
        results,
        records_created,
        ..
    } = setup_outcome;

    let total_records = dns_txt_records.len() as u32;
    let all_success = records_created == total_records;

    let message = if all_success {
        format!(
            "Successfully created all {} DNS TXT record(s) for {} challenge. You can now finalize the order.",
            total_records, domain.domain
        )
    } else {
        format!(
            "Created {} of {} DNS TXT record(s) for {}. Some records may need manual configuration.",
            records_created, total_records, domain.domain
        )
    };

    info!("{}", message);

    let response = SetupDnsChallengeResponse {
        success: all_success,
        records_created,
        total_records,
        results,
        message,
    };

    // Audit log
    let audit = DomainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain: domain.domain.clone(),
        action: "DNS_CHALLENGE_SETUP".to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(Json(response))
}

fn ensure_dns_provider_active(
    provider: &temps_entities::dns_providers::Model,
    domain: &str,
    domain_id: i32,
) -> Result<(), Problem> {
    if provider.is_active {
        return Ok(());
    }

    Err(ErrorBuilder::new(StatusCode::BAD_REQUEST)
        .title("DNS Provider Is Inactive")
        .detail(format!(
            "DNS provider {} ({}) is inactive and cannot set up the DNS challenge for domain {} (ID {})",
            provider.id, provider.name, domain, domain_id
        ))
        .build())
}

/// Extract the record name relative to the base domain
/// e.g., "_acme-challenge.example.com" for base domain "example.com" -> "_acme-challenge"
fn acme_txt_record_name(base_domain: &str, name: &str) -> String {
    let base_domain = base_domain.trim_end_matches('.');
    let name = name.trim_end_matches('.');
    if name.ends_with(&format!(".{}", base_domain)) {
        name.strip_suffix(&format!(".{}", base_domain))
            .unwrap_or(name)
            .to_string()
    } else if name == base_domain {
        "@".to_string()
    } else {
        name.to_string()
    }
}

fn dns_cleanup_plan(
    provider_id: i32,
    zone: &str,
    cleanup_records: Vec<DnsCleanupRecord>,
) -> DnsCleanupPlan {
    let mut seen = std::collections::HashSet::new();
    DnsCleanupPlan {
        provider_id,
        zone: zone.trim_end_matches('.').to_string(),
        records: cleanup_records
            .into_iter()
            .filter(|record| {
                seen.insert((
                    record.record_id.clone(),
                    record.name.clone(),
                    record.value.clone(),
                ))
            })
            .collect(),
    }
}

/// Keep `plan` on `order` as its cleanup receipt. One that lists nothing is
/// no receipt: every record was there already, or none was created, so
/// nothing is left to clean up once the certificate is issued.
fn store_dns_cleanup_plan(
    order: &mut crate::tls::models::AcmeOrder,
    plan: &DnsCleanupPlan,
) -> Result<(), serde_json::Error> {
    let authorizations = order
        .authorizations
        .get_or_insert_with(|| serde_json::json!({}));
    let Some(object) = authorizations.as_object_mut() else {
        return Err(<serde_json::Error as serde::de::Error>::custom(
            "ACME order authorizations must be a JSON object",
        ));
    };
    if plan.records.is_empty() {
        object.remove(DNS_CLEANUP_PLAN_KEY);
        return Ok(());
    }
    object.insert(
        DNS_CLEANUP_PLAN_KEY.to_string(),
        serde_json::to_value(plan)?,
    );
    Ok(())
}

fn load_dns_cleanup_plan(
    order: &crate::tls::models::AcmeOrder,
) -> Result<Option<DnsCleanupPlan>, serde_json::Error> {
    order
        .authorizations
        .as_ref()
        .and_then(|authorizations| authorizations.get(DNS_CLEANUP_PLAN_KEY))
        .cloned()
        .map(serde_json::from_value)
        .transpose()
}

/// Shortest piece of an ACME TXT value treated as that value: a provider
/// error body cut at its length limit can end part way through one.
const MIN_REDACTED_FRAGMENT: usize = 8;

/// `text` with every ACME TXT value in `values` replaced by `[REDACTED]`. The
/// values are proofs of control and never belong in logs, audit records or
/// renewal history. Each run of value characters (`A-Z a-z 0-9 _ -`, the
/// base64url alphabet ACME uses) is replaced when it contains a value or is
/// a piece of one at least [`MIN_REDACTED_FRAGMENT`] long, which covers a
/// value cut off by a truncated provider error.
pub(crate) fn redact_txt_values<'a>(
    text: &str,
    values: impl IntoIterator<Item = &'a str>,
) -> String {
    let values: Vec<&str> = values.into_iter().filter(|v| !v.is_empty()).collect();
    if values.is_empty() {
        return text.to_string();
    }
    // Whole values first, whatever characters they hold.
    let text = values.iter().fold(text.to_string(), |text, value| {
        text.replace(value, "[REDACTED]")
    });
    let is_value_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let secret = |run: &str| {
        values.iter().any(|value| {
            run.contains(value) || (run.len() >= MIN_REDACTED_FRAGMENT && value.contains(run))
        })
    };
    let mut redacted = String::with_capacity(text.len());
    let mut run = String::new();
    for c in text.chars() {
        if is_value_char(c) {
            run.push(c);
            continue;
        }
        redacted.push_str(if secret(&run) { "[REDACTED]" } else { &run });
        run.clear();
        redacted.push(c);
    }
    redacted.push_str(if secret(&run) { "[REDACTED]" } else { &run });
    redacted
}

/// Whether `provider_type` gives each TXT value its own record ID, so Temps
/// can remove exactly the values an ACME order published (see
/// [`cleanup_dns_txt_records`]). The others store every value at a name as
/// one shared record set.
pub(crate) fn supports_exact_txt_cleanup(
    provider_type: temps_dns::providers::DnsProviderType,
) -> bool {
    matches!(
        provider_type,
        temps_dns::providers::DnsProviderType::Cloudflare
            | temps_dns::providers::DnsProviderType::DigitalOcean
            | temps_dns::providers::DnsProviderType::DeSec
            | temps_dns::providers::DnsProviderType::PowerDns
            | temps_dns::providers::DnsProviderType::Pebble
    )
}

/// Remove the exact provider record IDs returned when this ACME order created
/// its TXT values. Providers can have multiple values at the same name during
/// wildcard issuance, so a later name-only lookup is unsafe and can also miss
/// records beyond a provider's first list page.
async fn cleanup_dns_txt_records(
    provider: &dyn temps_dns::providers::DnsProvider,
    plan: &DnsCleanupPlan,
) -> Result<DnsCleanupOutcome, DnsCleanupError> {
    // Cloudflare and DigitalOcean expose a distinct ID for each TXT value.
    // PowerDNS's API is RRset-based, but its provider issues per-value IDs
    // (`fqdn::TXT::value`) and its delete_record removes only that value,
    // keeping the RRset's other values; the deSEC provider does the same
    // with its `subname|TYPE|value` IDs. Pebble is the explicitly gated,
    // local-test-only exception: its synthetic ID is the challenge FQDN and
    // delete_record calls challtestsrv's post-validation clear-txt endpoint.
    // Azure, GCP, Route53, and Namecheap expose one synthetic ID per
    // RRset/name in real user-controlled zones, so calling their
    // delete_record implementation could remove a sibling ACME order's value
    // even after our exact-value filter succeeds.
    //
    // A receipt stored before empty ones were dropped has nothing to remove.
    let provider_type = provider.provider_type();
    if !plan.records.is_empty() && !supports_exact_txt_cleanup(provider_type) {
        return Err(DnsCleanupError::SharedRecordSet {
            provider: provider_type,
        });
    }

    let mut deleted = 0;
    let mut errors = Vec::new();
    let mut remaining_records = Vec::new();
    let mut unconfirmed = Vec::new();
    for expected in &plan.records {
        if expected.record_id.is_empty() {
            unconfirmed.push(expected.clone());
            continue;
        }
        match provider
            .delete_record(&plan.zone, &expected.record_id)
            .await
        {
            Ok(()) => deleted += 1,
            // Deletion is idempotent: the provider may have applied a previous
            // request whose response or subsequent receipt write was lost.
            Err(temps_dns::errors::DnsError::RecordNotFound(_)) => deleted += 1,
            Err(source) => {
                remaining_records.push(expected.clone());
                errors.push(DnsCleanupError::DeleteRecord {
                    zone: plan.zone.clone(),
                    name: expected.name.clone(),
                    detail: redact_txt_values(
                        &source.to_string(),
                        [expected.value.as_str(), expected.record_id.as_str()],
                    ),
                });
            }
        }
    }

    // Unconfirmed records stay even on Pebble, whose delete clears every
    // value at the name: a create that timed out can still land after that.

    Ok(DnsCleanupOutcome {
        deleted,
        errors,
        remaining_records,
        unconfirmed,
    })
}

/// Wait until no DNS-01 setup of domain `domain_id` is publishing, and keep
/// others from starting until the guard is dropped.
///
/// Setup saves a receipt without record IDs, calls the provider and only then
/// saves the exact one. Two of them for one order (the background completion
/// and a `setup-dns` request) must not interleave: the second would keep the
/// first one's entries without IDs, which cleanup can never remove. A fixed
/// set of locks keeps memory bounded; two domains that share one only wait
/// for each other's provider calls, which are bounded.
async fn lock_dns_setup(domain_id: i32) -> tokio::sync::MutexGuard<'static, ()> {
    const LOCKS: usize = 64;
    static SETUP: [tokio::sync::Mutex<()>; LOCKS] =
        [const { tokio::sync::Mutex::const_new(()) }; LOCKS];
    SETUP[domain_id.unsigned_abs() as usize % LOCKS]
        .lock()
        .await
}

async fn execute_dns_setup<S>(
    provider: &dyn temps_dns::providers::DnsProvider,
    receipt_store: &S,
    mut order: crate::tls::models::AcmeOrder,
    provider_id: i32,
    zone: &str,
    dns_txt_records: &[(String, String)],
) -> Result<DnsSetupOutcome, DnsSetupProgressError>
where
    S: DnsCleanupReceiptStore + ?Sized,
{
    let _publishing = lock_dns_setup(order.domain_id).await;
    // `order` was read before the lock: a setup that just finished saved the
    // records it created. An order cancelled or replaced meanwhile is found
    // by the writes below.
    let current = receipt_store
        .current_domain_order(order.domain_id)
        .await
        .map_err(|source| DnsSetupProgressError::IntentSave {
            source: source.into(),
        })?;
    if let Some(current) = current.filter(|current| current.order_url == order.order_url) {
        order.authorizations = current.authorizations;
        order.status = current.status;
        order.error = current.error;
    }
    if let Some(reason) = order_ended(&order) {
        return Err(DnsSetupProgressError::OrderEnded {
            issued: order.status == temps_entities::acme_orders::STATUS_VALID,
            order_url: order.order_url,
            domain_id: order.domain_id,
            reason,
            records: EndedOrderRecords::NotCreated,
        });
    }

    // What the order's receipt already names (an earlier attempt, or the
    // order it replaced) stays named until cleanup removes it: setup no
    // longer clears the challenge name first, so it may still be in the
    // zone. A receipt for another provider or zone cannot be merged into
    // this one and is replaced, as before.
    let previous: Vec<DnsCleanupRecord> = load_dns_cleanup_plan(&order)
        .map_err(|source| DnsSetupProgressError::ReceiptDecode { source })?
        .filter(|plan| {
            plan.provider_id == provider_id
                && plan.zone.eq_ignore_ascii_case(zone.trim_end_matches('.'))
        })
        .map(|plan| plan.records)
        .unwrap_or_default();
    let pending_records = previous
        .iter()
        .cloned()
        .chain(
            dns_txt_records
                .iter()
                .map(|(name, value)| DnsCleanupRecord {
                    name: acme_txt_record_name(zone, name),
                    value: value.clone(),
                    record_id: String::new(),
                }),
        )
        .collect();
    let pending_plan = dns_cleanup_plan(provider_id, zone, pending_records);
    store_dns_cleanup_plan(&mut order, &pending_plan)
        .map_err(|source| DnsSetupProgressError::IntentSerialize { source })?;
    receipt_store
        .save_cleanup_order(order.clone(), None)
        .await
        .map_err(|source| DnsSetupProgressError::IntentSave { source })?;

    let outcome =
        setup_dns_txt_records_with_cleanup(provider, zone, dns_txt_records, &previous).await;
    let exact_plan = dns_cleanup_plan(provider_id, zone, outcome.cleanup_records.clone());
    store_dns_cleanup_plan(&mut order, &exact_plan)
        .map_err(|source| DnsSetupProgressError::ReceiptSerialize { source })?;
    let gone = match receipt_store.save_cleanup_order(order.clone(), None).await {
        Ok(()) => None,
        Err(source @ ReceiptWriteError::OrderGone { .. }) => Some(source),
        Err(source) => return Err(DnsSetupProgressError::ReceiptSave { source }),
    };
    // The order may be over by now. Only one read again as open is reported
    // as ready to finalize.
    let current = match (
        receipt_store.current_domain_order(order.domain_id).await,
        gone,
    ) {
        (Ok(Some(current)), None) if current.order_url == order.order_url => current,
        (Ok(current), _) => {
            return Err(settle_replaced_order(
                provider,
                receipt_store,
                (&order.order_url, order.domain_id),
                current,
                dns_cleanup_plan(provider_id, zone, outcome.created),
            )
            .await)
        }
        // Nothing is deleted on a guess.
        (Err(_), Some(source)) => return Err(DnsSetupProgressError::ReceiptSave { source }),
        (Err(source), None) => {
            return Err(DnsSetupProgressError::OrderUnread {
                order_url: order.order_url,
                domain_id: order.domain_id,
                created: outcome.records_created,
                asked: dns_txt_records.len(),
                source,
            })
        }
    };
    let Some(reason) = order_ended(&current) else {
        return Ok(outcome);
    };
    // Ended while the provider was creating: nothing will ask for these
    // records any more, so they go again.
    let issued = current.status == temps_entities::acme_orders::STATUS_VALID;
    let records = match execute_dns_cleanup(provider, receipt_store, current, exact_plan).await {
        Ok(DnsCleanupResolution::Complete { .. }) => EndedOrderRecords::Removed,
        Ok(DnsCleanupResolution::Pending { errors }) => EndedOrderRecords::Left {
            why: errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        },
        Ok(DnsCleanupResolution::Manual { reason }) => EndedOrderRecords::Left {
            why: reason.to_string(),
        },
        Err(source) => EndedOrderRecords::Left {
            why: source.to_string(),
        },
    };
    Err(DnsSetupProgressError::OrderEnded {
        order_url: order.order_url,
        domain_id: order.domain_id,
        issued,
        reason,
        records,
    })
}

/// The order at `order_url` is no longer domain `domain_id`'s: it was
/// cancelled, or `current` replaced it, while the records in `created` were
/// being created or waited for. Hand them to the replacement when it took over
/// the receipt that lists them, for a newer order copies the receipt it finds,
/// maybe before the provider answered with their IDs. Otherwise no order would
/// ever remove them, so they go again.
async fn settle_replaced_order<S>(
    provider: &dyn temps_dns::providers::DnsProvider,
    receipt_store: &S,
    (order_url, domain_id): (&str, i32),
    current: Option<crate::tls::models::AcmeOrder>,
    created: DnsCleanupPlan,
) -> DnsSetupProgressError
where
    S: DnsCleanupReceiptStore + ?Sized,
{
    let order_url = order_url.to_string();
    if let Some(mut replacement) = current {
        let taken_over = match load_dns_cleanup_plan(&replacement) {
            Ok(plan) => plan.and_then(|listed| {
                receipt_with_ids(&listed, &created).map(|with_ids| (listed, with_ids))
            }),
            Err(source) => return DnsSetupProgressError::ReceiptSerialize { source },
        };
        if let Some((listed, with_ids)) = taken_over {
            if with_ids != listed {
                let read = replacement.authorizations.clone();
                if let Err(source) = store_dns_cleanup_plan(&mut replacement, &with_ids) {
                    return DnsSetupProgressError::ReceiptSerialize { source };
                }
                if let Err(source) = receipt_store
                    .save_cleanup_order(replacement, read.as_ref())
                    .await
                {
                    return DnsSetupProgressError::ReceiptSave { source };
                }
            }
            return DnsSetupProgressError::OrderReplaced {
                order_url,
                domain_id,
            };
        }
    }
    // Pebble's delete clears every value at the name, another order's too, so
    // there they stay for manual removal.
    let count = created.records.len();
    let (removed, left) =
        if provider.provider_type() == temps_dns::providers::DnsProviderType::Pebble {
            (0, count)
        } else {
            match cleanup_dns_txt_records(provider, &created).await {
                Ok(removal) => (
                    removal.deleted,
                    removal.remaining_records.len() + removal.unconfirmed.len(),
                ),
                Err(_) => (0, count),
            }
        };
    DnsSetupProgressError::OrderCancelled {
        order_url,
        domain_id,
        removed,
        left,
    }
}

/// `listed`, a replacement's receipt, with the provider's IDs of the records
/// in `created`, when it lists every one of them. It does only when it was
/// copied after they were first noted down, before they were created.
fn receipt_with_ids(listed: &DnsCleanupPlan, created: &DnsCleanupPlan) -> Option<DnsCleanupPlan> {
    if listed.provider_id != created.provider_id || !listed.zone.eq_ignore_ascii_case(&created.zone)
    {
        return None;
    }
    let mut records = listed.records.clone();
    for record in &created.records {
        let same =
            |listed: &DnsCleanupRecord| listed.name == record.name && listed.value == record.value;
        if !records.iter().any(same) {
            return None;
        }
        if record.record_id.is_empty()
            || records
                .iter()
                .any(|listed| same(listed) && listed.record_id == record.record_id)
        {
            continue;
        }
        match records
            .iter_mut()
            .find(|listed| same(listed) && listed.record_id.is_empty())
        {
            Some(unknown) => unknown.record_id = record.record_id.clone(),
            None => records.push(record.clone()),
        }
    }
    Some(DnsCleanupPlan {
        records,
        ..listed.clone()
    })
}

/// How a cleanup run whose receipt write was refused ends: a receipt saved
/// meanwhile by someone else still names what is left, so cleanup is simply
/// retried later; any other failure is the caller's to report.
fn receipt_not_recorded(
    source: ReceiptWriteError,
    mut errors: Vec<DnsCleanupError>,
) -> Result<DnsCleanupResolution, DnsCleanupProgressError> {
    match source {
        ReceiptWriteError::Changed { .. } => {
            errors.push(DnsCleanupError::ReceiptChanged { source });
            Ok(DnsCleanupResolution::Pending { errors })
        }
        ReceiptWriteError::OrderGone { .. } | ReceiptWriteError::Repository(_) => {
            Err(DnsCleanupProgressError::Save { source })
        }
    }
}

async fn execute_dns_cleanup<S>(
    provider: &dyn temps_dns::providers::DnsProvider,
    receipt_store: &S,
    mut order: crate::tls::models::AcmeOrder,
    mut plan: DnsCleanupPlan,
) -> Result<DnsCleanupResolution, DnsCleanupProgressError>
where
    S: DnsCleanupReceiptStore + ?Sized,
{
    // `order` was read before the provider calls below. A setup retry can
    // save new record IDs meanwhile, so every write here applies only while
    // the stored receipt is still the one this run started from.
    let started_from = order.authorizations.clone();
    let outcome = match cleanup_dns_txt_records(provider, &plan).await {
        Ok(outcome) => outcome,
        Err(reason) => return Ok(DnsCleanupResolution::Manual { reason }),
    };

    if outcome.errors.is_empty() && !outcome.unconfirmed.is_empty() {
        // Everything with a provider ID is gone; what is left may or may not
        // have been published. The order keeps exactly those records in its
        // receipt (issued or not) until the operator removes them and cancels
        // the order.
        // When nothing was removed the stored receipt already says this.
        let first = outcome.unconfirmed[0].name.clone();
        if outcome.unconfirmed.len() != plan.records.len() {
            plan.records = outcome.unconfirmed;
            store_dns_cleanup_plan(&mut order, &plan)
                .map_err(|source| DnsCleanupProgressError::Serialize { source })?;
            if let Err(source) = receipt_store
                .save_cleanup_order(order, started_from.as_ref())
                .await
            {
                return receipt_not_recorded(source, Vec::new());
            }
        }
        return Ok(DnsCleanupResolution::Manual {
            reason: DnsCleanupError::MissingRecordId {
                zone: plan.zone,
                name: first,
            },
        });
    }

    if outcome.errors.is_empty() {
        if order.status == "valid" {
            // Issued: the order only existed to keep this receipt.
            match receipt_store
                .delete_cleanup_order(&order, started_from.as_ref())
                .await
            {
                Ok(()) => {}
                Err(source @ ReceiptWriteError::Changed { .. }) => {
                    return receipt_not_recorded(source, Vec::new())
                }
                Err(source) => return Err(DnsCleanupProgressError::Delete { source }),
            }
        } else {
            // Not issued (validation failed, or was never asked for): the
            // operator may still complete or cancel the order, so only the
            // receipt goes. One cancelled meanwhile stays gone.
            if let Some(object) = order
                .authorizations
                .as_mut()
                .and_then(|authorizations| authorizations.as_object_mut())
            {
                object.remove(DNS_CLEANUP_PLAN_KEY);
            }
            match receipt_store
                .save_cleanup_order(order, started_from.as_ref())
                .await
            {
                Ok(()) | Err(ReceiptWriteError::OrderGone { .. }) => {}
                Err(source) => return receipt_not_recorded(source, Vec::new()),
            }
        }
        return Ok(DnsCleanupResolution::Complete {
            deleted: outcome.deleted,
        });
    }

    plan.records = outcome.remaining_records;
    plan.records.extend(outcome.unconfirmed);
    store_dns_cleanup_plan(&mut order, &plan)
        .map_err(|source| DnsCleanupProgressError::Serialize { source })?;
    if let Err(source) = receipt_store
        .save_cleanup_order(order, started_from.as_ref())
        .await
    {
        return receipt_not_recorded(source, outcome.errors);
    }
    Ok(DnsCleanupResolution::Pending {
        errors: outcome.errors,
    })
}

/// What publishing an order's DNS-01 challenge through a provider did.
#[derive(Debug)]
pub(crate) struct Dns01Published {
    pub(crate) created: u32,
    pub(crate) total: u32,
    /// `name: why` for each record the provider did not create.
    pub(crate) failures: Vec<String>,
    /// What the order's receipt lists now, for when the order goes away.
    pub(crate) receipt: DnsCleanupPlan,
}

/// Publish `order`'s DNS-01 challenge `records` through `provider`, the same
/// way the `setup-dns` endpoint does: the order first records which records
/// it is about to create, then exactly the ones the provider created, so
/// [`clean_up_dns01_challenge`] later removes those and nothing else. For
/// callers outside that endpoint (*Make it reachable*).
pub(crate) async fn publish_dns01_challenge(
    domain: &str,
    provider: &dyn temps_dns::providers::DnsProvider,
    repository: &dyn crate::CertificateRepository,
    order: crate::tls::models::AcmeOrder,
    provider_id: i32,
    zone: &str,
    records: &[(String, String)],
) -> Result<Dns01Published, DomainServiceError> {
    let outcome = execute_dns_setup(provider, repository, order, provider_id, zone, records)
        .await
        .map_err(|e| e.into_domain_error(domain))?;
    Ok(Dns01Published {
        created: outcome.records_created,
        total: records.len() as u32,
        failures: outcome
            .results
            .iter()
            .filter(|r| !r.success)
            .map(|r| format!("{}: {}", r.name, r.message))
            .collect(),
        receipt: dns_cleanup_plan(provider_id, zone, outcome.cleanup_records),
    })
}

/// Remove the DNS-01 records in `published`, the receipt of the order at
/// `order_url`, now that domain `domain_id` no longer has that order. A
/// replacement that lists them removes them itself (`Nothing`); a cancelled
/// order takes the only receipt with it, so they are removed here, by the IDs
/// the provider gave each of them.
pub(crate) async fn clean_up_dns01_challenge_without_order(
    domain: &str,
    provider: &dyn temps_dns::providers::DnsProvider,
    repository: &dyn crate::CertificateRepository,
    order_url: &str,
    domain_id: i32,
    published: DnsCleanupPlan,
) -> Result<Dns01Cleanup, DomainServiceError> {
    if published.records.is_empty() {
        return Ok(Dns01Cleanup::Nothing);
    }
    let _publishing = lock_dns_setup(domain_id).await;
    let current = repository.find_acme_order_by_domain(domain_id).await?;
    let order = (order_url, domain_id);
    match settle_replaced_order(provider, repository, order, current, published).await {
        DnsSetupProgressError::OrderReplaced { .. } => Ok(Dns01Cleanup::Nothing),
        DnsSetupProgressError::OrderCancelled {
            removed, left: 0, ..
        } => Ok(Dns01Cleanup::Removed(removed)),
        DnsSetupProgressError::OrderCancelled { left, .. } => Ok(Dns01Cleanup::Manual(format!(
            "the order was cancelled, and {left} of its record(s) could not be removed"
        ))),
        other => Err(other.into_domain_error(domain)),
    }
}

/// How removing a published DNS-01 challenge went.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Dns01Cleanup {
    /// The order records no published records.
    Nothing,
    Removed(u32),
    /// Some records remain; the order keeps them for a retry.
    Incomplete(Vec<String>),
    /// The provider cannot remove them safely; they need removing by hand.
    Manual(String),
}

/// Remove the DNS-01 challenge records `order` says were published through
/// `provider` (provider `provider_id`), clearing its receipt once all are
/// gone.
pub(crate) async fn clean_up_dns01_challenge(
    domain: &str,
    provider: &dyn temps_dns::providers::DnsProvider,
    provider_id: i32,
    repository: &dyn crate::CertificateRepository,
    order: crate::tls::models::AcmeOrder,
) -> Result<Dns01Cleanup, DomainServiceError> {
    let receipt_error = |detail: String| DomainServiceError::Dns01Receipt {
        domain: domain.to_string(),
        records_may_have_changed: true,
        detail,
    };
    let Some(plan) = load_dns_cleanup_plan(&order).map_err(|e| receipt_error(e.to_string()))?
    else {
        return Ok(Dns01Cleanup::Nothing);
    };
    if plan.provider_id != provider_id {
        return Ok(Dns01Cleanup::Manual(format!(
            "the records were published through DNS provider {}, not {provider_id}",
            plan.provider_id
        )));
    }
    Ok(
        match execute_dns_cleanup(provider, repository, order, plan)
            .await
            .map_err(|e| receipt_error(e.to_string()))?
        {
            DnsCleanupResolution::Complete { deleted } => Dns01Cleanup::Removed(deleted),
            DnsCleanupResolution::Pending { errors } => {
                Dns01Cleanup::Incomplete(errors.iter().map(ToString::to_string).collect())
            }
            DnsCleanupResolution::Manual { reason } => Dns01Cleanup::Manual(reason.to_string()),
        },
    )
}

/// Create every TXT record in the batch, as [`setup_dns_txt_records_with_cleanup`]
/// does for an order with no receipt yet. Production paths go through
/// `execute_dns_setup`, which also keeps the cleanup receipt.
#[cfg(test)]
pub(crate) async fn setup_dns_txt_records(
    provider: &dyn temps_dns::providers::DnsProvider,
    base_domain: &str,
    dns_txt_records: &[(String, String)],
) -> (Vec<DnsChallengeRecordResult>, u32) {
    let outcome =
        setup_dns_txt_records_with_cleanup(provider, base_domain, dns_txt_records, &[]).await;
    (outcome.results, outcome.records_created)
}

/// Create every record in the batch next to whatever the zone already has at
/// that name: another order's value (`example.com` and `*.example.com` share
/// `_acme-challenge.example.com`) or an operator's. `previous` is what the
/// order's receipt already names; it is kept in the returned receipt, and a
/// create refused because the value is already there counts as published
/// when `previous` names it (a retry of the same order publishes the same
/// value).
///
/// Nothing is ever removed first. A provider that stores every value at a name
/// as one record set (see [`supports_exact_txt_cleanup`]) cannot remove one
/// value without the others, so what is there stays, and a person decides
/// about it when the provider then refuses the new value.
async fn setup_dns_txt_records_with_cleanup(
    provider: &dyn temps_dns::providers::DnsProvider,
    base_domain: &str,
    dns_txt_records: &[(String, String)],
    previous: &[DnsCleanupRecord],
) -> DnsSetupOutcome {
    let mut results = Vec::new();
    let mut records_created: u32 = 0;
    let mut cleanup_records: Vec<DnsCleanupRecord> = previous.to_vec();
    let mut created = Vec::new();
    for (name, value) in dns_txt_records {
        let (result, cleanup_record) =
            create_acme_txt_record(provider, base_domain, name, value, previous).await;
        if result.success {
            records_created += 1;
        }
        if let Some(cleanup_record) = cleanup_record {
            created.push(cleanup_record.clone());
            cleanup_records.push(cleanup_record);
        }
        results.push(result);
    }

    DnsSetupOutcome {
        results,
        records_created,
        cleanup_records,
        created,
    }
}

pub(crate) enum DnsAutomationAuthorization {
    Allowed,
    Denied(String),
    AuthorizationError(String),
}

/// Validate and authorize an unattended DNS mutation before callers construct
/// a provider client. This function is deliberately provider-independent so a
/// denied or failed decision cannot decrypt provider credentials.
pub(crate) async fn authorize_dns_automation_request(
    gate: &dyn temps_core::DnsAutomationGate,
    request: &temps_core::DnsAutomationRequest,
    actual_provider_id: i32,
) -> DnsAutomationAuthorization {
    if let Err(reason) = validate_dns_automation_request(request, actual_provider_id) {
        return DnsAutomationAuthorization::Denied(reason);
    }
    match gate.authorize(request).await {
        Ok(temps_core::DnsAutomationDecision::Allow) => DnsAutomationAuthorization::Allowed,
        // Policy implementations receive the ACME proof in `request`. Their
        // free-form reason must never cross into logs or durable audit data,
        // because a buggy implementation could reflect that proof verbatim.
        Ok(temps_core::DnsAutomationDecision::Deny { .. }) => {
            DnsAutomationAuthorization::Denied("automation policy denied the request".to_string())
        }
        Err(_) => DnsAutomationAuthorization::AuthorizationError(
            "automation policy evaluation failed".to_string(),
        ),
    }
}

fn normalize_dns_name(name: &str) -> String {
    normalize_domain_name(name)
}

pub(crate) fn validate_dns_automation_request(
    request: &temps_core::DnsAutomationRequest,
    actual_provider_id: i32,
) -> Result<(), String> {
    if request.purpose != temps_core::DnsAutomationPurpose::AcmeDns01 {
        return Err("background DNS mutation boundary accepts only ACME DNS-01 requests".into());
    }
    if request.provider_id != actual_provider_id {
        return Err("authorized DNS provider does not match the provider instance".into());
    }
    if request.mutations.is_empty() {
        return Err("background DNS mutation batch must not be empty".into());
    }

    let zone = normalize_dns_name(&request.zone);
    let domain = normalize_dns_name(request.domain.trim_start_matches("*."));
    if zone.is_empty()
        || domain.is_empty()
        || (domain != zone && !domain.ends_with(&format!(".{zone}")))
    {
        return Err("request domain is not covered by the authoritative DNS zone".into());
    }

    let expected_name = format!("_acme-challenge.{domain}");
    for mutation in &request.mutations {
        if !mutation.record_type.eq_ignore_ascii_case("TXT") {
            return Err("background DNS mutation boundary accepts only TXT records".into());
        }
        if mutation.value.trim().is_empty() {
            return Err("ACME DNS-01 mutation values must not be empty".into());
        }
        if normalize_dns_name(&mutation.name) != expected_name {
            return Err(format!(
                "DNS mutation name must be exactly {expected_name} for this ACME authorization"
            ));
        }
    }

    Ok(())
}

/// Create a single ACME challenge TXT record using the DNS provider, next to
/// any value already at its name. `previous` is what the order's receipt
/// already names (see [`setup_dns_txt_records_with_cleanup`]).
async fn create_acme_txt_record(
    provider: &dyn temps_dns::providers::DnsProvider,
    base_domain: &str,
    name: &str,
    value: &str,
    previous: &[DnsCleanupRecord],
) -> (DnsChallengeRecordResult, Option<DnsCleanupRecord>) {
    use temps_dns::providers::{DnsRecordContent, DnsRecordRequest};

    let record_name = acme_txt_record_name(base_domain, name);
    let already_published = || {
        info!(
            "TXT record {} for {} was already published",
            name, base_domain
        );
        let result = DnsChallengeRecordResult {
            name: name.to_string(),
            value: value.to_string(),
            success: true,
            message: "TXT record already published".to_string(),
        };
        (result, None)
    };
    // There a refused create says something is at the name, not what, and some
    // of these providers add the same value twice.
    let shares_record_sets = !supports_exact_txt_cleanup(provider.provider_type());
    if shares_record_sets && has_txt_value(provider, base_domain, &record_name, value).await {
        return already_published();
    }

    debug!(
        "Creating TXT record: name={} (relative: {}), base_domain={}",
        name, record_name, base_domain
    );

    let request = DnsRecordRequest {
        name: record_name.clone(),
        content: DnsRecordContent::TXT {
            content: value.to_string(),
        },
        ttl: Some(120), // Short TTL for ACME challenges
        proxied: false,
    };

    match provider.create_record(base_domain, request).await {
        Ok(record) => {
            info!(
                "Successfully created TXT record {} for {}",
                name, base_domain
            );
            // A provider that returns no ID still created the value: kept
            // with an empty ID, it is reported for manual removal at cleanup
            // instead of being forgotten.
            let cleanup_record = Some(DnsCleanupRecord {
                name: record_name,
                value: value.to_string(),
                record_id: record.id.unwrap_or_default(),
            });
            (
                DnsChallengeRecordResult {
                    name: name.to_string(),
                    value: value.to_string(),
                    success: true,
                    message: "TXT record created successfully".to_string(),
                },
                cleanup_record,
            )
        }
        // This order published the value before: it is in the zone and
        // already in the receipt that `previous` carries over.
        Err(temps_dns::errors::DnsError::RecordConflict { .. })
            if !shares_record_sets
                && previous
                    .iter()
                    .any(|record| record.name == record_name && record.value == value) =>
        {
            already_published()
        }
        // The value there may be another order's, or another ACME client's.
        Err(temps_dns::errors::DnsError::RecordConflict { .. }) if shares_record_sets => {
            warn!(
                "TXT record {} for {} not created: {} already has another value there",
                name,
                base_domain,
                provider.provider_type()
            );
            (
                DnsChallengeRecordResult {
                    name: name.to_string(),
                    value: value.to_string(),
                    success: false,
                    message: format!(
                        "{name} already has another TXT value, and {} keeps all values of a name \
                         in one record set, so Temps changed nothing. Add this value next to it \
                         at your DNS provider, or remove the other value if nothing needs it any \
                         more, then set up the DNS challenge again.",
                        provider.provider_type()
                    ),
                },
                None,
            )
        }
        Err(e) => {
            // A provider's error can quote the value it was sent: it is a
            // proof of control and never goes into a log or a message.
            let detail = redact_txt_values(&e.to_string(), [value]);
            error!(
                "Failed to create TXT record {} for {}: {}",
                name, base_domain, detail
            );
            (
                DnsChallengeRecordResult {
                    name: name.to_string(),
                    value: value.to_string(),
                    success: false,
                    message: format!("Failed to create TXT record: {}", detail),
                },
                // A failed create may still have been applied (its response
                // lost or cut off by a deadline): kept with an empty ID, it is
                // reported for manual removal at cleanup. A provider that
                // refused before writing created nothing to remove.
                (!create_refused_before_writing(&e)
                    && !desec_create_wrote_nothing(provider.provider_type(), &e))
                .then(|| DnsCleanupRecord {
                    name: record_name,
                    value: value.to_string(),
                    record_id: String::new(),
                }),
            )
        }
    }
}

/// Whether `value` is one of the TXT values at `record_name`. A failed read
/// says no: creating it then never replaces what is there.
async fn has_txt_value(
    provider: &dyn temps_dns::providers::DnsProvider,
    zone: &str,
    record_name: &str,
    value: &str,
) -> bool {
    use temps_dns::providers::{DnsRecordContent, DnsRecordType};
    match provider
        .get_records(zone, record_name, DnsRecordType::TXT)
        .await
    {
        Ok(records) => records.iter().any(|record| {
            matches!(&record.content, DnsRecordContent::TXT { content }
                if content.trim_matches('"') == value)
        }),
        Err(e) => {
            debug!(
                "Could not read the TXT values at {} in {}: {}",
                record_name, zone, e
            );
            false
        }
    }
}

/// Whether a failed TXT create was refused before the provider wrote anything:
/// the value is already published (it belongs to whoever published it), the
/// record is owned by another instance, the zone or domain is not one the
/// provider manages, the credentials were rejected or not allowed to act, or
/// the request is invalid or unsupported. Any other failure may have been
/// applied.
fn create_refused_before_writing(error: &temps_dns::errors::DnsError) -> bool {
    use temps_dns::errors::DnsError;
    matches!(
        error,
        DnsError::RecordConflict { .. }
            | DnsError::NotOwnedByInstance { .. }
            | DnsError::ZoneNotFound(_)
            | DnsError::DomainNotFound(_)
            | DnsError::DomainNotManaged(_)
            | DnsError::PermissionDenied(_)
            | DnsError::InvalidCredentials(_)
            | DnsError::Validation(_)
            | DnsError::NotSupported(_)
    )
}

/// Whether a failed deSEC TXT create wrote nothing, for two failures the
/// list above cannot vouch for across providers: deSEC throttled it, or the
/// connection to deSEC was never made.
///
/// It holds for the deSEC client because every request it makes before the
/// write is a read, deSEC applies nothing of a write it throttles, and a
/// request whose connection was never made was not sent. The DNS-01 client
/// repeats a create only after one of these two failures, so the last
/// attempt failing this way means no attempt wrote. A timeout or a lost
/// response is neither, and keeps its entry.
fn desec_create_wrote_nothing(
    provider_type: temps_dns::providers::DnsProviderType,
    error: &temps_dns::errors::DnsError,
) -> bool {
    use temps_dns::errors::DnsError;
    provider_type == temps_dns::providers::DnsProviderType::DeSec
        && match error {
            DnsError::RateLimited(_) => true,
            DnsError::Request(source) => source.is_connect(),
            _ => false,
        }
}

/// Query parameters for listing on-demand cert attempts.
#[derive(Debug, Clone, serde::Deserialize, utoipa::IntoParams)]
pub struct ListOnDemandCertsParams {
    /// Page number (1-indexed)
    #[param(example = 1)]
    pub page: Option<u64>,
    /// Number of items per page (max 100)
    #[param(example = 20)]
    pub page_size: Option<u64>,
}

impl ListOnDemandCertsParams {
    pub fn normalize(&self) -> (u64, u64) {
        let page = temps_core::pagination::clamp_page(self.page);
        let page_size = self.page_size.unwrap_or(20).clamp(1, 100);
        (page, page_size)
    }
}

/// List on-demand TLS certificate attempts
///
/// Returns rows from the append-only `on_demand_cert_attempts` audit log
/// (ADR-018 §5), newest first, each joined with the current authoritative cert
/// state (`status`, `expiration_time`, `backoff_until`) from the `domains` row.
/// This backs the console "Certificates" surface. No certificate or private-key
/// material is returned — only audit metadata.
#[utoipa::path(
    get,
    path = "/domains/on-demand-certs",
    responses(
        (status = 200, description = "On-demand cert attempts retrieved successfully", body = ListOnDemandCertsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ListOnDemandCertsParams,
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn list_on_demand_certs(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Query(params): Query<ListOnDemandCertsParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    let (page, page_size) = params.normalize();

    debug!(
        "Listing on-demand cert attempts (page={}, page_size={}) for user: {}",
        page,
        page_size,
        auth.user_id()
    );

    let (rows, total) = app_state
        .domain_service
        .list_on_demand_attempts(page, page_size)
        .await
        .map_err(|e| {
            error!("Failed to list on-demand cert attempts: {}", e);
            e
        })?;

    let certs: Vec<OnDemandCertRow> = rows
        .into_iter()
        .map(|row| {
            let (status, expiration_time, backoff_until) = match row.domain {
                Some(d) => (Some(d.status), d.expiration_time, d.on_demand_backoff_until),
                None => (None, None, None),
            };
            OnDemandCertRow {
                hostname: row.attempt.hostname.clone(),
                status,
                expiration_time,
                backoff_until,
                attempt: OnDemandCertAttemptResponse::from(row.attempt),
            }
        })
        .collect();

    Ok((
        StatusCode::OK,
        Json(ListOnDemandCertsResponse {
            certs,
            total,
            page,
            page_size,
        }),
    ))
}

/// Get on-demand TLS certificate status for a hostname
///
/// Returns the current cert lifecycle state for a single hostname (from the
/// `domains` row) plus the most recent on-demand issuance attempt (from the
/// `on_demand_cert_attempts` audit log). This is the operator's first-line
/// diagnostic, surfaced by `temps domain cert-status` (ADR-018 §5). Returns the
/// hostname with `None` fields when no on-demand activity exists for it (never a
/// 404, so the CLI can render "no attempts recorded").
#[utoipa::path(
    get,
    path = "/domains/by-host/{hostname}/cert-status",
    responses(
        (status = 200, description = "On-demand cert status retrieved successfully", body = CertStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("hostname" = String, Path, description = "Domain hostname")
    ),
    tag = "Domains",
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_on_demand_cert_status(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DomainAppState>>,
    Path(hostname): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);

    debug!(
        "Getting on-demand cert status for hostname: {} (user: {})",
        hostname,
        auth.user_id()
    );

    let status = app_state
        .domain_service
        .on_demand_cert_status(&hostname)
        .await
        .map_err(|e| {
            error!(
                "Failed to get on-demand cert status for {}: {}",
                hostname, e
            );
            e
        })?;

    let (domain_status, backoff_until) = match status.domain {
        Some(d) => (Some(d.status), d.on_demand_backoff_until),
        None => (None, None),
    };

    Ok((
        StatusCode::OK,
        Json(CertStatusResponse {
            hostname,
            status: domain_status,
            backoff_until,
            last_attempt: status.latest_attempt.map(OnDemandCertAttemptResponse::from),
        }),
    ))
}

#[utoipa::path(get, path = "/domains/{domain_id}/certificate-settings", tag = "Domains",
    params(("domain_id" = i32, Path, description = "Domain ID")),
    responses((status = 200, body = DomainCertificateSettingsResponse), (status = 401, description = "Unauthorized", body = ProblemDetails, content_type = "application/problem+json"), (status = 403, description = "Forbidden", body = ProblemDetails, content_type = "application/problem+json"), (status = 404, description = "Domain not found", body = ProblemDetails, content_type = "application/problem+json"), (status = 500, description = "Internal server error", body = ProblemDetails, content_type = "application/problem+json")), security(("bearer_auth" = [])))]
async fn get_certificate_settings(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DomainAppState>>,
    Path(id): Path<i32>,
) -> Result<Json<DomainCertificateSettingsResponse>, Problem> {
    permission_guard!(auth, DomainsRead);
    Ok(Json(
        state
            .domain_service
            .certificate_settings_response(id)
            .await?,
    ))
}

#[utoipa::path(put, path = "/domains/{domain_id}/certificate-settings", tag = "Domains",
    params(("domain_id" = i32, Path, description = "Domain ID")), request_body = DomainCertificateSettings,
    responses((status = 200, body = DomainCertificateSettingsResponse), (status = 400, description = "Invalid settings", body = ProblemDetails, content_type = "application/problem+json"), (status = 401, description = "Unauthorized", body = ProblemDetails, content_type = "application/problem+json"), (status = 403, description = "Forbidden", body = ProblemDetails, content_type = "application/problem+json"), (status = 404, description = "Domain not found", body = ProblemDetails, content_type = "application/problem+json"), (status = 500, description = "Internal server error", body = ProblemDetails, content_type = "application/problem+json")), security(("bearer_auth" = [])))]
async fn update_certificate_settings(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
    Json(settings): Json<DomainCertificateSettings>,
) -> Result<Json<DomainCertificateSettingsResponse>, Problem> {
    permission_guard!(auth, DomainsWrite);
    let saved = state
        .domain_service
        .update_certificate_settings(id, settings)
        .await?;
    let audit = DomainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address),
            user_agent: metadata.user_agent,
        },
        domain: id.to_string(),
        action: format!(
            "DOMAIN_CERTIFICATE_SETTINGS_UPDATED method={} renewal_days={} alert_days={:?} alerts_enabled={:?}",
            saved.settings.challenge_type, saved.settings.renewal_days, saved.settings.alert_days, saved.settings.alerts_enabled
        ),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to audit certificate settings for domain {}: {}",
            id, e
        );
    }
    Ok(Json(saved))
}

pub fn configure_routes() -> Router<Arc<DomainAppState>> {
    Router::new()
        .route(
            "/domains/{domain_id}/certificate-settings",
            get(get_certificate_settings).put(update_certificate_settings),
        )
        .route("/domains", post(create_domain))
        .route("/domains", get(list_domains))
        // On-demand cert observability (ADR-018 §5). NOTE: declared before the
        // `/domains/{domain}` catch-all so `on-demand-certs` is not captured as
        // a `{domain}` path parameter.
        .route("/domains/on-demand-certs", get(list_on_demand_certs))
        .route("/domains/{domain}", get(get_domain_by_id))
        .route("/domains/{domain}/status", get(check_domain_status))
        .route(
            "/domains/by-host/{hostname}/cert-status",
            get(get_on_demand_cert_status),
        )
        .route("/domains/by-host/{hostname}", get(get_domain_by_host))
        .route("/domains/by-id/{domain_id}", delete(delete_domain_by_id))
        // Domain-based routes (using domain name)
        .route("/domains/{domain}", delete(delete_domain))
        .route("/domains/{domain}/provision", post(provision_domain))
        .route("/domains/{domain}/renew", post(renew_domain))
        .route(
            "/domains/{domain}/renewal-attempts",
            get(list_renewal_attempts),
        )
        .route("/domains/{domain}/challenge", get(get_domain_challenge))
        .route("/domains/{domain}/dns-completion", get(get_dns_completion))
        .route(
            "/domains/{domain}/challenge-token",
            get(get_challenge_token),
        )
        .route(
            "/domains/{domain}/http-challenge-debug",
            get(get_http_challenge_debug),
        )
        // ACME order management routes (using domain ID)
        .route("/domains/{domain_id}/order", post(create_or_recreate_order))
        .route("/domains/{domain_id}/order", get(get_domain_order))
        .route("/domains/{domain_id}/order", delete(cancel_domain_order))
        .route("/domains/{domain_id}/order/finalize", post(finalize_order))
        // DNS challenge auto-provisioning
        .route("/domains/{domain_id}/setup-dns", post(setup_dns_challenge))
        // The A/AAAA record an HTTP-01 challenge needs, through a provider
        .merge(super::address_record::routes())
        .route("/orders", get(list_orders))
}

#[cfg(test)]
mod tests;
