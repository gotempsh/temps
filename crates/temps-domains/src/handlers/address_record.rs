// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET`/`POST /domains/{domain_id}/address-record`: the A (or AAAA) record
//! an HTTP-01 challenge needs, planned and written through a configured DNS
//! provider. See [`crate::address_record`].

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_auth::{permission_guard, RequireAuth};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use temps_entities::domains;
use tracing::{error, info};
use utoipa::ToSchema;

use super::types::DomainAppState;
use crate::address_record::{AddressRecordCreated, AddressRecordError, AddressRecordPlan};

/// Create the address record.
#[derive(Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct CreateAddressRecordRequest {
    /// Proxy the record through the provider's CDN (Cloudflare's orange
    /// cloud). Defaults to DNS only, which HTTP-01 needs to reach this
    /// server directly.
    #[serde(default)]
    pub proxied: Option<bool>,
}

impl From<AddressRecordError> for Problem {
    fn from(error: AddressRecordError) -> Self {
        match error {
            error @ AddressRecordError::WildcardDomain { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .title("Wildcard Domain Has No HTTP-01 Address Record")
                    .detail(error.to_string())
                    .build()
            }
            error @ AddressRecordError::NoDnsProvider { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .title("No DNS Provider Configured")
                    .detail(error.to_string())
                    .value(
                        "setup_path",
                        crate::address_record::DNS_PROVIDERS_SETUP_PATH,
                    )
                    .build()
            }
            error @ AddressRecordError::NoManagedZone { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .title("No DNS Provider Manages This Zone")
                    .detail(error.to_string())
                    .value(
                        "setup_path",
                        crate::address_record::DNS_PROVIDERS_SETUP_PATH,
                    )
                    .build()
            }
            error @ AddressRecordError::ProviderCannotWrite { .. } => {
                ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .title("DNS Provider Cannot Write This Record")
                    .detail(error.to_string())
                    .build()
            }
            error @ AddressRecordError::PublicAddressUnknown { .. } => {
                ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
                    .title("Server Public Address Unknown")
                    .detail(error.to_string())
                    .build()
            }
            AddressRecordError::Dns(error) => Problem::from(error),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct AddressRecordAudit {
    context: AuditContext,
    action: &'static str,
    domain_id: i32,
    domain: String,
    record_type: Option<String>,
    value: Option<String>,
    proxied: Option<bool>,
    provider_id: Option<i32>,
    zone: Option<String>,
    error: Option<String>,
}

impl AuditOperation for AddressRecordAudit {
    fn operation_type(&self) -> String {
        self.action.to_string()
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

async fn find_domain(state: &DomainAppState, domain_id: i32) -> Result<domains::Model, Problem> {
    state
        .domain_service
        .get_domain_by_id(domain_id)
        .await?
        .ok_or_else(|| {
            ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("Domain Not Found")
                .detail(format!("Domain with ID {domain_id} not found"))
                .build()
        })
}

/// The address record a domain needs for HTTP-01, and whether a configured
/// DNS provider can create it (and if not, why).
#[utoipa::path(
    get,
    path = "/domains/{domain_id}/address-record",
    responses(
        (status = 200, description = "What Temps would write, or why it cannot", body = AddressRecordPlan),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Domain not found", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = temps_core::problemdetails::ProblemDetails)
    ),
    params(("domain_id" = i32, Path, description = "Domain ID")),
    tag = "Domains",
    security(("bearer_auth" = []))
)]
pub(crate) async fn get_address_record_plan(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DomainAppState>>,
    Path(domain_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsRead);
    permission_guard!(auth, DnsProvidersRead);

    let domain = find_domain(&state, domain_id).await?;
    let plan = state.address_records.plan(&domain).await?;
    Ok(Json(plan))
}

/// Create the domain's A (or AAAA) record, pointing at this server, through
/// the DNS provider that manages its zone. Never overwrites a record Temps
/// does not own, and never touches a name outside the provider's record
/// scope.
#[utoipa::path(
    post,
    path = "/domains/{domain_id}/address-record",
    request_body = CreateAddressRecordRequest,
    responses(
        (status = 200, description = "Record created (or already in place)", body = AddressRecordCreated),
        (status = 400, description = "No provider or zone, a wildcard domain, a name outside the provider's record scope, or a proxy the record cannot have", body = temps_core::problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Domain not found", body = temps_core::problemdetails::ProblemDetails),
        (status = 409, description = "A record Temps does not own exists at the name; the detail names it and its value", body = temps_core::problemdetails::ProblemDetails),
        (status = 502, description = "The DNS provider failed", body = temps_core::problemdetails::ProblemDetails),
        (status = 503, description = "The server's public address could not be detected", body = temps_core::problemdetails::ProblemDetails)
    ),
    params(("domain_id" = i32, Path, description = "Domain ID")),
    tag = "Domains",
    security(("bearer_auth" = []))
)]
pub(crate) async fn create_address_record(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DomainAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(domain_id): Path<i32>,
    Json(request): Json<CreateAddressRecordRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DomainsWrite);
    permission_guard!(auth, DnsProvidersWrite);

    let domain = find_domain(&state, domain_id).await?;
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };

    match state.address_records.create(&domain, request.proxied).await {
        Ok(created) => {
            info!(
                domain_id,
                domain = %created.name,
                record_type = %created.record_type,
                zone = %created.zone,
                provider_id = created.provider.id,
                proxied = created.proxied,
                "Created the HTTP-01 address record through the DNS provider"
            );
            audit(
                &state,
                AddressRecordAudit {
                    context,
                    action: "DOMAIN_ADDRESS_RECORD_CREATED",
                    domain_id,
                    domain: created.name.clone(),
                    record_type: Some(created.record_type.clone()),
                    value: Some(created.value.clone()),
                    proxied: Some(created.proxied),
                    provider_id: Some(created.provider.id),
                    zone: Some(created.zone.clone()),
                    error: None,
                },
            )
            .await;
            Ok(Json(created))
        }
        Err(failure) => {
            error!(
                domain_id,
                domain = %domain.domain,
                "Could not create the HTTP-01 address record: {failure}"
            );
            audit(
                &state,
                AddressRecordAudit {
                    context,
                    action: "DOMAIN_ADDRESS_RECORD_CREATE_FAILED",
                    domain_id,
                    domain: domain.domain.clone(),
                    record_type: None,
                    value: None,
                    proxied: request.proxied,
                    provider_id: None,
                    zone: None,
                    error: Some(failure.to_string()),
                },
            )
            .await;
            Err(failure.into())
        }
    }
}

/// A failed audit write is logged; the operation's outcome stands.
async fn audit(state: &DomainAppState, entry: AddressRecordAudit) {
    if let Err(error) = state.audit_service.create_audit_log(&entry).await {
        error!(
            domain_id = entry.domain_id,
            "Failed to write the {} audit log: {error}", entry.action
        );
    }
}

pub(crate) fn routes() -> Router<Arc<DomainAppState>> {
    Router::new().route(
        "/domains/{domain_id}/address-record",
        get(get_address_record_plan).post(create_address_record),
    )
}
