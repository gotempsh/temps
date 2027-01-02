// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Email services

pub(crate) mod attachment_store;
mod dns_setup;
mod domain_service;
mod email_service;
mod provider_service;
mod suppression_service;
mod tracking_service;
#[cfg(test)]
mod tracking_service_integration_tests;
#[cfg(test)]
mod tracking_setup_integration_tests;
mod tracking_setup_service;
mod validation;

pub use dns_setup::{set_up_dns_records, DnsSetup, RecordSetup, SetupOutcome};
pub use domain_service::{
    AddFallbackRequest, CreateDomainRequest, DomainAuthority, DomainService, DomainWithDnsRecords,
    FallbackDnsRecord, FallbackProvider, ImportDomainRequest, MAX_FALLBACK_PROVIDERS,
};
pub(crate) use email_service::recorded_attempts;
pub(crate) use email_service::validate_email_recipients;
pub(crate) use email_service::SMALL_SEND_BYTES;
pub use email_service::{
    DeliveryAttempt, DeliveryAttemptOutcome, EmailService, EmailStats, ListEmailsOptions,
    SendEmailRequest, SendEmailResponse, TrackingRewriter, SUPPRESSED_RECIPIENTS_ERROR,
    WITHHELD_BODY, WITHHELD_RECIPIENT, WITHHELD_TAG,
};
pub use provider_service::{
    CreateProviderRequest, ListProviderDomainsResult, ProviderCredentials, ProviderService,
    TestEmailResult, UpdateProviderOutcome, UpdateProviderRequest,
};
pub use suppression_service::{SuppressionReason, SuppressionService};
pub use tracking_service::{ExtractedLink, TrackingEvent, TrackingService, TransformResult};
pub use tracking_setup_service::{TrackingSetupResult, TrackingSetupService};
pub use validation::{
    is_valid_email_syntax, lookup_mx, MiscResult, MxRecords, MxResult, ProxyConfig,
    ReachabilityStatus, SmtpResult, SyntaxResult, ValidateEmailRequest, ValidateEmailResponse,
    ValidationConfig, ValidationService,
};

/// Refuses to delete the `resource` row `id` while a receiving domain points
/// at it through `column`: the foreign key would delete that domain and the
/// mail it stored, and leave its SES receipt rule accepting mail.
///
/// Run it in the deleting transaction after locking the parent row
/// `FOR UPDATE`: receiving setup's insert takes a key-share lock on that row
/// for its foreign key, so it either committed before the check (and is
/// seen) or waits until the delete commits (and then fails its foreign key).
pub(crate) async fn refuse_while_receiving<C: sea_orm::ConnectionTrait>(
    db: &C,
    resource: &'static str,
    id: i32,
    column: temps_entities::email_inbound_domains::Column,
) -> Result<(), crate::errors::EmailError> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
    use temps_entities::email_inbound_domains;

    let receiving: Vec<String> = email_inbound_domains::Entity::find()
        .select_only()
        .column(email_inbound_domains::Column::Domain)
        .filter(column.eq(id))
        .order_by_asc(email_inbound_domains::Column::Domain)
        .into_tuple()
        .all(db)
        .await?;
    if receiving.is_empty() {
        return Ok(());
    }
    Err(crate::errors::EmailError::ReceivingStillConfigured {
        resource,
        id,
        receiving_domains: receiving.join(", "),
    })
}
