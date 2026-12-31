// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP handlers for registry logins.
//!
//! A login serves the whole server, so the permission is an instance one
//! (`registry_logins:read`, `registry_logins:write`) and nothing else: a key
//! that rotates a registry password needs no access to the other settings.

use std::sync::Arc;

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use temps_authz::{deny_deployment_token, permission_guard, AuthContext, RequireAuth};
use temps_core::pagination::PageQuery;
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use tracing::error;
use utoipa::OpenApi;

use super::audit::{
    RegistryLoginCreatedAudit, RegistryLoginDeletedAudit, RegistryLoginUpdatedAudit,
};
use super::types::{
    CreateRegistryLoginRequest, RegistryLoginList, RegistryLoginResponse, RegistryLoginStatus,
    RegistryLoginsAppState, UpdateRegistryLoginRequest,
};
use crate::error::RegistryLoginError;

#[derive(OpenApi)]
#[openapi(
    paths(
        list_registry_logins,
        create_registry_login,
        get_registry_login,
        update_registry_login,
        delete_registry_login,
        check_registry_login,
    ),
    components(schemas(
        RegistryLoginList,
        RegistryLoginResponse,
        RegistryLoginStatus,
        CreateRegistryLoginRequest,
        UpdateRegistryLoginRequest,
    )),
    tags((
        name = "Registry Logins",
        description = "Accounts used to pull private images from container registries"
    ))
)]
pub struct RegistryLoginsApiDoc;

pub fn configure_routes() -> Router<Arc<RegistryLoginsAppState>> {
    Router::new()
        .route(
            "/registry-logins",
            get(list_registry_logins).post(create_registry_login),
        )
        .route(
            "/registry-logins/{login_id}",
            get(get_registry_login)
                .patch(update_registry_login)
                .delete(delete_registry_login),
        )
        .route(
            "/registry-logins/{login_id}/check",
            post(check_registry_login),
        )
}

impl From<RegistryLoginError> for Problem {
    fn from(error: RegistryLoginError) -> Self {
        if let RegistryLoginError::Settings {
            source: temps_config::ConfigServiceError::ChangeRefused(refusal),
            ..
        } = &error
        {
            return refusal.to_problem();
        }
        let (status, title) = match &error {
            RegistryLoginError::NotFound { .. } => {
                (StatusCode::NOT_FOUND, "Registry Login Not Found")
            }
            RegistryLoginError::ProjectNotFound { .. } => {
                (StatusCode::BAD_REQUEST, "Project Not Found")
            }
            RegistryLoginError::InvalidAddress(_) => {
                (StatusCode::BAD_REQUEST, "Invalid Registry Address")
            }
            RegistryLoginError::InvalidField { .. } => {
                (StatusCode::BAD_REQUEST, "Invalid Registry Login")
            }
            RegistryLoginError::PasswordNeeded { .. } => {
                (StatusCode::BAD_REQUEST, "Password Needed")
            }
            RegistryLoginError::RegistryTaken { .. } | RegistryLoginError::ProjectTaken { .. } => {
                (StatusCode::CONFLICT, "Registry Already Has a Login")
            }
            RegistryLoginError::StaleWrite { .. }
            | RegistryLoginError::SettingsDiffer { .. }
            | RegistryLoginError::KeyNotRecorded => {
                (StatusCode::CONFLICT, "Registry Login Changed")
            }
            RegistryLoginError::Encryption { .. }
            | RegistryLoginError::Settings { .. }
            | RegistryLoginError::Database { .. } => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
            }
        };
        problemdetails::new(status)
            .with_title(title)
            .with_detail(error.to_string())
    }
}

fn audit_context(auth: &AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

async fn record(state: &RegistryLoginsAppState, audit: &dyn AuditOperation) {
    if let Err(e) = state.audit_service.create_audit_log(audit).await {
        error!(
            operation = %audit.operation_type(),
            "Failed to create audit log for a registry login: {e}"
        );
    }
}

/// List registry logins
#[utoipa::path(
    tag = "Registry Logins",
    get,
    path = "/registry-logins",
    params(PageQuery),
    responses(
        (status = 200, description = "Registry logins, newest first", body = RegistryLoginList),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_registry_logins(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<RegistryLoginsAppState>>,
    Query(page): Query<PageQuery>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, RegistryLoginsRead);

    let (logins, total) = state.logins.list(page).await?;
    let items = logins.into_iter().map(Into::into).collect();
    Ok(Json(RegistryLoginList::new(items, total, page)))
}

/// Add a registry login
///
/// Used from the next pull on, by every project or by those it names, for
/// images of exactly this registry.
#[utoipa::path(
    tag = "Registry Logins",
    post,
    path = "/registry-logins",
    request_body = CreateRegistryLoginRequest,
    responses(
        (status = 201, description = "Login stored", body = RegistryLoginResponse),
        (status = 400, description = "Invalid registry, field or project"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 409, description = "The registry already has a login for these projects"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_registry_login(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<RegistryLoginsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateRegistryLoginRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, RegistryLoginsWrite);

    let login = state.logins.create(request.into()).await?;
    record(
        &state,
        &RegistryLoginCreatedAudit {
            context: audit_context(&auth, &metadata),
            registry_login_id: login.id(),
            login: (&login).into(),
        },
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(RegistryLoginResponse::from(login)),
    ))
}

/// Get a registry login
#[utoipa::path(
    tag = "Registry Logins",
    get,
    path = "/registry-logins/{login_id}",
    params(("login_id" = i32, Path, description = "Registry login ID")),
    responses(
        (status = 200, description = "The login, without its password", body = RegistryLoginResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Registry login not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_registry_login(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<RegistryLoginsAppState>>,
    Path(login_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, RegistryLoginsRead);

    let login = state.logins.get(login_id).await?;
    Ok(Json(RegistryLoginResponse::from(login)))
}

/// Change a registry login
///
/// Its stored password is only ever sent to the registry it was saved for:
/// moving a login to another registry needs the password again.
#[utoipa::path(
    tag = "Registry Logins",
    patch,
    path = "/registry-logins/{login_id}",
    params(("login_id" = i32, Path, description = "Registry login ID")),
    request_body = UpdateRegistryLoginRequest,
    responses(
        (status = 200, description = "Login changed", body = RegistryLoginResponse),
        (status = 400, description = "Invalid registry, field or project, or the password is needed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Registry login not found"),
        (status = 409, description = "It changed since it was read, or the registry already has a login for these projects"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_registry_login(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<RegistryLoginsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(login_id): Path<i32>,
    Json(request): Json<UpdateRegistryLoginRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, RegistryLoginsWrite);

    let password_changed = request.password.is_some();
    let (before, after) = state.logins.update(login_id, request.into()).await?;
    record(
        &state,
        &RegistryLoginUpdatedAudit {
            context: audit_context(&auth, &metadata),
            registry_login_id: login_id,
            before: (&before).into(),
            after: (&after).into(),
            password_changed,
        },
    )
    .await;
    Ok(Json(RegistryLoginResponse::from(after)))
}

/// Delete a registry login
///
/// Running containers are not touched. The next pull from this registry goes
/// without a login, or with another one that covers the project.
#[utoipa::path(
    tag = "Registry Logins",
    delete,
    path = "/registry-logins/{login_id}",
    params(("login_id" = i32, Path, description = "Registry login ID")),
    responses(
        (status = 204, description = "Login deleted"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Registry login not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_registry_login(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<RegistryLoginsAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(login_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, RegistryLoginsWrite);

    let login = state.logins.delete(login_id).await?;
    record(
        &state,
        &RegistryLoginDeletedAudit {
            context: audit_context(&auth, &metadata),
            registry_login_id: login_id,
            login: (&login).into(),
        },
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// Try a registry login now
///
/// Asks the registry whether it accepts the stored account, and stores the
/// answer. The same check runs by itself every hour.
#[utoipa::path(
    tag = "Registry Logins",
    post,
    path = "/registry-logins/{login_id}/check",
    params(("login_id" = i32, Path, description = "Registry login ID")),
    responses(
        (status = 200, description = "The login with the registry's answer in `status`", body = RegistryLoginResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Registry login not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn check_registry_login(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<RegistryLoginsAppState>>,
    Path(login_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, RegistryLoginsWrite);

    let login = state.watch.check_now(login_id).await?;
    Ok(Json(RegistryLoginResponse::from(login)))
}

#[cfg(test)]
mod tests;
