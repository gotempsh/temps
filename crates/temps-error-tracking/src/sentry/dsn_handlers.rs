// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_authz::{
    deny_deployment_token, permission_guard, project_access_guard, project_scope_guard, RequireAuth,
};
use temps_core::problemdetails::{self, Problem};
use temps_core::secret_string::SecretString;
use temps_core::{RequestMetadata, UtcDateTime};
use tracing::error;
use utoipa::{OpenApi, ToSchema};

use crate::handlers::audit::{
    AuditContext, DsnCreatedAudit, DsnForwardingUpdatedAudit, DsnRegeneratedAudit, DsnRevokedAudit,
};
use crate::sentry::forwarding::{
    DsnForwardingError, DsnForwardingService, ForwardTotals, ForwardingDsn, ForwardingSetting,
};
use crate::sentry::{DSNService, ProjectDSN, SentryIngesterError};

#[derive(OpenApi)]
#[openapi(
    paths(
        create_dsn,
        get_or_create_dsn,
        list_dsns,
        regenerate_dsn,
        revoke_dsn,
        get_dsn_forwarding,
        update_dsn_forwarding,
        list_forwarding_status,
    ),
    components(schemas(
        CreateDSNRequest,
        GetOrCreateDSNRequest,
        ProjectDSNResponse,
        RegenerateDSNRequest,
        DsnForwardingResponse,
        UpdateDsnForwardingRequest,
        ForwardingDsnResponse,
        ForwardingStatusResponse,
        ForwardTotals,
    )),
    tags(
        (name = "dsn", description = "DSN management endpoints")
    )
)]
pub struct DSNApiDoc;

#[derive(Clone)]
pub struct DSNAppState {
    pub dsn_service: Arc<DSNService>,
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    pub config_service: Arc<temps_config::ConfigService>,
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    /// A DSN's forwarding to another Sentry-compatible tracker.
    pub forwarding: Arc<DsnForwardingService>,
}

pub fn configure_dsn_routes() -> Router<Arc<DSNAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/dsns",
            post(create_dsn).get(list_dsns),
        )
        .route(
            "/projects/{project_id}/dsns/get-or-create",
            post(get_or_create_dsn),
        )
        .route(
            "/projects/{project_id}/dsns/{dsn_id}/regenerate",
            post(regenerate_dsn),
        )
        .route(
            "/projects/{project_id}/dsns/{dsn_id}/revoke",
            post(revoke_dsn),
        )
        .route(
            "/projects/{project_id}/dsns/{dsn_id}/forwarding",
            get(get_dsn_forwarding).put(update_dsn_forwarding),
        )
        .route(
            "/error-tracking/forwarding-status",
            get(list_forwarding_status),
        )
}

/// A DSN's forwarding to another Sentry-compatible tracker, so the team can
/// keep it running while they try Temps.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct DsnForwardingResponse {
    pub dsn_id: i32,
    /// Whether this DSN's envelopes are also sent to another DSN.
    pub enabled: bool,
    /// The target with its key masked: `https://***@host/<project id>`.
    pub target: Option<String>,
    pub target_host: Option<String>,
    /// When the counters below began: the server's start, or the last time
    /// the target was set or changed.
    #[schema(value_type = String, format = DateTime)]
    pub stats_since: chrono::DateTime<chrono::Utc>,
    /// Envelopes the target accepted since `stats_since`.
    pub forwarded: u64,
    /// Envelopes not forwarded because the forwarding queue was full.
    pub dropped: u64,
    /// Sends that failed or that the target refused.
    pub failed: u64,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_success_at: Option<chrono::DateTime<chrono::Utc>>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_error_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_error: Option<String>,
    /// Whether session replays are forwarded with the rest: false for a
    /// project that tracks visitors without cookies, which keeps no replay.
    pub replay_forwarded: bool,
}

impl From<ForwardingSetting> for DsnForwardingResponse {
    fn from(setting: ForwardingSetting) -> Self {
        Self {
            dsn_id: setting.dsn_id,
            enabled: setting.target.is_some(),
            target: setting.target,
            target_host: setting.host,
            stats_since: setting.status.since,
            replay_forwarded: setting.replay_forwarded,
            forwarded: setting.status.forwarded,
            dropped: setting.status.dropped,
            failed: setting.status.failed,
            last_success_at: setting.status.last_success_at,
            last_error_at: setting.status.last_error_at,
            last_error: setting.status.last_error,
        }
    }
}

/// One DSN that forwards to another tracker, with its project and counts.
#[derive(Debug, Serialize, ToSchema)]
pub struct ForwardingDsnResponse {
    pub project_id: i32,
    pub project_name: String,
    pub project_slug: String,
    pub dsn_id: i32,
    pub dsn_name: String,
    /// The target's host; `null` when the stored target cannot be read.
    pub target_host: Option<String>,
    /// When the counts began: the server's start, or the last time the
    /// target was set or changed.
    #[schema(value_type = String, format = DateTime)]
    pub stats_since: chrono::DateTime<chrono::Utc>,
    pub forwarded: u64,
    pub dropped: u64,
    pub failed: u64,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_success_at: Option<chrono::DateTime<chrono::Utc>>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_error_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_error: Option<String>,
}

impl From<ForwardingDsn> for ForwardingDsnResponse {
    fn from(dsn: ForwardingDsn) -> Self {
        Self {
            project_id: dsn.project_id,
            project_name: dsn.project_name,
            project_slug: dsn.project_slug,
            dsn_id: dsn.dsn_id,
            dsn_name: dsn.dsn_name,
            target_host: dsn.host,
            stats_since: dsn.status.since,
            forwarded: dsn.status.forwarded,
            dropped: dsn.status.dropped,
            failed: dsn.status.failed,
            last_success_at: dsn.status.last_success_at,
            last_error_at: dsn.status.last_error_at,
            last_error: dsn.status.last_error,
        }
    }
}

/// A page of the DSNs that forward, newest first, with every forwarding
/// DSN's counts added up.
#[derive(Debug, Serialize, ToSchema)]
pub struct ForwardingStatusResponse {
    pub data: Vec<ForwardingDsnResponse>,
    pub page: u64,
    pub page_size: u64,
    pub total_count: u64,
    pub totals: ForwardTotals,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ForwardingStatusQuery {
    /// Page number, from 1.
    #[serde(default = "default_page")]
    pub page: u64,
    /// DSNs per page, 1 to 100.
    #[serde(default = "default_page_size")]
    pub page_size: u64,
}

fn default_page() -> u64 {
    1
}

fn default_page_size() -> u64 {
    20
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateDsnForwardingRequest {
    /// The other tracker's DSN (`https://<key>@<host>/<project id>`), on a
    /// public host; `null` or empty stops forwarding. Its key is a
    /// credential for the other tracker, so it is never echoed back.
    pub forward_dsn: Option<SecretString>,
}

impl From<DsnForwardingError> for Problem {
    fn from(error: DsnForwardingError) -> Self {
        let detail = error.to_string();
        match error {
            DsnForwardingError::DsnNotFound { project_id, dsn_id } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("DSN Not Found")
                    .with_detail(detail)
                    .with_value("project_id", project_id)
                    .with_value("dsn_id", dsn_id)
            }
            DsnForwardingError::InvalidTarget { .. }
            | DsnForwardingError::UnreachableTarget { .. }
            | DsnForwardingError::SelfTarget { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Forward DSN")
                .with_detail(detail),
            DsnForwardingError::Encryption { dsn_id, .. } => {
                error!(dsn_id, error = %detail, "DSN forwarding encryption failed");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Forward DSN Unreadable")
                    .with_detail(format!(
                        "the stored forward DSN of DSN {dsn_id} cannot be read; set it again"
                    ))
            }
            DsnForwardingError::ListDatabase { page, .. } => {
                error!(page, error = %detail, "listing forwarding DSNs failed");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(format!("listing the forwarding DSNs (page {page}) failed"))
            }
            DsnForwardingError::Database { dsn_id, .. } => {
                error!(dsn_id, error = %detail, "DSN forwarding database error");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(format!(
                        "reading or writing the forwarding of DSN {dsn_id} failed"
                    ))
            }
        }
    }
}

/// Read a DSN's forwarding to another tracker
#[utoipa::path(
    get,
    path = "/projects/{project_id}/dsns/{dsn_id}/forwarding",
    tag = "dsn",
    operation_id = "getDsnForwarding",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("dsn_id" = i32, Path, description = "DSN ID")
    ),
    responses(
        (status = 200, description = "The forwarding, with its target masked", body = DsnForwardingResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "DSN not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_dsn_forwarding(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DSNAppState>>,
    Path((project_id, dsn_id)): Path<(i32, i32)>,
) -> Result<Json<DsnForwardingResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let setting = state.forwarding.get(project_id, dsn_id).await?;
    Ok(Json(setting.into()))
}

/// Every DSN that forwards to another tracker, with its counts
#[utoipa::path(
    get,
    path = "/error-tracking/forwarding-status",
    tag = "dsn",
    operation_id = "listForwardingStatus",
    params(ForwardingStatusQuery),
    responses(
        (status = 200, description = "A page of forwarding DSNs, newest first, with the totals", body = ForwardingStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "System read permission required"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn list_forwarding_status(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DSNAppState>>,
    Query(query): Query<ForwardingStatusQuery>,
) -> Result<Json<ForwardingStatusResponse>, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, SystemRead);
    let page = state
        .forwarding
        .list_forwarding(query.page, query.page_size)
        .await?;
    Ok(Json(ForwardingStatusResponse {
        data: page.items.into_iter().map(Into::into).collect(),
        page: page.page,
        page_size: page.page_size,
        total_count: page.total,
        totals: state.forwarding.totals(),
    }))
}

/// Keep sending a DSN's envelopes to another Sentry-compatible DSN, or stop
#[utoipa::path(
    put,
    path = "/projects/{project_id}/dsns/{dsn_id}/forwarding",
    tag = "dsn",
    operation_id = "updateDsnForwarding",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("dsn_id" = i32, Path, description = "DSN ID")
    ),
    request_body = UpdateDsnForwardingRequest,
    responses(
        (status = 200, description = "The saved forwarding, with its target masked", body = DsnForwardingResponse),
        (status = 400, description = "The forward DSN is malformed, private, unresolvable or this DSN itself"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "DSN not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn update_dsn_forwarding(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DSNAppState>>,
    Path((project_id, dsn_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateDsnForwardingRequest>,
) -> Result<Json<DsnForwardingResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let setting = state
        .forwarding
        .set(
            project_id,
            dsn_id,
            request.forward_dsn.as_ref().map(SecretString::expose),
        )
        .await?;
    let audit = DsnForwardingUpdatedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        dsn_id,
        enabled: setting.target.is_some(),
        target_host: setting.host.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            project_id,
            dsn_id, "Failed to create DSN forwarding audit log: {}", e
        );
    }
    Ok(Json(setting.into()))
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateDSNRequest {
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub name: Option<String>,
    pub base_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct GetOrCreateDSNRequest {
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub base_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RegenerateDSNRequest {
    pub base_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ProjectDSNResponse {
    pub id: i32,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub name: String,
    pub public_key: String,
    pub dsn: String,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: UtcDateTime,
    pub is_active: bool,
    pub event_count: i64,
}

impl From<ProjectDSN> for ProjectDSNResponse {
    fn from(dsn: ProjectDSN) -> Self {
        Self {
            id: dsn.id,
            project_id: dsn.project_id,
            environment_id: dsn.environment_id,
            deployment_id: dsn.deployment_id,
            name: dsn.name,
            public_key: dsn.public_key,
            dsn: dsn.dsn,
            created_at: dsn.created_at,
            is_active: dsn.is_active,
            event_count: dsn.event_count,
        }
    }
}

impl From<SentryIngesterError> for Problem {
    fn from(error: SentryIngesterError) -> Self {
        match error {
            SentryIngesterError::ProjectNotFound => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Project Not Found")
                .with_detail("The requested project does not exist"),
            SentryIngesterError::InvalidDSN => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("DSN Not Found")
                .with_detail("The requested DSN does not exist"),
            SentryIngesterError::Validation(msg) => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Validation Error")
                .with_detail(msg),
            SentryIngesterError::Database(e) => {
                error!("DSN database error: {}", e);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail("An internal error occurred")
            }
        }
    }
}

/// Create a new DSN for a project
#[utoipa::path(
    post,
    path = "/projects/{project_id}/dsns",
    params(
        ("project_id" = i32, Path, description = "Project ID")
    ),
    request_body = CreateDSNRequest,
    responses(
        (status = 201, description = "DSN created", body = ProjectDSNResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Project not found"),
    ),
    security(("bearer_auth" = []))
)]
async fn create_dsn(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DSNAppState>>,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateDSNRequest>,
) -> Result<(StatusCode, Json<ProjectDSNResponse>), Problem> {
    permission_guard!(auth, ErrorTrackingCreate);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // A DSN is embedded in applications and browser SDKs that report from
    // anywhere, so unless the caller names a base it uses the public ingress
    // URL (ADR-051), which defaults to the external URL.
    let base_url = match request.base_url {
        Some(url) => url,
        None => state
            .config_service
            .get_public_ingress_url()
            .await
            .map_err(|e| SentryIngesterError::Validation(format!("Config error: {}", e)))?,
    };

    let dsn = state
        .dsn_service
        .create_project_dsn(
            project_id,
            request.environment_id,
            request.deployment_id,
            request.name,
            &base_url,
        )
        .await?;

    record_dsn_created(&state, audit_context(&auth, &metadata), &dsn).await;

    Ok((StatusCode::CREATED, Json(dsn.into())))
}

/// Get or create DSN for a project/environment/deployment combination
#[utoipa::path(
    post,
    path = "/projects/{project_id}/dsns/get-or-create",
    params(
        ("project_id" = i32, Path, description = "Project ID")
    ),
    request_body = GetOrCreateDSNRequest,
    responses(
        (status = 200, description = "DSN retrieved or created", body = ProjectDSNResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Project not found"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_or_create_dsn(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DSNAppState>>,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<GetOrCreateDSNRequest>,
) -> Result<Json<ProjectDSNResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingCreate);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // A DSN is embedded in applications and browser SDKs that report from
    // anywhere, so unless the caller names a base it uses the public ingress
    // URL (ADR-051), which defaults to the external URL.
    let base_url = match request.base_url {
        Some(url) => url,
        None => state
            .config_service
            .get_public_ingress_url()
            .await
            .map_err(|e| SentryIngesterError::Validation(format!("Config error: {}", e)))?,
    };

    let (dsn, created) = state
        .dsn_service
        .get_or_create_project_dsn_reporting_creation(
            project_id,
            request.environment_id,
            request.deployment_id,
            &base_url,
        )
        .await?;

    // Returning an existing DSN is a read; only minting one is audited.
    if created {
        record_dsn_created(&state, audit_context(&auth, &metadata), &dsn).await;
    }

    Ok(Json(dsn.into()))
}

/// List all DSNs for a project
#[utoipa::path(
    get,
    path = "/projects/{project_id}/dsns",
    params(
        ("project_id" = i32, Path, description = "Project ID")
    ),
    responses(
        (status = 200, description = "List of DSNs", body = Vec<ProjectDSNResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
    ),
    security(("bearer_auth" = []))
)]
async fn list_dsns(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DSNAppState>>,
    Path(project_id): Path<i32>,
) -> Result<Json<Vec<ProjectDSNResponse>>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // DSNs use the public ingress URL (ADR-051), which defaults to the
    // external URL.
    let base_url = state
        .config_service
        .get_public_ingress_url()
        .await
        .map_err(|e| SentryIngesterError::Validation(format!("Config error: {}", e)))?;

    let dsns = state
        .dsn_service
        .list_project_dsns(project_id, &base_url)
        .await?;

    Ok(Json(dsns.into_iter().map(|d| d.into()).collect()))
}

/// Regenerate DSN keys (rotate keys)
#[utoipa::path(
    post,
    path = "/projects/{project_id}/dsns/{dsn_id}/regenerate",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("dsn_id" = i32, Path, description = "DSN ID")
    ),
    request_body = RegenerateDSNRequest,
    responses(
        (status = 200, description = "DSN keys regenerated", body = ProjectDSNResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "DSN not found"),
    ),
    security(("bearer_auth" = []))
)]
async fn regenerate_dsn(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DSNAppState>>,
    Path((project_id, dsn_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<RegenerateDSNRequest>,
) -> Result<Json<ProjectDSNResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingWrite);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // A DSN is embedded in applications and browser SDKs that report from
    // anywhere, so unless the caller names a base it uses the public ingress
    // URL (ADR-051), which defaults to the external URL.
    let base_url = match request.base_url {
        Some(url) => url,
        None => state
            .config_service
            .get_public_ingress_url()
            .await
            .map_err(|e| SentryIngesterError::Validation(format!("Config error: {}", e)))?,
    };

    let dsn = state
        .dsn_service
        .regenerate_project_dsn(dsn_id, project_id, &base_url)
        .await?;

    let audit = DsnRegeneratedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        dsn_id: dsn.id,
        environment_id: dsn.environment_id,
        deployment_id: dsn.deployment_id,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            project_id,
            dsn_id, "Failed to create DSN regeneration audit log: {}", e
        );
    }

    Ok(Json(dsn.into()))
}

/// Revoke (deactivate) a DSN
#[utoipa::path(
    post,
    path = "/projects/{project_id}/dsns/{dsn_id}/revoke",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("dsn_id" = i32, Path, description = "DSN ID")
    ),
    responses(
        (status = 204, description = "DSN revoked"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "DSN not found"),
    ),
    security(("bearer_auth" = []))
)]
async fn revoke_dsn(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DSNAppState>>,
    Path((project_id, dsn_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<StatusCode, Problem> {
    permission_guard!(auth, ErrorTrackingWrite);
    project_access_guard!(auth, project_id, state.project_access_checker);

    state.dsn_service.revoke_dsn(dsn_id, project_id).await?;

    let audit = DsnRevokedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        dsn_id,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            project_id,
            dsn_id, "Failed to create DSN revocation audit log: {}", e
        );
    }

    Ok(StatusCode::NO_CONTENT)
}

fn audit_context(auth: &temps_authz::AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

/// Audit the minting of a DSN. Records ids and scope only, never the key.
/// An audit failure is logged and does not fail the request.
async fn record_dsn_created(state: &DSNAppState, context: AuditContext, dsn: &ProjectDSN) {
    let audit = DsnCreatedAudit {
        context,
        project_id: dsn.project_id,
        dsn_id: dsn.id,
        environment_id: dsn.environment_id,
        deployment_id: dsn.deployment_id,
        name: dsn.name.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            project_id = dsn.project_id,
            dsn_id = dsn.id,
            "Failed to create DSN creation audit log: {}",
            e
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use chrono::Utc;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_authz::context::AuthContext;
    use temps_authz::permissions::Role;
    use temps_entities::users;

    // Regression tests for the unauthenticated-access finding: every DSN
    // management handler (create/get-or-create/list/regenerate/revoke) had
    // no `RequireAuth` extractor at all, so any caller who knew (or
    // guessed) an integer `project_id` could enumerate, rotate, or revoke
    // that project's Sentry-compatible DSN with zero credentials.

    struct NoopAuditLogger;

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for NoopAuditLogger {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::audit::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    fn test_state() -> Arc<DSNAppState> {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let server_config = Arc::new(
            temps_config::ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgres://test:test@localhost/test".to_string(),
                None,
                None,
            )
            .expect("failed to build test ServerConfig"),
        );
        let dsn_service = Arc::new(DSNService::new(db.clone()));
        Arc::new(DSNAppState {
            forwarding: forwarding_service(db.clone(), dsn_service.clone()),
            dsn_service,
            audit_service: Arc::new(NoopAuditLogger),
            config_service: Arc::new(temps_config::ConfigService::new(server_config, db)),
            project_access_checker: None,
        })
    }

    fn forwarding_service(
        db: Arc<sea_orm::DatabaseConnection>,
        dsn_service: Arc<DSNService>,
    ) -> Arc<DsnForwardingService> {
        Arc::new(DsnForwardingService::new(
            db.clone(),
            Arc::new(
                temps_core::EncryptionService::new(
                    "0000000000000000000000000000000000000000000000000000000000000000",
                )
                .expect("encryption"),
            ),
            dsn_service,
            Arc::new(crate::sentry::forwarding::EnvelopeForwarder::new().0),
            Arc::new(crate::sentry::forwarding::AcceptingTransport),
            Arc::new(temps_analytics::cookieless::CookielessIdentity::new(
                db.clone(),
                Arc::new(
                    temps_core::EncryptionService::new(
                        "0000000000000000000000000000000000000000000000000000000000000000",
                    )
                    .expect("encryption"),
                ),
            )),
        ))
    }

    fn test_user(id: i32) -> users::Model {
        let now = Utc::now();
        users::Model {
            id,
            name: "Test User".to_string(),
            email: format!("user{id}@example.com"),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn user_auth(role: Role) -> RequireAuth {
        RequireAuth(AuthContext::new_session(test_user(1), role))
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "203.0.113.9".to_string(),
            user_agent: "audit-test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://temps.test".to_string(),
            scheme: "https".to_string(),
            host: "temps.test".to_string(),
            is_secure: true,
        }
    }

    /// Audit logger that records every operation it receives.
    #[derive(Default)]
    struct RecordingAuditLogger {
        entries: std::sync::Mutex<Vec<(String, Option<i32>, serde_json::Value)>>,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::audit::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let payload: serde_json::Value = serde_json::from_str(&operation.serialize()?)
                .expect("audit operation serializes to valid JSON");
            self.entries
                .lock()
                .map_err(|_| {
                    temps_core::AuditError::write(
                        operation.operation_type(),
                        "recording audit logger lock poisoned",
                    )
                })?
                .push((operation.operation_type(), operation.user_id(), payload));
            Ok(())
        }
    }

    impl RecordingAuditLogger {
        fn ops(&self) -> Vec<String> {
            self.entries
                .lock()
                .expect("lock")
                .iter()
                .map(|(op, _, _)| op.clone())
                .collect()
        }
    }

    #[tokio::test]
    async fn forwarding_without_a_token_is_401_and_a_reader_cannot_change_it() {
        use tower::ServiceExt;
        let state = test_state();
        for method in ["GET", "PUT"] {
            let response = configure_dsn_routes()
                .with_state(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri("/projects/1/dsns/2/forwarding")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(r#"{"forward_dsn":null}"#))
                        .expect("request"),
                )
                .await
                .expect("the router answers");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
        }
        let response = configure_dsn_routes()
            .with_state(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/error-tracking/forwarding-status")
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("the router answers");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let not_admin = list_forwarding_status(
            user_auth(Role::Reader),
            State(state.clone()),
            Query(ForwardingStatusQuery {
                page: 1,
                page_size: 20,
            }),
        )
        .await
        .expect_err("the instance-wide list needs system read");
        assert_eq!(not_admin.status_code, StatusCode::FORBIDDEN);
        assert!(not_admin.body.contains_key("title"), "{:?}", not_admin.body);
        let refused = update_dsn_forwarding(
            user_auth(Role::Reader),
            State(state),
            Path((1, 2)),
            Extension(metadata()),
            Json(UpdateDsnForwardingRequest { forward_dsn: None }),
        )
        .await
        .expect_err("a reader cannot change forwarding");
        assert_eq!(refused.status_code, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn forwarding_is_saved_masked_audited_without_the_key_and_refused_as_problems() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping DSN forwarding handler test: {error}");
                return;
            }
            Err(error) => panic!("DSN forwarding handler test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let now = Utc::now();
        let project = temps_entities::projects::ActiveModel {
            name: Set("Forwarding Project".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(format!("forwarding-{}", uuid::Uuid::new_v4())),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(now),
            updated_at: Set(now),
            // Replay storage and forwarding need a stored visitor id; a new
            // project would otherwise start cookieless.
            analytics_identity_mode: Set(
                temps_entities::analytics_identity_mode::AnalyticsIdentityMode::Persistent,
            ),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let recorder = Arc::new(RecordingAuditLogger::default());
        let server_config = Arc::new(
            temps_config::ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgres://test:test@localhost/test".to_string(),
                None,
                None,
            )
            .expect("failed to build test ServerConfig"),
        );
        let dsn_service = Arc::new(DSNService::new(db.clone()));
        let dsn = dsn_service
            .create_project_dsn(project.id, None, None, None, "https://temps.test")
            .await
            .expect("dsn");
        let state = Arc::new(DSNAppState {
            forwarding: forwarding_service(db.clone(), dsn_service.clone()),
            dsn_service,
            audit_service: recorder.clone(),
            config_service: Arc::new(temps_config::ConfigService::new(server_config, db.clone())),
            project_access_checker: None,
        });
        let key = "fedcba9876543210fedcba9876543210";
        let update = |forward_dsn: Option<String>| {
            update_dsn_forwarding(
                user_auth(Role::Admin),
                State(state.clone()),
                Path((project.id, dsn.id)),
                Extension(metadata()),
                Json(UpdateDsnForwardingRequest {
                    forward_dsn: forward_dsn.map(SecretString::new),
                }),
            )
        };

        let Json(saved) = update(Some(format!("https://{key}@errors.example.com/42")))
            .await
            .expect("save");
        assert!(saved.enabled);
        assert_eq!(
            saved.target.as_deref(),
            Some("https://***@errors.example.com/42")
        );
        assert_eq!(saved.target_host.as_deref(), Some("errors.example.com"));
        assert!(saved.replay_forwarded);
        let body = serde_json::to_string(&saved).expect("json");
        assert!(!body.contains(key), "{body}");
        let shape: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert!(
            shape["stats_since"]
                .as_str()
                .is_some_and(|since| since.ends_with('Z')),
            "{body}"
        );
        assert_eq!(shape["replay_forwarded"], true);

        let Json(read) = get_dsn_forwarding(
            user_auth(Role::Reader),
            State(state.clone()),
            Path((project.id, dsn.id)),
        )
        .await
        .expect("a reader can read");
        assert_eq!(read.target, saved.target);

        let private = update(Some("https://k@10.1.2.3/1".into()))
            .await
            .expect_err("a private host");
        assert_eq!(private.status_code, StatusCode::BAD_REQUEST);
        assert!(private.body.contains_key("detail"), "{:?}", private.body);
        let missing = get_dsn_forwarding(
            user_auth(Role::Admin),
            State(state.clone()),
            Path((project.id, dsn.id + 1000)),
        )
        .await
        .expect_err("no such DSN");
        assert_eq!(missing.status_code, StatusCode::NOT_FOUND);
        assert_eq!(
            missing.body.get("dsn_id").and_then(|v| v.as_i64()),
            Some(i64::from(dsn.id + 1000))
        );

        // The instance-wide list has the forwarding DSN and not the other.
        state
            .dsn_service
            .create_project_dsn(project.id, None, None, None, "https://temps.test")
            .await
            .expect("a DSN that does not forward");
        let list = |page: u64, page_size: u64| {
            list_forwarding_status(
                user_auth(Role::Admin),
                State(state.clone()),
                Query(ForwardingStatusQuery { page, page_size }),
            )
        };
        let Json(forwarding) = list(1, 20).await.expect("list");
        assert_eq!(forwarding.total_count, 1);
        assert_eq!(forwarding.data.len(), 1);
        let row = &forwarding.data[0];
        assert_eq!((row.project_id, row.dsn_id), (project.id, dsn.id));
        assert_eq!(row.project_slug, project.slug);
        assert_eq!(row.target_host.as_deref(), Some("errors.example.com"));
        let body = serde_json::to_string(&forwarding).expect("json");
        assert!(!body.contains(key), "the key is never listed: {body}");
        let Json(capped) = list(0, 1000).await.expect("clamped");
        assert_eq!((capped.page, capped.page_size), (1, 100));
        let Json(past_end) = list(2, 20).await.expect("past the end");
        assert!(past_end.data.is_empty());
        assert_eq!(past_end.total_count, 1);

        let Json(cleared) = update(None).await.expect("clear");
        assert!(!cleared.enabled);
        let Json(none) = list(1, 20).await.expect("list");
        assert_eq!(none.total_count, 0, "a cleared DSN no longer forwards");

        let entries = recorder.entries.lock().expect("lock");
        let ops: Vec<&str> = entries.iter().map(|(op, _, _)| op.as_str()).collect();
        assert_eq!(ops, ["DSN_FORWARDING_UPDATED", "DSN_FORWARDING_UPDATED"]);
        assert_eq!(entries[0].2["enabled"], true);
        assert_eq!(entries[0].2["target_host"], "errors.example.com");
        assert!(
            !entries[0].2.to_string().contains(key),
            "the key is never audited"
        );
        assert_eq!(entries[1].2["enabled"], false);
    }

    /// Covers the whole DSN credential lifecycle against a real database:
    /// create, get-or-create (audited only when it mints), regenerate, and
    /// revoke each emit exactly one audit event carrying ids and never the
    /// key; a failed operation emits nothing.
    #[tokio::test]
    async fn dsn_lifecycle_emits_audit_events_without_the_key() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping DSN audit test: {error}");
                return;
            }
            Err(error) => panic!("DSN audit test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let now = Utc::now();
        let project = temps_entities::projects::ActiveModel {
            name: Set("DSN Audit Project".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(format!("dsn-audit-{}", uuid::Uuid::new_v4())),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let project_id = project.id;

        let recorder = Arc::new(RecordingAuditLogger::default());
        let server_config = Arc::new(
            temps_config::ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgres://test:test@localhost/test".to_string(),
                None,
                None,
            )
            .expect("failed to build test ServerConfig"),
        );
        let dsn_service = Arc::new(DSNService::new(db.clone()));
        let state = Arc::new(DSNAppState {
            forwarding: forwarding_service(db.clone(), dsn_service.clone()),
            dsn_service,
            audit_service: recorder.clone(),
            config_service: Arc::new(temps_config::ConfigService::new(server_config, db.clone())),
            project_access_checker: None,
        });
        let base_url = Some("https://temps.test".to_string());

        // create
        let (status, Json(created)) = create_dsn(
            user_auth(Role::Admin),
            State(state.clone()),
            Path(project_id),
            Extension(metadata()),
            Json(CreateDSNRequest {
                environment_id: None,
                deployment_id: None,
                name: Some("CI DSN".to_string()),
                base_url: base_url.clone(),
            }),
        )
        .await
        .expect("create succeeds");
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(recorder.ops(), ["DSN_CREATED"]);

        // get-or-create returns the existing (env=None, deployment=None) DSN:
        // a read, so no new audit event.
        let Json(existing) = get_or_create_dsn(
            user_auth(Role::Admin),
            State(state.clone()),
            Path(project_id),
            Extension(metadata()),
            Json(GetOrCreateDSNRequest {
                environment_id: None,
                deployment_id: None,
                base_url: base_url.clone(),
            }),
        )
        .await
        .expect("get-or-create succeeds");
        assert_eq!(existing.id, created.id);
        assert_eq!(
            recorder.ops(),
            ["DSN_CREATED"],
            "returning an existing DSN is not audited"
        );

        // regenerate
        let Json(rotated) = regenerate_dsn(
            user_auth(Role::Admin),
            State(state.clone()),
            Path((project_id, created.id)),
            Extension(metadata()),
            Json(RegenerateDSNRequest {
                base_url: base_url.clone(),
            }),
        )
        .await
        .expect("regenerate succeeds");
        assert_ne!(rotated.public_key, created.public_key);

        // revoke
        let status = revoke_dsn(
            user_auth(Role::Admin),
            State(state.clone()),
            Path((project_id, created.id)),
            Extension(metadata()),
        )
        .await
        .expect("revoke succeeds");
        assert_eq!(status, StatusCode::NO_CONTENT);

        // get-or-create after revocation mints a fresh DSN: audited.
        let Json(minted) = get_or_create_dsn(
            user_auth(Role::Admin),
            State(state.clone()),
            Path(project_id),
            Extension(metadata()),
            Json(GetOrCreateDSNRequest {
                environment_id: None,
                deployment_id: None,
                base_url,
            }),
        )
        .await
        .expect("get-or-create after revoke succeeds");
        assert_ne!(minted.id, created.id);

        // Revoking a DSN of another project fails and is not audited.
        let missing = revoke_dsn(
            user_auth(Role::Admin),
            State(state.clone()),
            Path((project_id + 10_000, created.id)),
            Extension(metadata()),
        )
        .await;
        assert!(missing.is_err(), "cross-project revoke must fail");

        let entries = recorder.entries.lock().expect("lock");
        let ops: Vec<&str> = entries.iter().map(|(op, _, _)| op.as_str()).collect();
        assert_eq!(
            ops,
            [
                "DSN_CREATED",
                "DSN_REGENERATED",
                "DSN_REVOKED",
                "DSN_CREATED"
            ]
        );
        for (op, user_id, payload) in entries.iter() {
            assert_eq!(*user_id, Some(1), "{op} records the acting user");
            assert_eq!(
                payload["project_id"], project_id,
                "{op} records the project"
            );
            assert!(payload["dsn_id"].is_i64(), "{op} records the DSN id");
            assert_eq!(payload["context"]["ip_address"], "203.0.113.9");
            let raw = payload.to_string();
            for key in [&created.public_key, &rotated.public_key, &minted.public_key] {
                assert!(!raw.contains(key.as_str()), "{op} audit leaked a DSN key");
            }
            assert!(payload.get("public_key").is_none());
            assert!(payload.get("dsn").is_none());
        }
        assert_eq!(entries[0].2["dsn_id"], created.id);
        assert_eq!(entries[0].2["name"], "CI DSN");
        assert_eq!(entries[1].2["dsn_id"], created.id);
        assert_eq!(entries[2].2["dsn_id"], created.id);
        assert_eq!(entries[3].2["dsn_id"], minted.id);
    }

    #[tokio::test]
    async fn list_dsns_rejects_reader_without_error_tracking_permission() {
        // `Role::ApiReader` holds no ErrorTracking* permissions, so this must
        // fail the `permission_guard!` check before ever touching the DB.
        let err = list_dsns(user_auth(Role::ApiReader), State(test_state()), Path(1))
            .await
            .expect_err("an ApiReader must not be able to list DSNs");
        assert_eq!(err.status_code, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn revoke_dsn_rejects_reader_without_error_tracking_permission() {
        let err = revoke_dsn(
            user_auth(Role::ApiReader),
            State(test_state()),
            Path((1, 1)),
            Extension(metadata()),
        )
        .await
        .expect_err("an ApiReader must not be able to revoke a DSN");
        assert_eq!(err.status_code, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn regenerate_dsn_rejects_reader_without_error_tracking_permission() {
        let err = regenerate_dsn(
            user_auth(Role::ApiReader),
            State(test_state()),
            Path((1, 1)),
            Extension(metadata()),
            Json(RegenerateDSNRequest { base_url: None }),
        )
        .await
        .expect_err("an ApiReader must not be able to regenerate a DSN");
        assert_eq!(err.status_code, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn create_dsn_rejects_reader_without_error_tracking_permission() {
        let err = create_dsn(
            user_auth(Role::ApiReader),
            State(test_state()),
            Path(1),
            Extension(metadata()),
            Json(CreateDSNRequest {
                environment_id: None,
                deployment_id: None,
                name: None,
                base_url: None,
            }),
        )
        .await
        .expect_err("an ApiReader must not be able to create a DSN");
        assert_eq!(err.status_code, StatusCode::FORBIDDEN);
    }

    /// Every route of this module: 401 without a credential, 403 (Problem
    /// Details) without error-tracking permission, for a reader on a write,
    /// and for a key scoped to another project.
    #[tokio::test]
    async fn every_project_forwarding_route_refuses_the_wrong_credential_with_problem_details() {
        use crate::handlers::guard_matrix::{
            expect_each, no_error_tracking_key, other_project_key, reader, Call,
        };
        use axum::http::StatusCode;
        let router = configure_dsn_routes().with_state(test_state());
        let read = || vec![Call::new("GET", "/projects/1/dsns/3/forwarding", r#"{}"#)];
        let write = || {
            vec![Call::new(
                "PUT",
                "/projects/1/dsns/3/forwarding",
                r#"{"forward_dsn":null}"#,
            )]
        };
        let all = || [read(), write()].concat();
        expect_each(&router, &all(), None, StatusCode::UNAUTHORIZED).await;
        expect_each(
            &router,
            &all(),
            Some(&no_error_tracking_key()),
            StatusCode::FORBIDDEN,
        )
        .await;
        // A reader may read, not change.
        expect_each(&router, &write(), Some(&reader()), StatusCode::FORBIDDEN).await;
        expect_each(
            &router,
            &all(),
            Some(&other_project_key(2)),
            StatusCode::FORBIDDEN,
        )
        .await;
    }

    /// The server-wide status: 401 without a credential, 403 (Problem
    /// Details) for a reader without system read, and for a key scoped to one
    /// project even when it holds system read: a scoped key reaches only its
    /// project's paths.
    #[tokio::test]
    async fn the_forwarding_status_refuses_the_wrong_credential_with_problem_details() {
        use crate::handlers::guard_matrix::{expect_each, other_project_key, reader, Call};
        use axum::http::StatusCode;
        let router = configure_dsn_routes().with_state(test_state());
        let calls = || vec![Call::new("GET", "/error-tracking/forwarding-status", "{}")];
        expect_each(&router, &calls(), None, StatusCode::UNAUTHORIZED).await;
        expect_each(&router, &calls(), Some(&reader()), StatusCode::FORBIDDEN).await;
        expect_each(
            &router,
            &calls(),
            Some(&other_project_key(2)),
            StatusCode::FORBIDDEN,
        )
        .await;
    }

    /// #2460: a DSN's `created_at` is ISO 8601 with a `Z`, as everywhere
    /// else in the API, not chrono's `2026-12-13 18:24:44.769296 UTC`.
    #[test]
    fn a_dsn_created_at_is_iso_8601_with_z() {
        use chrono::TimeZone;
        let created_at = Utc
            .with_ymd_and_hms(2026, 12, 13, 18, 24, 44)
            .single()
            .expect("valid time")
            + chrono::Duration::microseconds(769_296);
        let response = ProjectDSNResponse::from(ProjectDSN {
            id: 1,
            project_id: 2,
            environment_id: None,
            deployment_id: None,
            name: "default".to_string(),
            public_key: "public".to_string(),
            secret_key: "secret".to_string(),
            dsn: "https://public@errors.example.test/2".to_string(),
            created_at,
            is_active: true,
            event_count: 0,
            rate_limit_per_minute: None,
        });
        let json = serde_json::to_value(&response).expect("serialize");
        assert_eq!(json["created_at"], "2026-12-13T18:24:44.769296Z");
    }
}
