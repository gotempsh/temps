// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP API for receiving email.

mod addresses;
mod audit;
mod domains;
mod messages;
pub mod types;
mod webhook;

use std::sync::Arc;

use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::Router;
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditContext, RequestMetadata};
use temps_email::services::DomainAuthority;
use tracing::error;
use utoipa::OpenApi;

use crate::error::InboundError;
use crate::services::inbound_webhook_url;
pub use types::InboundAppState;

impl From<InboundError> for Problem {
    fn from(error: InboundError) -> Self {
        match error {
            InboundError::DomainNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Receiving Domain Not Found")
                .with_detail(error.to_string()),
            InboundError::EmailDomainNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Email Domain Not Found")
                .with_detail(error.to_string()),
            InboundError::ProviderNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Email Provider Not Found")
                .with_detail(error.to_string()),
            InboundError::AddressNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Receiving Address Not Found")
                .with_detail(error.to_string()),
            InboundError::MessageNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Received Email Not Found")
                .with_detail(error.to_string()),
            InboundError::AttachmentNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Attachment Not Found")
                .with_detail(error.to_string()),
            InboundError::ProbeNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Round-Trip Test Not Found")
                .with_detail(error.to_string()),
            InboundError::ProjectNotFound { project_id } => {
                temps_core::api_problems::project_not_found(project_id)
            }
            InboundError::AddressExists { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Address Already Exists")
                .with_detail(error.to_string()),
            InboundError::DomainAlreadyReceiving { existing_id, .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Domain Already Receives Mail")
                    .with_detail(error.to_string())
                    .with_value("existing_id", existing_id)
            }
            InboundError::EditNotPermitted {
                inbound_domain_id, ..
            } => problemdetails::new(StatusCode::FORBIDDEN)
                .with_type("https://temps.sh/probs/insufficient-permissions")
                .with_title("Insufficient Permissions")
                .with_detail(error.to_string())
                .with_value("required_permission", "email_domains:write")
                .with_value("inbound_domain_id", inbound_domain_id),
            InboundError::DomainNotLinked { project_id, .. } => {
                problemdetails::new(StatusCode::FORBIDDEN)
                    .with_type("https://temps.sh/probs/receiving-domain-not-linked")
                    .with_title("Receiving Domain Not Linked")
                    .with_detail(error.to_string())
                    .with_value("project_id", project_id)
            }
            InboundError::Validation { field, .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Request")
                .with_detail(error.to_string())
                .with_value("field", field),
            InboundError::Precondition { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_type("https://temps.sh/probs/email-inbound-blocked")
                .with_title("Receiving Cannot Be Set Up Yet")
                .with_detail(error.to_string()),
            InboundError::Aws {
                step,
                access_denied,
                ..
            } => problemdetails::new(StatusCode::BAD_GATEWAY)
                .with_type("https://temps.sh/probs/email-inbound-aws-step-failed")
                .with_title("AWS Setup Step Failed")
                .with_detail(error.to_string())
                .with_value("step", step)
                .with_value("access_denied", access_denied),
            InboundError::MessageFetch { .. } => problemdetails::new(StatusCode::BAD_GATEWAY)
                .with_title("Could Not Read The Message From S3")
                .with_detail(error.to_string()),
            InboundError::BucketList { .. } => problemdetails::new(StatusCode::BAD_GATEWAY)
                .with_title("Could Not List The Bucket")
                .with_detail(error.to_string()),
            InboundError::NotStoredBySes { .. } => problemdetails::new(StatusCode::BAD_GATEWAY)
                .with_title("Not A Message From SES")
                .with_detail(error.to_string()),
            InboundError::RecipientUnknown { .. } => problemdetails::new(StatusCode::BAD_GATEWAY)
                .with_title("Recipient Unknown")
                .with_detail(error.to_string()),
            InboundError::AddressTooNew { .. } => problemdetails::new(StatusCode::BAD_GATEWAY)
                .with_title("Address Too New")
                .with_detail(error.to_string()),
            InboundError::InvalidNotification { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid SES Notification")
                    .with_detail(error.to_string())
            }
            InboundError::Email { .. } => problemdetails::new(StatusCode::BAD_GATEWAY)
                .with_title("Email Provider Error")
                .with_detail(error.to_string()),
            InboundError::EventEncoding { .. } => {
                error!(%error, "Receiving email: could not encode an event");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Event Encoding Error")
                    .with_detail(error.to_string())
            }
            InboundError::Database(_) => {
                error!(%error, "Receiving email: database error");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(error.to_string())
            }
        }
    }
}

pub(crate) fn audit_context(
    auth: &temps_authz::AuthContext,
    metadata: &RequestMetadata,
) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

/// Refuse `action` to anyone who does not administer the instance.
///
/// Receiving setup works in the AWS account behind an email provider, which
/// belongs to the instance, so the email domain permissions (which the
/// ordinary user role holds) do not say who may do it. This runs after
/// `permission_guard!`, never instead of it. An API key with its own
/// permission list is refused, whoever owns it.
///
/// `action` completes "Only an instance administrator may ...".
pub(crate) fn require_instance_admin(
    auth: &temps_authz::AuthContext,
    action: &str,
) -> Result<(), Problem> {
    if auth.is_instance_admin() {
        return Ok(());
    }
    Err(temps_core::error_builder::forbidden()
        .title("Insufficient Permissions")
        .detail(format!("Only an instance administrator may {action}"))
        .value("user_role", auth.effective_role.to_string())
        .build())
}

/// The caller's say over which project a receiving domain's mail goes to.
pub(crate) fn domain_authority(auth: &temps_authz::AuthContext) -> DomainAuthority {
    if auth.is_instance_admin() {
        DomainAuthority::InstanceAdmin
    } else {
        DomainAuthority::Member
    }
}

/// Record an audit event; a failure is logged and never fails the request.
pub(crate) async fn record_audit(
    state: &InboundAppState,
    operation: &dyn temps_core::AuditOperation,
) {
    if let Err(error) = state.audit_service.create_audit_log(operation).await {
        error!(operation = %operation.operation_type(), %error, "Failed to write an audit log entry");
    }
}

/// The SNS endpoint for receipt notifications on this instance.
pub(crate) async fn webhook_url(state: &InboundAppState) -> Result<String, Problem> {
    let public = state
        .config_service
        .get_public_ingress_url()
        .await
        .map_err(|e| {
            error!(error = %e, "Failed to resolve the public ingress URL");
            temps_core::error_builder::internal_server_error()
                .title("Public URL Unavailable")
                .detail(format!("Could not resolve this instance's public URL: {e}"))
                .build()
        })?;
    Ok(inbound_webhook_url(&public))
}

/// Projects whose mail the caller may not see (team-based access).
pub(crate) async fn hidden_project_ids(
    state: &InboundAppState,
    auth: &temps_authz::AuthContext,
) -> Result<Vec<i32>, Problem> {
    if auth.bypasses_project_membership() {
        return Ok(Vec::new());
    }
    let (Some(checker), Some(user_id)) =
        (state.project_access_checker.as_ref(), auth.user_id_opt())
    else {
        return Ok(Vec::new());
    };
    let hidden = checker.hidden_project_ids(user_id).await.map_err(|e| {
        error!(user_id, error = %e, "Project visibility check failed while reading received email");
        temps_core::error_builder::internal_server_error()
            .title("Project Access Check Failed")
            .detail(format!(
                "Could not verify which projects' received email user {user_id} may read"
            ))
            .build()
    })?;
    Ok(hidden.unwrap_or_default())
}

pub(crate) fn total_pages(total: u64, page_size: u64) -> u64 {
    total.div_ceil(page_size.max(1))
}

/// Authenticated routes.
pub fn configure_routes() -> Router<Arc<InboundAppState>> {
    Router::new()
        .route(
            "/email-inbound/capability",
            get(domains::get_inbound_capability),
        )
        .route(
            "/email-inbound/setup/plan",
            post(domains::plan_inbound_setup),
        )
        .route(
            "/email-inbound/domains",
            get(domains::list_inbound_domains).post(domains::apply_inbound_setup),
        )
        .route(
            "/email-inbound/domains/{id}",
            get(domains::get_inbound_domain)
                .patch(domains::update_inbound_domain)
                .delete(domains::delete_inbound_domain),
        )
        .route(
            "/email-inbound/domains/{id}/recheck",
            post(domains::recheck_inbound_domain),
        )
        .route(
            "/email-inbound/domains/{id}/health",
            get(domains::get_inbound_health),
        )
        .route(
            "/email-inbound/domains/{id}/round-trip",
            post(domains::start_round_trip),
        )
        .route(
            "/email-inbound/domains/{id}/round-trip/{probe_id}",
            get(domains::get_round_trip),
        )
        .route(
            "/email-inbound/domains/{id}/unrouted",
            get(domains::list_unrouted_mail),
        )
        .route(
            "/email-inbound/domains/{id}/addresses",
            post(addresses::create_inbound_address),
        )
        .route(
            "/email-inbound/addresses",
            get(addresses::list_inbound_addresses),
        )
        .route(
            "/email-inbound/addresses/{id}",
            patch(addresses::update_inbound_address).delete(addresses::delete_inbound_address),
        )
        .route(
            "/email-inbound/messages",
            get(messages::list_inbound_messages),
        )
        .route("/email-inbound/stats", get(messages::get_inbound_stats))
        .route(
            "/email-inbound/messages/{id}",
            get(messages::get_inbound_message),
        )
        .route(
            "/email-inbound/messages/{id}/attachments/{attachment_id}",
            get(messages::download_inbound_attachment),
        )
}

/// Public routes: the SNS endpoint, authenticated by the SNS signature and
/// the topic being bound to a receiving domain.
pub fn configure_public_routes() -> Router<Arc<InboundAppState>> {
    Router::new().route("/t/webhook/ses-inbound", post(webhook::ses_inbound_webhook))
}

#[derive(OpenApi)]
#[openapi(
    paths(
        domains::get_inbound_capability,
        domains::plan_inbound_setup,
        domains::apply_inbound_setup,
        domains::list_inbound_domains,
        domains::get_inbound_domain,
        domains::update_inbound_domain,
        domains::delete_inbound_domain,
        domains::recheck_inbound_domain,
        domains::get_inbound_health,
        domains::start_round_trip,
        domains::get_round_trip,
        domains::list_unrouted_mail,
        addresses::create_inbound_address,
        addresses::list_inbound_addresses,
        addresses::update_inbound_address,
        addresses::delete_inbound_address,
        messages::list_inbound_messages,
        messages::get_inbound_stats,
        messages::get_inbound_message,
        messages::download_inbound_attachment,
        webhook::ses_inbound_webhook,
    ),
    components(schemas(
        types::InboundCapabilityResponse,
        types::InboundSetupPlanRequest,
        types::InboundSetupApplyRequest,
        types::UpdateInboundDomainRequest,
        types::PlannedChangeResponse,
        types::ReceiptRuleResponse,
        types::RuleSetPlanKind,
        types::RuleSetPlanResponse,
        types::MxRecordResponse,
        types::InboundSetupPlanResponse,
        types::ManualRuleResponse,
        types::InboundDomainResponse,
        types::InboundDomainListResponse,
        types::DeleteInboundDomainResponse,
        types::HealthStatus,
        types::HealthCheckResponse,
        types::HealthSectionResponse,
        types::InboundHealthResponse,
        types::RoundTripState,
        types::RoundTripResponse,
        types::CreateInboundAddressRequest,
        types::UpdateInboundAddressRequest,
        types::InboundAddressResponse,
        types::InboundAddressListResponse,
        types::InboundMessageSummaryResponse,
        types::InboundMessageListResponse,
        types::InboundVerdictFilter,
        types::InboundVerdictCountsResponse,
        types::InboundDailyCountResponse,
        types::InboundSenderCountResponse,
        types::InboundStatsResponse,
        types::InboundAttachmentResponse,
        types::InboundMessageResponse,
        types::UnroutedMailResponse,
        types::UnroutedMailListResponse,
    )),
    tags((name = "Email Inbound", description = "Receiving email through AWS SES"))
)]
pub struct InboundApiDoc;

#[cfg(test)]
mod tests;
