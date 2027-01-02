// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The fallback providers of a sending domain.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, post},
    Json, Router,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use temps_authz::{permission_guard, AuthContext, RequireAuth};
use temps_core::{
    detached_write::run_to_completion, problemdetails::Problem, AuditContext, RequestMetadata,
};
use tracing::error;
use utoipa::ToSchema;

use super::access::domain_authority;
use super::audit::{EmailDomainFallbackAudit, EmailDomainFallbackChange};
use super::domains::{domain_operation_problem, local_record_deleted};
use super::types::{AppState, DeleteDomainQuery, DnsRecordStatusResponse, EmailProviderTypeRoute};
use crate::errors::EmailError;
use crate::providers::EmailProviderType;
use crate::services::{AddFallbackRequest, FallbackDnsRecord, FallbackProvider};

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/email-domains/{id}/fallback-providers",
            get(list_fallback_providers)
                .post(add_fallback_provider)
                .put(order_fallback_providers),
        )
        .route(
            "/email-domains/{id}/fallback-providers/{provider_id}",
            delete(remove_fallback_provider),
        )
        .route(
            "/email-domains/{id}/fallback-providers/{provider_id}/verify",
            post(verify_fallback_provider),
        )
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AddFallbackProviderRequest {
    /// Email provider to try after the ones the domain already has
    pub provider_id: i32,
    /// The domain is already set up at this provider: look it up there instead
    /// of registering it
    #[serde(default)]
    pub existing: bool,
    /// The provider's id of that domain. Needed for Scaleway when `existing`
    /// is true
    #[schema(example = "12345678-1234-1234-1234-123456789012")]
    pub provider_identity_id: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct OrderFallbackProvidersRequest {
    /// Every fallback provider of the domain once, in the order to try them
    pub provider_ids: Vec<i32>,
}

/// A DNS record a fallback provider asks for.
#[derive(Debug, Serialize, ToSchema)]
pub struct FallbackDnsRecordResponse {
    #[schema(example = "TXT")]
    pub record_type: String,
    #[schema(example = "send.example.com")]
    pub name: String,
    #[schema(example = "v=spf1 include:amazonses.com ~all")]
    pub value: String,
    pub priority: Option<u16>,
    pub status: DnsRecordStatusResponse,
    /// What to do when another provider of the domain needs a different record
    /// at the same name
    pub note: Option<String>,
    /// The value to publish instead of `value`, covering both providers
    pub combined_value: Option<String>,
}

impl From<FallbackDnsRecord> for FallbackDnsRecordResponse {
    fn from(found: FallbackDnsRecord) -> Self {
        Self {
            record_type: found.record.record_type,
            name: found.record.name,
            value: found.record.value,
            priority: found.record.priority,
            status: found.record.status.into(),
            note: found.note,
            combined_value: found.combined_value,
        }
    }
}

/// A provider that sends a domain's email when the ones before it did not.
#[derive(Debug, Serialize, ToSchema)]
pub struct FallbackProviderResponse {
    pub domain_id: i32,
    pub provider_id: i32,
    #[schema(example = "Backup SES")]
    pub provider_name: String,
    pub provider_type: EmailProviderTypeRoute,
    /// An inactive provider is skipped
    pub provider_is_active: bool,
    /// Whether the domain is verified at this provider. It sends only when
    /// `verified`
    #[schema(example = "verified")]
    pub status: String,
    pub verification_error: Option<String>,
    #[schema(example = "2026-12-03T10:30:00Z")]
    pub last_verified_at: Option<String>,
    /// The DNS records this provider asks for, besides those of the others
    pub dns_records: Vec<FallbackDnsRecordResponse>,
    #[schema(example = "2026-12-03T10:30:00Z")]
    pub created_at: String,
}

impl TryFrom<FallbackProvider> for FallbackProviderResponse {
    type Error = EmailError;

    fn try_from(found: FallbackProvider) -> Result<Self, EmailError> {
        let FallbackProvider {
            fallback,
            provider,
            dns_records,
        } = found;
        Ok(Self {
            domain_id: fallback.domain_id,
            provider_id: provider.id,
            provider_type: EmailProviderType::from_str(&provider.provider_type)?.into(),
            provider_name: provider.name,
            provider_is_active: provider.is_active,
            status: fallback.status,
            verification_error: fallback.verification_error,
            last_verified_at: fallback.last_verified_at.map(iso_8601),
            dns_records: dns_records.into_iter().map(Into::into).collect(),
            created_at: iso_8601(fallback.created_at),
        })
    }
}

/// `at` with the `Z` suffix every response uses.
fn iso_8601(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn responses(found: Vec<FallbackProvider>) -> Result<Vec<FallbackProviderResponse>, EmailError> {
    found.into_iter().map(TryInto::try_into).collect()
}

async fn record(
    state: &AppState,
    auth: &AuthContext,
    metadata: &RequestMetadata,
    domain_id: i32,
    change: EmailDomainFallbackChange,
) {
    let audit = EmailDomainFallbackAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        domain_id,
        change,
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        error!(domain_id, %error, "Failed to audit a change of an email domain's fallback providers");
    }
}

/// List the fallback providers of an email domain
///
/// In the order they are tried when the domain's own provider does not send an
/// email, with the DNS records each asks for.
#[utoipa::path(
    tag = "Email Domains",
    get,
    path = "/email-domains/{id}/fallback-providers",
    params(("id" = i32, Path, description = "Domain ID")),
    responses(
        (status = 200, description = "Fallback providers, in order", body = Vec<FallbackProviderResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Domain not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_fallback_providers(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<Json<Vec<FallbackProviderResponse>>, Problem> {
    permission_guard!(auth, EmailDomainsRead);
    let found = state.domain_service.list_fallbacks(id).await?;
    Ok(Json(responses(found)?))
}

/// Add a fallback provider to an email domain
///
/// Registers the domain at the provider, which is then tried after the ones
/// the domain has, and only when they surely did not send the email. It sends
/// nothing until the domain is verified there.
#[utoipa::path(
    tag = "Email Domains",
    post,
    path = "/email-domains/{id}/fallback-providers",
    params(("id" = i32, Path, description = "Domain ID")),
    request_body = AddFallbackProviderRequest,
    responses(
        (status = 201, description = "Fallback provider added", body = FallbackProviderResponse),
        (status = 400, description = "The domain already has as many fallback providers as it can"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the provider cannot check who controls an existing domain and the caller is not an instance administrator"),
        (status = 404, description = "Domain or provider not found"),
        (status = 409, description = "The domain already uses this provider"),
        (status = 422, description = "The email provider rejected its credentials"),
        (status = 502, description = "Email provider unreachable"),
        (status = 504, description = "Email provider timed out"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn add_fallback_provider(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    axum::Extension(metadata): axum::Extension<RequestMetadata>,
    Path(id): Path<i32>,
    Json(request): Json<AddFallbackProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EmailDomainsWrite);
    let provider_id = request.provider_id;
    let request = AddFallbackRequest {
        provider_id,
        existing: request.existing,
        provider_identity_id: request.provider_identity_id,
    };
    let operation = format!("add fallback provider {provider_id} to email domain {id}");
    let added = run_to_completion(operation.clone(), async move {
        let added = state
            .domain_service
            .add_fallback(id, request, domain_authority(&auth))
            .await
            .map_err(|error| domain_operation_problem(&operation, error))?;
        let change = EmailDomainFallbackChange::Added { provider_id };
        record(&state, &auth, &metadata, id, change).await;
        Ok(FallbackProviderResponse::try_from(added)?)
    })
    .await?;
    Ok((StatusCode::CREATED, Json(added)))
}

/// Change the order of an email domain's fallback providers
#[utoipa::path(
    tag = "Email Domains",
    put,
    path = "/email-domains/{id}/fallback-providers",
    params(("id" = i32, Path, description = "Domain ID")),
    request_body = OrderFallbackProvidersRequest,
    responses(
        (status = 200, description = "Fallback providers, in the new order", body = Vec<FallbackProviderResponse>),
        (status = 400, description = "The list does not name each fallback provider once"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Domain not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn order_fallback_providers(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    axum::Extension(metadata): axum::Extension<RequestMetadata>,
    Path(id): Path<i32>,
    Json(request): Json<OrderFallbackProvidersRequest>,
) -> Result<Json<Vec<FallbackProviderResponse>>, Problem> {
    permission_guard!(auth, EmailDomainsWrite);
    let operation = format!("order the fallback providers of email domain {id}");
    run_to_completion(operation.clone(), async move {
        let ordered = state
            .domain_service
            .order_fallbacks(id, &request.provider_ids)
            .await
            .map_err(|error| domain_operation_problem(&operation, error))?;
        let change = EmailDomainFallbackChange::Ordered {
            provider_ids: request.provider_ids,
        };
        record(&state, &auth, &metadata, id, change).await;
        Ok(Json(responses(ordered)?))
    })
    .await
}

/// Verify an email domain at a fallback provider
///
/// Checks the DNS records the provider asks for. A domain at an SMTP provider,
/// which cannot check who controls it, is verified only for an instance
/// administrator.
#[utoipa::path(
    tag = "Email Domains",
    post,
    path = "/email-domains/{id}/fallback-providers/{provider_id}/verify",
    params(
        ("id" = i32, Path, description = "Domain ID"),
        ("provider_id" = i32, Path, description = "Fallback email provider ID")
    ),
    responses(
        (status = 200, description = "What the provider found", body = FallbackProviderResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the provider cannot check who controls the domain and the caller is not an instance administrator"),
        (status = 404, description = "Domain not found, or it does not use this provider as a fallback"),
        (status = 422, description = "The email provider rejected its credentials"),
        (status = 502, description = "Email provider unreachable"),
        (status = 504, description = "Email provider timed out"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn verify_fallback_provider(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    axum::Extension(metadata): axum::Extension<RequestMetadata>,
    Path((id, provider_id)): Path<(i32, i32)>,
) -> Result<Json<FallbackProviderResponse>, Problem> {
    permission_guard!(auth, EmailDomainsWrite);
    let operation = format!("verify email domain {id} at fallback provider {provider_id}");
    run_to_completion(operation.clone(), async move {
        let verified = state
            .domain_service
            .verify_fallback(id, provider_id, domain_authority(&auth))
            .await
            .map_err(|error| domain_operation_problem(&operation, error))?;
        let change = EmailDomainFallbackChange::Verified {
            provider_id,
            status: verified.fallback.status.clone(),
        };
        record(&state, &auth, &metadata, id, change).await;
        Ok(Json(verified.try_into()?))
    })
    .await
}

/// Remove a fallback provider from an email domain
///
/// The domain stays registered at the provider unless
/// `delete_from_provider=true`, which needs `email_domains:delete` too.
#[utoipa::path(
    tag = "Email Domains",
    delete,
    path = "/email-domains/{id}/fallback-providers/{provider_id}",
    params(
        ("id" = i32, Path, description = "Domain ID"),
        ("provider_id" = i32, Path, description = "Fallback email provider ID"),
        DeleteDomainQuery
    ),
    responses(
        (status = 204, description = "Fallback provider removed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Domain not found, or it does not use this provider as a fallback"),
        (status = 502, description = "Removed from Temps, but the domain could not be deleted at the provider"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn remove_fallback_provider(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    axum::Extension(metadata): axum::Extension<RequestMetadata>,
    Path((id, provider_id)): Path<(i32, i32)>,
    Query(query): Query<DeleteDomainQuery>,
) -> Result<StatusCode, Problem> {
    permission_guard!(auth, EmailDomainsWrite);
    // Others can send through the domain at the provider, outside Temps too.
    if query.delete_from_provider {
        permission_guard!(auth, EmailDomainsDelete);
    }
    let operation = format!("remove fallback provider {provider_id} from email domain {id}");
    run_to_completion(operation.clone(), async move {
        let removed = state
            .domain_service
            .remove_fallback(id, provider_id, query.delete_from_provider)
            .await;
        // Only a removal that happened is audited.
        if removed.as_ref().err().is_none_or(local_record_deleted) {
            let change = EmailDomainFallbackChange::Removed {
                provider_id,
                delete_from_provider: query.delete_from_provider,
            };
            record(&state, &auth, &metadata, id, change).await;
        }
        removed.map_err(|error| domain_operation_problem(&operation, error))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[cfg(test)]
mod tests;
