// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Json},
    Extension,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, CredentialLimits, RequestMetadata};
use tracing::error;
use utoipa::{OpenApi, ToSchema};

use super::permission_guard;
use super::RequireAuth;
use crate::ai_harness::{
    AiHarnessCredential, AiHarnessCredentialKind, AiHarnessState, AiHarnessStatusResponse,
};
use crate::apikey_handler_types::{
    ApiKeyListResponse, ApiKeyResponse, ApiKeyStatus, ApiKeySummary, CreateApiKeyRequest,
    CreateApiKeyResponse, UpdateApiKeyRequest,
};
use crate::audit::{
    ApiKeyCreatedAudit, ApiKeyDeletedAudit, ApiKeyRotatedAudit, ApiKeyUpdatedAudit,
};
use crate::{
    apikey_service::{ApiKeyService, KeyCaller},
    apikey_types::{get_available_permissions, AvailablePermissions},
};

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ListApiKeysQuery {
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}

pub struct ApiKeyState {
    pub api_key_service: Arc<ApiKeyService>,
    /// Anonymous product telemetry reporter
    pub telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
    /// Audit logger for write operations (e.g. key rotation)
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    /// Central policy evaluator for sensitive mutations.
    pub sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    /// Told when an agent key changed here, so its sessions stop at once.
    /// Absent when no plugin serves agent sessions.
    pub agent_key_listener: Option<Arc<dyn crate::apikey_service::AgentKeyChangeListener>>,
}

/// A cut of an agent key's ended sessions, running in a task of its own;
/// `None` when the key is not an agent key or no agent proxy runs.
struct AgentKeyCut {
    api_key_id: i32,
    task: Option<tokio::task::JoinHandle<Result<(), crate::apikey_service::AgentKeyCutError>>>,
}

impl AgentKeyCut {
    /// Waits (within the proxy's own deadline) until the proxy has stopped
    /// serving the key's ended sessions.
    async fn confirmed(self) -> Result<(), crate::apikey_service::AgentKeyCutError> {
        let Some(task) = self.task else {
            return Ok(());
        };
        match task.await {
            Ok(cut) => cut,
            Err(source) => Err(crate::apikey_service::AgentKeyCutError {
                api_key_id: self.api_key_id,
                source: Box::new(source),
            }),
        }
    }

    /// [`Self::confirmed`], answering a cut the proxy did not confirm with
    /// 503 that says the change itself is saved. `change` says what
    /// happened to the key ("deleted").
    async fn confirm(self, change: &'static str) -> Result<(), Problem> {
        self.confirmed()
            .await
            .map_err(|error| agent_key_cut_problem(&error, change))
    }
}

impl ApiKeyState {
    /// Tells the agent proxy, if one runs, that this agent key changed. Call
    /// it as soon as the change is committed: the cut runs in a task of its
    /// own, so it still happens at once if the request is dropped while the
    /// change is audited.
    fn start_agent_key_cut(&self, role_type: &str, api_key_id: i32) -> AgentKeyCut {
        let task = (temps_authz::Role::from_str(role_type)
            == Some(temps_authz::Role::VaultLauncher))
        .then_some(self.agent_key_listener.as_ref())
        .flatten()
        .map(|listener| {
            let listener = Arc::clone(listener);
            tokio::spawn(async move { listener.agent_key_changed(api_key_id).await })
        });
        AgentKeyCut { api_key_id, task }
    }
}

/// Why an agent key change was answered without a confirmed cut: the change
/// stands, and the sessions it ended stop being served within the proxy's
/// 30-second policy lease at the latest.
fn agent_key_cut_message(error: &crate::apikey_service::AgentKeyCutError, change: &str) -> String {
    tracing::warn!(
        api_key_id = error.api_key_id,
        %error,
        "Agent key {change}, but the agent proxy did not confirm its ended sessions are cut"
    );
    format!(
        "API key {} was {change}, and that change is saved. The agent proxy has not confirmed \
         that the sessions it ended are cut ({}); it stops serving them at its next pass, and \
         within 30 seconds at the latest, when their policy lease ends.",
        error.api_key_id, error.source
    )
}

fn agent_key_cut_problem(error: &crate::apikey_service::AgentKeyCutError, change: &str) -> Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
        .type_("https://temps.sh/probs/agent-key-sessions-not-cut")
        .title("Agent key change saved, sessions not yet cut")
        .detail(agent_key_cut_message(error, change))
        .value("api_key_id", error.api_key_id)
        .value("change_saved", true)
        .build()
}

/// Agent keys are issued by administrators (ADR-132 §1), so only an
/// administrator rotates one, moves its expiry or changes its networks.
fn require_admin_for_agent_key(
    auth: &temps_authz::AuthContext,
    role_type: &str,
    api_key_id: i32,
    action: &'static str,
) -> Result<(), Problem> {
    if temps_authz::Role::from_str(role_type) == Some(temps_authz::Role::VaultLauncher)
        && !auth.is_admin()
    {
        return Err(
            crate::apikey_service::ApiKeyServiceError::AgentKeyAdminOnly { api_key_id, action }
                .to_problem(),
        );
    }
    Ok(())
}

/// Privilege-escalation ceiling: an API key must never grant more than the
/// creating user's own effective permissions — whether requested as an
/// explicit `role_type: "custom"` permission list, or as a predefined role
/// name (`role_type: "admin"`, `"platform_admin"`, etc.).
///
/// Without this check, any role holding `ApiKeysCreate` (e.g. the standard
/// `Role::User`) could mint a key carrying `Permission::SystemAdmin` or any
/// other permission outside its own role — a full privilege escalation,
/// since `ApiKeyService::create_api_key` only validates that requested
/// custom permission strings parse, and for predefined roles only that the
/// role name is one of the known roles — neither path checks that the
/// requester actually holds the permissions being granted. Unparsable
/// custom permission strings and unrecognized role names are left to that
/// existing validation, which returns 400.
pub(crate) fn enforce_permission_ceiling_for_role(
    auth: &crate::context::AuthContext,
    role_type: &str,
    permissions: Option<&[String]>,
) -> Result<(), Problem> {
    // Explicitly requested permissions are checked for every role type, not
    // only `custom`: a predefined-role request that also lists permissions
    // above the requester's ceiling is rejected (403) rather than having the
    // list silently dropped by the service.
    enforce_explicit_permission_ceiling(auth, permissions)?;

    if role_type == "custom" {
        return Ok(());
    }

    // Predefined role type: the minted key inherits that role's ENTIRE
    // permission set, so every permission the role carries must also be
    // held by the requester — not just some of them.
    if let Some(role) = crate::permissions::Role::from_str(role_type) {
        for perm in role.permissions() {
            if !auth.has_permission(perm) {
                return Err(permission_ceiling_exceeded(&perm.to_string()));
            }
        }
    }
    Ok(())
}

/// Reject any explicitly requested permission the requester does not hold.
///
/// Shared by key creation/rotation (via
/// [`enforce_permission_ceiling_for_role`]) and key update, so a permission
/// list can never widen a key beyond its owner's own permissions on any
/// write path — including update, whose service layer does not currently
/// persist `permissions` but must not become an escalation path if it ever
/// does. Unparsable strings are left to the service layer's validation.
fn enforce_explicit_permission_ceiling(
    auth: &crate::context::AuthContext,
    permissions: Option<&[String]>,
) -> Result<(), Problem> {
    for perm_str in permissions.unwrap_or_default() {
        if let Some(perm) = crate::permissions::Permission::from_str(perm_str) {
            if !auth.has_permission(&perm) {
                return Err(permission_ceiling_exceeded(perm_str));
            }
        }
    }
    Ok(())
}

fn enforce_permission_ceiling(
    auth: &crate::context::AuthContext,
    request: &CreateApiKeyRequest,
) -> Result<(), Problem> {
    enforce_permission_ceiling_for_role(auth, &request.role_type, request.permissions.as_deref())
}

fn permission_ceiling_exceeded(perm_str: &str) -> Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
        .type_("https://temps.sh/probs/permission-ceiling-exceeded")
        .title("Forbidden")
        .detail(format!(
            "Cannot grant permission '{perm_str}': it exceeds your own permissions"
        ))
        .value("error_code", "PERMISSION_CEILING_EXCEEDED")
        .build()
}

#[utoipa::path(
    post,
    path = "/api-keys",
    request_body = CreateApiKeyRequest,
    responses(
        (status = 201, description = "API key created successfully", body = CreateApiKeyResponse),
        (status = 400, description = "Bad request: a blank name, an expiry in the past, invalid permissions or scope, an inactive owner, or an allowed_cidrs entry that is not an IP address or CIDR (or more than 32 of them)"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden: only instance admins can issue a key for another user, the permissions must be held by the caller and owner, and an API key cannot issue one with wider allowed networks or a later expiry than its own"),
        (status = 404, description = "API key owner does not exist"),
        (status = 428, description = "Recent MFA verification required"),
        (status = 409, description = "Conflict - API key name already exists"),
        (status = 500, description = "Internal server error")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn create_api_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateApiKeyRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysCreate);

    let actor_user_id = auth.user_id();
    let owner_user_id = request.owner_user_id.unwrap_or(actor_user_id);
    let issuing_for_another_user = owner_user_id != actor_user_id;
    if issuing_for_another_user && !auth.is_instance_admin() {
        return Err(
            temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
                .type_("https://temps.sh/probs/instance-admin-required")
                .title("Instance Admin Required")
                .detail("Only an instance admin can create an API key for another user")
                .build(),
        );
    }

    enforce_permission_ceiling(&auth, &request)?;

    crate::require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        temps_core::SensitiveAction::CreateApiKey,
    )
    .await?;

    // An API key issues only keys held to its own networks and lifetime.
    let caller = KeyCaller::from_auth(&auth);
    // Capture audit fields before request is moved into the service call.
    let role_type = request.role_type.clone();
    let permissions = request.permissions.clone();

    let api_key = if issuing_for_another_user {
        state
            .api_key_service
            .create_api_key_for_user(owner_user_id, actor_user_id, request.into(), caller)
            .await
    } else {
        state
            .api_key_service
            .create_api_key_as(actor_user_id, request.into(), caller)
            .await
    }
    .map_err(|e| e.to_problem())?;

    let audit = ApiKeyCreatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        api_key_id: api_key.id,
        owner_user_id,
        api_key_name: api_key.name.clone(),
        project_id: api_key.project_id,
        environment_id: api_key.environment_id,
        role_type,
        permissions,
        allowed_cidrs: api_key.allowed_cidrs.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for API key {} creation: {}",
            api_key.id, e
        );
    }

    state.telemetry.report(temps_core::TelemetryEvent::new(
        temps_core::TelemetryEventKind::ApiKeyCreated,
    ));

    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(api_key),
    ))
}

#[utoipa::path(
    get,
    path = "/api-keys",
    params(
        ("page" = Option<u64>, Query, description = "Page number (default: 1)"),
        ("page_size" = Option<u64>, Query, description = "Items per page (default: 20)")
    ),
    responses(
        (status = 200, description = "API keys retrieved successfully", body = ApiKeyListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 500, description = "Internal server error")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn list_api_keys(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
    Query(query): Query<ListApiKeysQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysRead);

    let page = temps_core::pagination::clamp_page(query.page);
    let page_size = query.page_size.unwrap_or(20).clamp(1, 100);

    match state
        .api_key_service
        .list_api_keys(auth.user_id(), page, page_size)
        .await
    {
        Ok(response) => Ok(Json(response)),
        Err(e) => Err(e.to_problem()),
    }
}

#[utoipa::path(
    get,
    path = "/api-keys/{id}",
    params(
        ("id" = i32, Path, description = "API key ID")
    ),
    responses(
        (status = 200, description = "API key retrieved successfully", body = ApiKeyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_api_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
    Path(api_key_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysRead);

    match state
        .api_key_service
        .get_api_key(auth.user_id(), api_key_id)
        .await
    {
        Ok(api_key) => Ok(Json(api_key)),
        Err(e) => Err(e.to_problem()),
    }
}

#[utoipa::path(
    patch,
    path = "/api-keys/{id}",
    params(
        ("id" = i32, Path, description = "API key ID")
    ),
    request_body = UpdateApiKeyRequest,
    responses(
        (status = 200, description = "API key updated successfully", body = ApiKeyResponse),
        (status = 400, description = "Bad request: a blank name, a new expiry in the past (the key's current expiry may be sent back unchanged), a removed expiry, permissions that differ from the key's (they cannot change after creation), or an allowed_cidrs entry that is not an IP address or CIDR (or more than 32 of them)"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden: also when an API key widens or clears a list of allowed networks, or moves an expiry past its own"),
        (status = 404, description = "Not found"),
        (status = 409, description = "Conflict - API key name already exists"),
        (status = 428, description = "Recent MFA verification is required to widen or clear the allowed networks"),
        (status = 503, description = "The change is saved, but the agent proxy did not confirm in time that the sessions it ended for this agent key are cut; they stop within 30 seconds at the latest"),
        (status = 500, description = "Internal server error")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn update_api_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(api_key_id): Path<i32>,
    Json(request): Json<UpdateApiKeyRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysWrite);

    enforce_explicit_permission_ceiling(&auth, request.permissions.as_deref())?;

    let changed_fields = [
        ("name", request.name.is_some()),
        ("is_active", request.is_active.is_some()),
        ("expires_at", matches!(request.expires_at, Some(Some(_)))),
        ("allowed_cidrs", request.allowed_cidrs.is_some()),
    ]
    .into_iter()
    .filter_map(|(field, set)| set.then_some(field))
    .collect::<Vec<_>>();

    // The service decides what changes against the row it locks and writes,
    // and refuses there what this caller may not change. A session that
    // widens the allowed networks verifies itself first, then tries again.
    let caller = KeyCaller::from_auth(&auth);
    let change: crate::apikey_service::UpdateApiKeyRequest = request.into();
    let update = |caller| {
        state
            .api_key_service
            .update_api_key(auth.user_id(), api_key_id, change.clone(), caller)
    };
    let mut updated = update(caller).await;
    if matches!(
        updated,
        Err(crate::apikey_service::ApiKeyServiceError::NetworksWideningUnconfirmed { .. })
    ) {
        crate::require_sensitive_action(
            state.sensitive_action_authorizer.as_ref(),
            &auth,
            temps_core::SensitiveAction::WidenApiKeyNetworks { api_key_id },
        )
        .await?;
        updated = update(caller.with_widening_confirmed()).await;
    }
    let api_key = updated.map_err(|e| e.to_problem())?;
    let cut = state.start_agent_key_cut(&api_key.role_type, api_key.id);

    audit_api_key_update(&state, &auth, &metadata, &api_key, changed_fields).await;
    cut.confirm("updated").await?;
    Ok(Json(api_key))
}

/// Records a successful change to a key (never its secret). A failed audit
/// write is logged and the change still succeeds.
async fn audit_api_key_update(
    state: &ApiKeyState,
    auth: &temps_authz::AuthContext,
    metadata: &RequestMetadata,
    api_key: &crate::apikey_service::ApiKeyResponse,
    changed_fields: Vec<&'static str>,
) {
    let audit = ApiKeyUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        api_key_id: api_key.id,
        api_key_name: api_key.name.clone(),
        changed_fields,
        is_active: api_key.is_active,
        expires_at: api_key.expires_at,
        allowed_cidrs: api_key.allowed_cidrs.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for API key {} update: {}",
            api_key.id, e
        );
    }
}

#[utoipa::path(
    delete,
    path = "/api-keys/{id}",
    params(
        ("id" = i32, Path, description = "API key ID")
    ),
    responses(
        (status = 204, description = "API key deleted successfully"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
        (status = 503, description = "The change is saved, but the agent proxy did not confirm in time that the sessions it ended for this agent key are cut; they stop within 30 seconds at the latest"),
        (status = 500, description = "Internal server error")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn delete_api_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(api_key_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysDelete);

    let deleted = state
        .api_key_service
        .delete_api_key(auth.user_id(), api_key_id)
        .await
        .map_err(|e| e.to_problem())?;
    let deleted_id = deleted.id;
    let cut = state.start_agent_key_cut(&deleted.role_type, deleted_id);

    let audit = ApiKeyDeletedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        api_key_id: deleted.id,
        api_key_name: deleted.name,
        key_prefix: deleted.key_prefix,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for API key {} deletion: {}",
            deleted_id, e
        );
    }
    // Audited first: the deletion is committed whether or not the cut is
    // confirmed in time.
    cut.confirm("deleted").await?;

    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/api-keys/{id}/deactivate",
    params(
        ("id" = i32, Path, description = "API key ID")
    ),
    responses(
        (status = 200, description = "API key deactivated successfully", body = ApiKeyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
        (status = 503, description = "The change is saved, but the agent proxy did not confirm in time that the sessions it ended for this agent key are cut; they stop within 30 seconds at the latest"),
        (status = 500, description = "Internal server error")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn deactivate_api_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(api_key_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysWrite);

    let api_key = state
        .api_key_service
        .deactivate_api_key(auth.user_id(), api_key_id)
        .await
        .map_err(|e| e.to_problem())?;
    let cut = state.start_agent_key_cut(&api_key.role_type, api_key.id);
    audit_api_key_update(&state, &auth, &metadata, &api_key, vec!["is_active"]).await;
    cut.confirm("deactivated").await?;
    Ok(Json(api_key))
}

#[utoipa::path(
    post,
    path = "/api-keys/{id}/activate",
    params(
        ("id" = i32, Path, description = "API key ID")
    ),
    responses(
        (status = 200, description = "API key activated successfully", body = ApiKeyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn activate_api_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(api_key_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysWrite);

    let api_key = state
        .api_key_service
        .activate_api_key(auth.user_id(), api_key_id)
        .await
        .map_err(|e| e.to_problem())?;
    audit_api_key_update(&state, &auth, &metadata, &api_key, vec!["is_active"]).await;
    Ok(Json(api_key))
}

#[utoipa::path(
    post,
    path = "/api-keys/{id}/rotate",
    params(
        ("id" = i32, Path, description = "API key ID")
    ),
    responses(
        (status = 200, description = "API key rotated successfully; the response contains the new plaintext secret, shown only once. For an agent key whose ended sessions the agent proxy did not confirm are cut in time, `warning` says so", body = CreateApiKeyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden: also when the key shares no allowed network with the API key rotating it"),
        (status = 404, description = "Not found"),
        (status = 428, description = "Recent MFA verification required"),
        (status = 500, description = "Internal server error")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn rotate_api_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(api_key_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysWrite);
    permission_guard!(auth, ApiKeysCreate);

    crate::require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        temps_core::SensitiveAction::RotateApiKey { api_key_id },
    )
    .await?;

    let target = state
        .api_key_service
        .get_api_key(auth.user_id(), api_key_id)
        .await
        .map_err(|e| e.to_problem())?;
    // An agent key's role carries no permissions to compare against the
    // caller's; what bounds it is that only an administrator manages one.
    if temps_authz::Role::from_str(&target.role_type) == Some(temps_authz::Role::VaultLauncher) {
        require_admin_for_agent_key(&auth, &target.role_type, api_key_id, "rotate")?;
    } else {
        enforce_permission_ceiling_for_role(
            &auth,
            &target.role_type,
            target.permissions.as_deref(),
        )?;
    }

    let mut rotated = state
        .api_key_service
        .rotate_api_key_as(auth.user_id(), api_key_id, KeyCaller::from_auth(&auth))
        .await
        .map_err(|e| e.to_problem())?;
    let cut = state.start_agent_key_cut(&rotated.role_type, rotated.id);

    let audit = ApiKeyRotatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        api_key_id: rotated.id,
        api_key_name: rotated.name.clone(),
        role_type: rotated.role_type.clone(),
        permissions: rotated.permissions.clone(),
        expires_at: rotated.expires_at,
        allowed_cidrs: rotated.allowed_cidrs.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for API key {} rotation: {}",
            api_key_id, e
        );
    }

    // The rotation ended the old secret's sessions. A cut the proxy did not
    // confirm cannot fail the response, which is the only copy of the new
    // secret: it is reported in `warning` instead.
    if let Err(error) = cut.confirmed().await {
        let uncut = agent_key_cut_message(&error, "rotated");
        rotated.warning = Some(match rotated.warning.take() {
            Some(limited) => format!("{limited} {uncut}"),
            None => uncut,
        });
    }

    // The new secret is shown this once, like a created key's.
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(rotated)))
}

#[utoipa::path(
    get,
    path = "/api-keys/permissions",
    responses(
        (status = 200, description = "Available permissions and roles retrieved successfully", body = AvailablePermissions),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_api_key_permissions(RequireAuth(_auth): RequireAuth) -> impl IntoResponse {
    // No specific permission check needed - authenticated users can see available permissions
    Json(get_available_permissions())
}

/// Whether the caller's external AI harness has connected.
///
/// Backs the console's "Let your AI operate Temps" onboarding and its
/// app-wide "finish connecting" banner. `connected` when the dedicated
/// `Temps AI harness` key has authenticated a request, or when a key minted
/// by a browser-approved `temps login` after it has: the CLI falls back to
/// that flow when it is not handed a usable key, so the harness works
/// without ever sending the dedicated key.
#[utoipa::path(
    get,
    path = "/api-keys/ai-harness/status",
    responses(
        (status = 200, description = "AI harness connection status for the caller", body = AiHarnessStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 500, description = "Internal server error")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_ai_harness_status(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysRead);

    let status = state
        .api_key_service
        .ai_harness_status(auth.user_id())
        .await
        .map_err(|e| e.to_problem())?;
    Ok(Json(status))
}

/// The limits a new API key or project token has to meet, and after how
/// long without use one is pointed out.
///
/// The create forms read it to offer only lifetimes the server accepts.
/// This server sets no limit of its own, so without a plugin that supplies
/// limits the answer is always the same: no longest lifetime, no required
/// expiry, and a warning after 90 unused days.
#[utoipa::path(
    get,
    path = "/api-keys/limits",
    responses(
        (status = 200, description = "The limits in force", body = CredentialLimits),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "The limits could not be read; no credential is issued until they can")
    ),
    tag = "API Keys",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_credential_limits(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysRead);

    let limits = state
        .api_key_service
        .credential_limits()
        .await
        .map_err(|e| e.to_problem())?;
    Ok(Json(limits))
}

#[derive(OpenApi)]
#[openapi(
    paths(
        create_api_key,
        list_api_keys,
        get_api_key,
        update_api_key,
        delete_api_key,
        activate_api_key,
        deactivate_api_key,
        rotate_api_key,
        get_api_key_permissions,
        get_ai_harness_status,
        get_credential_limits,
    ),
    components(
        schemas(
            CreateApiKeyRequest,
            UpdateApiKeyRequest,
            ApiKeyResponse,
            CreateApiKeyResponse,
            ApiKeyListResponse,
            ApiKeyStatus,
            ApiKeySummary,
            ListApiKeysQuery,
            AvailablePermissions,
            AiHarnessStatusResponse,
            AiHarnessState,
            AiHarnessCredential,
            AiHarnessCredentialKind,
            CredentialLimits,
        )
    ),
    tags(
        (name = "API Keys", description = "API key management endpoints")
    ),
    security(
        ("bearer_auth" = [])
    )
)]
pub struct ApiKeyApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::Utc;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_core::{SensitiveActionAuthorizationError, SensitiveActionDecision};
    use temps_entities::users;

    use crate::context::AuthContext;
    use crate::permissions::{Permission, Role};

    struct RequireVerificationAuthorizer;

    #[async_trait]
    impl temps_core::SensitiveActionAuthorizer for RequireVerificationAuthorizer {
        async fn authorize(
            &self,
            _action: &temps_core::SensitiveAction,
            _principal: &temps_core::SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            Ok(SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false,
            })
        }
    }

    struct NoopAuditLogger;

    #[async_trait]
    impl temps_core::AuditLogger for NoopAuditLogger {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    fn guarded_state() -> Arc<ApiKeyState> {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        Arc::new(ApiKeyState {
            api_key_service: Arc::new(ApiKeyService::new(db)),
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            audit_service: Arc::new(NoopAuditLogger),
            sensitive_action_authorizer: Arc::new(RequireVerificationAuthorizer),
            agent_key_listener: None,
        })
    }

    fn request_metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "127.0.0.1".to_string(),
            user_agent: "sensitive-action-handler-test".to_string(),
            headers: Default::default(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        }
    }

    fn test_user(id: i32) -> users::Model {
        let now = Utc::now();
        users::Model {
            id,
            name: "Test User".to_string(),
            email: format!("user{}@example.com", id),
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

    fn user_auth(role: Role) -> AuthContext {
        AuthContext::new_session(test_user(42), role)
    }

    fn api_key_auth(role: Role) -> AuthContext {
        AuthContext::new_api_key(test_user(42), Some(role), None, "caller".to_string(), 7)
    }

    fn persisted_admin_auth() -> AuthContext {
        AuthContext::new_persisted_session(test_user(42), Role::Admin, 99)
    }

    #[tokio::test]
    async fn create_handler_stops_before_service_when_step_up_is_required() {
        let result = create_api_key(
            RequireAuth(persisted_admin_auth()),
            State(guarded_state()),
            Extension(request_metadata()),
            Json(predefined_request("admin")),
        )
        .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("API key creation must stop before querying the service"),
        };

        assert_eq!(error.status_code, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(
            error.body.get("action"),
            Some(&serde_json::json!("create_api_key"))
        );
    }

    #[tokio::test]
    async fn rotation_handler_stops_before_service_when_step_up_is_required() {
        let result = rotate_api_key(
            RequireAuth(persisted_admin_auth()),
            State(guarded_state()),
            Extension(request_metadata()),
            Path(123),
        )
        .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("API key rotation must stop before querying the service"),
        };

        assert_eq!(error.status_code, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(
            error.body.get("action"),
            Some(&serde_json::json!("rotate_api_key"))
        );
    }

    struct AllowAuthorizer;

    #[async_trait]
    impl temps_core::SensitiveActionAuthorizer for AllowAuthorizer {
        async fn authorize(
            &self,
            _action: &temps_core::SensitiveAction,
            _principal: &temps_core::SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            Ok(SensitiveActionDecision::Allow)
        }
    }

    fn agent_key_row() -> temps_entities::api_keys::Model {
        let now = Utc::now();
        temps_entities::api_keys::Model {
            id: 123,
            name: "laptop agent".to_string(),
            key_hash: "hash".to_string(),
            key_prefix: "tkv_abcd".to_string(),
            user_id: 42,
            created_by_user_id: Some(42),
            role_type: "vault_launcher".to_string(),
            permissions: None,
            is_active: true,
            expires_at: Some(now + chrono::Duration::days(30)),
            rotated_at: None,
            last_used_at: None,
            created_at: now,
            updated_at: now,
            service_id: None,
            project_id: None,
            environment_id: None,
            bundle_id: Some("bundle_fixture".to_string()),
            allowed_cidrs: None,
        }
    }

    /// A caller allowed to manage API keys, but not an administrator.
    fn key_manager_auth() -> AuthContext {
        AuthContext::new_api_key(
            test_user(42),
            Some(Role::Custom),
            Some(vec![
                Permission::ApiKeysRead,
                Permission::ApiKeysWrite,
                Permission::ApiKeysCreate,
            ]),
            "key manager".to_string(),
            7,
        )
    }

    fn agent_key_state() -> Arc<ApiKeyState> {
        agent_key_state_reading([agent_key_row()])
    }

    /// State whose database answers each read with the next of `rows`.
    fn agent_key_state_reading(
        rows: impl IntoIterator<Item = temps_entities::api_keys::Model>,
    ) -> Arc<ApiKeyState> {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(rows.into_iter().map(|row| vec![row]))
                .into_connection(),
        );
        Arc::new(ApiKeyState {
            api_key_service: Arc::new(ApiKeyService::new(db)),
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            audit_service: Arc::new(NoopAuditLogger),
            sensitive_action_authorizer: Arc::new(AllowAuthorizer),
            agent_key_listener: None,
        })
    }

    fn assert_admin_only(error: Problem) {
        assert_eq!(error.status_code, StatusCode::FORBIDDEN);
        assert_eq!(
            error.body.get("type").and_then(|t| t.as_str()),
            Some("https://temps.sh/probs/agent-key-admin-only")
        );
        let detail = error
            .body
            .get("detail")
            .and_then(|d| d.as_str())
            .unwrap_or_default();
        assert!(detail.contains("123"), "{detail}");
    }

    /// Agent keys are an administrator's: anyone else who may manage API
    /// keys is refused rotating one, before the service runs.
    #[tokio::test]
    async fn rotating_an_agent_key_takes_an_administrator() {
        let error = match rotate_api_key(
            RequireAuth(key_manager_auth()),
            State(agent_key_state()),
            Extension(request_metadata()),
            Path(123),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("only an administrator rotates an agent key"),
        };
        assert_admin_only(error);
    }

    /// Nor may they move its expiry.
    #[tokio::test]
    async fn moving_an_agent_key_s_expiry_takes_an_administrator() {
        let error = match update_api_key(
            RequireAuth(key_manager_auth()),
            // The calling key, then the agent key it asks to change.
            State(agent_key_state_reading([
                calling_key(None, 30),
                agent_key_row(),
            ])),
            Extension(request_metadata()),
            Path(123),
            Json(UpdateApiKeyRequest {
                name: None,
                is_active: None,
                permissions: None,
                allowed_cidrs: None,
                expires_at: Some(Some(Utc::now() + chrono::Duration::days(1))),
            }),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("only an administrator moves an agent key's expiry"),
        };
        assert_admin_only(error);
    }

    /// Stands in for the agent proxy: confirms or refuses the cut of a key's
    /// ended sessions after `delay`, and records that it finished.
    struct CutListener {
        delay: std::time::Duration,
        confirm: bool,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        finished: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::apikey_service::AgentKeyChangeListener for CutListener {
        fn agent_key_changed(&self, api_key_id: i32) -> crate::AgentKeyCutFuture<'_> {
            Box::pin(async move {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(self.delay).await;
                self.finished
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                if self.confirm {
                    Ok(())
                } else {
                    Err(crate::AgentKeyCutError {
                        api_key_id,
                        source: "the agent proxy was busy past its 10-second deadline".into(),
                    })
                }
            })
        }
    }

    struct CountingAuditLogger(Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait]
    impl temps_core::AuditLogger for CountingAuditLogger {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    struct CutHarness {
        state: Arc<ApiKeyState>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        finished: Arc<std::sync::atomic::AtomicBool>,
        audits: Arc<std::sync::atomic::AtomicUsize>,
    }

    /// API key state over a mock database holding `row` as the result of
    /// each of `reads` queries (and one delete), with a [`CutListener`].
    fn cut_harness(
        row: temps_entities::api_keys::Model,
        reads: usize,
        confirm: bool,
    ) -> CutHarness {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![row]; reads])
                // A deletion, or the approval requests a rotation withdraws.
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let audits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state = Arc::new(ApiKeyState {
            api_key_service: Arc::new(ApiKeyService::new(db)),
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            audit_service: Arc::new(CountingAuditLogger(Arc::clone(&audits))),
            sensitive_action_authorizer: Arc::new(AllowAuthorizer),
            agent_key_listener: Some(Arc::new(CutListener {
                delay: std::time::Duration::from_millis(100),
                confirm,
                calls: Arc::clone(&calls),
                finished: Arc::clone(&finished),
            })),
        });
        CutHarness {
            state,
            calls,
            finished,
            audits,
        }
    }

    async fn delete_as_admin(state: Arc<ApiKeyState>) -> Result<axum::response::Response, Problem> {
        delete_api_key(
            RequireAuth(user_auth(Role::Admin)),
            State(state),
            Extension(request_metadata()),
            Path(123),
        )
        .await
        .map(IntoResponse::into_response)
    }

    /// Deleting an agent key answers only once the agent proxy has cut the
    /// sessions the deletion ended.
    #[tokio::test]
    async fn deleting_an_agent_key_waits_for_the_proxy_to_cut_its_sessions() {
        let harness = cut_harness(agent_key_row(), 1, true);
        let response = delete_as_admin(Arc::clone(&harness.state))
            .await
            .unwrap_or_else(|error| panic!("delete failed: {:?}", error.body));
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(harness.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            harness.finished.load(std::sync::atomic::Ordering::SeqCst),
            "the response waited for the cut"
        );
        assert_eq!(harness.audits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A cut the proxy did not confirm is reported as such (503), never as
    /// a plain success, and the deletion, which is committed, is audited.
    #[tokio::test]
    async fn an_agent_key_deletion_the_proxy_could_not_cut_is_reported() {
        let harness = cut_harness(agent_key_row(), 1, false);
        let error = match delete_as_admin(Arc::clone(&harness.state)).await {
            Err(error) => error,
            Ok(response) => panic!("answered {} for an unconfirmed cut", response.status()),
        };
        assert_eq!(error.status_code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            error.body["type"],
            "https://temps.sh/probs/agent-key-sessions-not-cut"
        );
        assert_eq!(error.body["change_saved"], true);
        assert_eq!(error.body["api_key_id"], 123);
        let detail = error.body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("API key 123 was deleted"), "{detail}");
        assert!(
            detail.contains("busy past its 10-second deadline"),
            "{detail}"
        );
        assert_eq!(harness.audits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A rotation's response is the only copy of the new secret, so a cut
    /// the proxy did not confirm is reported in `warning`, not as an error.
    #[tokio::test]
    async fn an_agent_key_rotation_the_proxy_could_not_cut_still_returns_the_secret() {
        let harness = cut_harness(agent_key_row(), 3, false);
        let response = match rotate_api_key(
            RequireAuth(persisted_admin_auth()),
            State(Arc::clone(&harness.state)),
            Extension(request_metadata()),
            Path(123),
        )
        .await
        {
            Ok(response) => response.into_response(),
            Err(error) => panic!("rotation failed: {:?}", error.body),
        };
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(body["api_key"]
            .as_str()
            .unwrap_or_default()
            .starts_with(crate::AGENT_KEY_PREFIX));
        let warning = body["warning"].as_str().unwrap_or_default();
        assert!(warning.contains("API key 123 was rotated"), "{warning}");
        assert!(harness.finished.load(std::sync::atomic::Ordering::SeqCst));
    }

    struct HangingAuditLogger;

    #[async_trait]
    impl temps_core::AuditLogger for HangingAuditLogger {
        async fn create_audit_log(
            &self,
            _operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            std::future::pending().await
        }
    }

    /// The cut starts as soon as the deletion is committed, in a task of its
    /// own: a request dropped while the deletion is audited still cuts the
    /// key's sessions at once, not at the proxy's next pass.
    #[tokio::test]
    async fn an_agent_key_deletion_dropped_while_audited_still_cuts_its_sessions() {
        let harness = cut_harness(agent_key_row(), 1, true);
        let state = Arc::new(ApiKeyState {
            api_key_service: Arc::clone(&harness.state.api_key_service),
            telemetry: Arc::clone(&harness.state.telemetry),
            audit_service: Arc::new(HangingAuditLogger),
            sensitive_action_authorizer: Arc::clone(&harness.state.sensitive_action_authorizer),
            agent_key_listener: harness.state.agent_key_listener.clone(),
        });
        let dropped =
            tokio::time::timeout(std::time::Duration::from_millis(50), delete_as_admin(state))
                .await;
        assert!(dropped.is_err(), "the audit write never finishes");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(harness.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            harness.finished.load(std::sync::atomic::Ordering::SeqCst),
            "the cut ran to the end after the request was dropped"
        );
    }

    /// Only agent keys have sessions to cut: other keys never wait on the proxy.
    #[tokio::test]
    async fn deleting_another_key_does_not_wait_on_the_agent_proxy() {
        let mut row = agent_key_row();
        row.role_type = "admin".into();
        row.bundle_id = None;
        let harness = cut_harness(row, 1, false);
        let response = delete_as_admin(Arc::clone(&harness.state))
            .await
            .unwrap_or_else(|error| panic!("delete failed: {:?}", error.body));
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(harness.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    fn custom_request(permissions: Vec<&str>) -> CreateApiKeyRequest {
        CreateApiKeyRequest {
            allowed_cidrs: None,
            owner_user_id: None,
            project_id: None,
            environment_id: None,
            name: "test-key".to_string(),
            role_type: "custom".to_string(),
            permissions: Some(permissions.into_iter().map(String::from).collect()),
            expires_at: None,
        }
    }

    /// `Role::User` does not hold `Permission::SystemAdmin` — this is the
    /// exact escalation path that motivated this check (see finding logged
    /// during ADR 0008 research).
    #[test]
    fn custom_role_cannot_grant_permission_actor_does_not_hold() {
        let auth = user_auth(Role::User);
        let req = custom_request(vec!["system:admin"]);
        let err = enforce_permission_ceiling(&auth, &req).unwrap_err();
        assert_eq!(err.status_code, StatusCode::FORBIDDEN);
    }

    /// `Role::User` does hold `ProjectsRead` — a custom key scoped to a
    /// subset of the actor's own permissions must succeed.
    #[test]
    fn custom_role_can_grant_permission_actor_holds() {
        let auth = user_auth(Role::User);
        let req = custom_request(vec!["projects:read"]);
        assert!(enforce_permission_ceiling(&auth, &req).is_ok());
    }

    /// `Role::Admin` holds every permission, including `SystemAdmin` —
    /// confirms the check is a real ceiling, not a blanket denial.
    #[test]
    fn admin_can_grant_any_permission() {
        let auth = user_auth(Role::Admin);
        let req = custom_request(vec!["system:admin", "users:delete"]);
        assert!(enforce_permission_ceiling(&auth, &req).is_ok());
    }

    fn predefined_request(role_type: &str) -> CreateApiKeyRequest {
        CreateApiKeyRequest {
            allowed_cidrs: None,
            owner_user_id: None,
            project_id: None,
            environment_id: None,
            name: "test-key".to_string(),
            role_type: role_type.to_string(),
            permissions: None,
            expires_at: None,
        }
    }

    /// `Role::User` does not hold every permission `Role::Admin` carries —
    /// self-minting a key with `role_type: "admin"` is the predefined-role
    /// counterpart of the custom-permission escalation above, and must be
    /// denied the same way.
    #[test]
    fn predefined_role_type_cannot_grant_role_actor_does_not_hold() {
        let auth = user_auth(Role::User);
        let req = predefined_request("admin");
        let err = enforce_permission_ceiling(&auth, &req).unwrap_err();
        assert_eq!(err.status_code, StatusCode::FORBIDDEN);
    }

    #[test]
    fn lower_privileged_api_key_cannot_rotate_admin_key() {
        let auth = api_key_auth(Role::User);
        let err = enforce_permission_ceiling_for_role(&auth, "admin", None)
            .expect_err("user API key must not acquire an admin key secret");

        assert_eq!(err.status_code, StatusCode::FORBIDDEN);
        assert_eq!(
            err.body.get("error_code"),
            Some(&serde_json::json!("PERMISSION_CEILING_EXCEEDED"))
        );
    }

    #[test]
    fn api_key_can_rotate_key_within_its_permission_ceiling() {
        let auth = api_key_auth(Role::User);

        assert!(enforce_permission_ceiling_for_role(&auth, "user", None).is_ok());
        assert!(enforce_permission_ceiling_for_role(
            &auth,
            "custom",
            Some(&["projects:read".to_string()])
        )
        .is_ok());
    }

    /// A user requesting a predefined role that is a subset of (or equal
    /// to) their own permissions — the common case of a `Role::User`
    /// minting a `role_type: "user"` key — must succeed.
    #[test]
    fn predefined_role_type_can_grant_role_actor_holds() {
        let auth = user_auth(Role::User);
        let req = predefined_request("user");
        assert!(enforce_permission_ceiling(&auth, &req).is_ok());
    }

    /// `Role::Admin` holds every permission, including everything
    /// `Role::Admin` itself carries — confirms the predefined-role check is
    /// a real ceiling, not a blanket denial.
    #[test]
    fn admin_can_grant_predefined_admin_role() {
        let auth = user_auth(Role::Admin);
        let req = predefined_request("admin");
        assert!(enforce_permission_ceiling(&auth, &req).is_ok());
    }

    /// An unrecognized role name is left to the service layer's existing
    /// validation (400), not rejected here as a ceiling violation.
    #[test]
    fn unrecognized_role_type_is_not_a_ceiling_violation() {
        let auth = user_auth(Role::User);
        let req = predefined_request("not-a-real-role");
        assert!(enforce_permission_ceiling(&auth, &req).is_ok());
    }

    /// An unparsable permission string is left to the service layer's
    /// existing validation (400), not rejected here as a ceiling violation.
    #[test]
    fn unparsable_permission_string_is_not_a_ceiling_violation() {
        let auth = user_auth(Role::User);
        let req = custom_request(vec!["not-a-real-permission"]);
        assert!(enforce_permission_ceiling(&auth, &req).is_ok());
    }

    fn predefined_request_with_permissions(
        role_type: &str,
        permissions: Vec<&str>,
    ) -> CreateApiKeyRequest {
        CreateApiKeyRequest {
            project_id: None,
            environment_id: None,
            permissions: Some(permissions.into_iter().map(String::from).collect()),
            ..predefined_request(role_type)
        }
    }

    /// A predefined role whose own permission set fits the ceiling must
    /// still be rejected when the request also lists explicit permissions
    /// the requester does not hold — previously the list was silently
    /// dropped and the key created (201).
    #[test]
    fn predefined_role_with_explicit_permissions_above_ceiling_is_rejected() {
        let auth = user_auth(Role::User);
        let req = predefined_request_with_permissions("user", vec!["users:manage", "secrets:read"]);
        let err = enforce_permission_ceiling(&auth, &req).unwrap_err();
        assert_eq!(err.status_code, StatusCode::FORBIDDEN);
        assert_eq!(
            err.body.get("error_code"),
            Some(&serde_json::json!("PERMISSION_CEILING_EXCEEDED"))
        );
    }

    #[test]
    fn predefined_role_with_explicit_permissions_within_ceiling_is_allowed() {
        let auth = user_auth(Role::User);
        let req = predefined_request_with_permissions("user", vec!["projects:read"]);
        assert!(enforce_permission_ceiling(&auth, &req).is_ok());
    }

    #[tokio::test]
    async fn create_handler_rejects_explicit_permissions_above_ceiling() {
        let result = create_api_key(
            RequireAuth(user_auth(Role::User)),
            State(guarded_state()),
            Extension(request_metadata()),
            Json(predefined_request_with_permissions(
                "user",
                vec!["users:manage", "secrets:read"],
            )),
        )
        .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("over-ceiling API key creation must be rejected"),
        };

        assert_eq!(error.status_code, StatusCode::FORBIDDEN);
        assert_eq!(
            error.body.get("error_code"),
            Some(&serde_json::json!("PERMISSION_CEILING_EXCEEDED"))
        );
    }

    #[tokio::test]
    async fn issuing_for_another_user_requires_an_instance_admin() {
        let scoped_admin = api_key_auth(Role::Admin)
            .with_api_key_scope(temps_authz::ApiKeyScope::from_ids(Some(7), None).unwrap());
        for actor in [user_auth(Role::User), scoped_admin] {
            let error = create_api_key(
                RequireAuth(actor),
                State(guarded_state()),
                Extension(request_metadata()),
                Json(CreateApiKeyRequest {
                    owner_user_id: Some(43),
                    ..custom_request(vec!["projects:read"])
                }),
            )
            .await
            .err()
            .expect("cross-user request must be refused before step-up or database access");
            assert_eq!(error.status_code, StatusCode::FORBIDDEN);
            assert_eq!(error.body["title"], "Instance Admin Required");
        }
    }

    /// A rotated secret is returned once and must not be cached, like a
    /// created key's.
    #[tokio::test]
    async fn a_rotated_secret_is_not_cached() {
        use sea_orm::{ActiveModelTrait, Set};

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping rotated secret caching: database unavailable");
            return;
        }
        let db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let owner = users::ActiveModel {
            name: Set("rotator".into()),
            email: Set("rotator@example.com".into()),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let service = Arc::new(ApiKeyService::new(db.db.clone()));
        let key = service
            .create_api_key(owner.id, custom_request(vec!["projects:read"]).into())
            .await
            .unwrap();
        let state = Arc::new(ApiKeyState {
            api_key_service: service,
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            audit_service: Arc::new(NoopAuditLogger),
            sensitive_action_authorizer: Arc::new(AllowAuthorizer),
            agent_key_listener: None,
        });
        let response = match rotate_api_key(
            RequireAuth(AuthContext::new_persisted_session(owner, Role::Admin, 1)),
            State(state),
            Extension(request_metadata()),
            Path(key.id),
        )
        .await
        {
            Ok(response) => response.into_response(),
            Err(error) => panic!("rotation failed: {:?}", error.body),
        };
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }

    #[tokio::test]
    async fn cross_user_api_key_lifecycle_uses_the_owners_identity_and_key_inventory() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
            routing::{delete, get, post},
            Router,
        };
        use sea_orm::{ActiveModelTrait, Set};
        use tower::ServiceExt;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping cross-user API key lifecycle: database unavailable");
            return;
        }
        let db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let create_user = |name: &'static str| users::ActiveModel {
            name: Set(name.into()),
            email: Set(format!("{name}@example.com")),
            ..Default::default()
        };
        let admin = create_user("issuer").insert(db.db.as_ref()).await.unwrap();
        let owner = create_user("automation")
            .insert(db.db.as_ref())
            .await
            .unwrap();
        let inactive = users::ActiveModel {
            deleted_at: Set(Some(Utc::now())),
            ..create_user("inactive")
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let audit = Arc::new(RecordingAuditLogger::default());
        let service = Arc::new(ApiKeyService::new(db.db.clone()));
        let router = Router::new()
            .route("/api-keys", get(list_api_keys).post(create_api_key))
            .route("/api-keys/{id}", delete(delete_api_key))
            .route("/api-keys/{id}/deactivate", post(deactivate_api_key))
            .layer(Extension(request_metadata()))
            .with_state(Arc::new(ApiKeyState {
                api_key_service: service.clone(),
                telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
                audit_service: audit.clone(),
                sensitive_action_authorizer: Arc::new(
                    crate::sensitive_action::DefaultSensitiveActionAuthorizer::new(db.db.clone()),
                ),
                agent_key_listener: None,
            }));
        let send = |method: &'static str, path: String, actor: Option<AuthContext>, body: Body| {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .unwrap();
            if let Some(actor) = actor {
                request.extensions_mut().insert(actor);
            }
            router.clone().oneshot(request)
        };
        let admin_auth = AuthContext::new_persisted_session(admin.clone(), Role::Admin, 1);
        let owner_auth = AuthContext::new_persisted_session(owner.clone(), Role::User, 2);
        let create = |actor, owner_id, permission| {
            let request = CreateApiKeyRequest {
                owner_user_id: Some(owner_id),
                ..custom_request(vec![permission])
            };
            send(
                "POST",
                "/api-keys".into(),
                actor,
                Body::from(serde_json::to_vec(&request).unwrap()),
            )
        };

        assert_eq!(
            create(None, owner.id, "projects:read")
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        for (id, permission, status) in [
            (i32::MAX, "projects:read", StatusCode::NOT_FOUND),
            (inactive.id, "projects:read", StatusCode::BAD_REQUEST),
            (owner.id, "system:admin", StatusCode::FORBIDDEN),
        ] {
            let response = create(Some(admin_auth.clone()), id, permission)
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/problem+json"
            );
        }
        assert!(audit.entries.lock().unwrap().is_empty());

        let created = create(Some(admin_auth.clone()), owner.id, "projects:read")
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        assert_eq!(created.headers()[header::CACHE_CONTROL], "no-store");
        let key: CreateApiKeyResponse =
            serde_json::from_slice(&to_bytes(created.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(key.created_by_user_id, Some(admin.id));

        let auth = service
            .validate_api_key_with_scope(&key.api_key, None)
            .await
            .unwrap()
            .into_auth_context();
        assert_eq!(auth.user_id(), owner.id);
        assert!(auth.has_permission(&crate::permissions::Permission::ProjectsRead));
        assert!(!auth.has_permission(&crate::permissions::Permission::SystemAdmin));
        {
            let entries = audit.entries.lock().unwrap();
            assert_eq!(entries.len(), 1);
            let (operation, payload) = &entries[0];
            assert_eq!(operation, "API_KEY_CREATED");
            let audit_payload: serde_json::Value = serde_json::from_str(payload).unwrap();
            assert_eq!(audit_payload["context"]["user_id"], admin.id);
            assert_eq!(audit_payload["owner_user_id"], owner.id);
            assert!(!payload.contains(&key.api_key));
        }

        for (actor, total) in [(admin_auth.clone(), 0), (owner_auth.clone(), 1)] {
            let listed = send("GET", "/api-keys".into(), Some(actor), Body::empty())
                .await
                .unwrap();
            assert_eq!(listed.status(), StatusCode::OK);
            let body = to_bytes(listed.into_body(), 1 << 20).await.unwrap();
            assert!(!String::from_utf8_lossy(&body).contains(&key.api_key));
            let list: ApiKeyListResponse = serde_json::from_slice(&body).unwrap();
            assert_eq!(list.total, total);
            if total == 1 {
                assert_eq!(list.api_keys[0].id, key.id);
                assert_eq!(list.api_keys[0].created_by_user_id, Some(admin.id));
            }
        }

        let path = format!("/api-keys/{}", key.id);
        let delete = send("DELETE", path.clone(), Some(admin_auth), Body::empty())
            .await
            .unwrap();
        assert_eq!(delete.status(), StatusCode::NOT_FOUND);
        let revoked = send(
            "POST",
            format!("{path}/deactivate"),
            Some(owner_auth),
            Body::empty(),
        )
        .await
        .unwrap();
        assert_eq!(revoked.status(), StatusCode::OK);
        assert!(service
            .validate_api_key_with_scope(&key.api_key, None)
            .await
            .is_err());
    }

    fn update_request(permissions: Option<Vec<&str>>) -> UpdateApiKeyRequest {
        UpdateApiKeyRequest {
            allowed_cidrs: None,
            name: None,
            is_active: None,
            permissions: permissions.map(|p| p.into_iter().map(String::from).collect()),
            expires_at: None,
        }
    }

    #[tokio::test]
    async fn update_handler_rejects_permissions_above_ceiling() {
        let result = update_api_key(
            RequireAuth(user_auth(Role::User)),
            State(guarded_state()),
            Extension(request_metadata()),
            Path(123),
            Json(update_request(Some(vec!["system:admin"]))),
        )
        .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("over-ceiling API key update must be rejected"),
        };

        assert_eq!(error.status_code, StatusCode::FORBIDDEN);
        assert_eq!(
            error.body.get("error_code"),
            Some(&serde_json::json!("PERMISSION_CEILING_EXCEEDED"))
        );
    }

    #[test]
    fn update_permissions_within_ceiling_or_absent_pass_the_check() {
        let auth = user_auth(Role::User);
        let within = update_request(Some(vec!["projects:read"]));
        assert!(enforce_explicit_permission_ceiling(&auth, within.permissions.as_deref()).is_ok());
        let absent = update_request(None);
        assert!(enforce_explicit_permission_ceiling(&auth, absent.permissions.as_deref()).is_ok());
    }

    fn harness_key_model(last_used: bool) -> temps_entities::api_keys::Model {
        let now = Utc::now();
        temps_entities::api_keys::Model {
            allowed_cidrs: None,
            id: 12,
            name: crate::ai_harness::AI_HARNESS_KEY_NAME.to_string(),
            key_hash: "stored-hash-never-returned".to_string(),
            key_prefix: "tk_abc12".to_string(),
            user_id: 42,
            created_by_user_id: None,
            role_type: "admin".to_string(),
            permissions: None,
            is_active: true,
            expires_at: None,
            rotated_at: None,
            last_used_at: last_used.then_some(now),
            created_at: now,
            updated_at: now,
            service_id: None,
            project_id: None,
            environment_id: None,
            bundle_id: None,
        }
    }

    fn state_over(
        db: sea_orm::DatabaseConnection,
    ) -> (Arc<ApiKeyState>, Arc<RecordingAuditLogger>) {
        let audit = Arc::new(RecordingAuditLogger::default());
        let state = Arc::new(ApiKeyState {
            api_key_service: Arc::new(ApiKeyService::new(Arc::new(db))),
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            audit_service: audit.clone(),
            sensitive_action_authorizer: Arc::new(RequireVerificationAuthorizer),
            agent_key_listener: None,
        });
        (state, audit)
    }

    #[derive(Default)]
    struct RecordingAuditLogger {
        entries: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl temps_core::AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let payload = operation.serialize()?;
            self.entries
                .lock()
                .unwrap()
                .push((operation.operation_type(), payload));
            Ok(())
        }
    }

    #[tokio::test]
    async fn ai_harness_status_route_requires_authentication() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let router = Router::new()
            .route("/api-keys/ai-harness/status", get(get_ai_harness_status))
            .with_state(guarded_state());
        let response = router
            .oneshot(
                Request::get("/api-keys/ai-harness/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn ai_harness_status_requires_api_key_read_permission() {
        let result =
            get_ai_harness_status(RequireAuth(user_auth(Role::Reader)), State(guarded_state()))
                .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("a reader without api_keys:read must be refused"),
        };
        assert_eq!(error.status_code, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn ai_harness_status_returns_the_typed_status_without_secrets() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![harness_key_model(false)]])
            .append_query_results([Vec::<temps_entities::api_keys::Model>::new()])
            .into_connection();
        let (state, _) = state_over(db);

        let response = get_ai_harness_status(RequireAuth(user_auth(Role::Admin)), State(state))
            .await
            .unwrap_or_else(|_| panic!("status lookup succeeds"))
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "waiting");
        assert_eq!(json["key_id"], 12);
        assert_eq!(json["setup_path"], "/setup/ai");
        assert!(!String::from_utf8_lossy(&body).contains("stored-hash"));
    }

    #[tokio::test]
    async fn ai_harness_status_database_failure_is_a_problem_document() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("api_keys unavailable".into())])
            .into_connection();
        let (state, _) = state_over(db);

        let error =
            match get_ai_harness_status(RequireAuth(user_auth(Role::Admin)), State(state)).await {
                Err(error) => error,
                Ok(_) => panic!("a database failure must surface"),
            };
        assert_eq!(error.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(error.body.contains_key("title"));
    }

    #[tokio::test]
    async fn updating_a_key_is_audit_logged_without_its_secret() {
        let stored = harness_key_model(false);
        let mut updated = stored.clone();
        updated.is_active = false;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored]])
            .append_query_results([vec![updated]])
            .into_connection();
        let (state, audit) = state_over(db);

        let response = update_api_key(
            RequireAuth(user_auth(Role::Admin)),
            State(state),
            Extension(request_metadata()),
            Path(12),
            Json(UpdateApiKeyRequest {
                is_active: Some(false),
                ..Default::default()
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("update succeeds"))
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let entries = audit.entries.lock().unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].0, "API_KEY_UPDATED");
        let payload: serde_json::Value = serde_json::from_str(&entries[0].1).unwrap();
        assert_eq!(payload["api_key_id"], 12);
        assert_eq!(payload["changed_fields"], serde_json::json!(["is_active"]));
        assert_eq!(payload["is_active"], false);
        assert!(!entries[0].1.contains("stored-hash"));
    }

    #[tokio::test]
    async fn changing_a_keys_allowed_networks_is_returned_and_audit_logged() {
        let stored = harness_key_model(false);
        let mut updated = stored.clone();
        updated.allowed_cidrs = Some(vec!["203.0.113.0/24".to_string()]);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored]])
            .append_query_results([vec![updated]])
            .into_connection();
        let (state, audit) = state_over(db);

        let response = update_api_key(
            RequireAuth(user_auth(Role::Admin)),
            State(state),
            Extension(request_metadata()),
            Path(12),
            Json(UpdateApiKeyRequest {
                allowed_cidrs: Some(vec!["203.0.113.9/24".to_string()]),
                ..Default::default()
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("update succeeds"))
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body: ApiKeyResponse = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body.allowed_cidrs, Some(vec!["203.0.113.0/24".to_string()]));

        let entries = audit.entries.lock().unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].0, "API_KEY_UPDATED");
        let payload: serde_json::Value = serde_json::from_str(&entries[0].1).unwrap();
        assert_eq!(
            payload["changed_fields"],
            serde_json::json!(["allowed_cidrs"])
        );
        assert_eq!(
            payload["allowed_cidrs"],
            serde_json::json!(["203.0.113.0/24"])
        );
        assert!(!entries[0].1.contains("stored-hash"));
    }

    #[tokio::test]
    async fn an_allowed_network_that_is_not_a_cidr_is_a_400_and_is_not_audited() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![harness_key_model(false)]])
            .into_connection();
        let (state, audit) = state_over(db);

        let error = match update_api_key(
            RequireAuth(user_auth(Role::Admin)),
            State(state),
            Extension(request_metadata()),
            Path(12),
            Json(UpdateApiKeyRequest {
                allowed_cidrs: Some(vec!["the office".to_string()]),
                ..Default::default()
            }),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("an entry that is not a network must not report success"),
        };
        assert_eq!(error.status_code, StatusCode::BAD_REQUEST);
        assert_eq!(
            error.body.get("error_code"),
            Some(&serde_json::json!("VALIDATION_ERROR"))
        );
        let detail = error.body.get("detail").and_then(|detail| detail.as_str());
        assert!(
            detail.is_some_and(|detail| detail.contains("the office")),
            "{detail:?}"
        );
        assert!(audit.entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn activating_or_deactivating_a_key_is_audit_logged_without_its_secret() {
        for active in [false, true] {
            let stored = harness_key_model(false);
            let mut updated = stored.clone();
            updated.is_active = active;
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![stored]])
                .append_query_results([vec![updated]])
                .into_connection();
            let (state, audit) = state_over(db);

            let auth = RequireAuth(user_auth(Role::Admin));
            let result = if active {
                activate_api_key(auth, State(state), Extension(request_metadata()), Path(12))
                    .await
                    .map(IntoResponse::into_response)
            } else {
                deactivate_api_key(auth, State(state), Extension(request_metadata()), Path(12))
                    .await
                    .map(IntoResponse::into_response)
            };
            let response = result.unwrap_or_else(|_| panic!("the change succeeds"));
            assert_eq!(response.status(), StatusCode::OK);

            let entries = audit.entries.lock().unwrap();
            assert_eq!(entries.len(), 1, "{entries:?}");
            assert_eq!(entries[0].0, "API_KEY_UPDATED");
            let payload: serde_json::Value = serde_json::from_str(&entries[0].1).unwrap();
            assert_eq!(payload["api_key_id"], 12);
            assert_eq!(payload["changed_fields"], serde_json::json!(["is_active"]));
            assert_eq!(payload["is_active"], active);
            assert!(!entries[0].1.contains("stored-hash"));
        }
    }

    #[tokio::test]
    async fn a_refused_permission_change_is_a_400_and_is_not_audited() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![harness_key_model(false)]])
            .into_connection();
        let (state, audit) = state_over(db);

        let error = match update_api_key(
            RequireAuth(user_auth(Role::Admin)),
            State(state),
            Extension(request_metadata()),
            Path(12),
            Json(update_request(Some(vec!["projects:read"]))),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("a permission change must not report success"),
        };
        assert_eq!(error.status_code, StatusCode::BAD_REQUEST);
        assert_eq!(
            error.body.get("error_code"),
            Some(&serde_json::json!("API_KEY_PERMISSIONS_IMMUTABLE"))
        );
        assert!(audit.entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deleting_a_key_is_audit_logged_without_its_secret() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![harness_key_model(false)]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let (state, audit) = state_over(db);

        let response = delete_api_key(
            RequireAuth(user_auth(Role::Admin)),
            State(state),
            Extension(request_metadata()),
            Path(12),
        )
        .await
        .unwrap_or_else(|_| panic!("delete succeeds"))
        .into_response();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let entries = audit.entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        let (operation, payload) = &entries[0];
        assert_eq!(operation, "API_KEY_DELETED");
        assert!(payload.contains("\"api_key_id\":12"), "{payload}");
        assert!(payload.contains(crate::ai_harness::AI_HARNESS_KEY_NAME));
        assert!(!payload.contains("stored-hash"));
    }

    #[tokio::test]
    async fn deleting_a_missing_key_is_404_and_not_audited() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::api_keys::Model>::new()])
            .into_connection();
        let (state, audit) = state_over(db);

        let error = match delete_api_key(
            RequireAuth(user_auth(Role::Admin)),
            State(state),
            Extension(request_metadata()),
            Path(77),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("deleting a missing key must fail"),
        };
        assert_eq!(error.status_code, StatusCode::NOT_FOUND);
        assert!(audit.entries.lock().unwrap().is_empty());
    }

    /// State whose policy lets sensitive actions through, over `db`, which
    /// the test keeps to read what was written.
    fn permissive_state(db: &Arc<sea_orm::DatabaseConnection>) -> Arc<ApiKeyState> {
        Arc::new(ApiKeyState {
            api_key_service: Arc::new(ApiKeyService::new(db.clone())),
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            audit_service: Arc::new(NoopAuditLogger),
            sensitive_action_authorizer: Arc::new(AllowAuthorizer),
            agent_key_listener: None,
        })
    }

    /// Every statement run on `db`, with its values.
    fn statements(db: Arc<sea_orm::DatabaseConnection>) -> Vec<String> {
        Arc::try_unwrap(db)
            .expect("the state released the database")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| format!("{} {:?}", statement.sql, statement.values))
            .collect()
    }

    /// Key 7, the one [`api_key_auth`] authenticates as.
    fn calling_key(networks: Option<&[&str]>, days: i64) -> temps_entities::api_keys::Model {
        temps_entities::api_keys::Model {
            id: 7,
            name: "caller".to_string(),
            allowed_cidrs: networks.map(|list| list.iter().map(|n| n.to_string()).collect()),
            expires_at: Some(Utc::now() + chrono::Duration::days(days)),
            ..harness_key_model(false)
        }
    }

    fn networks(list: &[&str]) -> UpdateApiKeyRequest {
        UpdateApiKeyRequest {
            allowed_cidrs: Some(list.iter().map(|n| n.to_string()).collect()),
            ..Default::default()
        }
    }

    fn assert_exceeds_caller(error: &Problem, detail: &str) {
        assert_eq!(error.status_code, StatusCode::FORBIDDEN, "{:?}", error.body);
        assert_eq!(
            error.body.get("error_code"),
            Some(&serde_json::json!("API_KEY_EXCEEDS_CALLER"))
        );
        let found = error.body.get("detail").and_then(|d| d.as_str());
        assert!(found.is_some_and(|d| d.contains(detail)), "{found:?}");
    }

    async fn update_with(
        db: &Arc<sea_orm::DatabaseConnection>,
        auth: AuthContext,
        api_key_id: i32,
        request: UpdateApiKeyRequest,
    ) -> Result<axum::response::Response, Problem> {
        update_api_key(
            RequireAuth(auth),
            State(permissive_state(db)),
            Extension(request_metadata()),
            Path(api_key_id),
            Json(request),
        )
        .await
        .map(IntoResponse::into_response)
    }

    /// One request from an allowed address must not turn a restricted key
    /// into one usable from anywhere, on the key itself or on another.
    #[tokio::test]
    async fn an_api_key_cannot_widen_or_clear_a_list_of_allowed_networks() {
        for target in [7, 12] {
            for requested in [&[][..], &["203.0.112.0/23"], &["0.0.0.0/0", "::/0"]] {
                let mut stored = calling_key(Some(&["203.0.113.0/24"]), 30);
                stored.id = target;
                let db = Arc::new(
                    MockDatabase::new(DatabaseBackend::Postgres)
                        .append_query_results([vec![stored]])
                        .into_connection(),
                );
                let error =
                    update_with(&db, api_key_auth(Role::Admin), target, networks(requested))
                        .await
                        .expect_err("an API key must not widen a list");
                assert_exceeds_caller(&error, &format!("API key {target}"));
                assert!(
                    !statements(db)
                        .iter()
                        .any(|sql| sql.contains("UPDATE \"api_keys\"")),
                    "nothing is written"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_api_key_may_narrow_its_own_networks() {
        let stored = calling_key(Some(&["203.0.113.0/24"]), 30);
        let narrowed = calling_key(Some(&["203.0.113.16/28"]), 30);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![stored]])
                .append_query_results([vec![narrowed]])
                .into_connection(),
        );
        // The IPv4-mapped spelling of a part of the list.
        let response = update_with(
            &db,
            api_key_auth(Role::Admin),
            7,
            networks(&["::ffff:203.0.113.16/124"]),
        )
        .await
        .unwrap_or_else(|error| panic!("narrowing succeeds: {:?}", error.body));
        assert_eq!(response.status(), StatusCode::OK);
        assert!(statements(db)
            .iter()
            .any(|sql| sql.contains("UPDATE \"api_keys\"") && sql.contains("203.0.113.16/28")));
    }

    #[tokio::test]
    async fn an_api_key_cannot_extend_itself_or_another_key_past_its_own_expiry() {
        for (target, stored_days) in [(7, 30), (12, 5)] {
            let mut stored = calling_key(None, stored_days);
            stored.id = target;
            // Rows are locked in id order, and a key changing itself once.
            let locked = if target == 7 {
                vec![vec![stored]]
            } else {
                vec![vec![calling_key(None, 30)], vec![stored]]
            };
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(locked)
                    .into_connection(),
            );
            let error = update_with(
                &db,
                api_key_auth(Role::Admin),
                target,
                UpdateApiKeyRequest {
                    expires_at: Some(Some(Utc::now() + chrono::Duration::days(60))),
                    ..Default::default()
                },
            )
            .await
            .expect_err("a key must not outlive the one extending it");
            assert_exceeds_caller(&error, "API key 7 expires at");
            assert!(
                error.body.contains_key("latest_expires_at"),
                "the CLI offers the longest life instead"
            );
            assert!(!statements(db)
                .iter()
                .any(|sql| sql.contains("UPDATE \"api_keys\"")));
        }
    }

    /// A person may widen a list, after the verification any other sensitive
    /// action asks for; narrowing one asks for nothing.
    #[tokio::test]
    async fn a_session_widens_a_list_only_after_step_up() {
        let restricted = || {
            let mut key = harness_key_model(false);
            key.allowed_cidrs = Some(vec!["203.0.113.0/24".to_string()]);
            key
        };
        for requested in [&[][..], &["203.0.112.0/23"]] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![restricted()]])
                .into_connection();
            let (state, audit) = state_over(db);
            let error = update_api_key(
                RequireAuth(persisted_admin_auth()),
                State(state),
                Extension(request_metadata()),
                Path(12),
                Json(networks(requested)),
            )
            .await
            .map(|_| ())
            .expect_err("widening asks for a verification");
            assert_eq!(error.status_code, StatusCode::PRECONDITION_REQUIRED);
            assert_eq!(
                error.body.get("action"),
                Some(&serde_json::json!("widen_api_key_networks"))
            );
            assert!(audit.entries.lock().unwrap().is_empty());
        }

        // Verified: decided again on the row, then written.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![restricted()]])
                .append_query_results([vec![restricted()]])
                .append_query_results([vec![harness_key_model(false)]])
                .into_connection(),
        );
        update_with(&db, persisted_admin_auth(), 12, networks(&[]))
            .await
            .unwrap_or_else(|error| panic!("widening succeeds: {:?}", error.body));
        assert!(statements(db)
            .iter()
            .any(|sql| sql.contains("UPDATE \"api_keys\"")));

        let mut narrowed = restricted();
        narrowed.allowed_cidrs = Some(vec!["203.0.113.9/32".to_string()]);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![restricted()]])
            .append_query_results([vec![narrowed]])
            .into_connection();
        let (state, _) = state_over(db);
        update_api_key(
            RequireAuth(persisted_admin_auth()),
            State(state),
            Extension(request_metadata()),
            Path(12),
            Json(networks(&["203.0.113.9"])),
        )
        .await
        .map(|_| ())
        .unwrap_or_else(|error| panic!("narrowing asks for nothing: {:?}", error.body));
    }

    async fn create_with(
        db: &Arc<sea_orm::DatabaseConnection>,
        request: CreateApiKeyRequest,
    ) -> Result<axum::response::Response, Problem> {
        create_api_key(
            RequireAuth(api_key_auth(Role::Admin)),
            State(permissive_state(db)),
            Extension(request_metadata()),
            Json(request),
        )
        .await
        .map(IntoResponse::into_response)
    }

    #[tokio::test]
    async fn a_key_created_by_a_restricted_key_is_held_to_its_limits() {
        // Neither networks nor an expiry asked for: both are the caller's.
        let caller = calling_key(Some(&["203.0.113.0/24"]), 10);
        let expires_at = caller.expires_at.unwrap();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![caller]])
                .append_query_results([
                    Vec::<temps_entities::api_keys::Model>::new(),
                    vec![calling_key(Some(&["203.0.113.0/24"]), 10)],
                ])
                .into_connection(),
        );
        create_with(&db, custom_request(vec!["projects:read"]))
            .await
            .unwrap_or_else(|error| panic!("creation succeeds: {:?}", error.body));
        let inserted = statements(db)
            .into_iter()
            .find(|sql| sql.contains("INSERT"))
            .expect("the key is inserted");
        assert!(inserted.contains("203.0.113.0/24"), "{inserted}");
        let stamp = expires_at.format("%Y-%m-%dT%H:%M:%S").to_string();
        assert!(inserted.contains(&stamp), "{stamp} not in {inserted}");

        // Asking for more is refused, not quietly cut down.
        for (request, detail) in [
            (
                CreateApiKeyRequest {
                    allowed_cidrs: Some(vec![]),
                    ..custom_request(vec!["projects:read"])
                },
                "203.0.113.0/24",
            ),
            (
                CreateApiKeyRequest {
                    allowed_cidrs: Some(vec!["203.0.113.4".into(), "198.51.100.4".into()]),
                    ..custom_request(vec!["projects:read"])
                },
                "203.0.113.0/24",
            ),
            (
                CreateApiKeyRequest {
                    expires_at: Some(Utc::now() + chrono::Duration::days(11)),
                    ..custom_request(vec!["projects:read"])
                },
                "API key 7 expires at",
            ),
        ] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![calling_key(Some(&["203.0.113.0/24"]), 10)]])
                    .into_connection(),
            );
            let error = create_with(&db, request)
                .await
                .expect_err("a key must not issue one with fewer limits");
            assert_exceeds_caller(&error, detail);
            assert!(!statements(db).iter().any(|sql| sql.contains("INSERT")));
        }
    }

    /// Rotating returns a secret, so an unrestricted key rotated by a
    /// restricted one takes on that one's limits, and the response says so.
    #[tokio::test]
    async fn a_key_rotated_by_a_restricted_key_takes_on_its_limits() {
        let caller = calling_key(Some(&["203.0.113.0/24"]), 10);
        let expires_at = caller.expires_at;
        let mut limited = harness_key_model(false);
        limited.allowed_cidrs = caller.allowed_cidrs.clone();
        limited.expires_at = caller.expires_at;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // read for its role, the caller locked, then the key (rows
                // are locked in id order), the update
                .append_query_results([vec![harness_key_model(false)]])
                .append_query_results([vec![caller]])
                .append_query_results([vec![harness_key_model(false)]])
                .append_query_results([vec![limited]])
                // and what the old secret asked for, withdrawn
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let audit = Arc::new(RecordingAuditLogger::default());
        let state = Arc::new(ApiKeyState {
            api_key_service: Arc::new(ApiKeyService::new(db.clone())),
            telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            audit_service: audit.clone(),
            sensitive_action_authorizer: Arc::new(AllowAuthorizer),
            agent_key_listener: None,
        });
        let response = rotate_api_key(
            RequireAuth(api_key_auth(Role::Admin)),
            State(state),
            Extension(request_metadata()),
            Path(12),
        )
        .await
        .unwrap_or_else(|error| panic!("rotation succeeds: {:?}", error.body))
        .into_response();
        let body: CreateApiKeyResponse = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        let warning = body.warning.expect("the change is reported");
        assert!(warning.contains("203.0.113.0/24"), "{warning}");
        // The audit entry says what the key is left with, not only that its
        // secret changed.
        let entries = audit.entries.lock().unwrap().clone();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].0, "API_KEY_ROTATED");
        let entry: serde_json::Value = serde_json::from_str(&entries[0].1).unwrap();
        assert_eq!(
            entry["allowed_cidrs"],
            serde_json::json!(["203.0.113.0/24"])
        );
        assert_eq!(entry["expires_at"], serde_json::json!(expires_at));
        let updated = statements(db)
            .into_iter()
            .find(|sql| sql.contains("UPDATE \"api_keys\""))
            .expect("the key is updated");
        assert!(updated.contains("203.0.113.0/24"), "{updated}");
        assert!(updated.contains("\"expires_at\" ="), "{updated}");
    }
}

#[cfg(test)]
mod limits_tests;
