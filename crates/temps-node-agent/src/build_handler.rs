// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Authenticated image build and export endpoints.
//!
//! Together they let a control plane with no Docker daemon turn source into a
//! running container: `POST /agent/images/build` builds on this node, and
//! `GET /agent/images/export` hands the result to whichever node runs it.
//! Neither depends on this node hosting replicas, so a build-only node serves
//! both unchanged.

use axum::{
    body::Body,
    extract::{Extension, Multipart, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use futures::{stream, StreamExt};
use serde::Deserialize;
use std::{convert::Infallible, path::Path, sync::Arc};
use temps_deployer::{
    build_protocol::{
        safe_extract_context, BuildEvent, BuildFailure, BuildFailureKind, BuildSpec, BUILD_PATH,
        MAX_BUILD_CONTEXT_BYTES, MAX_BUILD_SPEC_BYTES, MAX_SEALED_BUILD_SPEC_BYTES,
        SEALED_BUILD_SPEC_FIELD,
    },
    image_scan::{ImageScanReport, ImageScanRequest, MAX_SCAN_FINDINGS},
    BuildRequest, BuildRequestWithCallback, BuildResult, BuilderError,
};
use tokio::io::AsyncWriteExt;

use crate::sealed_requests::SealedRequestState;

use crate::auth::RequireAgentAuth;
use crate::handlers::{AgentResourceLimits, AgentState};
use temps_authz::permission_guard;
use temps_core::problemdetails::{self, Problem};

#[derive(Debug, thiserror::Error)]
enum AgentImageError {
    #[error("Invalid worker image request: {0}")]
    Invalid(String),
    #[error("Worker image resource limit exceeded: {0}")]
    TooLarge(String),
    #[error("Worker image capacity unavailable: {0}")]
    Unavailable(String),
    #[error("Worker image deadline exceeded: {0}")]
    Deadline(String),
    #[error("Worker image not found: {0}")]
    NotFound(String),
    #[error("Worker image storage operation failed: {0}")]
    Storage(String),
    #[error("Worker image conflict: {0}")]
    Conflict(String),
}

impl From<AgentImageError> for Problem {
    fn from(error: AgentImageError) -> Self {
        let (status, title) = match &error {
            AgentImageError::Invalid(_) => (StatusCode::BAD_REQUEST, "Invalid image request"),
            AgentImageError::TooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, "Image resource limit"),
            AgentImageError::Unavailable(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Image capacity unavailable",
            ),
            AgentImageError::Deadline(_) => {
                (StatusCode::GATEWAY_TIMEOUT, "Image operation timed out")
            }
            AgentImageError::NotFound(_) => (StatusCode::NOT_FOUND, "Image not found"),
            AgentImageError::Storage(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Image operation failed")
            }
            AgentImageError::Conflict(_) => (StatusCode::CONFLICT, "Image identity mismatch"),
        };
        problemdetails::new(status)
            .with_title(title)
            .with_detail(error.to_string())
    }
}

const BUILD_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Own (rather than detach) the build future. Dropping it cancels the Docker
/// request and releases its scratch directory and admission permit before the
/// terminal event is sent. A disconnected/slow consumer cannot retain a slot.
async fn supervise_build(
    build: impl std::future::Future<Output = Result<BuildResult, BuilderError>>,
    tx: tokio::sync::mpsc::Sender<BuildEvent>,
    deadline: tokio::time::Instant,
) {
    let event = tokio::select! {
        _ = tx.closed() => return,
        result = tokio::time::timeout_at(deadline, build) => match result {
            Ok(Ok(result)) => BuildEvent::Result(result),
            Ok(Err(error)) => BuildEvent::Failure(BuildFailure {
                kind: if matches!(error, BuilderError::BuildFailed(_) | BuilderError::BuildOutOfMemory { .. }) {
                    BuildFailureKind::Build
                } else {
                    BuildFailureKind::Worker
                },
                message: bounded_log_line(error.to_string()),
            }),
            Err(_) => BuildEvent::Failure(BuildFailure {
                kind: BuildFailureKind::Timeout,
                message: "Worker build exceeded its configured deadline".into(),
            }),
        }
    };
    // Do not leave even this small task waiting forever on a full log queue.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(event)).await;
}

fn event_bytes(event: BuildEvent) -> bytes::Bytes {
    let mut encoded = serde_json::to_vec(&event).unwrap_or_else(|_| {
        b"{\"type\":\"failure\",\"data\":{\"kind\":\"worker\",\"message\":\"Worker could not encode build event\"}}".to_vec()
    });
    encoded.push(b'\n');
    bytes::Bytes::from(encoded)
}

fn bounded_log_line(mut line: String) -> String {
    const MAX_LINE_BYTES: usize = 8 * 1024;
    if line.len() > MAX_LINE_BYTES {
        let mut end = MAX_LINE_BYTES;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push_str(" [truncated]");
    }
    line
}

/// Build an image on this node from a streamed source tree.
#[utoipa::path(
    tag = "Images",
    post,
    path = "/agent/images/build",
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses(
        (status = 200, description = "NDJSON build log and terminal result", content_type = "application/x-ndjson", body = String),
        (status = 400, description = "Invalid build specification or archive"),
        (status = 401, description = "Unauthorized"),
        (status = 413, description = "Build context too large"),
        (status = 403, description = "Deployment-create permission required"),
        (status = 500, description = "Worker build storage operation failed"),
        (status = 503, description = "Worker build capacity unavailable"),
        (status = 503, description = "Builder busy: no build slot became free in the queue window"),
        (status = 504, description = "Build upload deadline exceeded")
    ),
    security(("bearer_auth" = []))
)]
pub async fn build_image(
    RequireAgentAuth(auth): RequireAgentAuth,
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    Extension(sealed_requests): Extension<Arc<SealedRequestState>>,
    headers: axum::http::HeaderMap,
    multipart: Multipart,
) -> Result<Response, Problem> {
    permission_guard!(auth, DeploymentsCreate);
    let mut settings = temps_deployer::build_protocol::BuildLimits::default();
    for (name, target) in [
        (
            "x-temps-build-queue-seconds",
            &mut settings.queue_wait_seconds,
        ),
        (
            "x-temps-build-timeout-seconds",
            &mut settings.build_timeout_seconds,
        ),
    ] {
        if let Some(value) = headers.get(name) {
            *target = value
                .to_str()
                .ok()
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| AgentImageError::Invalid(format!("Invalid {name}")))?;
        }
    }
    if let Some(value) = headers.get("x-temps-build-concurrency") {
        settings.concurrency = value
            .to_str()
            .ok()
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| AgentImageError::Invalid("Invalid build concurrency".into()))?;
    }
    settings.validate().map_err(AgentImageError::Invalid)?;
    let settings_version = headers
        .get("x-temps-build-limits-version")
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| AgentImageError::Invalid("Invalid build limits version".into()))
        })
        .transpose()?
        .unwrap_or(0);
    let request_permit = limits
        .build_request_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            AgentImageError::Unavailable(format!(
                "Builder busy: all {} build request slots are queued or executing",
                crate::handlers::MAX_BUILD_REQUESTS
            ))
        })?;
    let deadline = tokio::time::Instant::now()
        + BUILD_DEADLINE
        + std::time::Duration::from_secs(u64::from(settings.queue_wait_seconds));
    tokio::time::timeout_at(
        deadline,
        receive_build(
            state,
            limits,
            sealed_requests,
            multipart,
            deadline,
            settings,
            settings_version,
            request_permit,
        ),
    )
    .await
    .map_err(|_| {
        Problem::from(AgentImageError::Deadline(
            "Build admission/upload exceeded its queue and upload deadline".into(),
        ))
    })?
}

#[allow(
    clippy::too_many_arguments,
    reason = "what the handler has already resolved; a struct would only rename them"
)]
async fn receive_build(
    state: Arc<AgentState>,
    limits: Arc<AgentResourceLimits>,
    sealed_requests: Arc<SealedRequestState>,
    mut multipart: Multipart,
    deadline: tokio::time::Instant,
    settings: temps_deployer::build_protocol::BuildLimits,
    settings_version: u64,
    request_permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response, Problem> {
    let (mut spec_field, spec_is_sealed) = match multipart.next_field().await {
        Ok(Some(field)) if field.name() == Some("spec") => (field, false),
        Ok(Some(field)) if field.name() == Some(SEALED_BUILD_SPEC_FIELD) => (field, true),
        _ => return Err(AgentImageError::Invalid("Expected spec field first".into()).into()),
    };
    let spec_limit = if spec_is_sealed {
        MAX_SEALED_BUILD_SPEC_BYTES
    } else {
        MAX_BUILD_SPEC_BYTES
    };
    let mut spec_bytes = Vec::new();
    loop {
        match spec_field.chunk().await {
            Ok(Some(chunk)) if spec_bytes.len().saturating_add(chunk.len()) <= spec_limit => {
                spec_bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            _ => {
                return Err(
                    AgentImageError::Invalid("Build spec is invalid or too large".into()).into(),
                )
            }
        }
    }
    // Multer only advances to the next part after this Field is dropped,
    // even when chunk() has returned None. Keep this before next_field().
    drop(spec_field);
    if spec_is_sealed {
        spec_bytes = sealed_requests
            .key
            .open(&sealed_requests.node_name, BUILD_PATH, &spec_bytes)
            .await
            .map_err(|refusal| {
                tracing::warn!(error = %refusal, "refused a sealed build spec");
                AgentImageError::Invalid(refusal.to_string())
            })?;
        if spec_bytes.len() > MAX_BUILD_SPEC_BYTES {
            return Err(
                AgentImageError::Invalid("Build spec is invalid or too large".into()).into(),
            );
        }
    }
    let spec: BuildSpec = match serde_json::from_slice(&spec_bytes) {
        Ok(spec) => spec,
        Err(_) => {
            return Err(AgentImageError::Invalid("Build spec is not valid JSON".into()).into())
        }
    };
    if let Err(message) = spec.validate() {
        return Err(AgentImageError::Invalid(message).into());
    }

    let permit = tokio::time::timeout(
        std::time::Duration::from_secs(u64::from(settings.queue_wait_seconds)),
        async {
            let build = limits
                .build_admission
                .acquire(settings.concurrency, settings_version)
                .await;
            // Preserve the one-operation default on small workers. Raising the
            // build cap explicitly permits parallel builds beside artifact I/O.
            let image = if limits.build_admission.serial() {
                Some(
                    limits
                        .image_import_slots
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| {
                            AgentImageError::Unavailable("Worker image capacity unavailable".into())
                        })?,
                )
            } else {
                None
            };
            Ok::<_, AgentImageError>((build, image))
        },
    )
    .await
    .map_err(|_| {
        AgentImageError::Unavailable(format!(
            "Builder busy: no slot within {}s at concurrency {}",
            settings.queue_wait_seconds, settings.concurrency
        ))
    })??;
    let scratch = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(error) => {
            return Err(AgentImageError::Storage(format!(
                "Cannot create worker build scratch directory: {error}"
            ))
            .into())
        }
    };
    let archive_path = scratch.path().join("context.tar");
    let mut archive_file = match tokio::fs::File::create(&archive_path).await {
        Ok(file) => file,
        Err(error) => {
            return Err(AgentImageError::Storage(format!(
                "Cannot create worker build archive: {error}"
            ))
            .into())
        }
    };
    let mut context = match multipart.next_field().await {
        Ok(Some(field)) if field.name() == Some("context") => field,
        _ => {
            return Err(AgentImageError::Invalid("Expected context field after spec".into()).into())
        }
    };
    let mut received = 0_u64;
    loop {
        let chunk = match tokio::time::timeout_at(deadline, context.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => break,
            Ok(Err(error)) => {
                return Err(AgentImageError::Invalid(format!(
                    "Build context upload failed: {error}"
                ))
                .into())
            }
            Err(_) => {
                return Err(AgentImageError::Deadline(
                    "Build context upload exceeded 30 minutes".into(),
                )
                .into())
            }
        };
        received = received.saturating_add(chunk.len() as u64);
        if received > MAX_BUILD_CONTEXT_BYTES {
            return Err(AgentImageError::TooLarge(format!(
                "Build context exceeds the {MAX_BUILD_CONTEXT_BYTES}-byte limit"
            ))
            .into());
        }
        if let Err(error) = archive_file.write_all(&chunk).await {
            return Err(AgentImageError::Storage(format!(
                "Cannot write worker build archive: {error}"
            ))
            .into());
        }
    }
    drop(archive_file);
    drop(context);
    match multipart.next_field().await {
        Ok(None) => {}
        _ => {
            return Err(
                AgentImageError::Invalid("Unexpected field after build context".into()).into(),
            )
        }
    }
    let context_dir = scratch.path().join("source");
    if let Err(error) = std::fs::create_dir(&context_dir) {
        return Err(AgentImageError::Storage(format!(
            "Cannot create worker source directory: {error}"
        ))
        .into());
    }
    let archive_for_extract = archive_path.clone();
    let context_for_extract = context_dir.clone();
    let (scratch, permit, request_permit) = match tokio::task::spawn_blocking(move || {
        // A blocking extraction cannot be aborted. Keep its resources owned
        // here if the HTTP handler disconnects or expires while it finishes.
        safe_extract_context(&archive_for_extract, &context_for_extract)
            .map(|()| (scratch, permit, request_permit))
    })
    .await
    {
        Ok(Ok(resources)) => resources,
        Ok(Err(message)) => return Err(AgentImageError::Invalid(message).into()),
        Err(error) => {
            return Err(AgentImageError::Storage(format!(
                "Worker build extraction task failed: {error}"
            ))
            .into())
        }
    };
    let dockerfile = context_dir.join(&spec.dockerfile);
    if !dockerfile.is_file() {
        return Err(AgentImageError::Invalid(format!(
            "Dockerfile '{}' is absent from the uploaded context",
            spec.dockerfile
        ))
        .into());
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<BuildEvent>(64);
    let log_tx = tx.clone();
    let callback: temps_deployer::LogCallback = Arc::new(move |line| {
        let log_tx = log_tx.clone();
        Box::pin(async move {
            let _ = log_tx.send(BuildEvent::Log(bounded_log_line(line))).await;
        })
    });
    let request = BuildRequest {
        // Validated with the spec: `sh.temps.image.*` ownership labels only.
        labels: spec.labels.into_iter().collect(),
        registry_credentials: Default::default(),
        build_secrets: Default::default(),
        cache_from: Vec::new(),
        image_name: spec.image_name,
        context_path: context_dir,
        dockerfile_path: Some(dockerfile),
        // The control plane's cache namespace and the build-argument values
        // it chose to send (both validated with the spec above). They stay
        // in memory and go to the local daemon as `--build-arg` values.
        build_args: worker_build_args(spec.cache_namespace, spec.build_args),
        build_args_buildkit: Default::default(),
        platform: spec.platform,
        log_path: scratch.path().join("build.log"),
    };
    let builder = state.image_builder.clone();
    let build = async move {
        let _permit = permit;
        let _request_permit = request_permit;
        let _scratch = scratch;
        let requested_platform = request.platform.clone();
        let result = builder
            .build_image_with_callback(BuildRequestWithCallback {
                request,
                log_callback: Some(callback),
                output_secrets: Default::default(),
            })
            .await?;
        if let Some(expected) = requested_platform {
            let info = builder.inspect_image(&result.image_name).await?;
            if !temps_deployer::platform::platforms_match(&info.platform, &expected) {
                return Err(BuilderError::BuildFailed(format!(
                    "Worker built '{}' for {} instead of requested {}",
                    result.image_name, info.platform, expected
                )));
            }
        }
        Ok(result)
    };
    // The build's own budget starts now that it holds a slot and has its
    // context: time spent queued or uploading must not shorten it.
    tokio::spawn(supervise_build(
        build,
        tx,
        tokio::time::Instant::now()
            + std::time::Duration::from_secs(u64::from(settings.build_timeout_seconds)),
    ));
    let output = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|event| (Ok::<_, Infallible>(event_bytes(event)), rx))
    });
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/x-ndjson")],
        Body::from_stream(output),
    )
        .into_response())
}

/// Query for `GET /agent/images/export`. The reference travels as a query
/// parameter because image names contain `/` and `:`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ExportImageQuery {
    /// Image reference to export, e.g. `temps-app:3f2a`.
    pub image: String,
}

/// Inspect on the daemon that actually owns the image, never on the control plane.
#[utoipa::path(
    tag = "Images", get, path = "/agent/images/inspect", params(ExportImageQuery),
    responses(
        (status = 200, description = "Image metadata", body = temps_deployer::ImageInfo),
        (status = 400, description = "Invalid image reference"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Image not found"),
        (status = 403, description = "Deployment-read permission required"),
        (status = 500, description = "Image inspection failed"),
        (status = 504, description = "Inspection deadline exceeded")
    ), security(("bearer_auth" = []))
)]
pub async fn inspect_image(
    RequireAgentAuth(auth): RequireAgentAuth,
    State(state): State<Arc<AgentState>>,
    Query(query): Query<ExportImageQuery>,
) -> Result<axum::Json<temps_deployer::ImageInfo>, Problem> {
    permission_guard!(auth, DeploymentsRead);
    validate_image_reference(&query.image)?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        state.image_builder.inspect_image(&query.image),
    )
    .await
    .map_err(|_| {
        AgentImageError::Deadline(format!("Inspect '{}' exceeded 30 seconds", query.image))
    })?;
    result.map(axum::Json).map_err(|error| match error {
        BuilderError::ImageNotFound(_) => AgentImageError::NotFound(query.image).into(),
        error => {
            AgentImageError::Storage(format!("Cannot inspect '{}': {error}", query.image)).into()
        }
    })
}

fn validate_image_reference(image: &str) -> Result<(), AgentImageError> {
    if image.is_empty() || image.len() > 256 || image.chars().any(char::is_whitespace) {
        return Err(AgentImageError::Invalid(
            "Image reference must be 1–256 characters without whitespace".into(),
        ));
    }
    Ok(())
}

/// Stream an image on this node out as a `docker save` tar.
///
/// Holds one of the node's image-operation slots for the whole transfer, so
/// exports, imports, pulls and builds share one concurrency bound.
#[utoipa::path(
    tag = "Images",
    get,
    path = "/agent/images/export",
    params(ExportImageQuery),
    responses(
        (status = 200, description = "Image tar stream", content_type = "application/x-tar", body = Vec<u8>),
        (status = 400, description = "Invalid image reference"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Image not present on this node"),
        (status = 403, description = "Deployment-read permission required"),
        (status = 500, description = "Image export failed"),
        (status = 503, description = "Image operation capacity unavailable"),
        (status = 504, description = "Timed out waiting for image operation capacity")
    ),
    security(("bearer_auth" = []))
)]
pub async fn export_image(
    RequireAgentAuth(auth): RequireAgentAuth,
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    Query(query): Query<ExportImageQuery>,
) -> Result<Response, Problem> {
    permission_guard!(auth, DeploymentsRead);
    let image = query.image;
    validate_image_reference(&image)?;
    let deadline = tokio::time::Instant::now() + BUILD_DEADLINE;
    let permit = acquire_image_slot(&limits, deadline, &format!("Export of '{image}'")).await?;
    let export_result =
        tokio::time::timeout_at(deadline, state.image_builder.export_image_stream(&image))
            .await
            .map_err(|_| {
                AgentImageError::Deadline(format!(
                    "Export of '{image}' exceeded 30 minutes before streaming"
                ))
            })?;
    let exported = match export_result {
        Ok(stream) => stream,
        Err(BuilderError::ImageNotFound(_)) => {
            return Err(AgentImageError::NotFound(format!(
                "Image '{image}' is not present on this node"
            ))
            .into())
        }
        Err(error) => {
            tracing::error!(image = %image, "Image export failed to start: {error}");
            return Err(AgentImageError::Storage(format!(
                "Cannot export image '{image}': {error}"
            ))
            .into());
        }
    };
    tracing::info!(image = %image, "Streaming image export");
    Ok(tar_response(stream_holding_slot(
        exported,
        permit,
        deadline,
        "Image export exceeded its 30-minute deadline",
    )))
}

/// Scan an image on this node for vulnerabilities, so the control plane never
/// has to hold the image to do it.
///
/// The scan is a multi-minute CPU burst. It takes one of the node's
/// image-operation slots for its whole run, so it queues behind -- and is
/// bounded together with -- builds, imports and exports instead of competing
/// with them. Only images already on this node are scanned; nothing is pulled
/// on request.
#[utoipa::path(
    tag = "Images",
    post,
    path = "/agent/images/scan",
    request_body = ImageScanRequest,
    responses(
        (status = 200, description = "Vulnerability findings for the image", body = ImageScanReport),
        (status = 400, description = "Invalid image reference"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Deployment-read permission required"),
        (status = 404, description = "Image not present on this node"),
        (status = 409, description = "The tag names a different image than expected_image_id"),
        (status = 413, description = "The report exceeds the finding limit"),
        (status = 500, description = "Scan failed"),
        (status = 503, description = "Docker unavailable or image operation capacity unavailable"),
        (status = 504, description = "Scan or capacity wait exceeded its deadline")
    ),
    security(("bearer_auth" = []))
)]
pub async fn scan_image(
    RequireAgentAuth(auth): RequireAgentAuth,
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    axum::Json(request): axum::Json<ImageScanRequest>,
) -> Result<axum::Json<ImageScanReport>, Problem> {
    permission_guard!(auth, DeploymentsRead);
    let ImageScanRequest {
        image,
        expected_image_id,
    } = request;
    validate_image_reference(&image)?;
    // The reference becomes an argument of the scanner container; a leading
    // dash would be read as one of its options.
    if image.starts_with('-') {
        return Err(AgentImageError::Invalid(format!(
            "Image reference '{image}' must not start with '-'"
        ))
        .into());
    }
    if let Some(expected) = expected_image_id.as_deref() {
        validate_image_reference(expected)?;
    }
    let docker = state.docker.clone().ok_or_else(|| {
        AgentImageError::Unavailable(format!(
            "This node has no Docker client to scan '{image}' with"
        ))
    })?;
    // Waiting for capacity has its own bound; the scan's deadline starts once
    // it holds a slot, so a scan admitted late still gets its full time.
    let admission_deadline =
        tokio::time::Instant::now() + temps_deployer::image_scan::SCAN_ADMISSION_DEADLINE;
    let _permit =
        acquire_image_slot(&limits, admission_deadline, &format!("Scan of '{image}'")).await?;
    let deadline = tokio::time::Instant::now() + temps_deployer::image_scan::SCAN_RUN_DEADLINE;

    // Identity first: the report must describe the image that was built, and
    // a tag can be re-pointed by a later build on the same node.
    let info = state
        .image_builder
        .inspect_image(&image)
        .await
        .map_err(|error| match error {
            BuilderError::ImageNotFound(_) => {
                AgentImageError::NotFound(format!("Image '{image}' is not present on this node"))
            }
            error => AgentImageError::Storage(format!("Cannot inspect '{image}': {error}")),
        })?;
    if let Some(expected) = expected_image_id.as_deref() {
        if !same_image_id(&info.id, expected) {
            return Err(AgentImageError::Conflict(format!(
                "Image '{image}' on this node is {}, not the {expected} built for the deployment; refusing to attribute its findings to that deployment",
                info.id
            ))
            .into());
        }
    }

    let scanner = temps_vulnerability_scanner::TrivyScanner::new(Arc::new(
        temps_core::DockerHandle::available(Arc::new(docker)),
    ));
    // The scanner enforces the deadline itself and removes its container
    // before returning, so the slot held by `_permit` is only released once
    // nothing is left running on this node on the scan's behalf.
    //
    // It scans the image inspected above by its id: it can read the image
    // more than once, and the tag may name another one by then.
    let result = scanner
        .scan_image_before(&info.id, deadline)
        .await
        .map_err(|error| match error {
            temps_vulnerability_scanner::ScannerError::DeadlineExceeded { .. } => {
                tracing::error!(image = %image, "Image scan timed out: {error}");
                AgentImageError::Deadline(format!("Scan of '{image}' exceeded 30 minutes"))
            }
            error => {
                tracing::error!(image = %image, "Image scan failed: {error}");
                AgentImageError::Storage(format!("Cannot scan '{image}': {error}"))
            }
        })?;
    if result.total_count > MAX_SCAN_FINDINGS {
        return Err(AgentImageError::TooLarge(format!(
            "Scan of '{image}' found {} vulnerabilities, more than the {MAX_SCAN_FINDINGS} a report may carry",
            result.total_count
        ))
        .into());
    }
    tracing::info!(
        image = %image,
        total = result.total_count,
        critical = result.critical_count,
        high = result.high_count,
        "Image scan completed on node"
    );
    Ok(axum::Json(
        temps_vulnerability_scanner::node_report::report_from_result(info.id, &result),
    ))
}

/// Whether two Docker image ids name the same image, with or without the
/// `sha256:` prefix.
fn same_image_id(a: &str, b: &str) -> bool {
    let strip = |id: &str| id.trim().trim_start_matches("sha256:").to_ascii_lowercase();
    !a.trim().is_empty() && strip(a) == strip(b)
}

/// Query for `GET /agent/images/extract`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ExtractImagePathQuery {
    /// Image reference on this node, e.g. `temps-app:3f2a`.
    pub image: String,
    /// Absolute path inside the image to export, e.g. `/app/dist`.
    pub path: String,
}

/// Longest image path accepted for export; matches Linux `PATH_MAX`.
const MAX_IMAGE_PATH_BYTES: usize = 4096;

fn validate_image_path(path: &str) -> Result<(), AgentImageError> {
    let invalid = |reason: &str| {
        Err(AgentImageError::Invalid(format!(
            "Image path '{}' {reason}",
            path.chars().take(256).collect::<String>()
        )))
    };
    if path.len() > MAX_IMAGE_PATH_BYTES {
        return invalid(&format!("exceeds {MAX_IMAGE_PATH_BYTES} bytes"));
    }
    if !path.starts_with('/') || path.contains('\0') {
        return invalid("must be absolute and must not contain NUL bytes");
    }
    if Path::new(path)
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return invalid("must not contain '..' components");
    }
    if Path::new(path).file_name().is_none() {
        return invalid("must name a file or directory, not the image root");
    }
    Ok(())
}

/// Stream one path of an image this node built as a container-archive tar.
///
/// The control plane uses it to collect a static site's output directory, or
/// a container image's immutable assets, from the node that built the image
/// — it has no Docker daemon to read the image itself. Only images already on
/// this node are served; nothing is pulled on request. The control plane
/// re-validates and unpacks the archive itself.
#[utoipa::path(
    tag = "Images",
    get,
    path = "/agent/images/extract",
    params(ExtractImagePathQuery),
    responses(
        (status = 200, description = "Container-archive tar of the path", content_type = "application/x-tar", body = Vec<u8>),
        (status = 400, description = "Invalid image reference or path"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Deployment-read permission required"),
        (status = 404, description = "Image not present on this node"),
        (status = 413, description = "Path exceeds the static archive limit"),
        (status = 500, description = "Path export failed"),
        (status = 503, description = "Image operation capacity unavailable"),
        (status = 504, description = "Timed out waiting for image operation capacity")
    ),
    security(("bearer_auth" = []))
)]
pub async fn extract_image_path(
    RequireAgentAuth(auth): RequireAgentAuth,
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    Query(query): Query<ExtractImagePathQuery>,
) -> Result<Response, Problem> {
    permission_guard!(auth, DeploymentsRead);
    let ExtractImagePathQuery { image, path } = query;
    validate_image_reference(&image)?;
    validate_image_path(&path)?;
    let deadline = tokio::time::Instant::now() + BUILD_DEADLINE;
    let permit = acquire_image_slot(
        &limits,
        deadline,
        &format!("Export of path '{path}' from '{image}'"),
    )
    .await?;
    let export_result = tokio::time::timeout_at(
        deadline,
        state.image_builder.export_path_stream(&image, &path),
    )
    .await
    .map_err(|_| {
        AgentImageError::Deadline(format!(
            "Export of path '{path}' from '{image}' exceeded 30 minutes before streaming"
        ))
    })?;
    let exported = match export_result {
        Ok(stream) => stream,
        Err(BuilderError::ImageNotFound(_)) => {
            return Err(AgentImageError::NotFound(format!(
                "Image '{image}' is not present on this node"
            ))
            .into())
        }
        Err(BuilderError::InvalidContext(reason)) => {
            return Err(AgentImageError::Invalid(reason).into())
        }
        Err(BuilderError::ResourceLimitExceeded(reason)) => {
            return Err(AgentImageError::TooLarge(reason).into())
        }
        Err(error) => {
            // Usually a path the image does not contain: callers probe
            // several candidate asset directories, so this is not an error
            // on the node.
            tracing::warn!(image = %image, path = %path, "Image path export failed: {error}");
            return Err(AgentImageError::Storage(format!(
                "Cannot export path '{path}' from image '{image}': {error}"
            ))
            .into());
        }
    };
    tracing::info!(image = %image, path = %path, "Streaming image path export");
    Ok(tar_response(stream_holding_slot(
        exported,
        permit,
        deadline,
        "Image path export exceeded its 30-minute deadline",
    )))
}

/// Wait until `deadline` for one of the node's image-operation slots, so
/// exports, imports, pulls and builds share one concurrency bound.
async fn acquire_image_slot(
    limits: &AgentResourceLimits,
    deadline: tokio::time::Instant,
    operation: &str,
) -> Result<tokio::sync::OwnedSemaphorePermit, AgentImageError> {
    match tokio::time::timeout_at(deadline, limits.image_import_slots.clone().acquire_owned()).await
    {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) => Err(AgentImageError::Unavailable(
            "Worker image operation capacity unavailable".into(),
        )),
        Err(_) => Err(AgentImageError::Deadline(format!(
            "{operation} waited 30 minutes for capacity"
        ))),
    }
}

/// Forward `exported` to the client. The permit lives in the stream state, so
/// the slot is released exactly when the transfer ends — completed, failed,
/// or dropped by the client.
fn stream_holding_slot(
    exported: temps_deployer::ImageImportStream,
    permit: tokio::sync::OwnedSemaphorePermit,
    deadline: tokio::time::Instant,
    deadline_message: &'static str,
) -> Body {
    Body::from_stream(stream::unfold(
        (exported, permit, false),
        move |(mut exported, permit, finished)| async move {
            if finished {
                return None;
            }
            match tokio::time::timeout_at(deadline, exported.next()).await {
                Ok(Some(Ok(chunk))) => Some((Ok(chunk), (exported, permit, false))),
                Ok(Some(Err(error))) => Some((Err(error), (exported, permit, true))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        deadline_message,
                    )),
                    (exported, permit, true),
                )),
            }
        },
    ))
}

fn tar_response(body: Body) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/x-tar")],
        body,
    )
        .into_response()
}

/// The build arguments a worker build runs with: the values the control
/// plane sent for the Dockerfile's `ARG`s, plus its cache namespace, so builds
/// of different projects on this node never share BuildKit cache mounts.
/// Both were validated with the spec; `BuildSpec::validate` refuses every
/// `BUILDKIT_*` name in `build_args`, so a value can never replace the
/// namespace.
fn worker_build_args(
    cache_namespace: Option<String>,
    build_args: std::collections::BTreeMap<String, String>,
) -> std::collections::HashMap<String, String> {
    let mut args: std::collections::HashMap<String, String> = build_args.into_iter().collect();
    if let Some(namespace) = cache_namespace {
        args.insert(
            temps_deployer::build_protocol::CACHE_MOUNT_NAMESPACE_ARG.to_string(),
            namespace,
        );
    }
    args
}

#[derive(serde::Deserialize, utoipa::ToSchema)]
pub(crate) struct FetchRegistryImage {
    reference: String,
    tag: String,
    credentials: Option<temps_deployer::remote::RemotePullCredentials>,
}
#[utoipa::path(post, path = "/agent/images/fetch", tag = "Agent images",
    request_body = FetchRegistryImage,
    responses((status = 200, body = crate::handlers::AgentResponse<bool>),
        (status = 400, description = "Invalid immutable reference or tag"),
        (status = 401, description = "Node authentication required"),
        (status = 403, description = "Deployment-create permission required"),
        (status = 500, description = "Registry transfer failed"),
        (status = 503, description = "Capacity unavailable"),
        (status = 504, description = "Transfer deadline expired")),
    security(("bearer_auth" = []))
)]
pub(crate) async fn fetch_registry_image(
    RequireAgentAuth(auth): RequireAgentAuth,
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    axum::Json(request): axum::Json<FetchRegistryImage>,
) -> Result<axum::Json<crate::handlers::AgentResponse<bool>>, Problem> {
    permission_guard!(auth, DeploymentsCreate);
    let (repository, digest) = request.reference.rsplit_once('@').ok_or_else(|| {
        AgentImageError::Invalid("Registry image must be addressed by digest".into())
    })?;
    temps_deployer::build_verification::validate_repository(0, repository)
        .map_err(|error| AgentImageError::Invalid(error.to_string()))?;
    temps_deployer::build_verification::ImageDigest::parse(digest)
        .map_err(|error| AgentImageError::Invalid(error.to_string()))?;
    if request.tag.is_empty()
        || request.tag.len() > 256
        || request.tag.chars().any(char::is_whitespace)
        || request.tag.contains('@')
    {
        return Err(AgentImageError::Invalid(
            "Expected a bounded image tag without whitespace".into(),
        )
        .into());
    }
    let deadline = tokio::time::Instant::now() + BUILD_DEADLINE;
    let _permit = acquire_image_slot(&limits, deadline, "Registry image transfer").await?;
    tokio::time::timeout_at(
        deadline,
        state.image_builder.fetch_registry_image(
            &request.reference,
            &request.tag,
            request.credentials,
        ),
    )
    .await
    .map_err(|_| AgentImageError::Deadline("Registry image transfer".into()))?
    .map_err(|error| AgentImageError::Storage(error.to_string()))?;
    Ok(crate::handlers::AgentResponse::ok(true))
}

#[cfg(test)]
mod tests {
    #[test]
    fn worker_build_args_hold_the_sent_values_and_the_cache_namespace() {
        use std::collections::BTreeMap;
        use temps_deployer::build_protocol::CACHE_MOUNT_NAMESPACE_ARG;
        assert!(super::worker_build_args(None, BTreeMap::new()).is_empty());
        let args = super::worker_build_args(Some("abc123".to_string()), BTreeMap::new());
        assert_eq!(args.len(), 1);
        assert_eq!(
            args.get(CACHE_MOUNT_NAMESPACE_ARG).map(String::as_str),
            Some("abc123")
        );
        let args = super::worker_build_args(
            Some("abc123".to_string()),
            BTreeMap::from([(
                "VITE_API_URL".to_string(),
                "https://api.example.test".to_string(),
            )]),
        );
        assert_eq!(args.len(), 2);
        assert_eq!(
            args.get("VITE_API_URL").map(String::as_str),
            Some("https://api.example.test")
        );
        assert_eq!(
            args.get(CACHE_MOUNT_NAMESPACE_ARG).map(String::as_str),
            Some("abc123")
        );
    }

    use super::*;

    #[tokio::test]
    async fn image_handlers_authenticate_even_without_router_middleware() {
        use axum::{
            routing::{get, post},
            Router,
        };
        use tower::ServiceExt;
        let remote = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "no-io".into(),
            )
            .unwrap(),
        );
        let state = Arc::new(AgentState {
            lifecycle_fence: Default::default(),
            service_runtime: crate::test_engines::service_runtime(),
            plugin_builder: crate::test_engines::plugin_builder(),
            container_deployer: remote.clone(),
            image_builder: remote,
            docker: None,
            overlay_bridge_address: Default::default(),
            overlay_peers: Default::default(),
            platform: Default::default(),
            host_bind_address: std::sync::Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
        });
        // Deliberately omit require_agent_auth middleware. Each real handler
        // must still reject credentials before touching Docker or source data.
        let limits = Arc::new(AgentResourceLimits::new());
        let router = Router::new()
            .route("/build", post(build_image))
            .route("/inspect", get(inspect_image))
            .route("/export", get(export_image))
            .route("/extract", get(extract_image_path))
            .layer(Extension(Arc::new(crate::auth::AgentAuth::new(
                "node-token",
            ))))
            .layer(Extension(limits.clone()))
            .layer(Extension(Arc::new(SealedRequestState {
                key: crate::sealed_requests::NodeRequestKey::fixed(None),
                node_name: "worker-a".to_string(),
            })))
            .with_state(state);
        for (method, path) in [
            ("POST", "/build"),
            ("GET", "/inspect?image="),
            ("GET", "/export?image="),
            ("GET", "/extract?image=&path=/app/dist"),
        ] {
            for token in [None, Some("Bearer wrong-token"), Some("Bearer node-token")] {
                let mut request = axum::http::Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "multipart/form-data; boundary=test");
                if let Some(token) = token {
                    request = request.header("authorization", token);
                }
                let response = router
                    .clone()
                    .oneshot(request.body(Body::from("--test--\r\n")).unwrap())
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    if token == Some("Bearer node-token") {
                        StatusCode::BAD_REQUEST
                    } else {
                        StatusCode::UNAUTHORIZED
                    },
                    "{method} {path} {token:?}"
                );
                assert_eq!(
                    response.headers()[header::CONTENT_TYPE],
                    "application/problem+json"
                );
            }
        }
        let occupied = limits
            .build_request_slots
            .clone()
            .acquire_many_owned(crate::handlers::MAX_BUILD_REQUESTS as u32)
            .await
            .unwrap();
        let request = || {
            axum::http::Request::builder()
                .method("POST")
                .uri("/build")
                .header("authorization", "Bearer node-token")
                .header("content-type", "multipart/form-data; boundary=test")
                .body(Body::from("--test--\r\n"))
                .unwrap()
        };
        // A full pool rejects before reading even an invalid spec.
        let response = router.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(occupied);
        let response = router.oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            limits.build_request_slots.available_permits(),
            crate::handlers::MAX_BUILD_REQUESTS
        );
    }

    /// Records the request a worker build hands to the local daemon, and
    /// echoes the kind of progress line Docker prints.
    #[derive(Default)]
    struct RecordingBuilder {
        delay: Option<std::time::Duration>,
        requests: std::sync::Mutex<Vec<BuildRequest>>,
    }

    #[async_trait::async_trait]
    impl temps_deployer::ImageBuilder for RecordingBuilder {
        async fn build_image(&self, request: BuildRequest) -> Result<BuildResult, BuilderError> {
            self.build_image_with_callback(BuildRequestWithCallback {
                request,
                log_callback: None,
                output_secrets: Default::default(),
            })
            .await
        }
        async fn build_image_with_callback(
            &self,
            request: BuildRequestWithCallback,
        ) -> Result<BuildResult, BuilderError> {
            if let Some(callback) = &request.log_callback {
                callback("#5 [builder 4/5] RUN npm run build".to_string()).await;
            }
            let image_name = request.request.image_name.clone();
            self.requests
                .lock()
                .map_err(|error| BuilderError::Other(error.to_string()))?
                .push(request.request);
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            Ok(BuildResult {
                image_id: "sha256:worker-built".into(),
                image_name,
                size_bytes: 1,
                build_duration_ms: 1,
            })
        }
        async fn import_image(
            &self,
            _image_path: std::path::PathBuf,
            _tag: &str,
        ) -> Result<String, BuilderError> {
            unimplemented!("not used by builds")
        }
        async fn save_image(
            &self,
            _image_name: &str,
            _output_path: &Path,
        ) -> Result<(), BuilderError> {
            unimplemented!("not used by builds")
        }
        async fn extract_from_image(
            &self,
            _image_name: &str,
            _source_path: &str,
            _destination_path: &Path,
        ) -> Result<(), BuilderError> {
            unimplemented!("not used by builds")
        }
        async fn list_images(&self) -> Result<Vec<String>, BuilderError> {
            unimplemented!("not used by builds")
        }
        async fn remove_image(&self, _image_name: &str) -> Result<(), BuilderError> {
            unimplemented!("not used by builds")
        }
        async fn inspect_image(
            &self,
            _image_name: &str,
        ) -> Result<temps_deployer::ImageInfo, BuilderError> {
            unimplemented!("no platform is requested")
        }
        fn get_native_platform(&self) -> String {
            "linux/amd64".into()
        }
    }

    /// Issue #1344 across the real wire: the control plane's
    /// `RemoteNodeDeployer` uploads to this agent's build handler, which
    /// hands the Dockerfile's build-argument values to the local daemon --
    /// and nothing it streams back quotes them.
    #[tokio::test]
    async fn worker_build_receives_build_argument_values_sealed_to_the_node() {
        use axum::{routing::post, Router};
        let (node_private_key, node_public_key) =
            temps_core::worker_ingress::generate_ingress_key().unwrap();
        let builder = Arc::new(RecordingBuilder::default());
        let remote_for_containers = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "no-io".into(),
            )
            .unwrap(),
        );
        let state = Arc::new(AgentState {
            lifecycle_fence: Default::default(),
            service_runtime: crate::test_engines::service_runtime(),
            plugin_builder: crate::test_engines::plugin_builder(),
            container_deployer: remote_for_containers,
            image_builder: builder.clone(),
            docker: None,
            overlay_bridge_address: Default::default(),
            overlay_peers: Default::default(),
            platform: Default::default(),
            host_bind_address: std::sync::Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
        });
        let limits = Arc::new(AgentResourceLimits::new());
        let router = Router::new()
            .route("/agent/images/build", post(build_image))
            .layer(Extension(Arc::new(crate::auth::AgentAuth::new(
                "node-token",
            ))))
            .layer(Extension(limits.clone()))
            .layer(Extension(Arc::new(SealedRequestState {
                key: crate::sealed_requests::NodeRequestKey::fixed(Some(node_private_key)),
                node_name: "worker-1".to_string(),
            })))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("Dockerfile"),
            "FROM node:22 AS builder\nARG VITE_API_URL\nARG VITE_SENTRY_DSN\nRUN npm run build\n",
        )
        .unwrap();
        std::fs::write(source.path().join("index.html"), "<!doctype html>").unwrap();
        const API_URL: &str = "https://api.example.test/v1";
        const DSN: &str = "https://synthetic-public-key@errors.example.test/7";
        let remote = temps_deployer::remote::RemoteNodeDeployer::new(
            format!("http://{address}"),
            "node-token".into(),
            "worker-1".into(),
        )
        .unwrap();
        let remote = remote
            .with_sealing(temps_core::sealed_request::NodeSealing::Key(
                node_public_key,
            ))
            .with_build_limits(temps_deployer::build_protocol::BuildLimits {
                concurrency: 3,
                queue_wait_seconds: 2,
                build_timeout_seconds: 7,
            });
        let logs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log_sink = logs.clone();
        let callback: temps_deployer::LogCallback = Arc::new(move |line| {
            let log_sink = log_sink.clone();
            Box::pin(async move {
                log_sink.lock().unwrap().push(line);
            })
        });
        let result = temps_deployer::ImageBuilder::build_image_with_callback(
            &remote,
            BuildRequestWithCallback {
                request: BuildRequest {
                    // An ownership label travels; a label outside the image
                    // namespace is dropped by the control plane.
                    labels: std::collections::HashMap::from([
                        ("sh.temps.image.project_id".to_string(), "7".to_string()),
                        ("maintainer".to_string(), "not-forwarded".to_string()),
                    ]),
                    registry_credentials: Default::default(),
                    build_secrets: Default::default(),
                    cache_from: Vec::new(),
                    image_name: "web:worker".into(),
                    context_path: source.path().to_path_buf(),
                    dockerfile_path: None,
                    build_args: std::collections::HashMap::from([
                        ("VITE_API_URL".to_string(), API_URL.to_string()),
                        ("VITE_SENTRY_DSN".to_string(), DSN.to_string()),
                        ("UNREAD".to_string(), "must-not-transfer".to_string()),
                        (
                            temps_deployer::build_protocol::CACHE_MOUNT_NAMESPACE_ARG.to_string(),
                            "ns-web".to_string(),
                        ),
                    ]),
                    build_args_buildkit: Default::default(),
                    platform: None,
                    log_path: source.path().join("build.log"),
                },
                log_callback: Some(callback),
                output_secrets: Default::default(),
            },
        )
        .await
        .expect("the worker builds with its build arguments");
        server.abort();

        assert_eq!(result.image_name, "web:worker");
        assert_eq!(limits.build_admission.available(), 3);
        let requests = builder.requests.lock().unwrap();
        let request = requests.first().expect("the daemon received the build");
        assert_eq!(
            request.labels,
            std::collections::HashMap::from([(
                "sh.temps.image.project_id".to_string(),
                "7".to_string()
            )]),
            "the worker builds with the forwarded ownership labels"
        );
        assert_eq!(
            request.build_args,
            std::collections::HashMap::from([
                ("VITE_API_URL".to_string(), API_URL.to_string()),
                ("VITE_SENTRY_DSN".to_string(), DSN.to_string()),
                (
                    temps_deployer::build_protocol::CACHE_MOUNT_NAMESPACE_ARG.to_string(),
                    "ns-web".to_string(),
                ),
            ])
        );
        let logs = logs.lock().unwrap();
        assert!(!logs.is_empty(), "the build streamed its progress");
        for line in logs.iter() {
            for value in [API_URL, DSN, "must-not-transfer"] {
                assert!(!line.contains(value), "log line quotes a value: {line}");
            }
        }
    }

    /// One request's `sealed_spec` field, against a router holding `private_key`.
    async fn post_sealed_spec(private_key: Option<String>, sealed: &[u8]) -> (StatusCode, String) {
        use axum::{routing::post, Router};
        use tower::ServiceExt;
        let remote = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "no-io".into(),
            )
            .unwrap(),
        );
        let router = Router::new()
            .route("/agent/images/build", post(build_image))
            .layer(Extension(Arc::new(crate::auth::AgentAuth::new(
                "node-token",
            ))))
            .layer(Extension(Arc::new(AgentResourceLimits::new())))
            .layer(Extension(Arc::new(SealedRequestState {
                key: crate::sealed_requests::NodeRequestKey::fixed(private_key),
                node_name: "worker-1".to_string(),
            })))
            .with_state(Arc::new(AgentState {
                lifecycle_fence: Default::default(),
                container_deployer: remote,
                image_builder: Arc::new(RecordingBuilder::default()),
                docker: None,
                overlay_bridge_address: Default::default(),
                overlay_peers: Default::default(),
                platform: Default::default(),
                host_bind_address: std::sync::Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
                service_runtime: crate::test_engines::service_runtime(),
                plugin_builder: crate::test_engines::plugin_builder(),
            }));
        let mut body = format!(
            "--test\r\nContent-Disposition: form-data; name=\"{SEALED_BUILD_SPEC_FIELD}\"\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(sealed);
        body.extend_from_slice(b"\r\n--test--\r\n");
        let response = router
            .oneshot(
                axum::http::Request::post("/agent/images/build")
                    .header("authorization", "Bearer node-token")
                    .header("content-type", "multipart/form-data; boundary=test")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    #[tokio::test]
    async fn a_sealed_build_spec_is_refused_without_the_right_key_or_for_another_route() {
        use temps_core::sealed_request::NodeSealing;
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let (other_private, _) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let spec =
            br#"{"version":1,"image_name":"web:worker","dockerfile":"Dockerfile","platform":null}"#;
        let sealing = NodeSealing::Key(public);
        let for_build = sealing.seal("worker-1", BUILD_PATH, spec).unwrap();
        let for_another_route = sealing.seal("worker-1", "/agent/services", spec).unwrap();

        for (key, sealed, expected) in [
            (Some(other_private), &for_build, "cannot be opened"),
            (Some(private), &for_another_route, "cannot be opened"),
            (None, &for_build, "no key"),
        ] {
            let (status, body) = post_sealed_spec(key, sealed).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(body.contains(expected), "{body}");
        }
    }

    #[tokio::test]
    async fn a_sealed_build_spec_may_not_exceed_what_a_plain_one_may() {
        use temps_core::sealed_request::NodeSealing;
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let oversized = vec![b'x'; MAX_BUILD_SPEC_BYTES + 1];
        let sealed = NodeSealing::Key(public)
            .seal("worker-1", BUILD_PATH, &oversized)
            .unwrap();
        assert!(sealed.len() <= MAX_SEALED_BUILD_SPEC_BYTES);

        let (status, body) = post_sealed_spec(Some(private), &sealed).await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("too large"), "{body}");
    }

    #[tokio::test]
    async fn worker_build_timeout_releases_capacity_and_scratch_before_terminal_event() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = slots.clone().acquire_owned().await.unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().to_owned();
        let build = async move {
            let _permit = permit;
            let _scratch = scratch;
            std::future::pending::<Result<BuildResult, BuilderError>>().await
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        supervise_build(
            build,
            tx,
            tokio::time::Instant::now() + std::time::Duration::from_millis(10),
        )
        .await;
        assert_eq!(slots.available_permits(), 1);
        assert!(!path.exists());
        assert!(matches!(
            rx.recv().await,
            Some(BuildEvent::Failure(BuildFailure {
                kind: BuildFailureKind::Timeout,
                ..
            }))
        ));
    }

    #[tokio::test]
    async fn configured_queue_and_build_deadlines_are_enforced_over_the_wire() {
        use axum::{routing::post, Router};
        let builder = Arc::new(RecordingBuilder {
            delay: Some(std::time::Duration::from_secs(60)),
            ..Default::default()
        });
        let container = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "no-io".into(),
            )
            .unwrap(),
        );
        let state = Arc::new(AgentState {
            lifecycle_fence: Default::default(),
            service_runtime: crate::test_engines::service_runtime(),
            plugin_builder: crate::test_engines::plugin_builder(),
            container_deployer: container,
            image_builder: builder.clone(),
            docker: None,
            overlay_bridge_address: Default::default(),
            overlay_peers: Default::default(),
            platform: Default::default(),
            host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
        });
        let limits = Arc::new(AgentResourceLimits::new());
        let occupied = limits.build_admission.acquire(1, 0).await;
        let router = Router::new()
            .route("/agent/images/build", post(build_image))
            .layer(Extension(Arc::new(crate::auth::AgentAuth::new(
                "node-token",
            ))))
            .layer(Extension(limits.clone()))
            .layer(Extension(Arc::new(SealedRequestState {
                key: crate::sealed_requests::NodeRequestKey::fixed(None),
                node_name: "worker-a".to_string(),
            })))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let remote = temps_deployer::remote::RemoteNodeDeployer::new(
            format!("http://{address}"),
            "node-token".into(),
            "limited-builder".into(),
        )
        .unwrap()
        .with_build_limits(temps_deployer::build_protocol::BuildLimits {
            concurrency: 1,
            queue_wait_seconds: 1,
            build_timeout_seconds: 1,
        })
        .with_build_limits_version(19);
        let request = || BuildRequest {
            labels: Default::default(),
            registry_credentials: Default::default(),
            build_secrets: Default::default(),
            context_path: source.path().into(),
            dockerfile_path: None,
            image_name: "app:limited".into(),
            build_args: Default::default(),
            build_args_buildkit: Default::default(),
            platform: None,
            log_path: source.path().join("build.log"),
            cache_from: vec![],
        };
        let error = temps_deployer::ImageBuilder::build_image(&remote, request())
            .await
            .unwrap_err();
        assert!(matches!(error, BuilderError::Busy(_)), "{error}");
        assert!(builder.requests.lock().unwrap().is_empty());
        // The real remote client must carry the version header through parsing.
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            limits.build_admission.acquire(8, 18)
        )
        .await
        .is_err());
        assert_eq!(limits.build_admission.concurrency_limit(), 1);
        drop(occupied);
        let error = temps_deployer::ImageBuilder::build_image(&remote, request())
            .await
            .unwrap_err();
        assert!(
            !matches!(error, BuilderError::Busy(_)),
            "an admitted build timeout must not trigger local fallback"
        );
        assert!(error.to_string().contains("configured deadline"));
        assert_eq!(limits.build_admission.available(), 1);
        assert_eq!(builder.requests.lock().unwrap().len(), 1);
        server.abort();
    }

    /// The control plane holds one HTTP request open for the whole build. A
    /// build admitted at the very end of the admission window still gets its
    /// full, fresh build deadline here, so the client's request timeout must
    /// cover both, or the stream is cut while the worker is still building.
    #[test]
    fn the_control_plane_request_outlasts_admission_plus_the_build_deadline() {
        let worst_case = BUILD_DEADLINE + BUILD_DEADLINE;
        assert!(
            temps_deployer::remote::IMAGE_BUILD_REQUEST_TIMEOUT > worst_case,
            "a build admitted late must keep its whole build deadline"
        );
    }

    #[tokio::test]
    async fn worker_build_disconnect_releases_capacity_and_scratch() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = slots.clone().acquire_owned().await.unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().to_owned();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let build = async move {
            let _permit = permit;
            let _scratch = scratch;
            let _ = started_tx.send(());
            std::future::pending::<Result<BuildResult, BuilderError>>().await
        };
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(supervise_build(
            build,
            tx,
            tokio::time::Instant::now() + BUILD_DEADLINE,
        ));
        started_rx.await.unwrap();
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(slots.available_permits(), 1);
        assert!(!path.exists());
    }

    #[test]
    fn image_path_validation_rejects_relative_traversal_and_root() {
        assert!(validate_image_path("/app/dist").is_ok());
        assert!(validate_image_path("/app/.next/static").is_ok());
        for path in [
            "",
            "app/dist",
            "/app/../etc",
            "/",
            "/app/\0dist",
            &format!("/{}", "a".repeat(MAX_IMAGE_PATH_BYTES)),
        ] {
            let error = validate_image_path(path).expect_err(path);
            assert!(matches!(error, AgentImageError::Invalid(_)), "{path:?}");
        }
    }

    /// Serves `export_path_stream` from canned results keyed by image name.
    struct PathExportBuilder;

    #[async_trait::async_trait]
    impl temps_deployer::ImageBuilder for PathExportBuilder {
        async fn build_image(&self, _request: BuildRequest) -> Result<BuildResult, BuilderError> {
            unimplemented!("not used by path export")
        }
        async fn build_image_with_callback(
            &self,
            _request: BuildRequestWithCallback,
        ) -> Result<BuildResult, BuilderError> {
            unimplemented!("not used by path export")
        }
        async fn import_image(
            &self,
            _image_path: std::path::PathBuf,
            _tag: &str,
        ) -> Result<String, BuilderError> {
            unimplemented!("not used by path export")
        }
        async fn save_image(
            &self,
            _image_name: &str,
            _output_path: &Path,
        ) -> Result<(), BuilderError> {
            unimplemented!("not used by path export")
        }
        async fn export_path_stream(
            &self,
            image_name: &str,
            source_path: &str,
        ) -> Result<temps_deployer::ImageImportStream, BuilderError> {
            match image_name {
                "temps-site:abc" => Ok(Box::pin(stream::iter(vec![Ok(bytes::Bytes::from(
                    format!("tar-of:{source_path}"),
                ))]))),
                "temps-huge:abc" => Err(BuilderError::ResourceLimitExceeded(format!(
                    "'{source_path}' exceeds the static archive limit"
                ))),
                _ => Err(BuilderError::ImageNotFound(image_name.to_string())),
            }
        }
        async fn extract_from_image(
            &self,
            _image_name: &str,
            _source_path: &str,
            _destination_path: &Path,
        ) -> Result<(), BuilderError> {
            unimplemented!("the agent never unpacks for the control plane")
        }
        async fn list_images(&self) -> Result<Vec<String>, BuilderError> {
            unimplemented!("not used by path export")
        }
        async fn remove_image(&self, _image_name: &str) -> Result<(), BuilderError> {
            unimplemented!("not used by path export")
        }
        async fn inspect_image(
            &self,
            _image_name: &str,
        ) -> Result<temps_deployer::ImageInfo, BuilderError> {
            unimplemented!("not used by path export")
        }
        fn get_native_platform(&self) -> String {
            "linux/amd64".into()
        }
    }

    #[tokio::test]
    async fn extract_image_path_streams_the_archive_and_releases_capacity() {
        use axum::{routing::get, Router};
        use tower::ServiceExt;
        let remote = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "no-io".into(),
            )
            .unwrap(),
        );
        let state = Arc::new(AgentState {
            lifecycle_fence: Default::default(),
            service_runtime: crate::test_engines::service_runtime(),
            plugin_builder: crate::test_engines::plugin_builder(),
            container_deployer: remote,
            image_builder: Arc::new(PathExportBuilder),
            docker: None,
            overlay_bridge_address: Default::default(),
            overlay_peers: Default::default(),
            platform: Default::default(),
            host_bind_address: std::sync::Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
        });
        let limits = Arc::new(AgentResourceLimits::new());
        let slots = limits.image_import_slots.available_permits();
        let router = Router::new()
            .route("/extract", get(extract_image_path))
            .layer(Extension(Arc::new(crate::auth::AgentAuth::new(
                "node-token",
            ))))
            .layer(Extension(limits.clone()))
            .with_state(state);
        let request = |query: &str| {
            axum::http::Request::builder()
                .uri(format!("/extract?{query}"))
                .header("authorization", "Bearer node-token")
                .body(Body::empty())
                .unwrap()
        };

        let response = router
            .clone()
            .oneshot(request("image=temps-site%3Aabc&path=%2Fapp%2Fdist"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/x-tar"
        );
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(&body[..], b"tar-of:/app/dist");
        assert_eq!(limits.image_import_slots.available_permits(), slots);

        for (query, status) in [
            (
                "image=missing%3A1&path=%2Fapp%2Fdist",
                StatusCode::NOT_FOUND,
            ),
            (
                "image=temps-huge%3Aabc&path=%2Fapp%2Fdist",
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                "image=temps-site%3Aabc&path=%2Fapp%2F..%2Fetc",
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = router.clone().oneshot(request(query)).await.unwrap();
            assert_eq!(response.status(), status, "{query}");
            assert_eq!(limits.image_import_slots.available_permits(), slots);
        }
    }

    /// Answers `inspect_image` for one known image, as a node would.
    struct InspectOnlyBuilder;

    #[async_trait::async_trait]
    impl temps_deployer::ImageBuilder for InspectOnlyBuilder {
        async fn build_image(&self, _request: BuildRequest) -> Result<BuildResult, BuilderError> {
            unimplemented!("not used by scan")
        }
        async fn build_image_with_callback(
            &self,
            _request: BuildRequestWithCallback,
        ) -> Result<BuildResult, BuilderError> {
            unimplemented!("not used by scan")
        }
        async fn import_image(
            &self,
            _image_path: std::path::PathBuf,
            _tag: &str,
        ) -> Result<String, BuilderError> {
            unimplemented!("not used by scan")
        }
        async fn extract_from_image(
            &self,
            _image_name: &str,
            _source_path: &str,
            _destination_path: &Path,
        ) -> Result<(), BuilderError> {
            unimplemented!("not used by scan")
        }
        async fn save_image(
            &self,
            _image_name: &str,
            _output_path: &Path,
        ) -> Result<(), BuilderError> {
            unimplemented!("not used by scan")
        }
        async fn list_images(&self) -> Result<Vec<String>, BuilderError> {
            unimplemented!("not used by scan")
        }
        async fn remove_image(&self, _image_name: &str) -> Result<(), BuilderError> {
            unimplemented!("not used by scan")
        }
        async fn inspect_image(
            &self,
            image_name: &str,
        ) -> Result<temps_deployer::ImageInfo, BuilderError> {
            if image_name != "temps-app:abc" {
                return Err(BuilderError::ImageNotFound(image_name.to_string()));
            }
            Ok(temps_deployer::ImageInfo {
                id: "sha256:deadbeef".into(),
                architecture: "amd64".into(),
                os: "linux".into(),
                platform: "linux/amd64".into(),
                size_bytes: 1,
                tags: vec![image_name.to_string()],
                created: None,
                working_dir: None,
                config: None,
            })
        }
        fn get_native_platform(&self) -> String {
            "linux/amd64".into()
        }
    }

    fn scan_router(docker: Option<bollard::Docker>) -> (axum::Router, Arc<AgentResourceLimits>) {
        use axum::routing::post;
        let remote = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                "http://127.0.0.1:9".into(),
                "unused".into(),
                "no-io".into(),
            )
            .unwrap(),
        );
        let state = Arc::new(AgentState {
            lifecycle_fence: Default::default(),
            service_runtime: crate::test_engines::service_runtime(),
            plugin_builder: crate::test_engines::plugin_builder(),
            container_deployer: remote,
            image_builder: Arc::new(InspectOnlyBuilder),
            docker,
            overlay_bridge_address: Default::default(),
            overlay_peers: Default::default(),
            platform: Default::default(),
            host_bind_address: std::sync::Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
        });
        let limits = Arc::new(AgentResourceLimits::new());
        let router = axum::Router::new()
            .route("/scan", post(scan_image))
            .layer(Extension(Arc::new(crate::auth::AgentAuth::new(
                "node-token",
            ))))
            .layer(Extension(limits.clone()))
            .with_state(state);
        (router, limits)
    }

    fn scan_request(token: Option<&str>, body: serde_json::Value) -> axum::http::Request<Body> {
        let mut builder = axum::http::Request::builder()
            .method("POST")
            .uri("/scan")
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        builder.body(Body::from(body.to_string())).unwrap()
    }

    #[tokio::test]
    async fn scan_requires_agent_authentication() {
        use tower::ServiceExt;
        let (router, _limits) = scan_router(None);
        let response = router
            .oneshot(scan_request(
                None,
                serde_json::json!({"image": "temps-app:abc"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// A node without a Docker client says so (503) instead of reporting a
    /// clean scan; the control plane treats that as a failed, non-blocking
    /// scan.
    #[tokio::test]
    async fn scan_without_a_docker_client_is_unavailable_and_keeps_capacity() {
        use tower::ServiceExt;
        let (router, limits) = scan_router(None);
        let slots = limits.image_import_slots.available_permits();
        let response = router
            .oneshot(scan_request(
                Some("node-token"),
                serde_json::json!({"image": "temps-app:abc"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(limits.image_import_slots.available_permits(), slots);
    }

    #[tokio::test]
    async fn scan_rejects_invalid_image_references() {
        use tower::ServiceExt;
        let (router, _limits) = scan_router(None);
        for image in ["", "app:1; rm -rf /", "-flag"] {
            let response = router
                .clone()
                .oneshot(scan_request(
                    Some("node-token"),
                    serde_json::json!({"image": image}),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{image:?}");
        }
    }

    /// The tag can be re-pointed while the scan runs, so the scanner is given
    /// the id the report is about.
    #[tokio::test]
    async fn scan_reads_the_inspected_image_and_not_its_tag() {
        use axum::{http::Uri, response::IntoResponse};
        use tower::ServiceExt;
        const FINDINGS: &[u8] = br#"{"Results":[]}"#;
        let scanned = Arc::new(std::sync::Mutex::new(None));
        let created = scanned.clone();
        let api = move |uri: Uri, body: String| {
            let created = created.clone();
            async move {
                let path = uri.path();
                if path.ends_with("/create") {
                    let config: serde_json::Value = serde_json::from_str(&body).expect("a config");
                    *created.lock().expect("not poisoned") =
                        config["Cmd"].as_array().and_then(|cmd| cmd.last()).cloned();
                }
                if path.ends_with("/archive") {
                    return StatusCode::NOT_FOUND.into_response();
                }
                if path.ends_with("/logs") {
                    let mut log = vec![1, 0, 0, 0];
                    log.extend((FINDINGS.len() as u32).to_be_bytes());
                    log.extend(FINDINGS);
                    return log.into_response();
                }
                if path.ends_with("/start") {
                    return StatusCode::NO_CONTENT.into_response();
                }
                // By its tag, another image is found by now.
                let id = if path.contains("deadbeef") {
                    "sha256:deadbeef"
                } else {
                    "sha256:later"
                };
                axum::Json(serde_json::json!({"Id": id, "Warnings": [], "StatusCode": 0}))
                    .into_response()
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, axum::Router::new().fallback(api)).await });
        let docker =
            bollard::Docker::connect_with_http(&address, 30, bollard::API_DEFAULT_VERSION).unwrap();

        let (router, _limits) = scan_router(Some(docker));
        let response = router
            .oneshot(scan_request(
                Some("node-token"),
                serde_json::json!({"image": "temps-app:abc"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let report: ImageScanReport = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            scanned.lock().unwrap().clone(),
            Some(serde_json::json!(report.image_id))
        );
    }

    /// The image checks run before any scanner container is started, so
    /// they hold with a client that was never connected.
    #[tokio::test]
    async fn scan_refuses_missing_and_re_pointed_images_before_scanning() {
        use tower::ServiceExt;
        let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
            println!("Docker client unavailable, skipping");
            return;
        };
        let (router, limits) = scan_router(Some(docker));
        let slots = limits.image_import_slots.available_permits();

        let response = router
            .clone()
            .oneshot(scan_request(
                Some("node-token"),
                serde_json::json!({"image": "missing:1"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = router
            .clone()
            .oneshot(scan_request(
                Some("node-token"),
                serde_json::json!({
                    "image": "temps-app:abc",
                    "expected_image_id": "sha256:someoneelse",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(limits.image_import_slots.available_permits(), slots);
    }

    #[test]
    fn image_ids_compare_with_or_without_the_digest_prefix() {
        assert!(same_image_id("sha256:ABCDEF", "abcdef"));
        assert!(same_image_id("abcdef", "sha256:abcdef"));
        assert!(!same_image_id("sha256:abcdef", "sha256:abcdee"));
        assert!(!same_image_id("", ""));
    }

    #[tokio::test]
    async fn worker_image_errors_are_problem_details() {
        for (error, status) in [
            (
                AgentImageError::Invalid("bad spec".into()),
                StatusCode::BAD_REQUEST,
            ),
            (
                AgentImageError::TooLarge("context limit".into()),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                AgentImageError::Unavailable("closed capacity".into()),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                AgentImageError::Deadline("build deadline".into()),
                StatusCode::GATEWAY_TIMEOUT,
            ),
            (
                AgentImageError::NotFound("app:1".into()),
                StatusCode::NOT_FOUND,
            ),
            (
                AgentImageError::Storage("scratch creation".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let response = Problem::from(error).into_response();
            assert_eq!(response.status(), status);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/problem+json"
            );
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let detail: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            // Problem's status is conveyed by HTTP; the JSON status member is optional.
            assert!(detail["title"].is_string());
            assert!(
                detail["detail"].as_str().unwrap().contains("Worker")
                    || detail["detail"].as_str().unwrap().contains("worker")
            );
        }
    }

    /// Opt-in only: never build against an operator's shared Docker daemon.
    #[tokio::test]
    async fn real_worker_build_returns_config_and_extracts_assets_without_local_image_transfer() {
        use axum::{
            routing::{get, post},
            Router,
        };
        use futures::FutureExt;
        use temps_deployer::ImageBuilder;
        let Ok(expected_daemon) = std::env::var("TEMPS_TEST_DEDICATED_DOCKER_ID") else {
            eprintln!("Dedicated Docker fixture not configured; skipping real worker smoke test");
            return;
        };
        let docker = Arc::new(bollard::Docker::connect_with_defaults().unwrap());
        assert_eq!(
            docker.info().await.unwrap().id.as_deref(),
            Some(expected_daemon.as_str()),
            "Refusing to mutate a daemon other than the dedicated test fixture"
        );
        let builder = Arc::new(temps_deployer::docker::DockerRuntime::new(
            docker,
            true,
            "bridge".into(),
        ));
        let platform = builder.ensure_platform_discovered().await.unwrap();
        let state = Arc::new(AgentState {
            lifecycle_fence: Default::default(),
            service_runtime: crate::test_engines::service_runtime(),
            plugin_builder: crate::test_engines::plugin_builder(),
            container_deployer: Arc::new(
                temps_deployer::remote::RemoteNodeDeployer::new(
                    "http://127.0.0.1:9".into(),
                    "unused".into(),
                    "no-local-io".into(),
                )
                .unwrap(),
            ),
            image_builder: builder.clone(),
            docker: None,
            overlay_bridge_address: Default::default(),
            overlay_peers: Default::default(),
            platform: Default::default(),
            host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
        });
        let router = Router::new()
            .route("/agent/images/build", post(build_image))
            .route("/agent/images/inspect", get(inspect_image))
            .route("/agent/images/extract", get(extract_image_path))
            .layer(Extension(Arc::new(crate::auth::AgentAuth::new(
                "node-token",
            ))))
            .layer(Extension(Arc::new(AgentResourceLimits::new())))
            .layer(Extension(Arc::new(SealedRequestState {
                key: crate::sealed_requests::NodeRequestKey::fixed(None),
                node_name: "worker-a".to_string(),
            })))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let image_name = format!("temps-agent-smoke:{}", uuid::Uuid::new_v4());
        let outcome = std::panic::AssertUnwindSafe(async {
            tokio::time::timeout(std::time::Duration::from_secs(120), async {
                let source = tempfile::tempdir().unwrap();
                std::fs::create_dir(source.path().join("public")).unwrap();
                std::fs::write(source.path().join("public/index.html"), "worker static fixture").unwrap();
                std::fs::write(source.path().join("public/app.js.map"), r#"{"version":3,"sources":[]}"#).unwrap();
                std::fs::write(source.path().join("Dockerfile"), "FROM scratch\nWORKDIR /srv\nCOPY public /srv/public\nEXPOSE 8080\nENV PUBLIC_MARKER=fixture-value\nUSER 10001\nENTRYPOINT [\"/app\"]\n").unwrap();
                let remote = temps_deployer::remote::RemoteNodeDeployer::new(format!("http://{address}"), "node-token".into(), "real-worker".into()).unwrap();
                let result = remote.build_image(BuildRequest {
                    labels: Default::default(),
                    registry_credentials: Default::default(),
                    build_secrets: Default::default(),
                    context_path: source.path().into(), dockerfile_path: None,
                    image_name: image_name.clone(), build_args: Default::default(),
                    build_args_buildkit: Default::default(), cache_from: vec![],
                    platform: Some(platform.clone()), log_path: source.path().join("build.log"),
                }).await.unwrap();
                assert_eq!(result.image_name, image_name);
                let image = remote.inspect_image(&image_name).await.unwrap();
                assert_eq!(image.platform, platform);
                assert_eq!(image.working_dir.as_deref(), Some("/srv"));
                let config = image.config.unwrap();
                assert!(config.exposed_ports.contains(&8080));
                assert_eq!(config.user.as_deref(), Some("10001"));
                assert!(config.env.iter().any(|value| value == "PUBLIC_MARKER=fixture-value"));
                assert_eq!(config.entrypoint, vec!["/app".to_string()]);
                let destination = source.path().join("extracted");
                remote.extract_from_image(&image_name, "/srv/public", &destination).await.unwrap();
                assert_eq!(std::fs::read_to_string(destination.join("index.html")).unwrap(), "worker static fixture");
                assert!(destination.join("app.js.map").is_file());
            }).await.expect("real worker build/extraction deadline");
        }).catch_unwind().await;
        let cleanup = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            builder.remove_image(&image_name),
        )
        .await;
        server.abort();
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
        cleanup
            .expect("image cleanup deadline")
            .expect("remove test image");
    }

    #[test]
    fn archive_extracts_regular_files_and_rejects_links() {
        let root = tempfile::tempdir().expect("scratch");
        let valid = root.path().join("valid.tar");
        let file = std::fs::File::create(&valid).expect("create tar");
        let mut tar = tar::Builder::new(file);
        let contents = b"FROM scratch\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o4755);
        header.set_cksum();
        tar.append_data(&mut header, "Dockerfile", &contents[..])
            .expect("append file");
        tar.finish().expect("finish tar");
        let source = root.path().join("source");
        std::fs::create_dir(&source).expect("create source");
        safe_extract_context(&valid, &source).expect("extract safe archive");
        assert_eq!(
            std::fs::read(source.join("Dockerfile")).expect("read source"),
            contents
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(source.join("Dockerfile"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                0o755
            );
        }

        let linked = root.path().join("linked.tar");
        let file = std::fs::File::create(&linked).expect("create tar");
        let mut tar = tar::Builder::new(file);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_link_name("/etc/passwd").expect("link target");
        header.set_cksum();
        tar.append_data(&mut header, "linked", &[][..])
            .expect("append link");
        tar.finish().expect("finish tar");
        let other_source = root.path().join("other-source");
        std::fs::create_dir(&other_source).expect("create source");
        assert!(safe_extract_context(&linked, &other_source).is_err());
    }

    #[test]
    fn build_logs_are_bounded_without_breaking_utf8() {
        let line = "é".repeat(10_000);
        let bounded = bounded_log_line(line);
        assert!(bounded.len() < 9_000);
        assert!(bounded.ends_with("[truncated]"));
    }
}
