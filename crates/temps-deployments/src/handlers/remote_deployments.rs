// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Remote Deployment API Handlers
//!
//! Handles remote deployments from pre-built Docker images and static file bundles.
//! These endpoints enable external CI/CD systems to deploy to Temps without Git integration.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::audit::{
    DeployFromImageAudit, DeployFromImageUploadAudit, DeployFromStaticAudit,
    ExternalImageDeletedAudit, ExternalImageRegisteredAudit, StaticBundleDeletedAudit,
    StaticBundleUploadedAudit,
};
use super::image_upload::stage_image_tarball;
use super::protected_environment::{self, Upload};
use super::types::AppState;
use crate::services::remote_deployment_service::{RemoteDeploymentError, RemoteDeploymentService};
use crate::services::uploaded_source::rollback_uploaded_source;
use crate::services::NOBODY_ASKED;
use axum::{
    extract::{Extension, Multipart, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, Set, TransactionTrait};
use serde::{Deserialize, Serialize};
use temps_auth::{
    permission_guard, project_access_guard, project_permission_guard, project_scope_guard,
    AuthContext, HeldJson, RequireAuth,
};
use temps_core::problemdetails::{self, Problem};
use temps_core::{
    ApprovedChange, AuditContext, DeploymentCreatedJob, Job, RequestMetadata, UtcDateTime,
};
use temps_entities::deployments::DeploymentMetadata;
use temps_entities::source_type::SourceType;
use temps_entities::types::PipelineStatus;
use temps_entities::{deployments, environments, projects, source_bundles};
use temps_plugin_protocol::VerifiedPluginApiCaller;
use tokio::io::AsyncWriteExt;
use tracing::{debug, error, info, warn};
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::jobs::image_source::{is_reserved_local_image_ref, RESERVED_LOCAL_IMAGE_PREFIX};
use crate::services::{
    ExternalImageInfo, RegisterExternalImageRequest, SourceUploadRequestMatch, StaticBundleInfo,
};

#[derive(OpenApi)]
#[openapi(
    paths(
        deploy_from_image,
        deploy_from_image_upload,
        get_deployment_by_upload_request_id,
        deploy_from_static,
        deploy_from_uploaded_source,
        get_source_deployment_by_upload_request_id,
        upload_static_bundle,
        register_external_image,
        list_remote_external_images,
        get_remote_external_image,
        delete_external_image,
        list_static_bundles,
        get_static_bundle,
        delete_static_bundle
    ),
    components(schemas(
        DeployFromImageRequest,
        DeployFromImageUploadQuery,
        DeployFromUploadedSourceQuery,
        DeployFromStaticRequest,
        RemoteDeploymentResponse,
        ExternalImageResponse,
        StaticBundleResponse,
        PaginatedExternalImagesResponse,
        PaginatedStaticBundlesResponse
    )),
    info(
        title = "Remote Deployments API",
        description = "API endpoints for deploying pre-built Docker images and static files",
        version = "1.0.0"
    )
)]
pub struct RemoteDeploymentsApiDoc;

#[derive(ToSchema)]
pub struct SourceArchiveUpload {
    #[schema(value_type = String, format = Binary)]
    pub file: String,
}

static ARCHIVE_UPLOADS_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

struct ArchiveUploadPermit;

impl ArchiveUploadPermit {
    fn acquire() -> Result<Self, Problem> {
        ARCHIVE_UPLOADS_IN_FLIGHT
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < 4).then_some(current + 1)
            })
            .map_err(|_| {
                problemdetails::new(StatusCode::TOO_MANY_REQUESTS)
                    .with_title("Too Many Archive Uploads")
                    .with_detail(
                        "At most four source or static archives may be uploaded concurrently",
                    )
            })?;
        Ok(Self)
    }
}

impl Drop for ArchiveUploadPermit {
    fn drop(&mut self) {
        ARCHIVE_UPLOADS_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Refuse, before anything is written, to deploy a project whose app runs
/// outside Temps.
pub(crate) fn refuse_external_project(project: &projects::Model) -> Result<(), Problem> {
    match project.hosting.deploy_refusal(&project.name) {
        Some(reason) => Err(problemdetails::new(StatusCode::CONFLICT)
            .with_type("https://temps.sh/probs/project-hosted-externally")
            .with_title("Project Runs Outside Temps")
            .with_detail(reason)),
        None => Ok(()),
    }
}

/// Largest image tarball an upload may carry.
const MAX_IMAGE_TARBALL_BYTES: u64 = 1024 * 1024 * 1024;

async fn ensure_local_archive_deployments_supported(state: &AppState) -> Result<(), Problem> {
    let stateless = state
        .config_service
        .is_stateless_installation()
        .await
        .map_err(|error| {
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Invalid Stateless Configuration")
                .with_detail(format!(
                    "Could not determine whether local archive deployments are supported: {error}"
                ))
        })?;
    ensure_local_archive_deployments_supported_for_mode(stateless)
}

fn ensure_local_archive_deployments_supported_for_mode(stateless: bool) -> Result<(), Problem> {
    if stateless {
        return Err(problemdetails::new(StatusCode::CONFLICT)
            .with_title("Deployment Method Unavailable")
            .with_detail(
                "Uploaded source archives, static bundles, and Docker image tarballs require durable local storage and are unavailable on a stateless control plane. Push a prebuilt image to a registry and deploy it by image reference instead.",
            ));
    }
    Ok(())
}

async fn read_bounded_multipart_text(
    mut field: axum::extract::multipart::Field<'_>,
    label: &str,
    max_bytes: usize,
) -> Result<String, Problem> {
    let mut bytes = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(|error| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Multipart Field Error")
            .with_detail(format!("Failed to read {label}: {error}"))
    })? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(problemdetails::new(StatusCode::PAYLOAD_TOO_LARGE)
                .with_title("Multipart Field Too Large")
                .with_detail(format!("{label} exceeds {max_bytes} bytes")));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|error| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Multipart Text")
            .with_detail(format!("{label} is not valid UTF-8: {error}"))
    })
}

/// A failed project or environment lookup for a deployment request.
pub(super) fn deployment_target_problem(error: RemoteDeploymentError) -> Problem {
    match error {
        RemoteDeploymentError::ProjectNotFound(project_id) => {
            problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Project Not Found")
                .with_detail(format!("Project {} not found", project_id))
        }
        RemoteDeploymentError::EnvironmentNotFound(environment_id)
        | RemoteDeploymentError::EnvironmentNotInProject { environment_id, .. } => {
            problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Environment Not Found")
                .with_detail(format!("Environment {} not found", environment_id))
        }
        RemoteDeploymentError::Database(error) => {
            error!(%error, "Could not load the deployment target");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Database Error")
                .with_detail(error.to_string())
        }
        other => {
            error!(error = %other, "Could not load the deployment target");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Database Error")
                .with_detail(other.to_string())
        }
    }
}

/// A refused or failed external-image registration. A reference the service
/// refuses (too long for its column, or holding a control character) is the
/// caller's to fix, so it is a 400 naming the field; anything else is a 500.
fn register_image_problem(error: RemoteDeploymentError) -> Problem {
    match error {
        RemoteDeploymentError::InvalidImageRef(_) => problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Image Reference")
            .with_detail(error.to_string())
            .with_value("field", "image_ref"),
        other => {
            error!(error = %other, "Failed to register external image");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Registration Failed")
                .with_detail(other.to_string())
        }
    }
}

pub(super) async fn load_deployment_project(
    state: &AppState,
    project_id: i32,
) -> Result<projects::Model, Problem> {
    state
        .remote_deployment_service
        .deployment_project(project_id)
        .await
        .map_err(deployment_target_problem)
}

/// The image a deploy request runs, and the registered image it records on the
/// deployment. A registered image must be the project's own, even when the
/// request also names the image to run.
async fn resolve_deploy_image(
    service: &RemoteDeploymentService,
    project_id: i32,
    req: &DeployFromImageRequest,
    saved_image_ref: Option<&str>,
) -> Result<(String, Option<i32>), Problem> {
    let registered_image_ref = match req.external_image_id {
        Some(ext_id) => {
            let image = service
                .get_external_image(project_id, ext_id)
                .await
                .map_err(|e| {
                    error!("Failed to get external image {}: {}", ext_id, e);
                    match e {
                        RemoteDeploymentError::ImageNotFound { .. } => {
                            problemdetails::new(StatusCode::NOT_FOUND)
                                .with_title("External Image Not Found")
                                .with_detail(format!("External image with ID {} not found", ext_id))
                        }
                        _ => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                            .with_title("Database Error")
                            .with_detail(e.to_string()),
                    }
                })?;
            Some(image.image_ref)
        }
        None => None,
    };

    match (&req.image_ref, registered_image_ref) {
        // An explicit image_ref is used as given.
        (Some(image_ref), _) => {
            if image_ref.is_empty() {
                return Err(problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Image Reference")
                    .with_detail("Image reference cannot be empty"));
            }
            Ok((image_ref.clone(), req.external_image_id))
        }
        (None, Some(registered)) => Ok((registered, req.external_image_id)),
        // Neither provided: use the durable service-template image when this
        // is an ordinary registry deployment. A local-image claim must always
        // identify the image it is claiming explicitly.
        (None, None) => {
            if req.claim_local {
                return Err(problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Missing Image Reference")
                    .with_detail("A local image claim requires image_ref"));
            }
            let image_ref = saved_image_ref
                .filter(|image| !image.is_empty())
                .ok_or_else(|| {
                    problemdetails::new(StatusCode::BAD_REQUEST)
                        .with_title("Missing Image Reference")
                        .with_detail("Either image_ref, external_image_id, or a saved service runtime is required")
                })?;
            Ok((image_ref.to_string(), None))
        }
    }
}

async fn load_deployment_environment(
    state: &AppState,
    project_id: i32,
    environment_id: i32,
) -> Result<environments::Model, Problem> {
    state
        .remote_deployment_service
        .deployment_environment(project_id, environment_id)
        .await
        .map_err(deployment_target_problem)
}

/// Upload source code and immediately start a preset-based deployment.
#[utoipa::path(
    post,
    tag = "Deployments",
    path = "/projects/{project_id}/environments/{environment_id}/deploy/source",
    params(DeployFromUploadedSourceQuery),
    request_body(content = SourceArchiveUpload, content_type = "multipart/form-data"),
    responses(
        (status = 202, description = "Source deployment started, or the deployment an earlier request with the same upload_request_id started", body = RemoteDeploymentResponse),
        (status = 400, description = "Invalid source archive or upload_request_id"),
        (status = 409, description = "Deployment method unavailable in stateless mode, or the upload_request_id belongs to another kind of upload"),
        (status = 403, description = "Insufficient permissions, or `APPROVAL_NOT_AVAILABLE`: the environment is protected, approvals are on, and an upload cannot be held for approval"),
        (status = 404, description = "Project or environment not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn deploy_from_uploaded_source(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Query(query): Query<DeployFromUploadedSourceQuery>,
    mut multipart: Multipart,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    ensure_local_archive_deployments_supported(&state).await?;
    if let Some(upload_request_id) = query.upload_request_id.as_deref() {
        validate_upload_request_id(upload_request_id)?;
    }

    let project = load_deployment_project(&state, project_id).await?;
    refuse_external_project(&project)?;
    // ADR 045, before the upload is consumed or any row is written: the
    // planner refuses this again (it is the enforcement point), but only after
    // a deployment row exists, and a 500 on a failed plan is the wrong answer
    // to "you are not allowed to do this".
    super::docker_socket::guard_deploy(&project.slug, &auth)?;
    if !accepts_source_archive(project.source_type, project.allow_alternate_sources) {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Project Type")
            .with_detail(format!(
                "Project {} deploys from '{}' and does not accept uploaded source archives. \
                 Either enable alternate sources for it \
                 (PATCH /projects/{}/alternate-sources with {{\"allow_alternate_sources\": true}}), \
                 or deploy it from its configured source instead.",
                project.id, project.source_type, project.id
            )));
    }
    let environment = state
        .remote_deployment_service
        .deployment_environment(project_id, environment_id)
        .await
        .map_err(|error| match error {
            RemoteDeploymentError::EnvironmentNotFound(_)
            | RemoteDeploymentError::EnvironmentNotInProject { .. } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("Environment Not Found")
                    .with_detail("Environment does not belong to the project")
            }
            other => deployment_target_problem(other),
        })?;

    // A retry of an upload whose response was lost gets the deployment the
    // first attempt started, before the archive is read again. Two requests
    // with the same ID can both get past this check; the unique index on
    // (project_id, environment_id, upload_request_id) settles that race at
    // the insert below.
    if let Some(upload_request_id) = query.upload_request_id.as_deref() {
        if let Some(existing) =
            existing_source_upload(&state, project_id, environment_id, upload_request_id).await?
        {
            info!(
                project_id,
                environment_id,
                upload_request_id,
                deployment_id = existing.id,
                "Source upload retried with a known upload_request_id; returning its deployment"
            );
            let replay = replayed_source_upload(&state, &auth, existing, upload_request_id).await?;
            return Ok((StatusCode::ACCEPTED, Json(replay)));
        }
    }
    // ADR-136: an upload cannot be held for a second person.
    protected_environment::refuse_upload(&state, &auth, &environment, Upload::Source).await?;

    // Taken only now: a replay above reads no archive, so a retry of a
    // committed upload is answered even while four other uploads stream.
    let upload_permit = ArchiveUploadPermit::acquire()?;

    const MAX_SOURCE_BYTES: u64 = 500 * 1024 * 1024;
    let relative_path = format!("source-bundles/{}.zip", uuid::Uuid::new_v4());
    let absolute_path = state.data_dir.join(&relative_path);
    if let Some(parent) = absolute_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Source Storage Failed")
                .with_detail(error.to_string())
        })?;
    }
    let staging_directory = absolute_path.parent().ok_or_else(|| {
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Source Storage Failed")
            .with_detail("Source archive path has no storage directory")
    })?;
    let staged_archive = tempfile::NamedTempFile::new_in(staging_directory).map_err(|error| {
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Source Storage Failed")
            .with_detail(error.to_string())
    })?;

    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut size_bytes = 0u64;
    let mut archive_received = false;
    let mut original_filename = None;
    while let Some(field) = multipart.next_field().await.map_err(|error| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Multipart Error")
            .with_detail(error.to_string())
    })? {
        if field.name() == Some("file") {
            original_filename = field.file_name().map(ToString::to_string);
            let staging_file = staged_archive.reopen().map_err(|error| {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Source Storage Failed")
                    .with_detail(error.to_string())
            })?;
            let mut output = tokio::fs::File::from_std(staging_file);
            let mut field = field;
            while let Some(chunk) = field.chunk().await.map_err(|error| {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("File Read Error")
                    .with_detail(error.to_string())
            })? {
                size_bytes = size_bytes.saturating_add(chunk.len() as u64);
                if size_bytes > MAX_SOURCE_BYTES {
                    return Err(problemdetails::new(StatusCode::PAYLOAD_TOO_LARGE)
                        .with_title("Source Archive Too Large")
                        .with_detail("Source archive exceeds 500 MiB"));
                }
                hasher.update(&chunk);
                output.write_all(&chunk).await.map_err(|error| {
                    problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .with_title("Source Storage Failed")
                        .with_detail(error.to_string())
                })?;
            }
            output.flush().await.map_err(|error| {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Source Storage Failed")
                    .with_detail(error.to_string())
            })?;
            archive_received = true;
            break;
        }
    }
    if !archive_received {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Missing Source Archive")
            .with_detail("Expected a ZIP archive in multipart field 'file'"));
    }
    let validation_path = staged_archive.path().to_path_buf();
    tokio::task::spawn_blocking(move || {
        let _upload_permit = upload_permit;
        let mut file = std::fs::File::open(&validation_path)?;
        temps_core::archive_security::validate_zip_metadata(&mut file)?;
        zip::ZipArchive::new(file)
            .map(|_| ())
            .map_err(std::io::Error::other)
    })
    .await
    .map_err(|error| {
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("ZIP Validation Failed")
            .with_detail(error.to_string())
    })?
    .map_err(|error| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid ZIP Archive")
            .with_detail(error.to_string())
    })?;

    staged_archive.persist(&absolute_path).map_err(|error| {
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Source Storage Failed")
            .with_detail(error.error.to_string())
    })?;

    let checksum = format!("sha256:{}", hex::encode(hasher.finalize()));

    let transaction = state.db.begin().await.map_err(|error| {
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Source Registration Failed")
            .with_detail(error.to_string())
    })?;
    // Asked before the archive was read, which took as long as the client
    // liked: the environment may need a second person by now.
    if let Err(error) = crate::services::lock_environment_to_deploy(
        &transaction,
        project_id,
        environment_id,
        &NOBODY_ASKED,
    )
    .await
    {
        let _ = transaction.rollback().await;
        rollback_uploaded_source(&state.db, None, None, &absolute_path).await;
        return Err(protected_environment::insert_problem(
            error,
            Some(Upload::Source),
        ));
    }
    let now = Utc::now();
    let bundle = match (source_bundles::ActiveModel {
        project_id: Set(project_id),
        archive_path: Set(relative_path.clone()),
        original_filename: Set(original_filename),
        content_type: Set("application/zip".to_string()),
        size_bytes: Set(size_bytes as i64),
        checksum: Set(checksum),
        directory: Set(project.directory.clone()),
        preset: Set(project.preset.as_str().to_string()),
        metadata: Set(None),
        uploaded_at: Set(now),
        created_at: Set(now),
        ..Default::default()
    })
    .insert(&transaction)
    .await
    {
        Ok(bundle) => bundle,
        Err(error) => {
            rollback_uploaded_source(&state.db, None, None, &absolute_path).await;
            return Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Source Registration Failed")
                .with_detail(error.to_string()));
        }
    };

    let deployment = match (deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        slug: Set(format!(
            "{}-{}",
            project.slug,
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        )),
        state: Set("pending".to_string()),
        metadata: Set(Some(DeploymentMetadata {
            source_bundle_id: Some(bundle.id),
            source_bundle_path: Some(relative_path),
            source_bundle_content_type: Some("application/zip".to_string()),
            deployment_source_type: Some(SourceType::UploadedSource),
            ..Default::default()
        })),
        context_vars: Set(Some(
            serde_json::json!({"trigger":"drop","source":"uploaded_source","bundle_id":bundle.id}),
        )),
        upload_request_id: Set(query.upload_request_id.clone()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    })
    .insert(&transaction)
    .await
    {
        Ok(deployment) => deployment,
        Err(error) => {
            let _ = transaction.rollback().await;
            rollback_uploaded_source(&state.db, None, None, &absolute_path).await;
            // A concurrent request with the same upload_request_id inserted
            // first: this upload's bundle and archive are gone, and the
            // caller gets the deployment that request started.
            if let Some(upload_request_id) = query
                .upload_request_id
                .as_deref()
                .filter(|_| crate::services::is_unique_violation(&error))
            {
                let winner =
                    existing_source_upload(&state, project_id, environment_id, upload_request_id)
                        .await?
                        .ok_or_else(|| {
                            error!(
                                project_id,
                                environment_id,
                                upload_request_id,
                                %error,
                                "Source upload hit the upload_request_id unique index, but no deployment holds the ID"
                            );
                            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                                .with_title("Deployment Creation Failed")
                                .with_detail(format!(
                                    "Upload request {upload_request_id} conflicted with another deployment of environment {environment_id} that could not be found"
                                ))
                        })?;
                info!(
                    project_id,
                    environment_id,
                    upload_request_id,
                    deployment_id = winner.id,
                    "Source upload lost the insert race for its upload_request_id; returning the winner"
                );
                let replay =
                    replayed_source_upload(&state, &auth, winner, upload_request_id).await?;
                return Ok((StatusCode::ACCEPTED, Json(replay)));
            }
            return Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Deployment Creation Failed")
                .with_detail(error.to_string()));
        }
    };

    if let Err(error) = transaction.commit().await {
        rollback_uploaded_source(&state.db, None, None, &absolute_path).await;
        return Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Source Registration Failed")
            .with_detail(format!("Failed to commit source deployment: {error}")));
    }

    // The row is committed and keyed by its upload_request_id: a retry is now
    // answered with it. Planning and then queueing it, or settling it as
    // failed, must therefore finish even if the client disconnects, which
    // drops this handler's future. A spawned task is not dropped with it.
    let deployment_id = deployment.id;
    let start = tokio::spawn(start_committed_source_upload(
        state.clone(),
        auth,
        metadata,
        CommittedSourceUpload {
            deployment,
            bundle_id: bundle.id,
            archive_path: absolute_path,
            environment_name: environment.name,
        },
    ));
    let response = start.await.map_err(|error| {
        error!(
            project_id,
            environment_id,
            deployment_id,
            %error,
            "The task starting a committed source upload did not finish"
        );
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Deployment Start Failed")
            .with_detail(format!(
                "Starting source deployment {deployment_id} of environment {environment_id} did not finish: {error}"
            ))
    })??;
    Ok((StatusCode::ACCEPTED, Json(response)))
}

/// The answer for a deployment started from an uploaded source archive.
fn uploaded_source_response(deployment: deployments::Model) -> RemoteDeploymentResponse {
    RemoteDeploymentResponse {
        id: deployment.id,
        project_id: deployment.project_id,
        environment_id: deployment.environment_id,
        slug: deployment.slug,
        state: deployment.state,
        source_type: "uploaded_source".to_string(),
        created_at: deployment.created_at,
    }
}

/// The answer to a source upload whose `upload_request_id` already started
/// `existing`. It describes that deployment, so the caller must also be
/// allowed to read deployments of its project, as the lookup GET requires:
/// otherwise a key that may only create deployments could send another
/// caller's ID and read that deployment. Such a caller gets a 409 that says
/// nothing about it.
async fn replayed_source_upload(
    state: &AppState,
    auth: &AuthContext,
    existing: deployments::Model,
    upload_request_id: &str,
) -> Result<RemoteDeploymentResponse, Problem> {
    match may_read_deployments(state, auth, existing.project_id).await {
        Ok(()) => Ok(uploaded_source_response(existing)),
        Err(refusal) if refusal.status_code == StatusCode::FORBIDDEN => {
            warn!(
                project_id = existing.project_id,
                environment_id = existing.environment_id,
                upload_request_id,
                "Source upload reused an upload_request_id by a caller that may not read deployments; refusing without the deployment"
            );
            Err(problemdetails::new(StatusCode::CONFLICT)
                .with_title("Upload Request ID Already Used")
                .with_detail(format!(
                    "upload_request_id {upload_request_id} already started a deployment in environment {} of project {}, and this credential may not read deployments of that project. Generate a new ID for each upload.",
                    existing.environment_id, existing.project_id
                )))
        }
        Err(problem) => Err(problem),
    }
}

/// `Ok` when the caller may read deployments of `project_id`: the checks of
/// the source upload lookup GET.
async fn may_read_deployments(
    state: &AppState,
    auth: &AuthContext,
    project_id: i32,
) -> Result<(), Problem> {
    project_permission_guard!(
        auth,
        DeploymentsRead,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    Ok(())
}

/// The source deployment `upload_request_id` already started in this
/// environment, `None` when it has started none, or a 409 when the ID
/// belongs to a deployment of another kind.
async fn existing_source_upload(
    state: &AppState,
    project_id: i32,
    environment_id: i32,
    upload_request_id: &str,
) -> Result<Option<deployments::Model>, Problem> {
    let found = state
        .deployment_service
        .find_source_deployment_by_upload_request_id(project_id, environment_id, upload_request_id)
        .await
        .map_err(|error| {
            error!(
                project_id,
                environment_id,
                upload_request_id,
                %error,
                "Could not look up a source upload by its upload_request_id"
            );
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Database Error")
                .with_detail(format!(
                    "Could not look up upload request {upload_request_id} in environment {environment_id}: {error}"
                ))
        })?;
    source_upload_match_outcome(found, upload_request_id)
}

/// Map a lookup onto the handler's answer. Kept apart from the database
/// call so the mapping is unit-tested.
fn source_upload_match_outcome(
    found: SourceUploadRequestMatch,
    upload_request_id: &str,
) -> Result<Option<deployments::Model>, Problem> {
    match found {
        SourceUploadRequestMatch::None => Ok(None),
        SourceUploadRequestMatch::Found(deployment) => Ok(Some(*deployment)),
        SourceUploadRequestMatch::OtherKind { deployment_id } => {
            // The answer names no deployment: the caller may only create
            // deployments, and the ID tells it nothing it may read.
            warn!(
                upload_request_id,
                deployment_id, "Source upload reused an upload_request_id an image upload holds"
            );
            Err(problemdetails::new(StatusCode::CONFLICT)
                .with_title("Upload Request ID Already Used")
                .with_detail(format!(
                    "upload_request_id {upload_request_id} already belongs to a deployment that is not a source upload. Generate a new ID for each upload."
                )))
        }
    }
}

/// An image upload's lookup by `upload_request_id`. Both kinds share one
/// unique index: an ID a source upload holds is a 409 that names no
/// deployment, since the caller need only be allowed to create them.
fn image_upload_match_outcome(
    found: Option<deployments::Model>,
    upload_request_id: &str,
) -> Result<Option<deployments::Model>, Problem> {
    match found {
        Some(deployment) if crate::services::is_uploaded_source(&deployment) => {
            warn!(
                upload_request_id,
                deployment_id = deployment.id,
                "Image upload reused an upload_request_id a source upload holds"
            );
            Err(problemdetails::new(StatusCode::CONFLICT)
                .with_title("Upload Request ID Already Used")
                .with_detail(format!(
                    "upload_request_id {upload_request_id} already belongs to a source upload's deployment. Generate a new ID for each upload."
                )))
        }
        found => Ok(found),
    }
}

/// The longest `upload_request_id` accepted. A UUID is 36 characters.
const MAX_UPLOAD_REQUEST_ID_LEN: usize = 128;

/// An `upload_request_id` is a client-chosen token (the CLI sends a UUID):
/// 1 to 128 ASCII letters, digits, `-`, `_` or `.`, so it is safe in a URL
/// path, a log line and the unique index.
fn validate_upload_request_id(upload_request_id: &str) -> Result<(), Problem> {
    let valid = !upload_request_id.is_empty()
        && upload_request_id.len() <= MAX_UPLOAD_REQUEST_ID_LEN
        && upload_request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        // A path segment of `.` or `..` is normalized away by URL parsers,
        // so the lookup by this ID could never reach the deployment.
        && !matches!(upload_request_id, "." | "..");
    if valid {
        return Ok(());
    }
    Err(problemdetails::new(StatusCode::BAD_REQUEST)
        .with_title("Invalid Upload Request ID")
        .with_detail(format!(
            "upload_request_id must be 1 to {MAX_UPLOAD_REQUEST_ID_LEN} ASCII letters, digits, '-', '_' or '.', and not '.' or '..' alone (a UUID works); got {} characters",
            upload_request_id.chars().count()
        )))
}

/// Look up the deployment a source upload started, by its `upload_request_id`
///
/// A client that lost the response to `POST …/deploy/source` (a timeout, a
/// dropped connection, a proxy error) can ask with the same
/// `upload_request_id` it sent whether that upload started a deployment,
/// without uploading again. Returns 404 until a source upload with this ID
/// has created one; an ID used by another kind of upload is also a 404 here.
#[utoipa::path(
    get,
    tag = "Deployments",
    path = "/projects/{project_id}/environments/{environment_id}/deploy/source/{upload_request_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("upload_request_id" = String, Path, description = "The upload_request_id sent with the original source upload")
    ),
    responses(
        (status = 200, description = "Deployment started by this source upload", body = RemoteDeploymentResponse),
        (status = 400, description = "Invalid upload_request_id"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No source deployment for this upload request"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_source_deployment_by_upload_request_id(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, upload_request_id)): Path<(i32, i32, String)>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsRead,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    validate_upload_request_id(&upload_request_id)?;

    let not_found = || {
        problemdetails::new(StatusCode::NOT_FOUND)
            .with_title("Deployment Not Found")
            .with_detail(format!(
                "No source deployment found in environment {environment_id} of project {project_id} for upload request {upload_request_id}"
            ))
    };
    let deployment = existing_source_upload(&state, project_id, environment_id, &upload_request_id)
        .await
        .map_err(|problem| {
            if problem.status_code == StatusCode::CONFLICT {
                not_found()
            } else {
                problem
            }
        })?
        .ok_or_else(not_found)?;

    Ok(Json(uploaded_source_response(deployment)))
}

// Request Types

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DeployFromImageRequest {
    /// Docker image reference (e.g., "ghcr.io/org/app:v1.0")
    /// Required if external_image_id is not provided
    #[schema(example = "ghcr.io/myorg/myapp:v1.0")]
    pub image_ref: Option<String>,
    /// External image ID (if already registered). If provided without image_ref,
    /// the image reference will be fetched from the registered external image.
    pub external_image_id: Option<i32>,
    /// Claim an image already present in the platform host's Docker daemon.
    /// Temps retags it into a generated project-owned namespace and records
    /// its immutable image ID. Never set this for a registry image.
    #[serde(default)]
    pub claim_local: bool,
    /// Optional deployment metadata
    pub metadata: Option<serde_json::Value>,
    /// Optional HTTP health-check path override (e.g. "/api/healthz").
    /// Image deploys can't read `.temps.yaml`, so this sets the path the deployer
    /// probes after the container starts and the path the environment's uptime
    /// monitor checks. Must start with '/'. When omitted, defaults to "/".
    #[serde(default)]
    #[schema(example = "/api/healthz")]
    pub health_check_path: Option<String>,
    /// Optional container command override. Each entry is passed directly as
    /// one argv element; no shell parsing or interpolation is performed.
    #[serde(default)]
    pub command: Option<Vec<String>>,
}

fn platform_local_image_tag(project_id: i32, environment_id: i32, source: &str) -> String {
    format!(
        "{RESERVED_LOCAL_IMAGE_PREFIX}project-{project_id}/environment-{environment_id}/{source}-{}:immutable",
        uuid::Uuid::new_v4().simple()
    )
}

fn authorize_local_image_claim(
    claim_local: bool,
    caller: Option<&VerifiedPluginApiCaller>,
) -> Result<(), Problem> {
    if claim_local && caller.is_none() {
        return Err(problemdetails::new(StatusCode::FORBIDDEN)
            .with_title("Local Image Claim Not Permitted")
            .with_detail(
                "Local daemon images may be claimed only through a verified external-plugin channel call",
            ));
    }
    Ok(())
}

async fn claim_local_image(
    state: &AppState,
    project_id: i32,
    environment_id: i32,
    source_ref: &str,
) -> Result<(String, String), Problem> {
    if is_reserved_local_image_ref(source_ref) {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Reserved Image Reference")
            .with_detail("Platform-owned local image references cannot be claimed by name"));
    }

    // Claiming a local image is inherently a local-workload operation (it
    // inspects and retags an image in THIS host's daemon), so a
    // control-plane process (no local Docker daemon) must refuse it typed
    // rather than reach `inspect_image` on a client that was never
    // constructed.
    let docker = state.docker.require().map_err(|error| {
        problemdetails::new(StatusCode::CONFLICT)
            .with_title("Docker Unavailable")
            .with_detail(error.to_string())
    })?;

    let inspected = docker.inspect_image(source_ref).await.map_err(|error| {
        warn!(image = %source_ref, %error, "Could not inspect claimed local image");
        problemdetails::new(StatusCode::NOT_FOUND)
            .with_title("Local Image Not Found")
            .with_detail(format!("Local image '{source_ref}' was not found"))
    })?;
    let image_id = inspected.id.filter(|id| !id.is_empty()).ok_or_else(|| {
        problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
            .with_title("Local Image Has No Immutable ID")
            .with_detail(format!(
                "Docker did not report an immutable ID for local image '{source_ref}'"
            ))
    })?;

    let internal_ref = platform_local_image_tag(project_id, environment_id, "claim");
    let (repository, tag) = internal_ref.rsplit_once(':').ok_or_else(|| {
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Internal Image Reference Error")
            .with_detail("Temps generated an invalid internal image reference")
    })?;
    docker
        .tag_image(
            &image_id,
            Some(
                bollard::query_parameters::TagImageOptionsBuilder::new()
                    .repo(repository)
                    .tag(tag)
                    .build(),
            ),
        )
        .await
        .map_err(|error| {
            error!(image = %source_ref, image_id = %image_id, %error, "Failed to establish local image claim");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Local Image Claim Failed")
                .with_detail("Temps could not create the project-owned local image reference")
        })?;

    Ok((internal_ref, image_id))
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DeployFromStaticRequest {
    /// Static bundle ID (required)
    pub static_bundle_id: i32,
    /// Optional deployment metadata
    pub metadata: Option<serde_json::Value>,
    /// Optional HTTP health-check path override (e.g. "/api/healthz").
    /// Static deploys can't read `.temps.yaml`, so this sets the path the deployer
    /// probes after the container starts and the path the environment's uptime
    /// monitor checks. Must start with '/'. When omitted, defaults to "/".
    #[serde(default)]
    #[schema(example = "/api/healthz")]
    pub health_check_path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct RegisterImageRequest {
    /// Docker image reference (e.g., "ghcr.io/org/app:v1.0")
    #[schema(example = "ghcr.io/myorg/myapp:v1.0")]
    pub image_ref: String,
    /// Image digest (sha256:...)
    #[schema(example = "sha256:abc123def456")]
    pub digest: Option<String>,
    /// Image tag
    #[schema(example = "v1.0")]
    pub tag: Option<String>,
    /// Additional metadata
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, ToSchema, Default)]
pub struct PaginationQuery {
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}

/// Query parameters for deploying from an uploaded image tarball
#[derive(Debug, Clone, Deserialize, ToSchema, IntoParams)]
pub struct DeployFromImageUploadQuery {
    /// Deprecated display hint retained for wire compatibility. Temps always
    /// generates the actual project-scoped internal image reference.
    #[schema(example = "myapp:v1.0")]
    pub tag: Option<String>,
    /// Optional HTTP health-check path override (e.g. "/api/healthz").
    /// Must start with '/'. When omitted, defaults to "/".
    #[schema(example = "/api/healthz")]
    pub health_check_path: Option<String>,
    /// Client-generated UUID identifying this upload attempt. When a
    /// deployment already exists for this project, environment, and ID, that
    /// deployment is returned as-is instead of importing and deploying the
    /// image again — this makes a client retry after a lost response safe.
    /// Callers that omit it get no such protection (each call always creates
    /// a new deployment), so the CLI always sends one.
    #[schema(example = "9b1f7a4e-6e3e-4d9b-8c34-5b6b6a6d7e21")]
    pub upload_request_id: Option<String>,
}

/// Query parameters for deploying an uploaded source archive
#[derive(Debug, Clone, Deserialize, ToSchema, IntoParams)]
pub struct DeployFromUploadedSourceQuery {
    /// Client-generated ID for this upload attempt (a UUID): 1 to 128 ASCII
    /// letters, digits, `-`, `_` or `.`. It is stored on the deployment,
    /// unique per project and environment. A retry with the same ID gets the
    /// deployment the first attempt started instead of deploying again, and
    /// `GET …/deploy/source/{upload_request_id}` finds it after a lost
    /// response. Without it every call starts a new deployment.
    #[schema(example = "9b1f7a4e-6e3e-4d9b-8c34-5b6b6a6d7e21")]
    pub upload_request_id: Option<String>,
}

/// Validate a deploy-time `health_check_path` override.
///
/// This value becomes both the deployer's HTTP probe path and the environment's
/// uptime-monitor `check_path`, so it must be a safe relative path. Mirrors the
/// status-page `validate_check_path` rules to prevent URL/header injection:
/// - Must start with `/`
/// - Must not contain `@` (userinfo injection) or `://` (scheme injection)
/// - Must not contain CR, LF, NUL, or tab (request smuggling)
/// - Capped at 2048 bytes
///
/// Returns a 400 `Problem` on failure.
/// Reject an uploaded image only when **no** node in the cluster could run it.
///
/// The control plane's own platform is always a candidate (it is a scheduling
/// target), plus the architecture of every active worker node. An image
/// matching any of them is accepted; the scheduler then places it on a node
/// that can actually execute it.
///
/// Failing to inspect the image, or to list nodes, is not treated as a
/// rejection — a transient database error must not turn a valid upload into a
/// 400. The deploy path re-checks the architecture before transferring to a
/// node, so a genuinely unrunnable image still fails there, with context.
/// Whether an uploaded image may be accepted, given the platforms the cluster
/// is known to run.
///
/// An **empty** `cluster_platforms` means we know nothing — the daemon didn't
/// answer and no node reported an architecture — and accepts. Rejecting on
/// absence of information would turn a transient failure into a 400 on a valid
/// upload, and the deploy path re-checks the architecture before the image
/// reaches any node.
/// Whether a project will accept an uploaded source archive (`drop`).
///
/// A project whose primary source already IS an uploaded archive always
/// accepts one. Every other project — most importantly a Git-backed one — has
/// to opt in via `allow_alternate_sources`, because deploying an archive also
/// re-detects and rewrites the project's build directory and preset. That is a
/// silent overwrite of build configuration if it was never asked for, which is
/// why this is gated where Docker images and static bundles are not: those
/// leave build configuration untouched.
///
/// `None` means the column predates the opt-in and reads as "off".
fn accepts_source_archive(source_type: SourceType, allow_alternate_sources: Option<bool>) -> bool {
    source_type != SourceType::External
        && (source_type == SourceType::UploadedSource || allow_alternate_sources.unwrap_or(false))
}

fn uploaded_image_is_runnable(image_platform: &str, cluster_platforms: &[String]) -> bool {
    if cluster_platforms.is_empty() {
        return true;
    }
    cluster_platforms
        .iter()
        .any(|p| temps_deployer::platform::platforms_match(p, image_platform))
}

async fn validate_uploaded_image_platform(
    state: &Arc<AppState>,
    image_tag: &str,
) -> Result<(), Problem> {
    let image_platform = match state.image_builder.inspect_image(image_tag).await {
        Ok(info) => info.platform,
        Err(e) => {
            warn!(
                image = %image_tag,
                "Could not inspect uploaded image to validate its platform: {}", e
            );
            return Ok(());
        }
    };

    // Only a platform the daemon confirmed counts. `get_native_platform()`
    // would answer with this process's architecture when discovery hasn't
    // landed, and on a cross-architecture `DOCKER_HOST` that rejects images the
    // daemon can run — or accepts ones it can't. We just inspected an image, so
    // Docker is reachable and asking costs one `docker info`.
    let mut cluster_platforms: Vec<String> = state
        .image_builder
        .ensure_platform_discovered()
        .await
        .into_iter()
        .collect();

    match state.node_service.list_active(90).await {
        Ok(nodes) => {
            for node in nodes {
                if let Some(architecture) = node.architecture {
                    if !cluster_platforms.contains(&architecture) {
                        cluster_platforms.push(architecture);
                    }
                }
            }
        }
        // We can't see the fleet, so we can't say this image has nowhere to
        // run. Rejecting here would turn a transient database read error into
        // a 400 on a perfectly valid upload; the deploy path re-checks the
        // architecture before the image reaches any node.
        Err(e) => {
            warn!(
                "Could not list active nodes while validating uploaded image platform ({}); \
                 accepting the upload",
                e
            );
            return Ok(());
        }
    }

    if uploaded_image_is_runnable(&image_platform, &cluster_platforms) {
        info!(
            image = %image_tag,
            platform = %image_platform,
            "Image platform validation passed"
        );
        return Ok(());
    }

    error!(
        image = %image_tag,
        image_platform = %image_platform,
        cluster_platforms = ?cluster_platforms,
        "Rejecting uploaded image: no node in the cluster runs its architecture"
    );
    Err(problemdetails::new(StatusCode::BAD_REQUEST)
        .with_title("Platform Mismatch")
        .with_detail(format!(
            "The uploaded image is built for {}, but no node in this cluster runs that \
             architecture (available: {}). Rebuild the image for one of those platforms, \
             or join a {} worker node first.",
            image_platform,
            cluster_platforms.join(", "),
            image_platform
        )))
}

fn validate_health_check_path(path: &str) -> Result<(), Problem> {
    temps_core::request_path::validate_request_path(path).map_err(|error| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Health Check Path")
            .with_detail(format!("health_check_path {error}"))
    })
}

fn validate_container_command(command: &[String]) -> Result<(), Problem> {
    let invalid = |detail: &str| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Container Command")
            .with_detail(detail.to_string())
    };

    if command.len() > 64 {
        return Err(invalid("command supports at most 64 arguments"));
    }
    if command
        .iter()
        .any(|part| part.is_empty() || part.len() > 1024 || part.chars().any(char::is_control))
    {
        return Err(invalid(
            "command arguments must be non-empty, at most 1024 bytes, and contain no control characters",
        ));
    }
    Ok(())
}

fn persisted_project_image_runtime(
    preset_config: Option<&temps_entities::preset::PresetConfig>,
) -> Option<temps_entities::preset::ImageRuntimeConfig> {
    if let Some(temps_entities::preset::PresetConfig::Dockerfile(config)) = preset_config {
        if let Some(runtime) = config.image_runtime.as_ref() {
            return Some(runtime.clone());
        }
    }

    None
}

// Response Types

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RemoteDeploymentResponse {
    pub id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub slug: String,
    pub state: String,
    pub source_type: String,
    #[schema(value_type = String, format = DateTime, example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: UtcDateTime,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ExternalImageResponse {
    pub id: i32,
    pub project_id: i32,
    pub image_ref: String,
    pub digest: Option<String>,
    pub tag: Option<String>,
    pub size_bytes: Option<i64>,
    pub metadata: Option<serde_json::Value>,
    #[schema(value_type = String, format = DateTime, example = "2025-10-12T12:15:47.609192Z")]
    pub pushed_at: UtcDateTime,
    #[schema(value_type = String, format = DateTime, example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: UtcDateTime,
}

impl From<ExternalImageInfo> for ExternalImageResponse {
    fn from(info: ExternalImageInfo) -> Self {
        Self {
            id: info.id,
            project_id: info.project_id,
            image_ref: info.image_ref,
            digest: info.digest,
            tag: info.tag,
            size_bytes: info.size_bytes,
            metadata: info.metadata,
            pushed_at: info.pushed_at,
            created_at: info.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct StaticBundleResponse {
    pub id: i32,
    pub project_id: i32,
    pub blob_path: String,
    pub original_filename: Option<String>,
    pub content_type: String,
    pub format: Option<String>,
    pub size_bytes: i64,
    pub checksum: Option<String>,
    pub metadata: Option<serde_json::Value>,
    #[schema(value_type = String, format = DateTime, example = "2025-10-12T12:15:47.609192Z")]
    pub uploaded_at: UtcDateTime,
    #[schema(value_type = String, format = DateTime, example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: UtcDateTime,
}

impl From<StaticBundleInfo> for StaticBundleResponse {
    fn from(info: StaticBundleInfo) -> Self {
        Self {
            id: info.id,
            project_id: info.project_id,
            blob_path: info.blob_path,
            original_filename: info.original_filename,
            content_type: info.content_type,
            format: info.format,
            size_bytes: info.size_bytes,
            checksum: info.checksum,
            metadata: info.metadata,
            uploaded_at: info.uploaded_at,
            created_at: info.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PaginatedExternalImagesResponse {
    pub data: Vec<ExternalImageResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PaginatedStaticBundlesResponse {
    pub data: Vec<StaticBundleResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

// Handlers

/// Deploy from an external Docker image
///
/// Triggers a deployment using a pre-built Docker image from an external registry.
/// The image will be pulled and deployed to the specified environment.
#[utoipa::path(
    post,
    tag = "Deployments",
    path = "/projects/{project_id}/environments/{environment_id}/deploy/image",
    request_body = DeployFromImageRequest,
    responses(
        (status = 202, description = "Deployment started", body = RemoteDeploymentResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or `APPROVAL_REQUIRED`: the environment is protected and the deployment now waits for a second person's approval"),
        (status = 404, description = "Project or environment not found"),
        (status = 409, description = "Claiming a local daemon image needs a local Docker daemon, which this process has none of, or `APPROVAL_NOW_REQUIRED`: the environment was protected, or approvals turned on, after the request was checked; send it again"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn deploy_from_image(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    plugin_caller: Option<Extension<VerifiedPluginApiCaller>>,
    approved: Option<Extension<ApprovedChange>>,
    HeldJson {
        value: req,
        request: held,
    }: HeldJson<DeployFromImageRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    authorize_local_image_claim(
        req.claim_local,
        plugin_caller.as_ref().map(|Extension(caller)| caller),
    )?;

    // Load the project before resolving the request so saved template runtime
    // settings are authoritative for every API/CLI caller, not only the web UI.
    let project = load_deployment_project(&state, project_id).await?;
    refuse_external_project(&project)?;
    // ADR 045, before anything is resolved or written: this project's
    // containers receive `/var/run/docker.sock`, so the image and command in
    // this request would run as host root. The planner refuses it again — it
    // is the enforcement point — but only once a deployment row exists.
    super::docker_socket::guard_deploy(&project.slug, &auth)?;

    // Reject cross-project or deleted environments before creating the
    // deployment. Runtime defaults come only from the project's persisted
    // configuration; catalog state and deployment history are never inferred.
    let environment = load_deployment_environment(&state, project_id, environment_id).await?;

    // ADR-136: held for a second person when the environment is protected.
    // A local claim is refused instead: only the plugin's own call may make it.
    let claim = req.claim_local.then_some(Upload::LocalImageClaim);
    if let Some(claim) = claim {
        protected_environment::refuse_upload(&state, &auth, &environment, claim).await?;
    }
    let saved_runtime = persisted_project_image_runtime(project.preset_config.as_ref());
    let gate = protected_environment::call(&state, &auth, &metadata, approved.as_deref());
    let clearance = gate
        .deploy_image(&environment, &req, saved_runtime.as_ref(), held)
        .await?;

    let effective_command = match req.command.as_ref() {
        Some(command) if command.is_empty() => None,
        Some(command) => Some(command.clone()),
        None => saved_runtime
            .as_ref()
            .and_then(|runtime| runtime.command.clone()),
    };
    let effective_health_check_path = req.health_check_path.clone().or_else(|| {
        saved_runtime
            .as_ref()
            .and_then(|runtime| runtime.health_check_path.clone())
    });

    if let Some(ref path) = effective_health_check_path {
        validate_health_check_path(path)?;
    }
    if let Some(ref command) = effective_command {
        validate_container_command(command)?;
    }

    let (image_ref, external_image_id) = resolve_deploy_image(
        &state.remote_deployment_service,
        project_id,
        &req,
        saved_runtime
            .as_ref()
            .map(|runtime| runtime.image_ref.as_str()),
    )
    .await?;

    temps_presets::validate_image_runtime_config(&temps_entities::preset::ImageRuntimeConfig {
        image_ref: image_ref.clone(),
        command: effective_command.clone(),
        health_check_path: effective_health_check_path.clone(),
    })
    .map_err(|error| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Image Runtime")
            .with_detail(error.to_string())
    })?;

    info!(
        "Deploying external image {} to project {} environment {}",
        image_ref, project_id, environment_id
    );

    // Verify project source type allows Docker image deployments
    if !project
        .source_type
        .allows_deployment_method(&SourceType::DockerImage)
    {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Project Type")
            .with_detail(format!(
                "Project with source type {:?} does not allow Docker image deployments",
                project.source_type
            )));
    }

    let (image_ref, uploaded_image_id) = if req.claim_local {
        if external_image_id.is_some() {
            return Err(problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Local Image Claim")
                .with_detail("A local image claim cannot use an external_image_id"));
        }
        let (internal_ref, image_id) =
            claim_local_image(&state, project_id, environment_id, &image_ref).await?;
        (internal_ref, Some(image_id))
    } else {
        (image_ref, None)
    };

    // 3. Generate deployment slug using project slug (canonical hostname source —
    //    must match the normal git-push path so URLs read `<project>-<n>`, not `<env>-<n>`)
    let deployment_slug = state
        .deployment_service
        .allocate_deployment_slug(project_id, &project.slug)
        .await?;

    // 4. Create deployment metadata (track deployment source type for flexible projects)
    let deployment_metadata = DeploymentMetadata {
        external_image_ref: Some(image_ref.clone()),
        external_image_id,
        deployment_source_type: Some(SourceType::DockerImage),
        image_uploaded_locally: uploaded_image_id.is_some(),
        uploaded_image_id,
        health_check_path: effective_health_check_path,
        command: effective_command,
        ..Default::default()
    };

    // 5. Create deployment record
    let now = Utc::now();
    let new_deployment = deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        slug: Set(deployment_slug),
        state: Set("pending".to_string()),
        metadata: Set(Some(deployment_metadata)),
        context_vars: Set(Some(serde_json::json!({
            "trigger": "remote_deploy",
            "source": "docker_image"
        }))),
        image_name: Set(Some(image_ref.clone())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };

    let deployment = crate::services::insert_deployment_with_generation_lock(
        state.db.as_ref(),
        project_id,
        environment_id,
        &clearance,
        new_deployment,
    )
    .await
    .map_err(|error| protected_environment::insert_problem(error, claim))?;

    info!(
        "Created deployment {} for Docker image deployment",
        deployment.id
    );

    // 6. Fire DeploymentCreated event
    let deployment_created_event = Job::DeploymentCreated(DeploymentCreatedJob {
        deployment_id: deployment.id,
        project_id: project.id,
        environment_id: environment.id,
        environment_name: environment.name.clone(),
        branch: None,
        commit_sha: None,
    });
    if let Err(e) = state.queue_service.send(deployment_created_event).await {
        error!("Failed to send DeploymentCreated event: {}", e);
    }

    // 7. Create jobs using WorkflowPlanner
    let create_jobs_result = state
        .workflow_planner
        .create_deployment_jobs(deployment.id, super::docker_socket::deploy_caller(&auth))
        .await;

    match create_jobs_result {
        Ok(created_jobs) => {
            info!(
                "Created {} jobs for deployment {}",
                created_jobs.len(),
                deployment.id
            );

            // Gate check (if a plugin registered one), then transition to
            // Running and execute the workflow. Delegates to the same
            // helper the job-queue dispatch loop uses so this manual-deploy
            // path can't bypass a gate that the git-push / deploy-image job
            // paths honor.
            let workflow_executor = state.workflow_executor.clone();
            let deployment_gate = state.deployment_gate.clone();
            let deployment_id = deployment.id;
            let db = state.db.clone();
            let environment_name = environment.name.clone();
            tokio::spawn(async move {
                let _ = crate::services::job_processor::JobProcessorService::gate_check_then_run(
                    &db,
                    &workflow_executor,
                    &deployment_gate,
                    project_id,
                    &environment_name,
                    deployment_id,
                )
                .await;
            });
        }
        Err(e) => {
            error!("Failed to create jobs for deployment: {}", e);
            // Mark deployment as failed
            let _ = crate::services::job_processor::JobProcessorService::update_deployment_status_with_message(
                &state.db,
                deployment.id,
                PipelineStatus::Failed,
                Some(e.to_string()),
            )
            .await;

            return Err(job_creation_problem(e.as_ref()));
        }
    }

    // 8. Audit log
    let audit = DeployFromImageAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        environment_id,
        image_ref: image_ref.clone(),
        deployment_id: deployment.id,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    // 9. Return deployment info
    Ok((
        StatusCode::ACCEPTED,
        Json(RemoteDeploymentResponse {
            id: deployment.id,
            project_id: deployment.project_id,
            environment_id: deployment.environment_id,
            slug: deployment.slug,
            state: deployment.state,
            source_type: "docker_image".to_string(),
            created_at: deployment.created_at,
        }),
    ))
}

/// Deploy from an uploaded static bundle
///
/// Triggers a deployment using a previously uploaded static file bundle.
#[utoipa::path(
    post,
    tag = "Deployments",
    path = "/projects/{project_id}/environments/{environment_id}/deploy/static",
    request_body = DeployFromStaticRequest,
    responses(
        (status = 202, description = "Deployment started", body = RemoteDeploymentResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or `APPROVAL_REQUIRED`: the environment is protected and the deployment now waits for a second person's approval"),
        (status = 404, description = "Project, environment, or bundle not found"),
        (status = 409, description = "Deployment method unavailable in stateless mode, or `APPROVAL_NOW_REQUIRED`: the environment was protected, or approvals turned on, after the request was checked; send it again"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn deploy_from_static(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<ApprovedChange>>,
    HeldJson {
        value: req,
        request: held,
    }: HeldJson<DeployFromStaticRequest>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    ensure_local_archive_deployments_supported(&state).await?;

    // Validate optional deploy-time health-check path override up front
    if let Some(ref path) = req.health_check_path {
        validate_health_check_path(path)?;
    }

    info!(
        "Deploying static bundle {} to project {} environment {}",
        req.static_bundle_id, project_id, environment_id
    );

    // 1. Verify project exists and has StaticFiles source type
    let project = load_deployment_project(&state, project_id).await?;
    refuse_external_project(&project)?;
    // ADR 045: see `deploy_from_image`. A static bundle still starts a
    // container for this project, so it is refused on the same terms.
    super::docker_socket::guard_deploy(&project.slug, &auth)?;

    // Verify project source type allows static file deployments
    if !project
        .source_type
        .allows_deployment_method(&SourceType::StaticFiles)
    {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Project Type")
            .with_detail(format!(
                "Project with source type {:?} does not allow static file deployments",
                project.source_type
            )));
    }

    // 2. Verify environment exists, belongs to project, and is not deleted
    let environment = load_deployment_environment(&state, project_id, environment_id).await?;

    // ADR-136: held for a second person when the environment is protected.
    let gate = protected_environment::call(&state, &auth, &metadata, approved.as_deref());
    let bundle = req.static_bundle_id.to_string();
    let health_check = protected_environment::shown_health_check(req.health_check_path.as_deref());
    let details = vec![
        temps_core::ApprovalDetail::new("Static bundle", bundle),
        temps_core::ApprovalDetail::new("Health check", health_check),
    ];
    let clearance = gate.deploy(&environment, details, held).await?;

    // 3. Verify static bundle exists and belongs to project
    let bundle = state
        .remote_deployment_service
        .get_static_bundle(project_id, req.static_bundle_id)
        .await
        .map_err(|e| {
            error!("Failed to get static bundle: {}", e);
            match e {
                RemoteDeploymentError::BundleNotFound { .. } => {
                    problemdetails::new(StatusCode::NOT_FOUND)
                        .with_title("Static Bundle Not Found")
                        .with_detail(e.to_string())
                }
                _ => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Fetch Failed")
                    .with_detail(e.to_string()),
            }
        })?;

    // 4. Generate deployment slug using project slug (canonical hostname source —
    //    must match the normal git-push path so URLs read `<project>-<n>`, not `<env>-<n>`)
    let deployment_slug = state
        .deployment_service
        .allocate_deployment_slug(project_id, &project.slug)
        .await?;

    // 5. Create deployment metadata (track deployment source type for flexible projects)
    let deployment_metadata = DeploymentMetadata {
        static_bundle_path: Some(bundle.blob_path.clone()),
        static_bundle_id: Some(req.static_bundle_id),
        static_bundle_content_type: Some(bundle.content_type.clone()),
        deployment_source_type: Some(SourceType::StaticFiles),
        health_check_path: req.health_check_path.clone(),
        ..Default::default()
    };

    // 6. Create deployment record
    let now = Utc::now();
    let new_deployment = deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        slug: Set(deployment_slug),
        state: Set("pending".to_string()),
        metadata: Set(Some(deployment_metadata)),
        context_vars: Set(Some(serde_json::json!({
            "trigger": "remote_deploy",
            "source": "static_bundle",
            "bundle_id": req.static_bundle_id
        }))),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };

    let deployment = crate::services::insert_deployment_with_generation_lock(
        state.db.as_ref(),
        project_id,
        environment_id,
        &clearance,
        new_deployment,
    )
    .await
    .map_err(|error| protected_environment::insert_problem(error, None))?;

    info!(
        "Created deployment {} for static bundle deployment",
        deployment.id
    );

    // 7. Fire DeploymentCreated event
    let deployment_created_event = Job::DeploymentCreated(DeploymentCreatedJob {
        deployment_id: deployment.id,
        project_id: project.id,
        environment_id: environment.id,
        environment_name: environment.name.clone(),
        branch: None,
        commit_sha: None,
    });
    if let Err(e) = state.queue_service.send(deployment_created_event).await {
        error!("Failed to send DeploymentCreated event: {}", e);
    }

    // 8. Create jobs using WorkflowPlanner
    let create_jobs_result = state
        .workflow_planner
        .create_deployment_jobs(deployment.id, super::docker_socket::deploy_caller(&auth))
        .await;

    match create_jobs_result {
        Ok(created_jobs) => {
            info!(
                "Created {} jobs for deployment {}",
                created_jobs.len(),
                deployment.id
            );

            // Gate check (if a plugin registered one), then transition to
            // Running and execute the workflow. Delegates to the same
            // helper the job-queue dispatch loop uses so this manual-deploy
            // path can't bypass a gate that the git-push / deploy-image job
            // paths honor.
            let workflow_executor = state.workflow_executor.clone();
            let deployment_gate = state.deployment_gate.clone();
            let deployment_id = deployment.id;
            let db = state.db.clone();
            let environment_name = environment.name.clone();
            tokio::spawn(async move {
                let _ = crate::services::job_processor::JobProcessorService::gate_check_then_run(
                    &db,
                    &workflow_executor,
                    &deployment_gate,
                    project_id,
                    &environment_name,
                    deployment_id,
                )
                .await;
            });
        }
        Err(e) => {
            error!("Failed to create jobs for deployment: {}", e);
            // Mark deployment as failed
            let _ = crate::services::job_processor::JobProcessorService::update_deployment_status_with_message(
                &state.db,
                deployment.id,
                PipelineStatus::Failed,
                Some(e.to_string()),
            )
            .await;

            return Err(job_creation_problem(e.as_ref()));
        }
    }

    // 9. Audit log
    let audit = DeployFromStaticAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        environment_id,
        deployment_id: deployment.id,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    // 10. Return deployment info
    Ok((
        StatusCode::ACCEPTED,
        Json(RemoteDeploymentResponse {
            id: deployment.id,
            project_id: deployment.project_id,
            environment_id: deployment.environment_id,
            slug: deployment.slug,
            state: deployment.state,
            source_type: "static_files".to_string(),
            created_at: deployment.created_at,
        }),
    ))
}

/// Deploy from an uploaded Docker image tarball
///
/// Uploads a Docker image tarball (from `docker save`) and deploys it directly.
/// The image is imported using `docker load` and then deployed to the specified environment.
/// This is useful when you want to deploy an image without pushing to a registry first.
///
/// The uploaded file should be a tarball created by `docker save myimage:tag > image.tar`
/// or `docker save myimage:tag | gzip > image.tar.gz` (gzip compressed tarballs are also supported).
#[utoipa::path(
    post,
    tag = "Deployments",
    path = "/projects/{project_id}/environments/{environment_id}/deploy/image-upload",
    params(DeployFromImageUploadQuery),
    responses(
        (status = 202, description = "Image imported and deployment started", body = RemoteDeploymentResponse),
        (status = 400, description = "Invalid request or unsupported format"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or `APPROVAL_NOT_AVAILABLE`: the environment is protected, approvals are on, and an upload cannot be held for approval"),
        (status = 404, description = "Project or environment not found"),
        (status = 409, description = "Deployment method unavailable in stateless mode, or the upload_request_id belongs to a source upload"),
        (status = 413, description = "Image tarball too large"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn deploy_from_image_upload(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Query(query): Query<DeployFromImageUploadQuery>,
    multipart: Multipart,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    ensure_local_archive_deployments_supported(&state).await?;

    // Validate optional deploy-time health-check path override up front
    if let Some(ref path) = query.health_check_path {
        validate_health_check_path(path)?;
    }

    info!(
        "Deploying from uploaded image tarball to project {} environment {}",
        project_id, environment_id
    );

    // 1. Verify project exists and has DockerImage source type
    let project = load_deployment_project(&state, project_id).await?;
    refuse_external_project(&project)?;
    // ADR 045: see `deploy_from_image`. An uploaded image tarball is the same
    // attacker-chosen image and command, arriving by a different route.
    super::docker_socket::guard_deploy(&project.slug, &auth)?;

    // Verify project source type allows Docker image deployments
    if !project
        .source_type
        .allows_deployment_method(&SourceType::DockerImage)
    {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Project Type")
            .with_detail(format!(
                "Project with source type {:?} does not allow Docker image deployments",
                project.source_type
            )));
    }

    // 2. Verify environment exists, belongs to project, and is not deleted
    let environment = state
        .remote_deployment_service
        .deployment_environment(project_id, environment_id)
        .await
        .map_err(|error| match error {
            RemoteDeploymentError::EnvironmentNotInProject { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Environment")
                    .with_detail("Environment does not belong to this project")
            }
            other => deployment_target_problem(other),
        })?;

    // 2b. If this exact upload attempt already produced a deployment (the
    // caller's earlier response was lost — e.g. a client-side timeout after
    // the archive was fully sent — but the import and deployment creation
    // below actually completed), return that deployment instead of
    // re-importing and deploying the same image a second time.
    //
    // This check is an optimization, not the correctness guarantee: two
    // requests carrying the same upload_request_id can both pass it before
    // either inserts. The actual guarantee is the database's partial unique
    // index on (project_id, environment_id, upload_request_id), enforced
    // when the deployment is inserted below.
    if let Some(ref upload_request_id) = query.upload_request_id {
        let existing = state
            .deployment_service
            .find_deployment_by_upload_request_id(project_id, environment_id, upload_request_id)
            .await
            .map_err(|e| {
                error!("Database error: {}", e);
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(e.to_string())
            })?;

        if let Some(existing) = image_upload_match_outcome(existing, upload_request_id)? {
            info!(
                "Upload request {} already produced deployment {} — returning it instead of re-importing",
                upload_request_id, existing.id
            );
            return Ok((
                StatusCode::ACCEPTED,
                Json(RemoteDeploymentResponse {
                    id: existing.id,
                    project_id: existing.project_id,
                    environment_id: existing.environment_id,
                    slug: existing.slug,
                    state: existing.state,
                    source_type: "docker_image_upload".to_string(),
                    created_at: existing.created_at,
                }),
            ));
        }
    }

    // ADR-136: an uploaded tarball cannot be held for a second person.
    protected_environment::refuse_upload(&state, &auth, &environment, Upload::ImageTarball).await?;

    // 3. Stream the uploaded image tarball to disk
    let staged_image = stage_image_tarball(
        multipart,
        &state.data_dir.join("image-uploads"),
        MAX_IMAGE_TARBALL_BYTES,
    )
    .await?;

    info!(
        "Received image tarball: {} bytes, filename: {:?}",
        staged_image.size_bytes, staged_image.filename
    );

    // 5. The actual daemon tag is always generated by Temps. A caller-chosen
    // tag could collide with another project's local claim in the shared
    // Docker daemon. `query.tag` remains accepted for wire compatibility but
    // has no authority over the internal reference.
    let image_tag = platform_local_image_tag(project_id, environment_id, "upload");

    // 6. Import the image using docker load
    info!("Importing image from tarball with tag: {}", image_tag);
    let import_result = state
        .image_builder
        .import_image(staged_image.file.path().to_path_buf(), &image_tag)
        .await;

    // The daemon has its copy: delete the tarball before the rest of the deploy.
    drop(staged_image);

    import_result.map_err(|e| {
        error!("Failed to import image: {}", e);
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Image Import Failed")
            .with_detail(format!("Failed to import Docker image: {}", e))
    })?;

    // `docker load` may report the loaded tag rather than the content ID.
    // Inspect the generated internal tag and persist the daemon's immutable ID
    // so VerifyLocalImageJob can detect any later retagging or replacement.
    let imported_image_id = state
        .image_builder
        .inspect_image(&image_tag)
        .await
        .map_err(|error| {
            error!(image = %image_tag, %error, "Failed to inspect imported image");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Imported Image Verification Failed")
                .with_detail("Temps could not record the imported image's immutable ID")
        })?
        .id;
    if imported_image_id.is_empty() {
        return Err(problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
            .with_title("Imported Image Has No Immutable ID")
            .with_detail("Docker did not report an immutable ID for the imported image"));
    }

    info!(
        "Successfully imported image with ID: {}, tag: {}",
        imported_image_id, image_tag
    );

    // 7. Validate the image can run *somewhere* in this cluster.
    //
    // This deliberately checks against every node's architecture, not just the
    // control plane's: on a mixed cluster an arm64 image is perfectly valid
    // when an arm64 worker exists, and rejecting it because the control plane
    // is amd64 would block a legitimate deploy.
    validate_uploaded_image_platform(&state, &image_tag).await?;

    // 8. Generate deployment slug using project slug (canonical hostname source —
    //    must match the normal git-push path so URLs read `<project>-<n>`, not `<env>-<n>`)
    let env_slug = state
        .deployment_service
        .allocate_deployment_slug(project_id, &project.slug)
        .await?;

    // 9. Get deployment config from environment
    let deployment_config_snapshot = environment.deployment_config.as_ref().map(|config| {
        temps_entities::deployment_config::DeploymentConfigSnapshot::from_config(
            config,
            std::collections::HashMap::new(),
        )
    });

    // 10. Build deployment metadata
    // Mark image_uploaded_locally=true to skip PullExternalImageJob since image is already loaded
    let deployment_metadata = DeploymentMetadata {
        external_image_ref: Some(image_tag.clone()),
        external_image_id: None,
        deployment_source_type: Some(SourceType::DockerImage),
        image_uploaded_locally: true,
        uploaded_image_id: Some(imported_image_id.clone()),
        health_check_path: query.health_check_path.clone(),
        ..Default::default()
    };

    // 11. Create deployment record
    let now = Utc::now();
    let new_deployment = deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        slug: Set(env_slug),
        state: Set("pending".to_string()),
        metadata: Set(Some(deployment_metadata)),
        context_vars: Set(Some(serde_json::json!({
            "trigger": "image_upload",
            "source": "api",
            "image_tag": image_tag,
            "imported_image_id": imported_image_id,
        }))),
        image_name: Set(Some(image_tag.clone())),
        deployment_config: Set(deployment_config_snapshot),
        upload_request_id: Set(query.upload_request_id.clone()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };

    let deployment = match crate::services::insert_deployment_with_generation_lock(
        state.db.as_ref(),
        project_id,
        environment_id,
        &NOBODY_ASKED,
        new_deployment,
    )
    .await
    {
        Ok(deployment) => deployment,
        // A concurrent request carrying the same upload_request_id won the
        // race and inserted first — the database's partial unique index
        // rejects this insert instead of creating a duplicate deployment.
        // Look up and return the winner's row rather than surfacing an
        // error for an upload that in fact succeeded.
        Err(e) if query.upload_request_id.is_some() && e.is_unique_violation() => {
            let upload_request_id = query.upload_request_id.as_deref().unwrap_or_default();
            let winner = state
                .deployment_service
                .find_deployment_by_upload_request_id(
                    project_id,
                    environment_id,
                    upload_request_id,
                )
                .await
                .map_err(|e| {
                    error!("Database error: {}", e);
                    problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .with_title("Database Error")
                        .with_detail(e.to_string())
                })
                .and_then(|found| image_upload_match_outcome(found, upload_request_id))?
                .ok_or_else(|| {
                    error!(
                        "Upload request {} hit a unique-constraint violation on insert, but no matching deployment exists",
                        upload_request_id
                    );
                    problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .with_title("Deployment Creation Failed")
                        .with_detail(e.to_string())
                })?;

            info!(
                "Upload request {} lost the insert race to a concurrent request — returning deployment {} instead",
                upload_request_id, winner.id
            );
            return Ok((
                StatusCode::ACCEPTED,
                Json(RemoteDeploymentResponse {
                    id: winner.id,
                    project_id: winner.project_id,
                    environment_id: winner.environment_id,
                    slug: winner.slug,
                    state: winner.state,
                    source_type: "docker_image_upload".to_string(),
                    created_at: winner.created_at,
                }),
            ));
        }
        Err(error) => {
            return Err(protected_environment::uploaded_image_insert_problem(
                state.image_builder.as_ref(),
                &image_tag,
                error,
            )
            .await);
        }
    };

    info!(
        "Created deployment {} for image upload deployment",
        deployment.id
    );

    // 12. Fire DeploymentCreated event
    let deployment_created_event = Job::DeploymentCreated(DeploymentCreatedJob {
        deployment_id: deployment.id,
        project_id: project.id,
        environment_id: environment.id,
        environment_name: environment.name.clone(),
        branch: None,
        commit_sha: None,
    });
    if let Err(e) = state.queue_service.send(deployment_created_event).await {
        error!("Failed to send DeploymentCreated event: {}", e);
    }

    // Update project's last_deployment timestamp
    let mut active_project: projects::ActiveModel = project.into();
    active_project.last_deployment = Set(Some(Utc::now()));
    if let Err(e) = active_project.update(state.db.as_ref()).await {
        error!(
            "Failed to update last_deployment for project {}: {}",
            project_id, e
        );
    } else {
        debug!(
            "Updated last_deployment timestamp for project {}",
            project_id
        );
    }

    // 13. Create jobs using WorkflowPlanner
    let create_jobs_result = state
        .workflow_planner
        .create_deployment_jobs(deployment.id, super::docker_socket::deploy_caller(&auth))
        .await;

    match create_jobs_result {
        Ok(created_jobs) => {
            info!(
                "Created {} jobs for deployment {}",
                created_jobs.len(),
                deployment.id
            );

            // Gate check (if a plugin registered one), then transition to
            // Running and execute the workflow. Delegates to the same
            // helper the job-queue dispatch loop uses so this manual-deploy
            // path can't bypass a gate that the git-push / deploy-image job
            // paths honor.
            let workflow_executor = state.workflow_executor.clone();
            let deployment_gate = state.deployment_gate.clone();
            let deployment_id = deployment.id;
            let db = state.db.clone();
            let environment_name = environment.name.clone();
            tokio::spawn(async move {
                let _ = crate::services::job_processor::JobProcessorService::gate_check_then_run(
                    &db,
                    &workflow_executor,
                    &deployment_gate,
                    project_id,
                    &environment_name,
                    deployment_id,
                )
                .await;
            });
        }
        Err(e) => {
            error!(
                "Failed to create jobs for deployment {}: {}",
                deployment.id, e
            );
            // Update deployment status to Failed
            if let Err(e) =
                crate::services::job_processor::JobProcessorService::update_deployment_status(
                    &state.db,
                    deployment.id,
                    PipelineStatus::Failed,
                )
                .await
            {
                error!("Failed to update deployment status: {}", e);
            }

            return Err(job_creation_problem(e.as_ref()));
        }
    }

    // 14. Audit log
    let audit = DeployFromImageUploadAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        environment_id,
        deployment_id: deployment.id,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    // 15. Return deployment info
    Ok((
        StatusCode::ACCEPTED,
        Json(RemoteDeploymentResponse {
            id: deployment.id,
            project_id: deployment.project_id,
            environment_id: deployment.environment_id,
            slug: deployment.slug,
            state: deployment.state,
            source_type: "docker_image_upload".to_string(),
            created_at: deployment.created_at,
        }),
    ))
}

/// Look up the deployment produced by a specific local-image-upload attempt
///
/// A client that lost the response to `POST .../deploy/image-upload` (for
/// example, its own wait timed out after the archive was fully sent) can
/// poll this endpoint with the same `upload_request_id` it sent on that
/// request to find out whether the server finished the import and created a
/// deployment, without re-uploading the image. Returns 404 until the
/// deployment exists.
#[utoipa::path(
    get,
    tag = "Deployments",
    path = "/projects/{project_id}/environments/{environment_id}/deploy/image-upload/{upload_request_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID"),
        ("upload_request_id" = String, Path, description = "The upload_request_id sent with the original upload request")
    ),
    responses(
        (status = 200, description = "Deployment produced by this upload attempt", body = RemoteDeploymentResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No deployment found yet for this upload attempt"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_deployment_by_upload_request_id(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, environment_id, upload_request_id)): Path<(i32, i32, String)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let deployment = state
        .deployment_service
        .find_deployment_by_upload_request_id(project_id, environment_id, &upload_request_id)
        .await
        .map_err(|e| {
            error!("Database error: {}", e);
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Database Error")
                .with_detail(e.to_string())
        })?
        // A source upload's ID: not an image upload, so not found here.
        .filter(|deployment| !crate::services::is_uploaded_source(deployment))
        .ok_or_else(|| {
            problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Deployment Not Found")
                .with_detail(format!(
                    "No deployment found yet for upload request {}",
                    upload_request_id
                ))
        })?;

    Ok(Json(RemoteDeploymentResponse {
        id: deployment.id,
        project_id: deployment.project_id,
        environment_id: deployment.environment_id,
        slug: deployment.slug,
        state: deployment.state,
        source_type: "docker_image_upload".to_string(),
        created_at: deployment.created_at,
    }))
}

/// Upload a static bundle for later deployment
///
/// Uploads a tar.gz or zip file containing static assets. The bundle can be
/// deployed later using the deploy/static endpoint.
#[utoipa::path(
    post,
    tag = "Static Bundles",
    path = "/projects/{project_id}/upload/static",
    request_body(content = SourceArchiveUpload, content_type = "multipart/form-data"),
    responses(
        (status = 201, description = "Bundle uploaded successfully", body = StaticBundleResponse),
        (status = 400, description = "Invalid request or unsupported format"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Project not found"),
        (status = 409, description = "Deployment method unavailable in stateless mode"),
        (status = 413, description = "Bundle too large"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn upload_static_bundle(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Extension(request_metadata): Extension<RequestMetadata>,
    mut multipart: Multipart,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        DeploymentsCreate,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    ensure_local_archive_deployments_supported(&state).await?;
    let _static_upload_permit = ArchiveUploadPermit::acquire()?;

    debug!("Uploading static bundle for project {}", project_id);

    // 1. Verify project exists and has StaticFiles source type
    let project = load_deployment_project(&state, project_id).await?;
    refuse_external_project(&project)?;

    // Verify project source type allows static file deployments
    if !project
        .source_type
        .allows_deployment_method(&SourceType::StaticFiles)
    {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Project Type")
            .with_detail(format!(
                "Project with source type {:?} does not allow static file deployments",
                project.source_type
            )));
    }

    // 2. Stream the uploaded file into the static-bundle storage directory.
    let staging_directory = state.data_dir.join("static-bundles");
    tokio::fs::create_dir_all(&staging_directory)
        .await
        .map_err(|error| {
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Upload Failed")
                .with_detail(format!("Failed to create storage directory: {error}"))
        })?;
    let staged_bundle = tempfile::NamedTempFile::new_in(&staging_directory).map_err(|error| {
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Upload Failed")
            .with_detail(format!("Failed to create upload staging file: {error}"))
    })?;
    let mut file_received = false;
    let mut size_bytes = 0u64;
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut original_filename: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut explicit_content_type: Option<String> = None; // From form field
    let mut metadata: Option<serde_json::Value> = None;

    // Maximum file size: 500MB
    const MAX_FILE_SIZE: u64 = 500 * 1024 * 1024;

    while let Some(field) = multipart.next_field().await.map_err(|e| {
        error!("Multipart error: {}", e);
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Multipart Error")
            .with_detail(e.to_string())
    })? {
        let name = field.name().unwrap_or_default().to_string();

        match name.as_str() {
            "file" => {
                if file_received {
                    return Err(problemdetails::new(StatusCode::BAD_REQUEST)
                        .with_title("Duplicate File")
                        .with_detail("Only one static bundle may be uploaded per request"));
                }
                original_filename = field.file_name().map(|s| s.to_string());
                content_type = field.content_type().map(|s| s.to_string());

                let staging_file = staged_bundle.reopen().map_err(|error| {
                    problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .with_title("Upload Failed")
                        .with_detail(format!("Failed to open upload staging file: {error}"))
                })?;
                let mut output = tokio::fs::File::from_std(staging_file);
                let mut field = field;
                while let Some(chunk) = field.chunk().await.map_err(|error| {
                    problemdetails::new(StatusCode::BAD_REQUEST)
                        .with_title("File Read Error")
                        .with_detail(error.to_string())
                })? {
                    size_bytes = size_bytes.saturating_add(chunk.len() as u64);
                    if size_bytes > MAX_FILE_SIZE {
                        return Err(problemdetails::new(StatusCode::PAYLOAD_TOO_LARGE)
                            .with_title("File Too Large")
                            .with_detail("Static bundle exceeds 500 MiB"));
                    }
                    hasher.update(&chunk);
                    output.write_all(&chunk).await.map_err(|error| {
                        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                            .with_title("Upload Failed")
                            .with_detail(format!("Failed to stage static bundle: {error}"))
                    })?;
                }
                output.flush().await.map_err(|error| {
                    problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .with_title("Upload Failed")
                        .with_detail(format!("Failed to flush static bundle: {error}"))
                })?;
                file_received = true;
            }
            "metadata" => {
                let data = read_bounded_multipart_text(field, "metadata", 64 * 1024).await?;

                metadata = serde_json::from_str(&data).ok();
            }
            "content_type" => {
                // Explicit content_type field from CLI (more reliable than multipart header)
                let data = read_bounded_multipart_text(field, "content_type", 256).await?;
                explicit_content_type = Some(data);
            }
            _ => {
                // Ignore other fields
            }
        }
    }

    // Prefer explicit content_type field over multipart header
    if explicit_content_type.is_some() {
        content_type = explicit_content_type;
    }

    // Ensure file was provided
    if !file_received {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Missing File")
            .with_detail("No file was provided in the multipart request"));
    }

    // 3. Validate content type (tar.gz or zip)
    // Detect from filename if content type is missing or generic (application/octet-stream)
    let detected_content_type = match content_type.as_deref() {
        Some(ct) if ct != "application/octet-stream" => ct.to_string(),
        _ => {
            // Detect from filename extension
            if let Some(ref filename) = original_filename {
                if filename.ends_with(".tar.gz") || filename.ends_with(".tgz") {
                    "application/gzip".to_string()
                } else if filename.ends_with(".zip") {
                    "application/zip".to_string()
                } else if filename.ends_with(".tar") {
                    "application/x-tar".to_string()
                } else {
                    "application/octet-stream".to_string()
                }
            } else {
                "application/octet-stream".to_string()
            }
        }
    };

    // Validate content type
    let valid_types = [
        "application/gzip",
        "application/x-gzip",
        "application/zip",
        "application/x-tar",
    ];
    if !valid_types
        .iter()
        .any(|t| detected_content_type.contains(t))
    {
        // Check filename extension as fallback
        let has_valid_extension = original_filename
            .as_ref()
            .map(|f| {
                f.ends_with(".tar.gz")
                    || f.ends_with(".tgz")
                    || f.ends_with(".zip")
                    || f.ends_with(".tar")
            })
            .unwrap_or(false);

        if !has_valid_extension {
            return Err(problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Unsupported Format")
                .with_detail(format!(
                    "Unsupported file format. Expected tar.gz or zip, got content-type: {}",
                    detected_content_type
                )));
        }
    }

    // 4. Generate blob path and upload to blob storage
    let bundle_id = uuid::Uuid::new_v4();
    let extension = original_filename
        .as_ref()
        .and_then(|f| {
            if f.ends_with(".tar.gz") {
                Some("tar.gz")
            } else if f.ends_with(".tgz") {
                Some("tgz")
            } else if f.ends_with(".zip") {
                Some("zip")
            } else if f.ends_with(".tar") {
                Some("tar")
            } else {
                None
            }
        })
        .unwrap_or("tar.gz");

    let blob_path = format!("static-bundles/{}.{}", bundle_id, extension);

    // Sanity-check: the constructed path must match the expected pattern
    // `static-bundles/<uuid>.<ext>`.  This prevents future regressions where
    // an attacker-controlled value might slip in via a code change.
    {
        let parts: Vec<&str> = blob_path.splitn(2, '/').collect();
        let valid = parts.len() == 2
            && parts[0] == "static-bundles"
            && matches!(extension, "tar.gz" | "tgz" | "zip" | "tar")
            && parts[1] == format!("{}.{}", bundle_id, extension).as_str();
        if !valid {
            error!(
                blob_path = %blob_path,
                "Constructed bundle path does not match expected pattern; rejecting upload"
            );
            return Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Upload Failed")
                .with_detail("Internal error: generated bundle path failed validation"));
        }
    }

    // Calculate checksum accumulated while streaming the upload.
    let checksum = format!("sha256:{}", hex::encode(hasher.finalize()));

    // Store static bundle in local data directory
    let local_path = state.data_dir.join(&blob_path);

    staged_bundle.persist(&local_path).map_err(|error| {
        error!(
            "Failed to persist static bundle to local storage: {}",
            error.error
        );
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Upload Failed")
            .with_detail(format!(
                "Failed to persist file to local storage: {}",
                error.error
            ))
    })?;

    info!(
        "Uploaded static bundle to local storage: {} ({} bytes)",
        local_path.display(),
        size_bytes
    );

    // 5. Register in static_bundles table via RemoteDeploymentService
    let upload_request = crate::services::UploadStaticBundleRequest {
        original_filename,
        content_type: Some(detected_content_type),
        metadata,
    };

    let bundle_info = state
        .remote_deployment_service
        .register_static_bundle(
            project_id,
            blob_path,
            size_bytes as i64,
            upload_request,
            Some(checksum),
        )
        .await
        .map_err(|e| {
            error!("Failed to register static bundle: {}", e);
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Registration Failed")
                .with_detail(e.to_string())
        })?;

    info!(
        "Registered static bundle (id={}) for project {}",
        bundle_info.id, project_id
    );

    let audit = StaticBundleUploadedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(request_metadata.ip_address.clone()),
            user_agent: request_metadata.user_agent.clone(),
        },
        project_id,
        bundle_id: bundle_info.id,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    // 6. Return bundle info
    Ok((
        StatusCode::CREATED,
        Json(StaticBundleResponse::from(bundle_info)),
    ))
}

/// Register an external Docker image
///
/// Registers an external Docker image reference without triggering a deployment.
/// The image can be deployed later using the deploy/image endpoint.
#[utoipa::path(
    post,
    tag = "External Images",
    path = "/projects/{project_id}/external-images",
    request_body = RegisterImageRequest,
    responses(
        (status = 201, description = "Image registered successfully", body = ExternalImageResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn register_external_image(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(req): Json<RegisterImageRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsCreate);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    debug!(
        "Registering external image for project {}: {}",
        project_id, req.image_ref
    );

    if req.image_ref.is_empty() {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Image Reference")
            .with_detail("Image reference cannot be empty"));
    }

    let request = RegisterExternalImageRequest {
        image_ref: req.image_ref,
        digest: req.digest,
        tag: req.tag,
        metadata: req.metadata,
    };

    let result = state
        .remote_deployment_service
        .register_external_image(project_id, request)
        .await
        .map_err(register_image_problem)?;

    info!(
        "External image registered for project {}: id={}",
        project_id, result.id
    );

    let audit = ExternalImageRegisteredAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        image_id: result.id,
        image_ref: result.image_ref.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok((
        StatusCode::CREATED,
        Json(ExternalImageResponse::from(result)),
    ))
}

/// List external images for a project
#[utoipa::path(
    get,
    tag = "External Images",
    path = "/projects/{project_id}/external-images",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("page" = Option<u64>, Query, description = "Page number (default: 1)"),
        ("page_size" = Option<u64>, Query, description = "Items per page (default: 20)")
    ),
    responses(
        (status = 200, description = "List of external images", body = PaginatedExternalImagesResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_remote_external_images(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<PaginationQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let (images, total) = state
        .remote_deployment_service
        .list_external_images(project_id, query.page, query.page_size)
        .await
        .map_err(|e| {
            error!("Failed to list external images: {}", e);
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("List Failed")
                .with_detail(e.to_string())
        })?;

    let page = query.page.unwrap_or(1);
    let page_size = temps_core::pagination::clamp_page_size(query.page_size);

    Ok(Json(PaginatedExternalImagesResponse {
        data: images
            .into_iter()
            .map(ExternalImageResponse::from)
            .collect(),
        total,
        page,
        page_size,
    }))
}

/// Get details of a specific external image
#[utoipa::path(
    get,
    tag = "External Images",
    path = "/projects/{project_id}/external-images/{image_id}",
    responses(
        (status = 200, description = "Image details", body = ExternalImageResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Image not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_remote_external_image(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, image_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let image = state
        .remote_deployment_service
        .get_external_image(project_id, image_id)
        .await
        .map_err(|e| {
            error!("Failed to get external image: {}", e);
            match e {
                RemoteDeploymentError::ImageNotFound { .. } => {
                    problemdetails::new(StatusCode::NOT_FOUND)
                        .with_title("Image Not Found")
                        .with_detail(e.to_string())
                }
                _ => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Fetch Failed")
                    .with_detail(e.to_string()),
            }
        })?;

    Ok(Json(ExternalImageResponse::from(image)))
}

/// Delete an external image
#[utoipa::path(
    delete,
    tag = "External Images",
    path = "/projects/{project_id}/external-images/{image_id}",
    responses(
        (status = 204, description = "Image deleted"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Image not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_external_image(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, image_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsDelete);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    state
        .remote_deployment_service
        .delete_external_image(project_id, image_id)
        .await
        .map_err(|e| {
            error!("Failed to delete external image: {}", e);
            match e {
                RemoteDeploymentError::ImageNotFound { .. } => {
                    problemdetails::new(StatusCode::NOT_FOUND)
                        .with_title("Image Not Found")
                        .with_detail(e.to_string())
                }
                _ => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Delete Failed")
                    .with_detail(e.to_string()),
            }
        })?;

    let audit = ExternalImageDeletedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        image_id,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(StatusCode::NO_CONTENT)
}

/// List static bundles for a project
#[utoipa::path(
    get,
    tag = "Static Bundles",
    path = "/projects/{project_id}/static-bundles",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("page" = Option<u64>, Query, description = "Page number (default: 1)"),
        ("page_size" = Option<u64>, Query, description = "Items per page (default: 20)")
    ),
    responses(
        (status = 200, description = "List of static bundles", body = PaginatedStaticBundlesResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_static_bundles(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<PaginationQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let (bundles, total) = state
        .remote_deployment_service
        .list_static_bundles(project_id, query.page, query.page_size)
        .await
        .map_err(|e| {
            error!("Failed to list static bundles: {}", e);
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("List Failed")
                .with_detail(e.to_string())
        })?;

    let page = query.page.unwrap_or(1);
    let page_size = temps_core::pagination::clamp_page_size(query.page_size);

    Ok(Json(PaginatedStaticBundlesResponse {
        data: bundles
            .into_iter()
            .map(StaticBundleResponse::from)
            .collect(),
        total,
        page,
        page_size,
    }))
}

/// Get details of a specific static bundle
#[utoipa::path(
    get,
    tag = "Static Bundles",
    path = "/projects/{project_id}/static-bundles/{bundle_id}",
    responses(
        (status = 200, description = "Bundle details", body = StaticBundleResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Bundle not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_static_bundle(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, bundle_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let bundle = state
        .remote_deployment_service
        .get_static_bundle(project_id, bundle_id)
        .await
        .map_err(|e| {
            error!("Failed to get static bundle: {}", e);
            match e {
                RemoteDeploymentError::BundleNotFound { .. } => {
                    problemdetails::new(StatusCode::NOT_FOUND)
                        .with_title("Bundle Not Found")
                        .with_detail(e.to_string())
                }
                _ => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Fetch Failed")
                    .with_detail(e.to_string()),
            }
        })?;

    Ok(Json(StaticBundleResponse::from(bundle)))
}

/// Delete a static bundle
#[utoipa::path(
    delete,
    tag = "Static Bundles",
    path = "/projects/{project_id}/static-bundles/{bundle_id}",
    responses(
        (status = 204, description = "Bundle deleted"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Bundle not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_static_bundle(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, bundle_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsDelete);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    state
        .remote_deployment_service
        .delete_static_bundle(project_id, bundle_id)
        .await
        .map_err(|e| {
            error!("Failed to delete static bundle: {}", e);
            match e {
                RemoteDeploymentError::BundleNotFound { .. } => {
                    problemdetails::new(StatusCode::NOT_FOUND)
                        .with_title("Bundle Not Found")
                        .with_detail(e.to_string())
                }
                _ => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Delete Failed")
                    .with_detail(e.to_string()),
            }
        })?;

    let audit = StaticBundleDeletedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        bundle_id,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(StatusCode::NO_CONTENT)
}

pub fn configure_routes() -> Router<Arc<AppState>> {
    use axum::extract::DefaultBodyLimit;

    // 1GB limit for image and static bundle uploads
    const UPLOAD_LIMIT: usize = 1024 * 1024 * 1024;

    Router::new()
        // Deploy endpoints
        .route(
            "/projects/{project_id}/environments/{environment_id}/deploy/image",
            post(deploy_from_image),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/deploy/static",
            post(deploy_from_static),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/deploy/source",
            post(deploy_from_uploaded_source).layer(DefaultBodyLimit::max(501 * 1024 * 1024)),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/deploy/source/{upload_request_id}",
            get(get_source_deployment_by_upload_request_id),
        )
        // Upload endpoints with increased body limit
        .route(
            "/projects/{project_id}/environments/{environment_id}/deploy/image-upload",
            post(deploy_from_image_upload).layer(DefaultBodyLimit::max(UPLOAD_LIMIT)),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/deploy/image-upload/{upload_request_id}",
            get(get_deployment_by_upload_request_id),
        )
        .route(
            "/projects/{project_id}/upload/static",
            post(upload_static_bundle).layer(DefaultBodyLimit::max(UPLOAD_LIMIT)),
        )
        // External images CRUD
        .route(
            "/projects/{project_id}/external-images",
            post(register_external_image).get(list_remote_external_images),
        )
        .route(
            "/projects/{project_id}/external-images/{image_id}",
            get(get_remote_external_image).delete(delete_external_image),
        )
        // Static bundles CRUD
        .route(
            "/projects/{project_id}/static-bundles",
            get(list_static_bundles),
        )
        .route(
            "/projects/{project_id}/static-bundles/{bundle_id}",
            get(get_static_bundle).delete(delete_static_bundle),
        )
}

/// The response for a deployment whose jobs could not be created: 409 when
/// a linked service's node is lost (the operator has to bring the node back
/// or replace the service; retrying changes nothing), 500 for anything else.
fn job_creation_problem(error: &(dyn std::error::Error + Send + Sync + 'static)) -> Problem {
    use crate::services::workflow_planner::WorkflowPlanningError;
    match error.downcast_ref::<WorkflowPlanningError>() {
        Some(WorkflowPlanningError::LinkedServiceNodeLost { .. }) => {
            problemdetails::new(StatusCode::CONFLICT)
                .with_title("Linked Service Unavailable")
                .with_detail(error.to_string())
        }
        _ => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Job Creation Failed")
            .with_detail(error.to_string()),
    }
}

mod committed_source_upload;
use committed_source_upload::{start_committed_source_upload, CommittedSourceUpload};

#[cfg(test)]
mod tests {
    mod upload_request_access;

    /// CodeRabbit on #2287: a deploy refused because a linked service's node
    /// is lost answers 409 with the planner's message, not 500.
    #[test]
    fn a_lost_linked_service_refuses_the_deploy_with_409() {
        use crate::services::workflow_planner::WorkflowPlanningError;
        let lost: anyhow::Error = WorkflowPlanningError::LinkedServiceNodeLost {
            failed: 1,
            details: "  • Service ID 11: node 'worker-4' is lost".to_string(),
        }
        .into();
        let problem = job_creation_problem(lost.as_ref());
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let body = format!("{problem:?}");
        assert!(body.contains("worker-4"), "{body}");

        let other = anyhow::anyhow!("database unavailable");
        assert_eq!(
            job_creation_problem(other.as_ref()).status_code,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    use super::*;
    use crate::services::uploaded_source::{abandoned_source_upload, AbandonedSourceUpload};

    fn problem_parts(problem: Problem) -> (StatusCode, serde_json::Value) {
        let body = serde_json::to_value(&problem.body).expect("problem serializes");
        (problem.status_code, body)
    }

    #[test]
    fn a_missing_project_is_a_404_naming_the_id() {
        let (status, body) = problem_parts(deployment_target_problem(
            RemoteDeploymentError::ProjectNotFound(41),
        ));
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["title"], "Project Not Found");
        assert_eq!(body["detail"], "Project 41 not found");
    }

    /// Another project's environment is reported exactly like a missing one,
    /// so a caller cannot probe which environment IDs exist elsewhere.
    #[test]
    fn another_projects_environment_is_indistinguishable_from_a_missing_one() {
        for error in [
            RemoteDeploymentError::EnvironmentNotFound(7),
            RemoteDeploymentError::EnvironmentNotInProject {
                project_id: 3,
                environment_id: 7,
            },
        ] {
            let (status, body) = problem_parts(deployment_target_problem(error));
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body["title"], "Environment Not Found");
            assert_eq!(body["detail"], "Environment 7 not found");
        }
    }

    /// The Problem detail stays the bare database message, as it was before the
    /// lookup moved into the service.
    #[test]
    fn a_database_failure_is_a_500_with_the_database_message() {
        let (status, body) = problem_parts(deployment_target_problem(
            RemoteDeploymentError::Database(sea_orm::DbErr::Custom("connection lost".to_string())),
        ));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["title"], "Database Error");
        assert_eq!(body["detail"], "Custom Error: connection lost");
    }

    /// An image reference the service refuses is the caller's to fix: a 400
    /// naming the field, not a 500.
    #[test]
    fn a_refused_image_reference_is_a_400_naming_the_field() {
        let (status, body) = problem_parts(register_image_problem(
            RemoteDeploymentError::InvalidImageRef(
                "image_ref is 501 characters long; the maximum is 500".to_string(),
            ),
        ));
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["title"], "Invalid Image Reference");
        assert_eq!(body["field"], "image_ref");
        assert_eq!(
            body["detail"],
            "Invalid image reference: image_ref is 501 characters long; the maximum is 500"
        );

        let (status, _) = problem_parts(register_image_problem(RemoteDeploymentError::Database(
            sea_orm::DbErr::Custom("connection lost".to_string()),
        )));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// An `uploaded_source` project is what `drop` creates; it must keep
    /// working without anyone opting into anything.
    #[test]
    fn uploaded_source_projects_always_accept_an_archive() {
        assert!(accepts_source_archive(SourceType::UploadedSource, None));
        assert!(accepts_source_archive(
            SourceType::UploadedSource,
            Some(false)
        ));
    }

    /// The behaviour this opt-in exists for: a Git project keeps its repository
    /// and still becomes droppable once the operator asks for it.
    #[test]
    fn git_projects_accept_an_archive_only_after_opting_in() {
        assert!(!accepts_source_archive(SourceType::Git, None));
        assert!(!accepts_source_archive(SourceType::Git, Some(false)));
        assert!(accepts_source_archive(SourceType::Git, Some(true)));
    }

    /// `None` is what every row has immediately after the migration. Existing
    /// projects must not silently gain the ability to be overwritten by a drop.
    #[test]
    fn absent_opt_in_reads_as_off_for_every_non_upload_source() {
        for source_type in [
            SourceType::Git,
            SourceType::DockerImage,
            SourceType::StaticFiles,
            SourceType::Manual,
        ] {
            assert!(
                !accepts_source_archive(source_type, None),
                "{source_type} must reject archives until explicitly opted in"
            );
            assert!(
                accepts_source_archive(source_type, Some(true)),
                "{source_type} must accept archives once opted in"
            );
        }
    }

    #[test]
    fn uploaded_image_accepted_when_a_cluster_platform_matches() {
        let cluster = vec!["linux/amd64".to_string(), "linux/arm64".to_string()];
        assert!(uploaded_image_is_runnable("linux/arm64", &cluster));
        // An arm64 worker makes an arm64 upload valid even though the control
        // plane is amd64 — the case that used to be rejected outright.
        assert!(uploaded_image_is_runnable(
            "linux/aarch64",
            &["linux/amd64".to_string(), "linux/arm64".to_string()]
        ));
    }

    #[test]
    fn uploaded_image_rejected_when_no_node_runs_its_architecture() {
        let cluster = vec!["linux/amd64".to_string()];
        assert!(!uploaded_image_is_runnable("linux/arm64", &cluster));
    }

    /// Knowing nothing is not the same as knowing it won't run. A daemon that
    /// didn't answer, or a transient failure listing nodes, must not turn a
    /// valid upload into a permanent 400 — the deploy path checks the
    /// architecture again before the image reaches a node.
    #[test]
    fn uploaded_image_accepted_when_no_cluster_platform_is_known() {
        assert!(uploaded_image_is_runnable("linux/arm64", &[]));
        assert!(uploaded_image_is_runnable("linux/riscv64", &[]));
    }

    #[test]
    fn internal_local_image_tags_are_unique_and_project_scoped() {
        let first = platform_local_image_tag(7, 11, "claim");
        let second = platform_local_image_tag(8, 11, "claim");
        let another = platform_local_image_tag(7, 11, "claim");

        assert!(first.starts_with("temps.internal/project-7/environment-11/claim-"));
        assert!(second.starts_with("temps.internal/project-8/environment-11/claim-"));
        assert_ne!(
            first, another,
            "each claim must get an immutable unique tag"
        );
        assert!(is_reserved_local_image_ref(&first));
        assert!(!is_reserved_local_image_ref("plugin-built-image:latest"));
    }

    #[test]
    fn direct_http_callers_cannot_claim_local_daemon_images() {
        assert!(authorize_local_image_claim(true, None).is_err());
        assert!(authorize_local_image_claim(false, None).is_ok());

        let verified = VerifiedPluginApiCaller::new("trusted-builder");
        assert!(authorize_local_image_claim(true, Some(&verified)).is_ok());
        assert_eq!(verified.plugin_name(), "trusted-builder");
    }

    #[test]
    fn saved_image_runtime_wins_over_catalog_and_preserves_default_command_choice() {
        let stored = temps_entities::preset::PresetConfig::Dockerfile(
            temps_entities::preset::DockerfileConfig {
                image_runtime: Some(temps_entities::preset::ImageRuntimeConfig {
                    image_ref: "quay.io/keycloak/keycloak:27.0.0".to_string(),
                    command: None,
                    health_check_path: Some("/ready".to_string()),
                }),
                ..Default::default()
            },
        );

        let runtime =
            persisted_project_image_runtime(Some(&stored)).expect("saved runtime should resolve");
        assert_eq!(runtime.image_ref, "quay.io/keycloak/keycloak:27.0.0");
        assert_eq!(runtime.command, None);
        assert_eq!(runtime.health_check_path.as_deref(), Some("/ready"));
    }

    #[test]
    fn health_check_path_accepts_valid_paths() {
        assert!(validate_health_check_path("/").is_ok());
        assert!(validate_health_check_path("/api/healthz").is_ok());
        assert!(validate_health_check_path("/health?ready=1").is_ok());
    }

    #[test]
    fn health_check_path_rejects_missing_leading_slash() {
        assert!(validate_health_check_path("healthz").is_err());
        assert!(validate_health_check_path("api/healthz").is_err());
    }

    #[test]
    fn health_check_path_rejects_userinfo_injection() {
        assert!(validate_health_check_path("/foo@evil.com/bar").is_err());
    }

    #[test]
    fn health_check_path_rejects_scheme_injection() {
        assert!(validate_health_check_path("/x://attacker.com/y").is_err());
    }

    #[test]
    fn health_check_path_rejects_control_characters() {
        assert!(validate_health_check_path("/foo\r\nHost: evil").is_err());
        assert!(validate_health_check_path("/foo\tbar").is_err());
        assert!(validate_health_check_path("/foo\0bar").is_err());
    }

    #[test]
    fn container_command_accepts_argv_and_rejects_unsafe_parts() {
        assert!(
            validate_container_command(&["start".to_string(), "--optimized".to_string()]).is_ok()
        );
        assert!(validate_container_command(&[String::new()]).is_err());
        assert!(validate_container_command(&["bad\nargument".to_string()]).is_err());
        assert!(validate_container_command(&vec!["part".to_string(); 65]).is_err());
    }

    #[test]
    fn health_check_path_rejects_overlong_path() {
        let long = format!("/{}", "a".repeat(2048));
        assert!(validate_health_check_path(&long).is_err());
    }

    #[test]
    fn stateless_mode_rejects_local_archive_deployment_methods() {
        let problem = ensure_local_archive_deployments_supported_for_mode(true)
            .expect_err("stateless mode must reject local deployment inputs");
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(
            problem
                .body
                .get("title")
                .and_then(serde_json::Value::as_str),
            Some("Deployment Method Unavailable")
        );
        assert!(problem
            .body
            .get("detail")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|detail| detail.contains("prebuilt image")));
    }

    #[test]
    fn an_upload_request_id_is_a_short_url_safe_token() {
        for valid in [
            "9b1f7a4e-6e3e-4d9b-8c34-5b6b6a6d7e21",
            "attempt_1.retry",
            "...",
            &"a".repeat(MAX_UPLOAD_REQUEST_ID_LEN),
        ] {
            assert!(validate_upload_request_id(valid).is_ok(), "{valid}");
        }
        for invalid in [
            String::new(),
            "a".repeat(MAX_UPLOAD_REQUEST_ID_LEN + 1),
            "has space".to_string(),
            "a/b".to_string(),
            "line\nbreak".to_string(),
            "caf\u{e9}".to_string(),
            ".".to_string(),
            "..".to_string(),
        ] {
            let (status, body) =
                problem_parts(validate_upload_request_id(&invalid).expect_err("rejected"));
            assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid:?}");
            assert_eq!(body["title"], "Invalid Upload Request ID");
        }
    }

    fn deployment_row(id: i32) -> deployments::Model {
        deployments::Model {
            id,
            project_id: 3,
            environment_id: 5,
            slug: "app-abc".to_string(),
            state: "pending".to_string(),
            metadata: None,
            deploying_at: None,
            ready_at: None,
            started_at: None,
            finished_at: None,
            context_vars: None,
            branch_ref: None,
            tag_ref: None,
            commit_sha: None,
            commit_message: None,
            commit_author: None,
            commit_json: None,
            cancelled_reason: None,
            static_dir_location: None,
            screenshot_location: None,
            image_name: None,
            deployment_config: None,
            promoted_from_deployment_id: None,
            upload_request_id: Some("attempt-1".to_string()),
            docker_socket_mounted: false,
            runs_as_root: false,
            image_user: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// A retried source upload gets back the deployment its ID started,
    /// answered as a source deployment; an ID an image upload holds is a
    /// 409 that does not name that deployment; an unknown ID lets the
    /// upload proceed.
    #[test]
    fn a_known_upload_request_id_returns_its_deployment_or_refuses_another_kind() {
        let found = source_upload_match_outcome(
            SourceUploadRequestMatch::Found(Box::new(deployment_row(42))),
            "attempt-1",
        )
        .expect("found")
        .expect("a deployment");
        let response = uploaded_source_response(found);
        assert_eq!(response.id, 42);
        assert_eq!(response.project_id, 3);
        assert_eq!(response.environment_id, 5);
        assert_eq!(response.source_type, "uploaded_source");

        assert!(
            source_upload_match_outcome(SourceUploadRequestMatch::None, "attempt-1")
                .expect("none")
                .is_none()
        );

        let (status, body) = problem_parts(
            source_upload_match_outcome(
                SourceUploadRequestMatch::OtherKind { deployment_id: 77 },
                "attempt-1",
            )
            .expect_err("another kind of upload holds the ID"),
        );
        assert_eq!(status, StatusCode::CONFLICT);
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("attempt-1"), "{detail}");
        assert!(
            !detail.contains("77"),
            "names the other deployment: {detail}"
        );
    }

    fn source_upload_row(id: i32, upload_request_id: Option<&str>) -> deployments::Model {
        deployments::Model {
            metadata: Some(DeploymentMetadata {
                deployment_source_type: Some(SourceType::UploadedSource),
                ..Default::default()
            }),
            upload_request_id: upload_request_id.map(str::to_string),
            ..deployment_row(id)
        }
    }

    /// An image upload never answers with a source upload's deployment: the
    /// POST refuses the ID (409, naming no deployment), and its own and
    /// another image upload's rows pass through unchanged.
    #[test]
    fn an_image_upload_refuses_an_id_a_source_upload_holds() {
        let (status, body) = problem_parts(
            image_upload_match_outcome(Some(source_upload_row(42, Some("attempt-1"))), "attempt-1")
                .expect_err("a source upload holds the ID"),
        );
        assert_eq!(status, StatusCode::CONFLICT);
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("attempt-1"), "{detail}");
        assert!(
            !detail.contains("42"),
            "names the other deployment: {detail}"
        );

        let image = deployment_row(7);
        assert_eq!(
            image_upload_match_outcome(Some(image), "attempt-1")
                .expect("an image upload's own row")
                .map(|deployment| deployment.id),
            Some(7)
        );
        assert!(image_upload_match_outcome(None, "attempt-1")
            .expect("unknown")
            .is_none());

        // Both image POST checks and the image GET apply it.
        let source = include_str!("remote_deployments.rs");
        let handler = |name: &str| {
            let start = source
                .find(&format!("pub async fn {name}("))
                .unwrap_or_else(|| panic!("{name} exists"));
            let body = &source[start..];
            body[..body[1..].find("\npub async fn ").unwrap_or(body.len())].to_string()
        };
        assert_eq!(
            handler("deploy_from_image_upload")
                .matches("image_upload_match_outcome(")
                .count(),
            2,
            "the precheck and the insert-race recovery"
        );
        assert!(handler("get_deployment_by_upload_request_id")
            .contains(".filter(|deployment| !crate::services::is_uploaded_source(deployment))"));
    }

    /// A committed source upload that cannot be planned or queued stays,
    /// failed, when a client gave it an ID it may already have been handed;
    /// without an ID nobody can have seen it, and it is removed.
    #[test]
    fn an_unplanned_source_upload_with_a_request_id_is_kept_as_failed() {
        assert_eq!(
            abandoned_source_upload(&source_upload_row(1, Some("attempt-1"))),
            AbandonedSourceUpload::KeptAsFailed
        );
        assert_eq!(
            abandoned_source_upload(&source_upload_row(1, None)),
            AbandonedSourceUpload::Removed
        );

        let source = include_str!("remote_deployments.rs");
        let start = source
            .find("pub async fn deploy_from_uploaded_source")
            .expect("handler exists");
        let body = &source[start..];
        let body = &body[..body[1..].find("\npub async fn ").unwrap_or(body.len())];
        assert!(
            body.contains("tokio::spawn(start_committed_source_upload("),
            "a committed upload is started in a task that outlives the request"
        );
        let start = include_str!("remote_deployments/committed_source_upload.rs");
        assert_eq!(start.matches("abandon_uploaded_source(").count(), 2);
        for code in [body, start] {
            assert!(
                !code.contains("rollback_uploaded_source(&state.db, Some(deployment.id)"),
                "a committed deployment is settled through abandon_uploaded_source"
            );
        }
    }

    /// The source upload stores its ID, checks a retry before reading the
    /// archive, and settles a concurrent retry through the unique index.
    #[test]
    fn the_source_upload_records_and_checks_its_upload_request_id() {
        let source = include_str!("remote_deployments.rs");
        let start = source
            .find("pub async fn deploy_from_uploaded_source")
            .expect("handler exists");
        let body = &source[start..];
        let body = &body[..body[1..].find("\npub async fn ").unwrap_or(body.len())];
        let retry_check = body
            .find("existing_source_upload(&state")
            .expect("checks a retry");
        let archive_read = body
            .find("multipart.next_field")
            .expect("reads the archive");
        assert!(
            retry_check < archive_read,
            "a retry is answered before the upload is read"
        );
        let permit = body
            .find("ArchiveUploadPermit::acquire()")
            .expect("throttles archive reads");
        assert!(
            retry_check < permit && permit < archive_read,
            "a retry needs no upload permit; an archive read does"
        );
        assert!(body.contains("upload_request_id: Set(query.upload_request_id.clone())"));
        assert!(body.contains("is_unique_violation(&error)"));
        assert!(body.contains("validate_upload_request_id(upload_request_id)?"));
    }

    #[test]
    fn local_mode_accepts_local_archive_deployment_methods() {
        assert!(ensure_local_archive_deployments_supported_for_mode(false).is_ok());
    }

    #[test]
    fn every_local_archive_handler_checks_stateless_mode_before_storage_or_database_work() {
        let source = include_str!("remote_deployments.rs");
        for handler_name in [
            "deploy_from_uploaded_source",
            "deploy_from_static",
            "deploy_from_image_upload",
            "upload_static_bundle",
        ] {
            let start = source
                .find(&format!("pub async fn {handler_name}"))
                .unwrap_or_else(|| panic!("handler {handler_name} should exist"));
            let tail = &source[start + 1..];
            let end = tail.find("pub async fn").unwrap_or(tail.len());
            let body = &source[start..start + 1 + end];
            let guard = body
                .find("ensure_local_archive_deployments_supported(&state).await?")
                .unwrap_or_else(|| panic!("handler {handler_name} must reject stateless mode"));
            let first_database_or_storage_work = [
                body.find("Entity::find"),
                body.find("ArchiveUploadPermit::acquire"),
                body.find("tokio::fs"),
                body.find("multipart.next_field"),
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(body.len());
            assert!(
                guard < first_database_or_storage_work,
                "handler {handler_name} must reject stateless mode before database, file, or multipart work"
            );
        }
    }

    fn image_request(
        image_ref: Option<&str>,
        external_image_id: Option<i32>,
    ) -> DeployFromImageRequest {
        serde_json::from_value(serde_json::json!({
            "image_ref": image_ref,
            "external_image_id": external_image_id,
        }))
        .expect("valid request")
    }

    fn images_found(found: Vec<temps_entities::external_images::Model>) -> RemoteDeploymentService {
        RemoteDeploymentService::new(Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([found])
                .into_connection(),
        ))
    }

    #[tokio::test]
    async fn a_registered_image_of_another_project_is_a_404_even_with_an_image_ref() {
        for image_ref in [None, Some("registry.example.com/app:v1")] {
            let problem = resolve_deploy_image(
                &images_found(vec![]),
                3,
                &image_request(image_ref, Some(7)),
                None,
            )
            .await
            .expect_err("the image is not the project's");
            let (status, body) = problem_parts(problem);
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(body.to_string().contains("ID 7"), "{body}");
        }
    }

    #[tokio::test]
    async fn the_deployed_image_prefers_the_request_then_the_registered_then_the_saved_one() {
        let now = Utc::now();
        let registered = temps_entities::external_images::Model {
            id: 7,
            project_id: 3,
            image_ref: "registry.example.com/app:registered".to_string(),
            digest: None,
            size_bytes: None,
            tag: None,
            metadata: None,
            pushed_at: now,
            created_at: now,
        };
        let explicit = "registry.example.com/app:explicit";
        for (request, found, expected) in [
            (
                image_request(Some(explicit), Some(7)),
                vec![registered.clone()],
                (explicit, Some(7)),
            ),
            (
                image_request(None, Some(7)),
                vec![registered.clone()],
                (registered.image_ref.as_str(), Some(7)),
            ),
            (
                image_request(Some(explicit), None),
                vec![],
                (explicit, None),
            ),
            (image_request(None, None), vec![], ("saved:latest", None)),
        ] {
            let (image_ref, id) =
                resolve_deploy_image(&images_found(found), 3, &request, Some("saved:latest"))
                    .await
                    .expect("resolves");
            assert_eq!((image_ref.as_str(), id), expected);
        }

        for (request, saved) in [
            (image_request(Some(""), None), Some("saved:latest")),
            (image_request(None, None), None),
            (image_request(None, None), Some("")),
        ] {
            let problem = resolve_deploy_image(&images_found(vec![]), 3, &request, saved)
                .await
                .expect_err("no image to deploy");
            assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn a_failed_image_lookup_is_a_500() {
        let service = RemoteDeploymentService::new(Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())])
                .into_connection(),
        ));
        let problem = resolve_deploy_image(&service, 3, &image_request(None, Some(7)), None)
            .await
            .expect_err("the lookup failed");
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn every_project_scoped_remote_handler_enforces_deployment_token_scope() {
        let source = include_str!("remote_deployments.rs");
        for handler_name in [
            "deploy_from_uploaded_source",
            "deploy_from_image",
            "deploy_from_static",
            "deploy_from_image_upload",
            "upload_static_bundle",
            "register_external_image",
            "list_remote_external_images",
            "get_remote_external_image",
            "delete_external_image",
            "list_static_bundles",
            "get_static_bundle",
            "delete_static_bundle",
        ] {
            let start = source
                .find(&format!("pub async fn {handler_name}"))
                .unwrap_or_else(|| panic!("handler {handler_name} should exist"));
            let tail = &source[start + 1..];
            let end = tail.find("pub async fn").unwrap_or(tail.len());
            let body = &source[start..start + 1 + end];
            assert!(
                body.contains("project_scope_guard!(auth, project_id)"),
                "handler {handler_name} must restrict deployment tokens to their project"
            );
        }
    }

    /// Build a minimal `projects::Model` for unit tests. All fields that are
    /// not relevant to the test being written can stay at their defaults.
    fn minimal_project(
        id: i32,
        name: &str,
        hosting: temps_entities::types::Hosting,
    ) -> projects::Model {
        let now = Utc::now();
        projects::Model {
            id,
            name: name.to_string(),
            repo_name: "repo".to_string(),
            repo_owner: "owner".to_string(),
            directory: String::new(),
            pull_only_root_directory: false,
            main_branch: "main".to_string(),
            preset: temps_entities::preset::Preset::Dockerfile,
            preset_config: None,
            deployment_config: None,
            created_at: now,
            updated_at: now,
            slug: name.to_lowercase().replace(' ', "-"),
            is_deleted: false,
            deleted_at: None,
            last_deployment: None,
            is_public_repo: false,
            git_url: None,
            git_provider_connection_id: None,
            attack_mode: false,
            shield_mode: "log".to_string(),
            ai_alert_summaries_enabled: None,
            ai_debug_chat_enabled: None,
            ai_write_actions_enabled: false,
            error_source_context_enabled: false,
            vulnerability_scanning_enabled: false,
            error_source_root: None,
            enable_preview_environments: false,
            preview_envs_on_demand: false,
            preview_envs_idle_timeout_seconds: 300,
            preview_envs_wake_timeout_seconds: 30,
            source_type: Default::default(),
            project_type: temps_entities::types::ProjectType::Server,
            allow_alternate_sources: None,
            hosting,
            template_slug: None,
            service_template: None,
            gitlab_webhook_id: None,
            gitlab_webhook_signing_token: None,
            gitea_webhook_signing_token: None,
            github_webhook_id: None,
            github_webhook_signing_token: None,
            bitbucket_webhook_token: None,
            bitbucket_webhook_hook_id: None,
            generic_webhook_token: None,
            cross_project_trace_sharing: true,
            serves_own_temps_api: false,
            ai_api_traffic_summary_enabled: None,
            image_retention_hours: None,
            cloud_telemetry_fidelity: Default::default(),
            cloud_telemetry_attribute_allowlist: Vec::new(),
            cloud_telemetry_write_mode: Default::default(),
            cloud_analytics_write_mode: Default::default(),
            analytics_identity_mode: Default::default(),
            instantiation_token: None,
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            allowed_capabilities: Vec::new(),
            read_only_root_paths: None,
            identical_build_mode: Default::default(),
            identical_build_scope: Default::default(),
        }
    }

    #[test]
    fn hosted_project_passes_refuse_external() {
        let project = minimal_project(1, "my-app", temps_entities::types::Hosting::Hosted);
        assert!(
            refuse_external_project(&project).is_ok(),
            "a hosted project must not be refused"
        );
    }

    #[test]
    fn external_project_is_refused_with_conflict() {
        let project = minimal_project(2, "their-app", temps_entities::types::Hosting::External);
        let err =
            refuse_external_project(&project).expect_err("an external project must be refused");
        assert_eq!(
            err.status_code,
            StatusCode::CONFLICT,
            "external project refusal must be 409 Conflict"
        );
    }

    #[test]
    fn external_project_refusal_names_the_project() {
        let project = minimal_project(
            3,
            "ExternalService",
            temps_entities::types::Hosting::External,
        );
        let err = refuse_external_project(&project).unwrap_err();
        let detail = err
            .body
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(
            detail.contains("ExternalService"),
            "refusal detail must name the project; got: {detail}"
        );
    }

    #[test]
    fn deploy_refusal_returns_none_for_hosted() {
        assert_eq!(
            temps_entities::types::Hosting::Hosted.deploy_refusal("proj"),
            None
        );
    }

    #[test]
    fn deploy_refusal_returns_some_for_external() {
        let reason = temps_entities::types::Hosting::External
            .deploy_refusal("proj")
            .expect("External hosting must produce a refusal reason");
        assert!(
            reason.contains("proj"),
            "refusal reason must mention the project name; got: {reason}"
        );
        assert!(
            reason.contains("external"),
            "refusal reason must mention 'external'; got: {reason}"
        );
    }
}
