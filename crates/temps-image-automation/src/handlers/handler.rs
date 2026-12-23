// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP handlers for image sources (ADR-140).
//!
//! Reading a source needs `deployments:read`. Every write needs
//! `deployments:create`: whoever can point an environment at an image can
//! deploy that image. Deployment tokens, the credential a running workload
//! holds, carry neither permission and are refused on every write before the
//! permission is even consulted.

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use temps_authz::{
    deny_deployment_token, project_permission_guard, project_scope_guard, RequireAuth,
};
use temps_core::problemdetails::{self, Problem};
use temps_core::RequestMetadata;
use tracing::error;
use utoipa::OpenApi;

use super::types::{
    ImageAutomationAppState, ImageSourceDeploymentResponse, ImageSourceResponse,
    ImageSourceStatusResponse, PutImageSourceRequest, SyncImageSourceRequest,
};
use crate::audit::{
    AuditContext, ImageSourceDeletedAudit, ImageSourceSavedAudit, ImageSourceSnapshot,
    ImageSourceSyncRequestedAudit,
};
use crate::error::ImageAutomationError;
use crate::policy::PolicyKind;

#[derive(OpenApi)]
#[openapi(
    paths(
        get_image_source,
        put_image_source,
        delete_image_source,
        sync_image_source,
    ),
    components(schemas(
        PutImageSourceRequest,
        SyncImageSourceRequest,
        ImageSourceResponse,
        ImageSourceDeploymentResponse,
        ImageSourceStatusResponse,
        PolicyKind,
    )),
    tags((
        name = "Image Automation",
        description = "Environments that follow an image in a registry and redeploy when it changes"
    ))
)]
pub struct ImageAutomationApiDoc;

pub fn configure_routes() -> Router<Arc<ImageAutomationAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/environments/{environment_id}/image-source",
            get(get_image_source)
                .put(put_image_source)
                .delete(delete_image_source),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/image-source/sync",
            post(sync_image_source),
        )
}

impl From<ImageAutomationError> for Problem {
    fn from(error: ImageAutomationError) -> Self {
        match error {
            ImageAutomationError::ProjectNotFound { project_id } => {
                temps_core::api_problems::project_not_found(project_id)
            }

            ImageAutomationError::EnvironmentNotFound { .. } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("Environment Not Found")
                    .with_detail(error.to_string())
            }

            ImageAutomationError::SourceNotFound { .. } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("Image Source Not Found")
                    .with_detail(error.to_string())
            }

            ImageAutomationError::InvalidImage(_) => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Image")
                .with_detail(error.to_string()),

            ImageAutomationError::InvalidPolicy(_) => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Image Policy")
                .with_detail(error.to_string()),

            ImageAutomationError::InvalidInterval { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Scan Interval")
                    .with_detail(error.to_string())
            }

            ImageAutomationError::PreviewEnvironment { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Preview Environments Cannot Follow An Image")
                    .with_detail(error.to_string())
            }

            ImageAutomationError::ProjectNotDeployable { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Project Cannot Follow An Image")
                    .with_detail(error.to_string())
            }

            // Not a permission the caller lacks on this route: no caller may
            // automate this project, so 409 on the project's state.
            ImageAutomationError::HostDockerAccess { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Project Holds Host Docker Access")
                    .with_detail(error.to_string())
            }

            ImageAutomationError::SourcePaused { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Image Source Is Paused")
                .with_detail(error.to_string()),

            ImageAutomationError::ConcurrentWrite { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Image Source Changed")
                    .with_detail(error.to_string())
            }

            ImageAutomationError::Database { .. } => {
                error!("Image source database error: {}", error);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail("An internal database error occurred")
            }

            // Only the reconciler queues deployments; no handler produces
            // this, but the mapping stays explicit.
            ImageAutomationError::Queue { .. } => {
                error!("Image deployment could not be queued: {}", error);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Could Not Be Queued")
                    .with_detail("The deployment could not be queued")
            }
        }
    }
}

fn audit_context(auth: &temps_authz::AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

/// Whether an environment follows an image, and the state of its last scan.
#[utoipa::path(
    tag = "Image Automation",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/image-source",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, description = "The environment's image source, if it has one", body = ImageSourceStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Project or environment not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_image_source(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ImageAutomationAppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        DeploymentsRead,
        project_id,
        &state.project_access_checker
    );

    let status = state
        .source_service
        .status(project_id, environment_id)
        .await?;
    Ok(Json(ImageSourceStatusResponse::from(status)))
}

/// Make an environment follow an image, or change what it follows.
///
/// Changing the repository or the policy forgets the scan state: the next
/// scan deploys what it resolves. Changing only the interval or `paused`
/// keeps it. A source stays paused unless `paused` is `false`.
#[utoipa::path(
    tag = "Image Automation",
    put,
    path = "/projects/{project_id}/environments/{environment_id}/image-source",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    request_body = PutImageSourceRequest,
    responses(
        (status = 200, description = "Image source saved", body = ImageSourceResponse),
        (status = 400, description = "Invalid image, policy or interval"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Project or environment not found"),
        (status = 409, description = "The project cannot follow an image, or the source changed concurrently"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn put_image_source(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ImageAutomationAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Json(request): Json<PutImageSourceRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    // A deployment token is the credential a running workload holds. It must
    // not be able to choose the image its own environment deploys next.
    deny_deployment_token!(auth);
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        &state.project_access_checker
    );

    let saved = state
        .source_service
        .put(
            project_id,
            environment_id,
            request.into(),
            auth.user_id_opt(),
        )
        .await?;

    let audit = ImageSourceSavedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        environment_id,
        source_id: saved.after.id,
        before: saved.before.as_ref().map(ImageSourceSnapshot::from),
        after: ImageSourceSnapshot::from(&saved.after),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log for image source save: {}", e);
    }

    let history = state.source_service.history(&saved.after).await?;
    Ok(Json(ImageSourceResponse::new(saved.after, history)))
}

/// Stop an environment following an image. Its deployments are untouched.
#[utoipa::path(
    tag = "Image Automation",
    delete,
    path = "/projects/{project_id}/environments/{environment_id}/image-source",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 204, description = "Image source removed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Environment not found, or it follows no image"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_image_source(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ImageAutomationAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    // A deployment token is the credential a running workload holds. It must
    // not be able to choose the image its own environment deploys next.
    deny_deployment_token!(auth);
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        &state.project_access_checker
    );

    let removed = state
        .source_service
        .delete(project_id, environment_id)
        .await?;

    let audit = ImageSourceDeletedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        environment_id,
        source_id: removed.id,
        removed: ImageSourceSnapshot::from(&removed),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log for image source delete: {}", e);
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Scan the registry now instead of waiting for the interval.
///
/// The scan runs in the background; read the source again to see its result.
/// With `redeploy`, the digest that was last attempted is forgotten first, so
/// the scan deploys what the registry serves even if it was deployed before,
/// unless the environment already runs exactly that image.
#[utoipa::path(
    tag = "Image Automation",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/image-source/sync",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    request_body(content = Option<SyncImageSourceRequest>, description = "Optional; an empty request scans without forgetting the attempted digest"),
    responses(
        (status = 202, description = "Scan scheduled", body = ImageSourceResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Environment not found, or it follows no image"),
        (status = 409, description = "The image source is paused"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn sync_image_source(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ImageAutomationAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    request: Option<Json<SyncImageSourceRequest>>,
) -> Result<impl IntoResponse, Problem> {
    // The body is optional: a bare POST is "scan now".
    let request = request.map(|Json(request)| request).unwrap_or_default();
    project_scope_guard!(auth, project_id);
    // A deployment token is the credential a running workload holds. It must
    // not be able to choose the image its own environment deploys next.
    deny_deployment_token!(auth);
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        &state.project_access_checker
    );

    let source = state
        .source_service
        .request_sync(project_id, environment_id, request.redeploy)
        .await?;

    let audit = ImageSourceSyncRequestedAudit {
        context: audit_context(&auth, &metadata),
        project_id,
        environment_id,
        source_id: source.id,
        redeploy: request.redeploy,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log for image source sync: {}", e);
    }

    let history = state.source_service.history(&source).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(ImageSourceResponse::new(source, history)),
    ))
}

#[cfg(test)]
mod tests;
