// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP handlers for the image policy.

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use temps_authz::{
    deny_deployment_token, permission_guard, project_access_guard, project_permission_guard,
    project_scope_guard, AuthContext, RequireAuth,
};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditOperation, RequestMetadata};
use tracing::error;
use utoipa::OpenApi;

use super::audit::{
    AuditContext, EnvironmentImagePolicyUpdatedAudit, ServerImagePolicyUpdatedAudit,
};
use super::types::{
    EnvironmentImagePolicyResponse, ImagePolicyAppState, ServerImagePolicyResponse,
    UpdateImagePolicyRequest,
};
use crate::error::{ImageAdmissionError, ImagePolicyError};
use crate::services::{PolicyChange, PolicyScope};

#[derive(OpenApi)]
#[openapi(
    paths(
        get_server_image_policy,
        update_server_image_policy,
        get_environment_image_policy,
        update_environment_image_policy,
    ),
    components(schemas(
        ServerImagePolicyResponse,
        EnvironmentImagePolicyResponse,
        UpdateImagePolicyRequest,
    )),
    tags((
        name = "Image Policy",
        description = "Which container images the server and its environments may run"
    ))
)]
pub struct ImagePolicyApiDoc;

pub fn configure_routes() -> Router<Arc<ImagePolicyAppState>> {
    Router::new()
        .route(
            "/image-policy",
            get(get_server_image_policy).put(update_server_image_policy),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/image-policy",
            get(get_environment_image_policy).put(update_environment_image_policy),
        )
}

impl From<ImagePolicyError> for Problem {
    fn from(error: ImagePolicyError) -> Self {
        let (status, title) = match &error {
            ImagePolicyError::EnvironmentNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Environment Not Found")
            }
            ImagePolicyError::StaleWrite { .. } => (StatusCode::CONFLICT, "Image Policy Changed"),
            ImagePolicyError::Database { .. } => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
            }
        };
        problemdetails::new(status)
            .with_title(title)
            .with_detail(error.to_string())
    }
}

/// The type of every problem that means "this server's or environment's
/// policy does not allow that image".
pub const IMAGE_NOT_ALLOWED_PROBLEM_TYPE: &str = "https://temps.sh/probs/image-not-allowed";

impl From<ImageAdmissionError> for Problem {
    fn from(error: ImageAdmissionError) -> Self {
        let detail = error.to_string();
        match error {
            ImageAdmissionError::InvalidReference(_) => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Image Reference")
                    .with_detail(detail)
            }
            ImageAdmissionError::DigestRequired { .. }
            | ImageAdmissionError::DigestNotRecorded { .. } => {
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_type(IMAGE_NOT_ALLOWED_PROBLEM_TYPE)
                    .with_title("Image Digest Required")
                    .with_detail(detail)
            }
            ImageAdmissionError::PolicyUnavailable(_) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Image Policy Unavailable")
                    .with_detail(detail)
            }
        }
    }
}

fn audit_context(auth: &AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

async fn record(state: &ImagePolicyAppState, audit: &dyn AuditOperation) {
    if let Err(e) = state.audit_service.create_audit_log(audit).await {
        error!(
            operation = %audit.operation_type(),
            "Failed to create audit log for an image policy change: {e}"
        );
    }
}

/// The whole server's policy reaches every project at once, so a permission
/// that a narrower role or a scoped key can hold is not enough to change it.
fn require_instance_admin(auth: &AuthContext) -> Result<(), Problem> {
    if auth.is_instance_admin() {
        return Ok(());
    }
    Err(ErrorBuilder::new(StatusCode::FORBIDDEN)
        .type_("https://temps.sh/probs/insufficient-permissions")
        .title("Instance Administrator Required")
        .detail(
            "The image policy of the whole server can only be changed by an instance administrator",
        )
        .value(
            "required_role",
            temps_authz::Role::PlatformAdmin.to_string(),
        )
        .value("user_role", auth.effective_role.to_string())
        .build())
}

/// Get the server's image policy
#[utoipa::path(
    tag = "Image Policy",
    get,
    path = "/image-policy",
    responses(
        (status = 200, description = "The policy that applies to every environment", body = ServerImagePolicyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_server_image_policy(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ImagePolicyAppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);

    let policy = state.policy_service.get(PolicyScope::Server).await?;
    Ok(Json(ServerImagePolicyResponse::from(policy)))
}

/// Change the server's image policy
///
/// Applies to every environment from the next deployment on; what already
/// runs keeps running. Only an instance administrator may change it.
#[utoipa::path(
    tag = "Image Policy",
    put,
    path = "/image-policy",
    request_body = UpdateImagePolicyRequest,
    responses(
        (status = 200, description = "Policy changed", body = ServerImagePolicyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an instance administrator"),
        (status = 409, description = "The policy changed since it was read"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_server_image_policy(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ImagePolicyAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateImagePolicyRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    require_instance_admin(&auth)?;

    let (before, after) = state
        .policy_service
        .update(PolicyScope::Server, change(&auth, &request))
        .await?;
    record(
        &state,
        &ServerImagePolicyUpdatedAudit {
            context: audit_context(&auth, &metadata),
            old_require_digest: before.require_digest,
            new_require_digest: after.require_digest,
            revision: after.revision,
        },
    )
    .await;
    Ok(Json(ServerImagePolicyResponse::from(after)))
}

/// Get an environment's image policy
#[utoipa::path(
    tag = "Image Policy",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/image-policy",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, description = "The environment's own policy and what applies with the server's", body = EnvironmentImagePolicyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Environment not found in this project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_environment_image_policy(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ImagePolicyAppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, &state.project_access_checker);

    let environment = state
        .policy_service
        .get(PolicyScope::Environment {
            project_id,
            environment_id,
        })
        .await?;
    environment_response(&state, environment).await
}

/// Change an environment's image policy
///
/// An environment can add a rule the server does not have. It cannot lift
/// one the server has.
#[utoipa::path(
    tag = "Image Policy",
    put,
    path = "/projects/{project_id}/environments/{environment_id}/image-policy",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    request_body = UpdateImagePolicyRequest,
    responses(
        (status = 200, description = "Policy changed", body = EnvironmentImagePolicyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Environment not found in this project"),
        (status = 409, description = "The policy changed since it was read"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_environment_image_policy(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ImagePolicyAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Json(request): Json<UpdateImagePolicyRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        EnvironmentsWrite,
        project_id,
        &state.project_access_checker
    );

    let (before, after) = state
        .policy_service
        .update(
            PolicyScope::Environment {
                project_id,
                environment_id,
            },
            change(&auth, &request),
        )
        .await?;
    record(
        &state,
        &EnvironmentImagePolicyUpdatedAudit {
            context: audit_context(&auth, &metadata),
            project_id,
            environment_id,
            old_require_digest: before.require_digest,
            new_require_digest: after.require_digest,
            revision: after.revision,
        },
    )
    .await;
    environment_response(&state, after).await
}

fn change(auth: &AuthContext, request: &UpdateImagePolicyRequest) -> PolicyChange {
    PolicyChange {
        require_digest: request.require_digest,
        expected_revision: request.expected_revision,
        updated_by: auth.user_id_opt(),
    }
}

async fn environment_response(
    state: &ImagePolicyAppState,
    environment: crate::services::StoredImagePolicy,
) -> Result<Json<EnvironmentImagePolicyResponse>, Problem> {
    let server = state.policy_service.get(PolicyScope::Server).await?;
    Ok(Json(EnvironmentImagePolicyResponse::new(
        environment,
        &server,
    )))
}

#[cfg(test)]
mod tests;
