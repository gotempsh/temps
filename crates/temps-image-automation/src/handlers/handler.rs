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
    extract::{rejection::JsonRejection, Extension, Path, Query, State},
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
use temps_entities::environment_image_sources as sources;
use tracing::{error, warn};
use utoipa::OpenApi;

use super::types::{
    DeleteImageSourceQuery, ImageAutomationAppState, ImageSourceDeploymentResponse,
    ImageSourceResponse, ImageSourceStatusResponse, PutImageSourceRequest, SyncImageSourceRequest,
};
use crate::audit::{
    AuditContext, ImageSourceDeletedAudit, ImageSourceSavedAudit, ImageSourceSnapshot,
    ImageSourceSyncRequestedAudit,
};
use crate::error::ImageAutomationError;
use crate::policy::PolicyKind;
use crate::services::{ImageSourceService, SourceHistory};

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

            // The source is not the one the request was made for. Same title
            // as a concurrent create: either way the answer is to read it
            // again.
            ImageAutomationError::SourceChanged { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Image Source Changed")
                .with_detail(error.to_string()),

            ImageAutomationError::Database { .. } => {
                error!("Image source database error: {}", error);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail("An internal database error occurred")
            }

            // Only a scan deploys; no handler produces this one or the next
            // two, but the mapping stays explicit.
            ImageAutomationError::SourceRefused { source, .. } => Problem::from(source),
            ImageAutomationError::NeedsSecondPerson { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Environment Needs Approval")
                    .with_detail(error.to_string())
            }

            ImageAutomationError::Queue { .. } => {
                error!("Image deployment could not be queued: {}", error);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Could Not Be Queued")
                    .with_detail("The deployment could not be queued")
            }
        }
    }
}

/// Run a write and its audit entry on a task of their own, and wait for it.
///
/// Axum drops a handler's future when the client disconnects. Between the
/// write and its audit entry that would leave a saved, removed or rescanned
/// image source that the audit log never heard of. On its own task the pair
/// always finishes: a client that stays gets the result, and one that leaves
/// only stops waiting (dropping the `JoinHandle` detaches the task).
async fn run_to_completion<T, F>(operation: &'static str, work: F) -> Result<T, Problem>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, Problem>> + Send + 'static,
{
    let work = temps_core::saves::note_for_caller(work);
    let task = tokio::spawn(async move {
        let result = work.await;
        // Logged here: once the client is gone, nobody else sees a failure.
        // A refusal (4xx) is the caller's to read and is not worth a line.
        if let Some(problem) = result
            .as_ref()
            .err()
            .filter(|problem| problem.status_code.is_server_error())
        {
            warn!(
                operation,
                status = problem.status_code.as_u16(),
                detail = problem
                    .body
                    .get("detail")
                    .and_then(|detail| detail.as_str())
                    .unwrap_or_default(),
                "Image source write failed"
            );
        }
        result
    });
    match task.await {
        Ok(result) => result,
        Err(join_error) => {
            error!(operation, %join_error, "Image source write did not complete");
            Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Operation Did Not Complete")
                .with_detail(format!(
                    "The {operation} did not complete: {join_error}. Read the image source \
                     to see what was written."
                )))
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

/// The answer to a write that is already stored. Not being able to read how
/// the source's deployments went does not turn it into a failure.
async fn after_write(service: &ImageSourceService, source: sources::Model) -> ImageSourceResponse {
    let history = service.history(&source).await.unwrap_or_else(|error| {
        warn!(source_id = source.id, %error, "Could not load the deployments of an image source");
        SourceHistory::default()
    });
    ImageSourceResponse::new(source, history)
}

/// Make an environment follow an image, or change what it follows.
///
/// Changing the repository or the policy forgets the scan state: the next
/// scan deploys what it resolves. Changing only the interval or `paused`
/// keeps it, so resuming a source that was paused after a rollback does not
/// undo the rollback.
///
/// Send the `version` of the source the change was made from to have it
/// refused with `409`, and nothing written, when somebody else changed the
/// source meanwhile.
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
        (status = 409, description = "The project cannot follow an image, or the source is not the `version` the request names any more"),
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

    let context = audit_context(&auth, &metadata);
    let configured_by = auth.user_id_opt();
    let service = state.source_service.clone();
    let saved = run_to_completion("save of an image source", async move {
        let expected_version = request.version.clone();
        let saved = state
            .source_service
            .put(
                project_id,
                environment_id,
                request.into(),
                expected_version.as_deref(),
                configured_by,
            )
            .await?;

        let audit = ImageSourceSavedAudit {
            context,
            project_id,
            environment_id,
            source_id: saved.after.id,
            before: saved.before.as_ref().map(ImageSourceSnapshot::from),
            after: ImageSourceSnapshot::from(&saved.after),
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log for image source save: {}", e);
        }
        Ok(saved.after)
    })
    .await?;

    Ok(Json(after_write(&service, saved).await))
}

/// Stop an environment following an image. Its deployments are untouched.
///
/// `version` names the source that was read: only that one is removed. If
/// the environment follows something else by now the answer is `409` and the
/// source stays.
#[utoipa::path(
    tag = "Image Automation",
    delete,
    path = "/projects/{project_id}/environments/{environment_id}/image-source",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        DeleteImageSourceQuery
    ),
    responses(
        (status = 204, description = "Image source removed"),
        (status = 400, description = "No `version` was sent"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Environment not found, or it follows no image"),
        (status = 409, description = "The source is not the `version` the request names any more; nothing was removed"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_image_source(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ImageAutomationAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Query(query): Query<DeleteImageSourceQuery>,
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

    let context = audit_context(&auth, &metadata);
    run_to_completion("removal of an image source", async move {
        let removed = state
            .source_service
            .delete(project_id, environment_id, &query.version)
            .await?;

        // The row that was removed, not one read before it.
        let audit = ImageSourceDeletedAudit {
            context,
            project_id,
            environment_id,
            source_id: removed.id,
            removed: ImageSourceSnapshot::from(&removed),
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log for image source delete: {}", e);
        }
        Ok(())
    })
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Scan the registry now instead of waiting for the interval.
///
/// The scan runs in the background; read the source again to see its result.
/// With `redeploy`, the digest that was last attempted is forgotten first, so
/// the scan deploys what the registry serves even if it was deployed before,
/// unless the environment already runs exactly that image and no other
/// deployment is on its way there.
///
/// `version` names the source that was read: if the environment follows
/// something else by now the answer is `409` and no scan is asked for.
#[utoipa::path(
    tag = "Image Automation",
    post,
    path = "/projects/{project_id}/environments/{environment_id}/image-source/sync",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    request_body = SyncImageSourceRequest,
    responses(
        (status = 202, description = "Scan scheduled", body = ImageSourceResponse),
        (status = 400, description = "No `version` was sent"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Environment not found, or it follows no image"),
        (status = 409, description = "The image source is paused, or it is not the `version` the request names any more"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn sync_image_source(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ImageAutomationAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    body: Result<Json<SyncImageSourceRequest>, JsonRejection>,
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
    // After the guards, so a caller who may not ask for a scan is told that
    // and not what its body lacks. A body without `version` is the documented
    // `400`, in the shape every other refusal here has.
    let Json(request) = body.map_err(|rejection| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Scan Request")
            .with_detail(format!(
                "A scan of environment {environment_id} in project {project_id} is asked for with a JSON body that names the `version` of the image source that was read: {}",
                rejection.body_text()
            ))
    })?;

    let context = audit_context(&auth, &metadata);
    let service = state.source_service.clone();
    let source = run_to_completion("scan request for an image source", async move {
        let source = state
            .source_service
            .request_sync(
                project_id,
                environment_id,
                &request.version,
                request.redeploy,
            )
            .await?;

        let audit = ImageSourceSyncRequestedAudit {
            context,
            project_id,
            environment_id,
            source_id: source.id,
            redeploy: request.redeploy,
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log for image source sync: {}", e);
        }
        Ok(source)
    })
    .await?;

    Ok((
        StatusCode::ACCEPTED,
        Json(after_write(&service, source).await),
    ))
}

#[cfg(test)]
mod tests;
