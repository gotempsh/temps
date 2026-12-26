// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP handlers for KV operations

use std::sync::Arc;

use axum::{
    extract::{Extension, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, patch, post},
    Json, Router,
};
use std::collections::HashMap;
use temps_authz::{permission_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::RequestMetadata;
use temps_providers::externalsvc::{ExternalService, ServiceType};
use temps_providers::managed_names::{
    enable_failure_problem, get_managed_service, ManagedContainerNameSettings, ManagedServiceKind,
    UpdateManagedContainerName,
};
use temps_providers::{
    CreateExternalServiceRequest, ExternalServiceError, UpdateExternalServiceRequest,
};
use tracing::{error, info};
use utoipa::OpenApi;

use super::audit::{
    AuditContext, KvServiceDisabledAudit, KvServiceEnabledAudit, KvServiceSettingsUpdatedAudit,
    KvServiceUpdatedAudit,
};

use super::types::*;
use crate::services::SetOptions;

/// OpenAPI documentation for KV endpoints
#[derive(OpenApi)]
#[openapi(
    paths(
        kv_get,
        kv_set,
        kv_del,
        kv_incr,
        kv_expire,
        kv_ttl,
        kv_keys,
        kv_status,
        kv_enable,
        kv_update,
        kv_disable,
        kv_get_settings,
        kv_update_settings,
    ),
    components(
        schemas(
            GetRequest,
            GetResponse,
            SetRequest,
            SetResponse,
            DelRequest,
            DelResponse,
            IncrRequest,
            IncrResponse,
            ExpireRequest,
            ExpireResponse,
            TtlRequest,
            TtlResponse,
            KeysRequest,
            KeysResponse,
            KvStatusResponse,
            EnableKvRequest,
            EnableKvResponse,
            UpdateKvRequest,
            UpdateKvResponse,
            DisableKvResponse,
            ManagedContainerNameSettings,
            UpdateManagedContainerName,
        )
    ),
    tags(
        (name = "KV Store", description = "Key-Value storage operations"),
        (name = "KV Management", description = "KV service management operations")
    )
)]
pub struct KvApiDoc;

/// Configure KV routes
pub fn configure_routes() -> Router<Arc<KvAppState>> {
    Router::new()
        // Data operations
        .route("/kv/get", post(kv_get))
        .route("/kv/set", post(kv_set))
        .route("/kv/del", post(kv_del))
        .route("/kv/incr", post(kv_incr))
        .route("/kv/expire", post(kv_expire))
        .route("/kv/ttl", post(kv_ttl))
        .route("/kv/keys", post(kv_keys))
        // Management operations
        .route("/kv/status", get(kv_status))
        .route("/kv/enable", post(kv_enable))
        .route("/kv/update", patch(kv_update))
        .route("/kv/disable", delete(kv_disable))
        .route(
            "/kv/settings",
            get(kv_get_settings).patch(kv_update_settings),
        )
}

/// The name of this instance's KV service: the one that already exists, else
/// the saved or per-instance default (see `temps_providers::managed_names`).
async fn kv_service_name(state: &KvAppState) -> Result<String, Problem> {
    Ok(state
        .managed_names
        .resolve(ManagedServiceKind::Kv)
        .await?
        .service_name)
}

/// Get a value by key
#[utoipa::path(
    tag = "KV Store",
    post,
    path = "/kv/get",
    request_body = GetRequest,
    responses(
        (status = 200, description = "Value retrieved", body = GetResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_get(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Json(request): Json<GetRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, KvRead);

    let project_id =
        extract_project_id(&auth, request.project_id, &state.project_access_checker).await?;
    project_scope_guard!(auth, project_id);

    let value = state.kv_service.get(project_id, &request.key).await?;

    Ok(Json(GetResponse::from(value)))
}

/// Set a value with optional expiration
#[utoipa::path(
    tag = "KV Store",
    post,
    path = "/kv/set",
    request_body = SetRequest,
    responses(
        (status = 200, description = "Value set, or `result: null` when an NX/XX condition did not hold", body = SetResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_set(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Json(request): Json<SetRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, KvWrite);

    let project_id =
        extract_project_id(&auth, request.project_id, &state.project_access_checker).await?;
    project_scope_guard!(auth, project_id);

    info!(
        "KV SET request: key={}, project_id={}",
        request.key, project_id
    );

    let options = SetOptions {
        ex: request.ex,
        px: request.px,
        nx: request.nx,
        xx: request.xx,
    };

    match state
        .kv_service
        .set(project_id, &request.key, request.value, options)
        .await
    {
        Ok(written) => {
            info!(
                "KV SET {}: key={}, project_id={}",
                if written {
                    "success"
                } else {
                    "condition not met"
                },
                request.key,
                project_id
            );
            Ok(Json(SetResponse::from_written(written)))
        }
        Err(e) => {
            error!("KV SET failed: key={}, error={}", request.key, e);
            Err(e.into())
        }
    }
}

/// Delete one or more keys
#[utoipa::path(
    tag = "KV Store",
    post,
    path = "/kv/del",
    request_body = DelRequest,
    responses(
        (status = 200, description = "Keys deleted", body = DelResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_del(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Json(request): Json<DelRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, KvDelete);

    let project_id =
        extract_project_id(&auth, request.project_id, &state.project_access_checker).await?;
    project_scope_guard!(auth, project_id);

    let deleted = state.kv_service.del(project_id, request.keys).await?;

    Ok(Json(DelResponse { deleted }))
}

/// Increment a numeric value
#[utoipa::path(
    tag = "KV Store",
    post,
    path = "/kv/incr",
    request_body = IncrRequest,
    responses(
        (status = 200, description = "Value incremented", body = IncrResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_incr(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Json(request): Json<IncrRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, KvWrite);

    let project_id =
        extract_project_id(&auth, request.project_id, &state.project_access_checker).await?;
    project_scope_guard!(auth, project_id);

    let value = match request.amount {
        Some(amount) if amount != 1 => {
            state
                .kv_service
                .incrby(project_id, &request.key, amount)
                .await?
        }
        _ => state.kv_service.incr(project_id, &request.key).await?,
    };

    Ok(Json(IncrResponse { value }))
}

/// Set expiration on a key
#[utoipa::path(
    tag = "KV Store",
    post,
    path = "/kv/expire",
    request_body = ExpireRequest,
    responses(
        (status = 200, description = "Expiration set", body = ExpireResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_expire(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Json(request): Json<ExpireRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, KvWrite);

    let project_id =
        extract_project_id(&auth, request.project_id, &state.project_access_checker).await?;
    project_scope_guard!(auth, project_id);

    let success = state
        .kv_service
        .expire(project_id, &request.key, request.seconds)
        .await?;

    Ok(Json(ExpireResponse { success }))
}

/// Get time-to-live for a key
#[utoipa::path(
    tag = "KV Store",
    post,
    path = "/kv/ttl",
    request_body = TtlRequest,
    responses(
        (status = 200, description = "TTL retrieved", body = TtlResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_ttl(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Json(request): Json<TtlRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, KvRead);

    let project_id =
        extract_project_id(&auth, request.project_id, &state.project_access_checker).await?;
    project_scope_guard!(auth, project_id);

    let ttl = state.kv_service.ttl(project_id, &request.key).await?;

    Ok(Json(TtlResponse { ttl }))
}

/// Get keys matching a pattern
#[utoipa::path(
    tag = "KV Store",
    post,
    path = "/kv/keys",
    request_body = KeysRequest,
    responses(
        (status = 200, description = "Keys retrieved", body = KeysResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_keys(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Json(request): Json<KeysRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, KvRead);

    let project_id =
        extract_project_id(&auth, request.project_id, &state.project_access_checker).await?;
    project_scope_guard!(auth, project_id);

    let keys = state.kv_service.keys(project_id, &request.pattern).await?;

    Ok(Json(KeysResponse { keys }))
}

/// Extract project_id from request body or authentication context
///
/// Priority:
/// 1. Deployment tokens: Use project_id from token (request body ignored for security)
/// 2. API keys/sessions: Use project_id from request body (required)
async fn extract_project_id(
    auth: &temps_authz::AuthContext,
    request_project_id: Option<i32>,
    project_access_checker: &Option<Arc<dyn temps_core::ProjectAccessChecker>>,
) -> Result<i32, Problem> {
    // For deployment tokens, always use the token's project_id (security: prevent access to other projects)
    if let Some(token_project_id) = auth.project_id() {
        return Ok(token_project_id);
    }

    // For API keys and sessions, require project_id in the request body
    let project_id = request_project_id.ok_or_else(|| {
        temps_core::problemdetails::new(axum::http::StatusCode::BAD_REQUEST)
            .with_title("Project ID Required")
            .with_detail(
                "The 'project_id' field is required in the request body for API key or session authentication",
            )
    })?;

    // Confine session/API-key callers to projects they may access. Without this
    // the client-supplied project_id was trusted verbatim, allowing cross-tenant
    // reads/writes of another project's KV entries. No-op in plain OSS (no
    // checker registered); enforced when a team-access plugin is present.
    temps_authz::project_access_guard!(auth, project_id, project_access_checker);

    Ok(project_id)
}

// =============================================================================
// Management Handlers
// =============================================================================

/// Get KV service status
#[utoipa::path(
    tag = "KV Management",
    get,
    path = "/kv/status",
    responses(
        (status = 200, description = "KV service status", body = KvStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_status(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
) -> Result<impl IntoResponse, Problem> {
    // Status check requires SystemRead permission
    permission_guard!(auth, SystemRead);

    // This is the endpoint the console uses to onboard the feature, so an
    // unreadable container-name setting degrades to "not enabled" instead of
    // failing the whole status check.
    let service_name = match state.managed_names.resolve(ManagedServiceKind::Kv).await {
        Ok(resolved) => resolved.service_name,
        Err(error) => {
            tracing::warn!("KV status could not resolve its service name: {}", error);
            return Ok(Json(KvStatusResponse {
                enabled: false,
                healthy: false,
                version: None,
                docker_image: None,
            }));
        }
    };

    // Check if the service exists in the database via ExternalServiceManager
    let service_result = get_managed_service(
        &state.external_service_manager,
        ManagedServiceKind::Kv,
        &service_name,
    )
    .await;

    match service_result {
        Ok(service) => {
            // Service exists in database, get full details
            let details = state
                .external_service_manager
                .get_service_details(service.id)
                .await
                .ok();

            // Check service status
            let is_running = service.status == "running";
            let is_stopped = service.status == "stopped";

            // Service is enabled if it exists and is not stopped
            let enabled = !is_stopped;
            let healthy = is_running;

            // Get docker_image from parameters
            let docker_image = details
                .as_ref()
                .and_then(|d| d.current_parameters.as_ref())
                .and_then(|p| p.get("docker_image").cloned())
                .and_then(|v| v.as_str().map(String::from));

            // Extract version from docker_image tag (e.g., "ghcr.io/gotempsh/redis-walg:8-trixie" -> "8-trixie")
            // This ensures the version always matches the actual docker image being used
            let version = docker_image
                .as_ref()
                .and_then(|img| img.split(':').nth(1))
                .map(String::from)
                .or_else(|| Some("8-alpine".to_string()));

            Ok(Json(KvStatusResponse {
                enabled,
                healthy,
                version,
                docker_image,
            }))
        }
        Err(_) => {
            // Service not found in database - not enabled
            Ok(Json(KvStatusResponse {
                enabled: false,
                healthy: false,
                version: None,
                docker_image: None,
            }))
        }
    }
}

/// Enable KV service
#[utoipa::path(
    tag = "KV Management",
    post,
    path = "/kv/enable",
    request_body = EnableKvRequest,
    responses(
        (status = 200, description = "KV service enabled", body = EnableKvResponse),
        (status = 401, description = "Unauthorized"),
        (status = 409, description = "The KV container name is already taken on this Docker host by something that is not this instance's KV service. Set a unique kv.container_name via PATCH /kv/settings", body = temps_core::ProblemDetails),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_enable(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<EnableKvRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Enable requires SystemAdmin permission
    permission_guard!(auth, SystemAdmin);

    info!("Enabling KV service with config: {:?}", request);

    // A container-name change must not land between resolving the name below
    // and creating the service under it.
    let _naming = state.managed_names.lock_naming().await;

    // What this instance calls its KV service. The plugin built its engine at
    // startup; point it at the name resolved now (the operator may have chosen
    // another container name since) before anything creates or starts a
    // container.
    let resolved_name = state.managed_names.resolve(ManagedServiceKind::Kv).await?;
    state
        .redis_service
        .set_instance_name(resolved_name.service_name.clone());

    // Check if the service already exists (might be stopped)
    let existing_service = get_managed_service(
        &state.external_service_manager,
        ManagedServiceKind::Kv,
        &resolved_name.service_name,
    )
    .await
    .ok();

    let service_info = if let Some(existing) = existing_service {
        // Service exists - start it (will be a no-op if already running)
        info!(
            "KV service exists with status '{}', ensuring it's running...",
            existing.status
        );

        // Initialize the plugin's RedisService from the stored config, and
        // write the engine's inferred parameters back to the row. This is
        // necessary because the plugin skips initialization when the service
        // was stopped; going through the manager also keeps the stored port
        // — which `health_probe` reads — matching the live container.
        info!(
            "Initializing RedisService from stored config (service_id: {})...",
            existing.id
        );

        if let Err(e) = state
            .external_service_manager
            .initialize_plugin_service(existing.id, state.redis_service.as_ref())
            .await
        {
            error!("Failed to initialize RedisService: {}", e);
            return Err(
                temps_core::problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Failed to Enable KV Service")
                    .with_detail(format!("Could not initialize Redis service: {}", e)),
            );
        }

        info!("RedisService initialized, starting container...");

        // Start the container through the plugin's RedisService
        if let Err(e) = state.redis_service.start().await {
            // Log but continue - container might already be running
            info!(
                "Redis container start returned: {} (may already be running)",
                e
            );
        }

        // Start via ExternalServiceManager to update DB status
        state
            .external_service_manager
            .start_service(existing.id)
            .await
            .map_err(|e| {
                error!("Failed to update KV service status in database: {}", e);
                temps_core::problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Failed to Enable KV Service")
                    .with_detail(format!("Could not start KV service: {}", e))
            })?
    } else {
        // Service doesn't exist, create it
        info!("KV service doesn't exist, creating new service...");

        // Build parameters for Redis service creation
        let mut parameters: HashMap<String, serde_json::Value> = HashMap::new();
        if let Some(docker_image) = &request.docker_image {
            parameters.insert("docker_image".to_string(), serde_json::json!(docker_image));
        }
        if let Some(max_memory) = &request.max_memory {
            parameters.insert("max_memory".to_string(), serde_json::json!(max_memory));
        }
        parameters.insert(
            "persistence".to_string(),
            serde_json::json!(request.persistence),
        );

        // Extract version from docker_image (e.g., "ghcr.io/gotempsh/redis-walg:8-trixie" -> "8-trixie")
        let version = parameters
            .get("docker_image")
            .and_then(|v| v.as_str())
            .and_then(|img| img.split(':').nth(1))
            .map(String::from)
            .or_else(|| Some("8-alpine".to_string())); // Default Redis version

        // Create service request for ExternalServiceManager
        let create_request = CreateExternalServiceRequest {
            name: resolved_name.service_name.clone(),
            service_type: ServiceType::Redis,
            version,
            parameters,
            node_id: None,
            topology: "standalone".to_string(),
            members: Vec::new(),
        };

        // Create the service through ExternalServiceManager
        // This creates the database record AND initializes/starts the container
        let created = state
            .external_service_manager
            .create_service(create_request)
            .await
            .map_err(|e| {
                error!(
                    "Failed to create KV service '{}': {}",
                    resolved_name.service_name, e
                );
                enable_failure_problem(ManagedServiceKind::Kv, &e)
            })?;

        // `create_service` builds its own service instance to start the
        // container; the plugin's `redis_service` — the one every KV get and
        // set goes through — is still unconfigured. Without this the branch
        // above returns "enabled successfully" and then every KV request
        // fails until the server is restarted and the plugin initializes
        // itself on boot.
        state
            .external_service_manager
            .initialize_plugin_service(created.id, state.redis_service.as_ref())
            .await
            .map_err(|e| {
                error!("Failed to initialize RedisService after create: {}", e);
                temps_core::problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Failed to Enable KV Service")
                    .with_detail(format!("Could not initialize Redis service: {}", e))
            })?;

        created
    };

    // Get status from the service
    let healthy = service_info.status == "running";
    let version = service_info.version.clone();

    // Get docker image from service details
    let docker_image = state
        .external_service_manager
        .get_service_details(service_info.id)
        .await
        .ok()
        .and_then(|details| details.current_parameters)
        .and_then(|p| p.get("docker_image").cloned())
        .and_then(|v| v.as_str().map(String::from));

    // Create audit log
    let audit = KvServiceEnabledAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_name: service_info.name.clone(),
        docker_image: docker_image.clone(),
        version: version.clone(),
    };

    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(Json(EnableKvResponse {
        success: true,
        message: "KV service enabled successfully".to_string(),
        status: KvStatusResponse {
            enabled: true,
            healthy,
            version,
            docker_image,
        },
    }))
}

/// The response for an update the service manager did not carry out.
fn update_problem(error: &ExternalServiceError) -> Problem {
    error!("Failed to update KV service: {}", error);
    // Refused with nothing changed: its own status and explanation.
    if matches!(error, ExternalServiceError::WorkerContainerFixed { .. }) {
        return temps_core::problemdetails::new(StatusCode::CONFLICT)
            .with_title("Change Needs A New Container")
            .with_detail(error.to_string());
    }
    temps_core::problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
        .with_title("Failed to Update KV Service")
        .with_detail(format!("Could not update Redis service: {}", error))
}

/// Update KV service configuration
#[utoipa::path(
    tag = "KV Management",
    patch,
    path = "/kv/update",
    request_body = UpdateKvRequest,
    responses(
        (status = 200, description = "KV service updated", body = UpdateKvResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "KV service not enabled"),
        (status = 409, description = "The service runs on a worker node and the change needs a new container; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_update(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateKvRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Update requires SystemAdmin permission
    permission_guard!(auth, SystemAdmin);

    info!("Updating KV service with config: {:?}", request);

    // Get existing service
    let service = get_managed_service(
        &state.external_service_manager,
        ManagedServiceKind::Kv,
        &kv_service_name(&state).await?,
    )
    .await
    .map_err(|_| {
        temps_core::problemdetails::new(StatusCode::NOT_FOUND)
            .with_title("KV Service Not Found")
            .with_detail("KV service is not enabled. Enable it first before updating.")
    })?;

    // Get current details for audit log
    let current_details = state
        .external_service_manager
        .get_service_details(service.id)
        .await
        .ok();

    let old_docker_image = current_details
        .as_ref()
        .and_then(|d| d.current_parameters.as_ref())
        .and_then(|p| p.get("docker_image").cloned())
        .and_then(|v| v.as_str().map(String::from));

    let old_version = current_details
        .as_ref()
        .and_then(|d| d.service.version.clone());

    // Build parameters for update
    let mut parameters: HashMap<String, serde_json::Value> = HashMap::new();
    if let Some(docker_image) = &request.docker_image {
        parameters.insert("docker_image".to_string(), serde_json::json!(docker_image));
    }

    // Extract version from docker_image
    let new_version = request
        .docker_image
        .as_ref()
        .and_then(|img| img.split(':').nth(1))
        .map(String::from);

    // Build update request
    let update_request = UpdateExternalServiceRequest {
        name: None,
        parameters,
        docker_image: request.docker_image.clone(),
    };

    // Update the service
    let updated_service = state
        .external_service_manager
        .update_service(service.id, update_request)
        .await
        .map_err(|e| update_problem(&e))?;

    // Get updated docker image from service details
    let new_docker_image = state
        .external_service_manager
        .get_service_details(updated_service.id)
        .await
        .ok()
        .and_then(|details| details.current_parameters)
        .and_then(|p| p.get("docker_image").cloned())
        .and_then(|v| v.as_str().map(String::from));

    // Create audit log
    let audit = KvServiceUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_name: service.name.clone(),
        old_docker_image,
        new_docker_image: new_docker_image.clone(),
        old_version,
        new_version: new_version.clone(),
    };

    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    let healthy = updated_service.status == "running";

    Ok(Json(UpdateKvResponse {
        success: true,
        message:
            "KV service updated successfully. Restart may be required for changes to take effect."
                .to_string(),
        status: KvStatusResponse {
            enabled: true,
            healthy,
            version: new_version,
            docker_image: new_docker_image,
        },
    }))
}

/// Disable KV service
#[utoipa::path(
    tag = "KV Management",
    delete,
    path = "/kv/disable",
    responses(
        (status = 200, description = "KV service disabled", body = DisableKvResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "KV service not enabled"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_disable(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    // Disable requires SystemAdmin permission
    permission_guard!(auth, SystemAdmin);

    info!("Disabling KV service");

    // Get the service record
    let service = get_managed_service(
        &state.external_service_manager,
        ManagedServiceKind::Kv,
        &kv_service_name(&state).await?,
    )
    .await
    .map_err(|_| {
        temps_core::problemdetails::new(StatusCode::NOT_FOUND)
            .with_title("KV Service Not Found")
            .with_detail("KV service is not enabled")
    })?;

    // Stop the service through external_service_manager (stops container + updates DB status)
    state
        .external_service_manager
        .stop_service(service.id)
        .await
        .map_err(|e| {
            error!("Failed to stop KV service: {}", e);
            temps_core::problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Failed to Disable KV Service")
                .with_detail(format!("Could not stop KV service: {}", e))
        })?;

    // Create audit log
    let audit = KvServiceDisabledAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_name: service.name.clone(),
    };

    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(Json(DisableKvResponse {
        success: true,
        message: "KV service disabled successfully".to_string(),
    }))
}

/// Get the KV container-name setting
///
/// Returns the Docker container the KV service runs in on this instance, the
/// default an empty setting resolves to, and whether the name can still be
/// changed (it cannot once the service exists).
#[utoipa::path(
    tag = "KV Management",
    get,
    path = "/kv/settings",
    responses(
        (status = 200, description = "KV container-name settings", body = ManagedContainerNameSettings),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_get_settings(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemRead);

    let resolved = state.managed_names.resolve(ManagedServiceKind::Kv).await?;
    Ok(Json(ManagedContainerNameSettings::from(&resolved)))
}

/// Set the KV container name
///
/// Several Temps instances sharing one Docker daemon each need their own KV
/// container. The default is already unique per instance; set a name here to
/// choose it yourself. Must start with `redis-`; an empty value restores the
/// default. Refused with 409 while the KV service exists: renaming its
/// container would orphan the data, so delete the service first.
#[utoipa::path(
    tag = "KV Management",
    patch,
    path = "/kv/settings",
    request_body = UpdateManagedContainerName,
    responses(
        (status = 200, description = "Container name saved", body = ManagedContainerNameSettings),
        (status = 400, description = "The container name is not one Docker and Temps accept", body = temps_core::ProblemDetails),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 409, description = "The KV service already exists, so its container cannot be renamed", body = temps_core::ProblemDetails),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn kv_update_settings(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KvAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateManagedContainerName>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);

    // The engine is pointed at the saved name while the naming lock is still
    // held, so an enable running at the same moment never sees a name that
    // differs from the engine's.
    let change = state
        .managed_names
        .set_container_name(ManagedServiceKind::Kv, &request.container_name, |saved| {
            state
                .redis_service
                .set_instance_name(saved.service_name.clone());
        })
        .await?;
    let (previous, saved) = (change.previous, change.saved);

    info!(
        user_id = auth.user_id(),
        previous = %previous.container_name,
        container = %saved.container_name,
        "KV container name setting saved"
    );

    let audit = KvServiceSettingsUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        previous_container_name: previous.container_name,
        new_container_name: saved.container_name.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(Json(ManagedContainerNameSettings::from(&saved)))
}

#[cfg(test)]
mod idor_tests {
    //! Regression tests for the cross-tenant IDOR on the KV data plane
    //! (security review finding #3). Before the fix, `extract_project_id`
    //! trusted the client-supplied `project_id` verbatim for session/API-key
    //! auth, so any authenticated principal could read/write another project's
    //! KV entries by passing an arbitrary id. It now runs the team-based
    //! `project_access_guard!`.

    use super::extract_project_id;
    use async_trait::async_trait;
    use std::sync::Arc;
    use temps_authz::{AuthContext, Role};
    use temps_core::ProjectAccessChecker;

    struct MockChecker {
        allow: bool,
    }

    #[async_trait]
    impl ProjectAccessChecker for MockChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(self.allow)
        }
    }

    fn checker(allow: bool) -> Option<Arc<dyn ProjectAccessChecker>> {
        Some(Arc::new(MockChecker { allow }))
    }

    fn session_auth() -> AuthContext {
        let now = chrono::Utc::now();
        let user = temps_entities::users::Model {
            id: 42,
            name: "Test User".to_string(),
            email: "user42@example.com".to_string(),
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
        };
        AuthContext::new_session(user, Role::User)
    }

    #[tokio::test]
    async fn session_supplying_inaccessible_project_is_rejected() {
        // The exploit input: a non-admin session naming a project it cannot
        // reach. Old code returned Ok(999); now denied 403.
        let auth = session_auth();
        let err = extract_project_id(&auth, Some(999), &checker(false))
            .await
            .expect_err("cross-tenant project id must be rejected");
        assert_eq!(err.status_code, axum::http::StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn session_supplying_accessible_project_is_accepted() {
        let auth = session_auth();
        let pid = extract_project_id(&auth, Some(7), &checker(true))
            .await
            .expect("accessible project id must be accepted");
        assert_eq!(pid, 7);
    }

    #[tokio::test]
    async fn oss_without_checker_is_a_noop() {
        // Plain OSS (no team-access plugin) is unaffected: no checker → allow.
        let auth = session_auth();
        let pid = extract_project_id(&auth, Some(7), &None)
            .await
            .expect("OSS with no checker must remain a no-op");
        assert_eq!(pid, 7);
    }
}

#[cfg(test)]
mod update_problem_tests {
    use super::*;

    #[test]
    fn an_update_that_needs_a_new_container_on_a_worker_is_a_409() {
        let refused = update_problem(&ExternalServiceError::WorkerContainerFixed {
            service_id: 7,
            name: "store".to_string(),
            node_id: 3,
            settings: "docker_image".to_string(),
        });
        assert_eq!(refused.status_code, StatusCode::CONFLICT);
        assert!(format!("{:?}", refused.body).contains("Nothing was changed"));

        let failed = update_problem(&ExternalServiceError::InternalError {
            reason: "no answer".to_string(),
        });
        assert_eq!(failed.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
