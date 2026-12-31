// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pull External Image Job
//!
//! Pulls and verifies an external Docker image from a registry.
//! This job is used for remote deployments where images are built externally
//! and only the pre-built image reference is provided.

use crate::workflow::JobResult;
use crate::workflow::WorkflowContext;
use crate::workflow::WorkflowError;
use crate::workflow::WorkflowTask;
use async_trait::async_trait;
use bollard::auth::DockerCredentials;
use bollard::query_parameters::CreateImageOptionsBuilder;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_core::DockerHandle;
use temps_deployment_logs::{LogLevel, LogService};
use temps_docker_util::image_reference::{
    digest_from_pull_status, digest_in_repository, ImageReference,
};
use tracing::{debug, error, info, warn};

/// Output naming the image by the digest that was pulled
/// (`registry/repository@sha256:…`). Absent when no digest is known, or when
/// the pull was left to a worker.
pub const RESOLVED_IMAGE_OUTPUT: &str = "resolved_image";

/// Output from PullExternalImageJob
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullExternalImageOutput {
    /// The image reference that was pulled
    pub image_ref: String,
    /// Image ID (sha256:...)
    pub image_id: String,
    /// Image size in bytes
    pub size_bytes: u64,
    /// Image tag
    pub tag: String,
    /// Image digest if available (sha256:...)
    pub digest: Option<String>,
}

impl PullExternalImageOutput {
    /// Extract PullExternalImageOutput from WorkflowContext
    pub fn from_context(context: &WorkflowContext, job_id: &str) -> Result<Self, WorkflowError> {
        let image_ref: String = context.get_output(job_id, "image_ref")?.ok_or_else(|| {
            WorkflowError::JobValidationFailed("image_ref output not found".to_string())
        })?;
        let image_id: String = context.get_output(job_id, "image_id")?.ok_or_else(|| {
            WorkflowError::JobValidationFailed("image_id output not found".to_string())
        })?;
        let size_bytes: u64 = context.get_output(job_id, "size_bytes")?.ok_or_else(|| {
            WorkflowError::JobValidationFailed("size_bytes output not found".to_string())
        })?;
        let tag: String = context.get_output(job_id, "tag")?.ok_or_else(|| {
            WorkflowError::JobValidationFailed("tag output not found".to_string())
        })?;
        let digest: Option<String> = context.get_output(job_id, "digest")?;

        Ok(Self {
            image_ref,
            image_id,
            size_bytes,
            tag,
            digest,
        })
    }
}

/// Job that pulls an external Docker image from a registry
pub struct PullExternalImageJob {
    /// Unique job identifier
    job_id: String,
    /// External image reference (e.g., "ghcr.io/org/app:v1.0")
    image_ref: String,
    /// The digest reference an earlier deployment recorded for `image_ref`,
    /// when this one moves it to another node: pulled instead of the tag.
    recorded_image: Option<String>,
    /// Optional external image ID (from external_images table)
    external_image_id: Option<i32>,
    /// Process-wide Docker handle. Resolved lazily in `execute`, so this job
    /// can be constructed on a process with no local daemon (`--profile
    /// control-plane`) and fail with a typed error only if it is ever
    /// actually dispatched there.
    docker_handle: Arc<DockerHandle>,
    /// Log service for streaming logs
    log_service: Option<Arc<LogService>>,
    /// Log ID for this job's logs
    log_id: Option<String>,
    /// Optional registry credentials for private registries.
    /// When set, passed as the X-Registry-Auth header to the Docker daemon.
    pub(crate) registry_credentials: Option<DockerCredentials>,
}

impl std::fmt::Debug for PullExternalImageJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PullExternalImageJob")
            .field("job_id", &self.job_id)
            .field("image_ref", &self.image_ref)
            .field("external_image_id", &self.external_image_id)
            .finish()
    }
}

/// A registry login in the form a worker's agent takes it.
pub(crate) fn remote_pull_credentials(
    credentials: temps_registry_logins::RegistryCredentials,
) -> temps_deployer::remote::RemotePullCredentials {
    temps_deployer::remote::RemotePullCredentials {
        username: Some(credentials.username),
        password: Some(credentials.password.expose().to_string()),
        identity_token: None,
        server_address: Some(credentials.server_address),
    }
}

impl PullExternalImageJob {
    pub fn new(
        job_id: String,
        image_ref: String,
        external_image_id: Option<i32>,
        docker_handle: Arc<DockerHandle>,
    ) -> Self {
        Self {
            job_id,
            image_ref,
            recorded_image: None,
            external_image_id,
            docker_handle,
            log_service: None,
            log_id: None,
            registry_credentials: None,
        }
    }

    /// Pull `recorded_image` rather than what the tag names today.
    pub fn with_recorded_image(mut self, recorded_image: Option<String>) -> Self {
        self.recorded_image = recorded_image;
        self
    }

    /// The parsed image to pull, `None` when only Docker can make sense of
    /// the reference.
    fn wanted_image(&self) -> Option<ImageReference> {
        ImageReference::parse(self.recorded_image.as_ref().unwrap_or(&self.image_ref)).ok()
    }

    pub fn with_log_service(mut self, log_service: Arc<LogService>, log_id: String) -> Self {
        self.log_service = Some(log_service);
        self.log_id = Some(log_id);
        self
    }

    pub fn with_registry_credentials(mut self, credentials: DockerCredentials) -> Self {
        self.registry_credentials = Some(credentials);
        self
    }

    /// Extract the explicit registry host from an image reference.
    fn registry_from_image_ref(image_ref: &str) -> Option<String> {
        let image_name = Self::image_name_without_tag(image_ref);
        let registry = image_name.split('/').next()?;

        if registry.contains('.') || registry.contains(':') || registry == "localhost" {
            Some(registry.to_ascii_lowercase())
        } else {
            None
        }
    }

    fn image_name_without_tag(image_ref: &str) -> &str {
        if let Some(idx) = image_ref.rfind(':') {
            let potential_tag = &image_ref[idx + 1..];
            if potential_tag.contains('/') {
                image_ref
            } else {
                &image_ref[..idx]
            }
        } else {
            image_ref
        }
    }

    /// Parse image reference to extract registry, image name, and tag
    fn parse_image_ref(&self) -> (Option<String>, String, String) {
        let image_ref = &self.image_ref;

        // Extract tag (after last ':')
        let (image_name, tag) = if let Some(idx) = image_ref.rfind(':') {
            // Check if ':' is part of a port number in registry (e.g., "localhost:5000/app")
            let potential_tag = &image_ref[idx + 1..];
            if potential_tag.contains('/') {
                // It's a port number, not a tag
                (image_ref.as_str(), "latest")
            } else {
                (&image_ref[..idx], potential_tag)
            }
        } else {
            (image_ref.as_str(), "latest")
        };

        let registry = Self::registry_from_image_ref(image_ref);

        (registry, image_name.to_string(), tag.to_string())
    }

    /// Record that the registry pull is the worker node's job, and succeed.
    ///
    /// Publishes the same context outputs the local pull would, minus the
    /// daemon-derived ones (there is no local image to inspect): `image_id` is
    /// empty and `size_bytes` is zero. `DeployImageJob` never reads them for a
    /// registry-sourced deploy — it synthesises its `BuildImageOutput` from the
    /// image tag it was configured with — so the downstream contract holds.
    async fn defer_pull_to_worker(
        &self,
        mut context: WorkflowContext,
        tag: &str,
        unavailable: temps_core::DockerUnavailable,
    ) -> Result<JobResult, WorkflowError> {
        let message = format!(
            "Skipping the control-plane pull of '{}': {}. The worker node this deployment is \
             scheduled onto pulls the image directly from its registry.",
            self.image_ref, unavailable
        );
        info!("{}", message);
        self.log(LogLevel::Info, &format!("📦 {}", message)).await;

        context.set_output(&self.job_id, "image_ref", &self.image_ref)?;
        context.set_output(&self.job_id, "image_id", "")?;
        context.set_output(&self.job_id, "size_bytes", 0u64)?;
        context.set_output(&self.job_id, "tag", tag)?;
        let wanted = self.wanted_image();
        context.set_output(
            &self.job_id,
            "digest",
            wanted.as_ref().and_then(ImageReference::digest),
        )?;
        if let Some(pinned) = wanted.as_ref().and_then(ImageReference::pinned) {
            context.set_output(&self.job_id, RESOLVED_IMAGE_OUTPUT, pinned)?;
        }
        // Also store as image_tag for compatibility with DeployImageJob
        context.set_output(&self.job_id, "image_tag", &self.image_ref)?;
        // Lets downstream jobs and anyone reading the workflow context tell
        // "pulled here" from "the worker will pull it".
        context.set_output(&self.job_id, "deferred_to_worker", true)?;

        Ok(JobResult::success_with_message(context, message))
    }

    async fn log(&self, level: LogLevel, message: &str) {
        if let (Some(log_service), Some(log_id)) = (&self.log_service, &self.log_id) {
            if let Err(e) = log_service
                .append_structured_log(log_id, level, message)
                .await
            {
                error!("Failed to write to log: {}", e);
            }
        }
    }
}

#[async_trait]
impl WorkflowTask for PullExternalImageJob {
    fn job_id(&self) -> &str {
        &self.job_id
    }

    fn name(&self) -> &str {
        "Pull External Image"
    }

    fn description(&self) -> &str {
        "Pulls and verifies an external Docker image from a registry"
    }

    async fn execute(&self, mut context: WorkflowContext) -> Result<JobResult, WorkflowError> {
        let (registry, _image_name, tag) = self.parse_image_ref();

        let wanted = self.wanted_image();
        let pull_reference = wanted
            .as_ref()
            .map(ImageReference::pull_reference)
            .unwrap_or_else(|| self.image_ref.clone());

        // No local daemon: caching the image here would be pointless even if
        // it were possible. A process with no Docker daemon cannot host the
        // container either, so the deployment is necessarily scheduled onto a
        // worker node, and `DeployImageJob` asks that node to pull the image
        // straight from its registry (`POST /agent/images/pull`) rather than
        // streaming a `docker save` tarball through the control plane. Failing
        // here would block registry deployments that are perfectly valid — and
        // if no worker is eligible, `DeployImageJob`'s scheduler is the thing
        // that says so, naming the real remedy.
        let docker = match self.docker_handle.require() {
            Ok(docker) => docker,
            Err(unavailable) => {
                return self.defer_pull_to_worker(context, &tag, unavailable).await;
            }
        };

        info!(
            "Pulling external image: {} (registry: {:?}, tag: {})",
            self.image_ref,
            registry.as_deref().unwrap_or("docker.io"),
            tag
        );

        self.log(
            LogLevel::Info,
            &format!("🐳 Pulling external image: {}", self.image_ref),
        )
        .await;

        if let Some(external_image_id) = self.external_image_id {
            self.log(
                LogLevel::Info,
                &format!("📦 External image ID: {}", external_image_id),
            )
            .await;
        }

        // Pull the image using Docker daemon
        let create_image_options = CreateImageOptionsBuilder::new()
            .from_image(&pull_reference)
            .build();

        let mut stream = docker.create_image(
            Some(create_image_options),
            None,
            self.registry_credentials.clone(),
        );

        let mut pull_succeeded = false;
        let mut pulled_digest: Option<String> = None;
        // What the stream's last message said was downloaded.
        let mut last_downloaded: Option<String> = None;
        let mut last_error: Option<String> = None;

        while let Some(result) = stream.next().await {
            match result {
                Ok(info) => {
                    last_downloaded = (info.status.as_deref() == Some("Download complete"))
                        .then(|| info.id.clone())
                        .flatten();

                    // Log progress
                    if let Some(status) = &info.status {
                        let progress = info
                            .progress_detail
                            .as_ref()
                            .and_then(|pd| match (pd.current, pd.total) {
                                (Some(current), Some(total)) => {
                                    Some(format!(" {}/{}", current, total))
                                }
                                (Some(current), None) => Some(format!(" {}", current)),
                                _ => None,
                            })
                            .unwrap_or_default();

                        debug!("Pull progress: {}{}", status, progress);

                        // Log key events
                        if status.contains("Pulling") || status.contains("Downloading") {
                            self.log(LogLevel::Info, &format!("⏳ {}{}", status, progress))
                                .await;
                        } else if status.contains("Pull complete")
                            || status.contains("Download complete")
                        {
                            self.log(LogLevel::Success, &format!("✅ {}", status)).await;
                        } else if status.contains("Already exists") {
                            self.log(LogLevel::Info, &format!("📦 {}", status)).await;
                        }
                    }

                    // Check for digest in final status
                    if let Some(status) = &info.status {
                        if status.contains("Digest:") || status.contains("Status:") {
                            pull_succeeded = true;
                        }
                        if let Some(digest) = digest_from_pull_status(status) {
                            pulled_digest = Some(digest.to_string());
                        }
                    }
                }
                Err(e) => {
                    let error_msg = format!("Pull error: {}", e);
                    error!("{}", error_msg);
                    self.log(LogLevel::Error, &format!("❌ {}", error_msg))
                        .await;
                    last_error = Some(error_msg);
                }
            }
        }

        // Podman sends neither line. It ends a pull with the ID of the image it
        // stored, so the pull is confirmed when the reference names that image.
        // That inspection is kept: another pull may move the tag right after.
        let mut confirmed = None;
        if let (false, None, Some(downloaded)) = (pull_succeeded, &last_error, &last_downloaded) {
            confirmed = docker
                .inspect_image(&pull_reference)
                .await
                .ok()
                .filter(|image| {
                    image
                        .id
                        .as_deref()
                        .is_some_and(|image_id| is_short_id_of(downloaded, image_id))
                });
            pull_succeeded = confirmed.is_some();
        }

        if !pull_succeeded {
            let error = last_error.unwrap_or_else(|| {
                "the registry pull ended without confirming a downloaded image".to_string()
            });
            return Ok(JobResult::failure(
                context,
                format!(
                    "Failed to pull image {} from its registry: {error}. Local daemon images \
                     are never used as a fallback; use the authorized local-image claim path \
                     for an image built on this host.",
                    self.image_ref
                ),
            ));
        }

        // Inspect the image to get details
        self.log(LogLevel::Info, "🔍 Inspecting image...").await;

        // By the digest that was pulled: another pull may have moved the tag
        // in the meantime.
        let pinned = match (&wanted, &pulled_digest) {
            (Some(wanted), Some(digest)) => wanted
                .at_digest(digest)
                .ok()
                .and_then(|image| image.pinned()),
            (Some(wanted), None) => wanted.pinned(),
            (None, _) => None,
        };
        let by_digest = match &pinned {
            Some(pinned) => docker.inspect_image(pinned).await.ok(),
            None => None,
        };
        let known_by_digest = by_digest.is_some();
        let image_inspect = match by_digest.or(confirmed) {
            Some(image) => image,
            None => docker.inspect_image(&pull_reference).await.map_err(|e| {
                WorkflowError::JobExecutionFailed(format!(
                    "Failed to inspect image {pull_reference}: {e}"
                ))
            })?,
        };

        let image_id = image_inspect.id.unwrap_or_default();
        let size_bytes = image_inspect.size.unwrap_or(0) as u64;

        let resolved = if known_by_digest {
            pinned
        } else {
            wanted.as_ref().and_then(|wanted| {
                let listed = image_inspect.repo_digests.as_deref().unwrap_or_default();
                let digest = digest_in_repository(wanted, listed)?;
                wanted.at_digest(&digest).ok()?.pinned()
            })
        };
        let digest = resolved
            .as_deref()
            .and_then(|resolved| resolved.rsplit('@').next())
            .map(String::from);
        if resolved.is_none() {
            warn!(
                image = %self.image_ref,
                deployment_id = context.deployment_id,
                "Docker reported no registry digest for a pulled image; deploying it by tag"
            );
            self.log(
                LogLevel::Warning,
                "Docker reported no digest for this image. It is deployed by its tag, so a \
                 later restart on another node may run something else if the tag moves.",
            )
            .await;
        }

        self.log(
            LogLevel::Success,
            &format!(
                "✅ Image pulled successfully: {} ({:.2} MB)",
                self.image_ref,
                size_bytes as f64 / 1024.0 / 1024.0
            ),
        )
        .await;

        // Store outputs in context
        context.set_output(&self.job_id, "image_ref", &self.image_ref)?;
        context.set_output(&self.job_id, "image_id", &image_id)?;
        context.set_output(&self.job_id, "size_bytes", size_bytes)?;
        context.set_output(&self.job_id, "tag", &tag)?;
        context.set_output(&self.job_id, "digest", &digest)?;
        if let Some(resolved) = &resolved {
            context.set_output(&self.job_id, RESOLVED_IMAGE_OUTPUT, resolved)?;
        }
        // Also store as image_tag for compatibility with DeployImageJob
        context.set_output(&self.job_id, "image_tag", &self.image_ref)?;

        Ok(JobResult::success_with_message(
            context,
            format!(
                "Successfully pulled image: {} ({})",
                self.image_ref, image_id
            ),
        ))
    }
}

/// Whether `short` is `image_id` (`sha256:<hex>`) cut to at least the 12
/// characters engines print.
fn is_short_id_of(short: &str, image_id: &str) -> bool {
    short.len() >= 12
        && image_id
            .strip_prefix("sha256:")
            .unwrap_or(image_id)
            .starts_with(short)
}

#[cfg(test)]
mod registry_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn disabled_handle() -> Arc<DockerHandle> {
        Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            temps_core::CONTROL_PLANE_DOCKER_REASON,
        ))
    }

    const STORED: &str = "eb84fdc6f2a3a064445bb2a2fbc89c515666c428d6c96b6ab68a4cd218819688";

    /// Run the job against an engine whose pull answers with `stream` and that
    /// holds the image `stored`.
    async fn pull_from_engine(stream: &'static str, stored: Option<&'static str>) -> JobResult {
        pull_while_the_tag_moves(stream, stored, stored).await
    }

    /// The same, where the tag names `moved_to` from its second inspection on.
    async fn pull_while_the_tag_moves(
        stream: &'static str,
        stored: Option<&'static str>,
        moved_to: Option<&'static str>,
    ) -> JobResult {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicBool, Ordering};

        let inspected = Arc::new(AtomicBool::new(false));
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let inspected = inspected.clone();
            async move {
                if request.uri().path().ends_with("/images/create") {
                    return stream.into_response();
                }
                let named = if inspected.swap(true, Ordering::SeqCst) {
                    moved_to
                } else {
                    stored
                };
                match named {
                    Some(id) => {
                        axum::Json(serde_json::json!({ "Id": format!("sha256:{id}"), "Size": 7 }))
                            .into_response()
                    }
                    None => (
                        StatusCode::NOT_FOUND,
                        axum::Json(serde_json::json!({ "message": "no such image" })),
                    )
                        .into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker = bollard::Docker::connect_with_http(
            &format!("http://{address}"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        PullExternalImageJob::new(
            "pull_external_image".to_string(),
            "traefik/whoami:v1.10".to_string(),
            None,
            Arc::new(DockerHandle::available(Arc::new(docker))),
        )
        .execute(crate::test_utils::create_test_context(
            "run-engine".into(),
            1,
            1,
            1,
        ))
        .await
        .expect("the job reports a failed pull as its result")
    }

    /// Podman's pull has no `Digest:` or `Status:` line: it ends with the ID
    /// of the image it stored.
    #[tokio::test]
    async fn a_podman_pull_is_confirmed_by_the_stored_image() {
        let stream = concat!(
            r#"{"status":"Pulling fs layer","progressDetail":{},"id":"58dee6a49ef1"}"#,
            "\n",
            r#"{"status":"Download complete","progressDetail":{},"id":"58dee6a49ef1"}"#,
            "\n",
            r#"{"status":"Download complete","progressDetail":{},"id":"eb84fdc6f2a3"}"#,
            "\n",
        );
        let result = pull_from_engine(stream, Some(STORED)).await;
        assert_eq!(
            result.status,
            crate::workflow::JobStatus::Success,
            "{:?}",
            result.message
        );
    }

    /// The outputs name the image that confirmed the pull, not the one another
    /// pull moved the tag to since.
    #[tokio::test]
    async fn a_tag_moved_after_a_podman_pull_does_not_change_the_recorded_image() {
        let stream = concat!(
            r#"{"status":"Download complete","progressDetail":{},"id":"eb84fdc6f2a3"}"#,
            "\n",
        );
        let other = "58dee6a49ef1a064445bb2a2fbc89c515666c428d6c96b6ab68a4cd218819600";
        let result = pull_while_the_tag_moves(stream, Some(STORED), Some(other)).await;
        let image_id: Option<String> = result
            .context
            .get_output("pull_external_image", "image_id")
            .unwrap();
        assert_eq!(image_id, Some(format!("sha256:{STORED}")));
    }

    /// A stream that ends early never passes off a cached copy as pulled.
    #[tokio::test]
    async fn a_pull_that_stops_midway_is_not_confirmed_by_a_cached_image() {
        let layer_only = concat!(
            r#"{"status":"Download complete","progressDetail":{},"id":"58dee6a49ef1"}"#,
            "\n",
        );
        let still_pulling = concat!(
            r#"{"status":"Download complete","progressDetail":{},"id":"eb84fdc6f2a3"}"#,
            "\n",
            r#"{"status":"Pulling fs layer","progressDetail":{},"id":"58dee6a49ef1"}"#,
            "\n",
        );
        for (stream, stored) in [
            (layer_only, Some(STORED)),
            (still_pulling, Some(STORED)),
            (layer_only, None),
            ("", Some(STORED)),
        ] {
            let result = pull_from_engine(stream, stored).await;
            assert_eq!(
                result.status,
                crate::workflow::JobStatus::Failure,
                "{stream}"
            );
            let message = result.message.unwrap_or_default();
            assert!(
                message.contains("without confirming a downloaded image"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_short_id_matches_only_its_own_image() {
        let id = format!("sha256:{STORED}");
        assert!(is_short_id_of("eb84fdc6f2a3", &id));
        assert!(is_short_id_of("eb84fdc6f2a3", STORED));
        assert!(!is_short_id_of("58dee6a49ef1", &id));
        // Too short to identify an image, down to nothing at all.
        assert!(!is_short_id_of("eb84", &id));
        assert!(!is_short_id_of("", &id));
    }

    /// A registry deploy on a process with no daemon is valid: the worker node
    /// that will host the container pulls the image itself. Failing here would
    /// block the deployment before it ever reached the node that can run it.
    #[tokio::test]
    async fn a_dockerless_process_defers_the_pull_to_the_worker_node() {
        let job = PullExternalImageJob::new(
            "pull_external_image".to_string(),
            "ghcr.io/org/app:v1.0".to_string(),
            None,
            disabled_handle(),
        );

        let context = crate::test_utils::create_test_context("run-dockerless".into(), 1, 1, 1);
        let result = job
            .execute(context)
            .await
            .expect("a deferred pull is not a job error");

        assert_eq!(
            result.status,
            crate::workflow::JobStatus::Success,
            "the worker pulls the image, so this job has nothing left to fail at: {:?}",
            result.message,
        );
        let message = result.message.clone().unwrap_or_default();
        assert!(
            message.contains("worker node"),
            "the log must say who pulls the image instead: {message}",
        );

        // DeployImageJob synthesises its own output for a registry deploy, but
        // the context contract still has to hold for anything else reading it.
        let context = result.context;
        assert_eq!(
            context
                .get_output::<String>("pull_external_image", "image_tag")
                .expect("image_tag output"),
            Some("ghcr.io/org/app:v1.0".to_string()),
        );
        assert_eq!(
            context
                .get_output::<String>("pull_external_image", "tag")
                .expect("tag output"),
            Some("v1.0".to_string()),
        );
        assert_eq!(
            context
                .get_output::<bool>("pull_external_image", "deferred_to_worker")
                .expect("deferred marker"),
            Some(true),
        );
    }

    fn output(result: &JobResult, name: &str) -> Option<String> {
        result
            .context
            .get_output("pull_external_image", name)
            .unwrap()
    }

    /// A digest needs no lookup, so it is known even when a worker pulls.
    #[tokio::test]
    async fn a_known_digest_is_reported_without_docker() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let pinned = format!("ghcr.io/org/app@{digest}");
        for (image, recorded, expected) in [
            (
                format!("ghcr.io/org/app:v1.0@{digest}"),
                None,
                Some(&pinned),
            ),
            (
                "ghcr.io/org/app:v1.0".to_string(),
                Some(pinned.clone()),
                Some(&pinned),
            ),
            ("ghcr.io/org/app:v1.0".to_string(), None, None),
        ] {
            let job = PullExternalImageJob::new(
                "pull_external_image".to_string(),
                image.clone(),
                None,
                disabled_handle(),
            )
            .with_recorded_image(recorded);
            let context = crate::test_utils::create_test_context("run-digest".into(), 1, 1, 1);

            let result = job.execute(context).await.unwrap();

            assert_eq!(output(&result, "image_tag"), Some(image));
            assert_eq!(output(&result, RESOLVED_IMAGE_OUTPUT).as_ref(), expected);
        }
    }

    #[test]
    fn test_parse_image_ref_with_registry_and_tag() {
        let docker = Arc::new(DockerHandle::available(Arc::new(
            bollard::Docker::connect_with_local_defaults().expect("Failed to connect to Docker"),
        )));
        let job = PullExternalImageJob::new(
            "test".to_string(),
            "ghcr.io/org/app:v1.0".to_string(),
            None,
            docker,
        );

        let (registry, image_name, tag) = job.parse_image_ref();
        assert_eq!(registry, Some("ghcr.io".to_string()));
        assert_eq!(image_name, "ghcr.io/org/app");
        assert_eq!(tag, "v1.0");
    }

    #[test]
    fn test_parse_image_ref_docker_hub() {
        let docker = Arc::new(DockerHandle::available(Arc::new(
            bollard::Docker::connect_with_local_defaults().expect("Failed to connect to Docker"),
        )));
        let job =
            PullExternalImageJob::new("test".to_string(), "nginx:latest".to_string(), None, docker);

        let (registry, image_name, tag) = job.parse_image_ref();
        assert_eq!(registry, None);
        assert_eq!(image_name, "nginx");
        assert_eq!(tag, "latest");
    }

    #[test]
    fn test_parse_image_ref_with_port() {
        let docker = Arc::new(DockerHandle::available(Arc::new(
            bollard::Docker::connect_with_local_defaults().expect("Failed to connect to Docker"),
        )));
        let job = PullExternalImageJob::new(
            "test".to_string(),
            "localhost:5000/myapp:v2".to_string(),
            None,
            docker,
        );

        let (registry, image_name, tag) = job.parse_image_ref();
        assert_eq!(registry, Some("localhost:5000".to_string()));
        assert_eq!(image_name, "localhost:5000/myapp");
        assert_eq!(tag, "v2");
    }

    #[test]
    fn test_parse_image_ref_no_tag() {
        let docker = Arc::new(DockerHandle::available(Arc::new(
            bollard::Docker::connect_with_local_defaults().expect("Failed to connect to Docker"),
        )));
        let job = PullExternalImageJob::new(
            "test".to_string(),
            "myregistry.io/app".to_string(),
            None,
            docker,
        );

        let (registry, image_name, tag) = job.parse_image_ref();
        assert_eq!(registry, Some("myregistry.io".to_string()));
        assert_eq!(image_name, "myregistry.io/app");
        assert_eq!(tag, "latest");
    }

    #[test]
    fn registry_from_image_ref_normalizes_explicit_hosts() {
        assert_eq!(
            PullExternalImageJob::registry_from_image_ref("GHCR.IO/org/app:v1"),
            Some("ghcr.io".to_string())
        );
        assert_eq!(
            PullExternalImageJob::registry_from_image_ref("localhost:5000/myapp:v2"),
            Some("localhost:5000".to_string())
        );
        assert_eq!(
            PullExternalImageJob::registry_from_image_ref("nginx:latest"),
            None
        );
    }

    /// Even a bare tag already present locally must never satisfy a registry
    /// pull. Local images use the separately authorized claim flow.
    #[tokio::test]
    async fn an_arbitrary_bare_local_tag_never_satisfies_a_failed_pull() {
        let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        let docker = Arc::new(docker);

        // `hello-world` is a few KB and is the smallest thing that is
        // unambiguously a real image.
        docker
            .create_image(
                Some(
                    CreateImageOptionsBuilder::new()
                        .from_image("hello-world:latest")
                        .build(),
                ),
                None,
                None,
            )
            .for_each(|_| async {})
            .await;
        if docker.inspect_image("hello-world:latest").await.is_err() {
            println!("Could not fetch a base image (offline?), skipping");
            return;
        }

        // A tag that cannot resolve anywhere: no registry has it, and it is
        // unique per run so a leftover from a previous run cannot mask a
        // regression.
        let local_only = format!("temps-local-only-{}:test", uuid::Uuid::new_v4().simple());
        docker
            .tag_image(
                "hello-world:latest",
                Some(
                    bollard::query_parameters::TagImageOptionsBuilder::new()
                        .repo(local_only.split(':').next().unwrap_or(&local_only))
                        .tag("test")
                        .build(),
                ),
            )
            .await
            .expect("tagging a present image should succeed");

        let job = PullExternalImageJob::new(
            "local-image".to_string(),
            local_only.clone(),
            None,
            Arc::new(DockerHandle::available(docker.clone())),
        );
        let context = crate::test_utils::create_test_context("run-1".into(), 1, 1, 1);
        let result = job.execute(context).await.expect("job should not error");

        let _ = docker
            .remove_image(
                &local_only,
                None::<bollard::query_parameters::RemoveImageOptions>,
                None,
            )
            .await;

        assert_eq!(result.status, crate::workflow::JobStatus::Failure);
        assert!(result
            .message
            .as_deref()
            .is_some_and(|message| message.contains("never used as a fallback")));
    }

    /// A registry-qualified name must never resolve from local state.
    ///
    /// The daemon is shared by every tenant and `deploy/image-upload` lets a
    /// caller tag a loaded tarball with any reference. If this fell back, one
    /// tenant could plant `ghcr.io/victim/app:v1` and wait for the victim's
    /// own pull to fail — an expired credential, a rate limit — at which point
    /// their deploy would run the planted image with the victim's environment
    /// variables injected. Cross-tenant, and silent.
    #[tokio::test]
    async fn a_registry_qualified_name_never_resolves_from_local_state() {
        let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        let docker = Arc::new(docker);

        docker
            .create_image(
                Some(
                    CreateImageOptionsBuilder::new()
                        .from_image("hello-world:latest")
                        .build(),
                ),
                None,
                None,
            )
            .for_each(|_| async {})
            .await;
        if docker.inspect_image("hello-world:latest").await.is_err() {
            println!("Could not fetch a base image (offline?), skipping");
            return;
        }

        // Stand in for the planted image: registry-qualified, present locally,
        // and pullable from nowhere.
        let planted_repo = format!("ghcr.io/temps-e2e-victim/{}", uuid::Uuid::new_v4().simple());
        let planted = format!("{planted_repo}:v1");
        docker
            .tag_image(
                "hello-world:latest",
                Some(
                    bollard::query_parameters::TagImageOptionsBuilder::new()
                        .repo(&planted_repo)
                        .tag("v1")
                        .build(),
                ),
            )
            .await
            .expect("tagging a present image should succeed");

        let job = PullExternalImageJob::new(
            "planted".to_string(),
            planted.clone(),
            None,
            Arc::new(DockerHandle::available(docker.clone())),
        );
        let context = crate::test_utils::create_test_context("run-3".into(), 1, 1, 1);
        let result = job.execute(context).await.expect("job should not error");

        let _ = docker
            .remove_image(
                &planted,
                None::<bollard::query_parameters::RemoveImageOptions>,
                None,
            )
            .await;

        assert_eq!(
            result.status,
            crate::workflow::JobStatus::Failure,
            "a registry-qualified reference must not be satisfied by a local image"
        );
    }

    /// The local fallback must not swallow a genuinely missing image.
    ///
    /// The failure mode it guards against is the worst kind: a typo'd or
    /// deleted image reference sailing past the pull step and only blowing up
    /// later, at container creation, with an error that no longer mentions the
    /// registry.
    #[tokio::test]
    async fn an_image_that_exists_nowhere_still_fails() {
        let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }

        let missing = format!("temps-nonexistent-{}:test", uuid::Uuid::new_v4().simple());
        let job = PullExternalImageJob::new(
            "missing-image".to_string(),
            missing.clone(),
            None,
            Arc::new(DockerHandle::available(Arc::new(docker))),
        );
        let context = crate::test_utils::create_test_context("run-2".into(), 1, 1, 1);
        let result = job.execute(context).await.expect("job should not error");

        assert_eq!(
            result.status,
            crate::workflow::JobStatus::Failure,
            "an image in no registry and not on this host must fail the deploy"
        );
        let message = result.message.unwrap_or_default();
        assert!(
            message.contains(&missing),
            "the failure must name the image that could not be found, got: {message}"
        );
    }
}
