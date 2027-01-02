// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP handlers for the email service

mod access;
#[cfg(test)]
mod access_tests;
mod audit;
mod domains;
mod emails;
mod fallbacks;
mod project_domains;
mod providers;
pub mod tracking;
#[cfg(test)]
mod tracking_tests;
pub(crate) mod types;
mod validation;

pub use types::AppState;

use axum::Router;
use std::sync::Arc;
use utoipa::OpenApi;

/// Configure email routes (authenticated)
pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        .merge(providers::routes())
        .merge(domains::routes())
        .merge(fallbacks::routes())
        .merge(project_domains::routes())
        .merge(emails::routes())
        .merge(validation::routes())
        .merge(tracking::routes())
}

/// Configure public tracking routes (no auth required)
pub fn configure_public_routes() -> Router<Arc<AppState>> {
    tracking::public_routes()
}

#[derive(OpenApi)]
#[openapi(
    paths(
        // Providers
        providers::create_email_provider,
        providers::list_email_providers,
        providers::get_email_provider,
        providers::update_email_provider,
        providers::delete_email_provider,
        providers::test_provider,
        providers::list_discoverable_domains,
        providers::get_email_tracking_status,
        providers::setup_email_tracking,
        // Domains
        domains::import_email_domain,
        domains::create_email_domain,
        domains::list_email_domains,
        domains::get_domain,
        domains::get_domain_by_name,
        domains::get_domain_dns_records,
        domains::verify_domain,
        domains::delete_email_domain,
        domains::setup_dns,
        domains::list_email_domain_projects,
        domains::authorize_email_domain_project,
        domains::revoke_email_domain_project,
        fallbacks::list_fallback_providers,
        fallbacks::add_fallback_provider,
        fallbacks::order_fallback_providers,
        fallbacks::verify_fallback_provider,
        fallbacks::remove_fallback_provider,
        project_domains::create_project_email_domain,
        project_domains::verify_project_email_domain,
        // Emails
        emails::send_email,
        emails::list_emails,
        emails::get_email,
        emails::resend_email,
        emails::get_email_stats,
        // Tracking
        tracking::track_open,
        tracking::track_click,
        tracking::get_global_event_stats,
        tracking::get_global_events,
        tracking::get_email_tracking,
        tracking::get_email_events,
        tracking::get_email_links,
        // Validation
        validation::validate_email,
    ),
    components(
        schemas(
            // Provider types
            types::CreateEmailProviderRequest,
            types::UpdateEmailProviderRequest,
            types::EmailProviderResponse,
            types::EmailProviderTypeRoute,
            types::SesCredentialsRequest,
            types::ScalewayCredentialsRequest,
            types::SmtpCredentialsRequest,
            types::SmtpEncryptionRoute,
            types::TestEmailResponse,
            types::EmailTrackingStatusResponse,
            types::EmailTrackingSetupResponse,
            types::ListProviderDomainsResponse,
            types::ProviderDomainIdentityResponse,
            // Domain types
            types::ImportEmailDomainRequest,
            types::CreateEmailDomainRequest,
            types::CreateProjectEmailDomainRequest,
            types::EmailDomainResponse,
            types::DnsRecordResponse,
            types::EmailDomainWithDnsResponse,
            types::SetupDnsRequest,
            types::SetupDnsResponse,
            types::DnsRecordSetupResult,
            types::AuthorizedEmailDomainProjectResponse,
            fallbacks::AddFallbackProviderRequest,
            fallbacks::OrderFallbackProvidersRequest,
            fallbacks::FallbackProviderResponse,
            fallbacks::FallbackDnsRecordResponse,
            // Email types
            types::SendEmailRequestBody,
            types::EmailAttachmentBody,
            types::SendEmailResponseBody,
            types::EmailResponse,
            crate::services::DeliveryAttempt,
            crate::services::DeliveryAttemptOutcome,
            types::EmailAttachmentResponse,
            types::EmailStatsResponse,
            types::PaginatedEmailsResponse,
            // Tracking types
            tracking::EmailTrackingResponse,
            tracking::TrackedLinkResponse,
            tracking::TrackingEventResponse,
            tracking::GlobalEventStatsResponse,
            tracking::PaginatedEventsResponse,
            // Validation types
            validation::ValidateEmailRequest,
            validation::ValidateEmailResponse,
            validation::ReachabilityStatus,
            validation::SyntaxResult,
            validation::MxResult,
            validation::MiscResult,
            validation::SmtpResult,
        )
    ),
    tags(
        (name = "Email Providers", description = "Email provider management endpoints"),
        (name = "Email Domains", description = "Email domain management and verification"),
        (name = "Emails", description = "Email sending and retrieval"),
        (name = "Email Tracking", description = "Email open and click tracking"),
        (name = "Email Validation", description = "Email address validation and verification")
    )
)]
pub struct EmailApiDoc;
