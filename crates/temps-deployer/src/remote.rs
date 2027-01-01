// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Remote node deployer — implements `ContainerDeployer` and `ImageBuilder`
//! by calling the agent's HTTP API on a remote worker node.
//!
//! From `WorkflowExecutionService`'s perspective, deploying to a remote node
//! is identical to deploying locally.

use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::build_protocol::{
    dockerfile_build_arg_names, dockerfile_reads_build_arg, is_worker_build_arg_name,
    validate_archive_path, BuildEvent, BuildFailureKind, BuildSpec, DockerIgnore, BUILD_PATH,
    CACHE_MOUNT_NAMESPACE_ARG, MAX_BUILD_CONTEXT_BYTES, MAX_BUILD_CONTEXT_ENTRIES,
    MAX_BUILD_EVENT_BYTES, MAX_BUILD_SPEC_BYTES, SEALED_BUILD_SPEC_FIELD,
    WORKSPACE_ROOT_IGNORE_MARKER,
};

use crate::build_log_redaction::RedactingLog;
use crate::image_scan::{
    ImageScanReport, ImageScanRequest, MAX_SCAN_FINDINGS, MAX_SCAN_REPORT_BYTES,
};
mod compose_client;
#[cfg(test)]
mod sealing_tests;

use crate::{
    BuildRequest, BuildRequestWithCallback, BuildResult, BuilderError, ContainerDeployer,
    ContainerInfo, ContainerStats, DeployRequest, DeployResult, DeployerError, ImageBuilder,
    ImageImportStream, ImageInfo,
};

/// Slightly exceeds the worker's 30-minute queue-and-import deadline so the
/// control plane receives the worker's contextual timeout response.
const IMAGE_IMPORT_REQUEST_TIMEOUT: Duration = Duration::from_secs(31 * 60);

/// Slightly exceeds the worker's 30-minute pull-and-inspect deadline for the
/// same reason as [`IMAGE_IMPORT_REQUEST_TIMEOUT`] — the control plane should
/// see the worker's own timeout response rather than a client-side cutoff.
const IMAGE_PULL_REQUEST_TIMEOUT: Duration = Duration::from_secs(31 * 60);
/// Longest a worker build request stays open: the agent's 30-minute window to
/// admit the build and receive its context (the queue wait is part of it),
/// then a fresh 30-minute build deadline that starts once the build holds a
/// slot, plus a minute so the agent's own timeout answer arrives before this
/// client gives up. A build that queued must not lose build time to the time
/// it spent queued.
pub const IMAGE_BUILD_REQUEST_TIMEOUT: Duration = Duration::from_secs(61 * 60);
/// Slightly exceeds the worker's 30-minute export deadline.
const IMAGE_EXPORT_REQUEST_TIMEOUT: Duration = Duration::from_secs(31 * 60);
/// A node scan waits for an image-operation slot, then runs the scanner;
/// the request outlasts both of the agent's deadlines.
const IMAGE_SCAN_REQUEST_TIMEOUT: Duration = crate::image_scan::SCAN_REQUEST_TIMEOUT;
/// How often a busy build node is asked again whether a slot is free.
const BUILD_CAPACITY_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Longest agent error body quoted back into a deployment log.
const MAX_AGENT_ERROR_BYTES: usize = 4 * 1024;

async fn bounded_agent_json<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    operation: &str,
) -> Result<T, BuilderError> {
    bounded_json(response, operation, MAX_BUILD_EVENT_BYTES).await
}

/// Read a JSON response body of at most `limit` bytes, stopping as soon as
/// the limit is crossed rather than buffering what a node chooses to send.
async fn bounded_json<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    operation: &str,
    limit: usize,
) -> Result<T, BuilderError> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            BuilderError::Other(format!("{operation}: response stream failed: {error}"))
        })?;
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(BuilderError::ResourceLimitExceeded(format!(
                "{operation}: response exceeds {limit} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|error| {
        BuilderError::Other(format!("{operation}: invalid JSON response: {error}"))
    })
}

/// Read an agent's refusal body for an error message, bounded so a
/// misbehaving agent cannot inflate a deployment log.
async fn agent_error_detail(response: reqwest::Response) -> String {
    let mut stream = response.bytes_stream();
    let mut body = Vec::with_capacity(MAX_AGENT_ERROR_BYTES);
    while body.len() < MAX_AGENT_ERROR_BYTES {
        match stream.next().await {
            Some(Ok(chunk)) => {
                let remaining = MAX_AGENT_ERROR_BYTES - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            }
            Some(Err(error)) => return format!("unreadable response body: {error}"),
            None => break,
        }
    }
    match serde_json::from_slice::<AgentResponse<serde_json::Value>>(&body) {
        Ok(AgentResponse {
            error: Some(error), ..
        }) => error,
        _ => String::from_utf8_lossy(&body).trim().to_string(),
    }
}

/// What to archive from a build context, decided before anything is read.
pub(crate) struct ContextFilter {
    ignore: DockerIgnore,
    root_ignore: Option<DockerIgnore>,
    /// Paths the Docker CLI always sends even when ignored: the Dockerfile
    /// and the ignore file itself.
    always_include: Vec<PathBuf>,
}

impl ContextFilter {
    pub(crate) fn includes(&self, path: &Path) -> bool {
        self.always_include.iter().any(|kept| kept == path)
            || (!self.ignore.is_excluded(path)
                && !self
                    .root_ignore
                    .as_ref()
                    .is_some_and(|ignore| ignore.is_excluded(path)))
    }

    /// Whether an excluded directory may still contain something to send.
    pub(crate) fn must_descend(&self, directory: &Path) -> bool {
        self.ignore.has_exceptions()
            || self
                .root_ignore
                .as_ref()
                .is_some_and(DockerIgnore::has_exceptions)
            || self
                .always_include
                .iter()
                .any(|kept| kept.starts_with(directory))
    }
}

fn append_build_context(
    archive: &mut tar::Builder<std::fs::File>,
    root: &Path,
    relative: &Path,
    filter: &ContextFilter,
    total: &mut u64,
    entries: &mut usize,
) -> Result<(), BuilderError> {
    let directory = root.join(relative);
    for item in std::fs::read_dir(&directory).map_err(BuilderError::IoError)? {
        let item = item.map_err(BuilderError::IoError)?;
        let path = relative.join(item.file_name());
        validate_archive_path(&path).map_err(BuilderError::InvalidContext)?;
        if path.components().any(|part| part.as_os_str() == ".git") {
            continue;
        }
        let file_type = item.file_type().map_err(BuilderError::IoError)?;
        let included = filter.includes(&path);
        if !included && !(file_type.is_dir() && filter.must_descend(&path)) {
            continue;
        }
        if file_type.is_symlink() {
            return Err(BuilderError::InvalidContext(format!(
                "Worker build context contains a symlink: '{}'; add it to .dockerignore \
                 or replace it with a regular file",
                path.display()
            )));
        }
        let metadata = item.metadata().map_err(BuilderError::IoError)?;
        if metadata.is_dir() {
            if included {
                *entries += 1;
                if *entries > MAX_BUILD_CONTEXT_ENTRIES {
                    return Err(BuilderError::ResourceLimitExceeded(format!(
                        "Worker build context exceeds {MAX_BUILD_CONTEXT_ENTRIES} entries"
                    )));
                }
                archive
                    .append_dir(&path, item.path())
                    .map_err(BuilderError::IoError)?;
            }
            append_build_context(archive, root, &path, filter, total, entries)?;
        } else if metadata.is_file() {
            *entries += 1;
            if *entries > MAX_BUILD_CONTEXT_ENTRIES {
                return Err(BuilderError::ResourceLimitExceeded(format!(
                    "Worker build context exceeds {MAX_BUILD_CONTEXT_ENTRIES} entries"
                )));
            }
            *total = total.checked_add(metadata.len()).ok_or_else(|| {
                BuilderError::ResourceLimitExceeded("Worker build context size overflowed".into())
            })?;
            if *total > MAX_BUILD_CONTEXT_BYTES {
                return Err(BuilderError::ResourceLimitExceeded(format!(
                    "Worker build context exceeds {MAX_BUILD_CONTEXT_BYTES} bytes"
                )));
            }
            let mut file = std::fs::File::open(item.path()).map_err(BuilderError::IoError)?;
            archive
                .append_file(&path, &mut file)
                .map_err(BuilderError::IoError)?;
        } else {
            return Err(BuilderError::InvalidContext(format!(
                "Worker build context contains a non-file entry: '{}'",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Load the ignore rules Docker would apply for `dockerfile`: a
/// `<Dockerfile>.dockerignore` beside it takes precedence over the context
/// root's `.dockerignore`, as with BuildKit. Generated widened-workspace
/// contexts opt in via WORKSPACE_ROOT_IGNORE_MARKER: root exclusions are then
/// enforced independently, so app negations cannot expose private siblings.
pub(crate) fn load_context_filter(
    root: &Path,
    dockerfile: &Path,
) -> Result<ContextFilter, BuilderError> {
    let mut specific = dockerfile.as_os_str().to_owned();
    specific.push(".dockerignore");
    let candidates = [PathBuf::from(specific), PathBuf::from(".dockerignore")];
    let mut always_include = vec![dockerfile.to_path_buf()];
    for candidate in candidates {
        let full = root.join(&candidate);
        let metadata = match std::fs::symlink_metadata(&full) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(BuilderError::IoError(error)),
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(BuilderError::InvalidContext(format!(
                "'{}' must be a regular file",
                candidate.display()
            )));
        }
        let contents = read_ignore_file(root, &candidate)?;
        let ignore = DockerIgnore::parse(&contents, &candidate.to_string_lossy())
            .map_err(BuilderError::InvalidContext)?;
        let root_ignore = if candidate != Path::new(".dockerignore")
            && contents
                .lines()
                .any(|line| line == WORKSPACE_ROOT_IGNORE_MARKER)
        {
            let root_file = Path::new(".dockerignore");
            let root_contents = match std::fs::symlink_metadata(root.join(root_file)) {
                Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                    Some(read_ignore_file(root, root_file)?)
                }
                Ok(_) => {
                    return Err(BuilderError::InvalidContext(
                        "Workspace root .dockerignore must be a regular non-symlink file".into(),
                    ))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(BuilderError::IoError(error)),
            };
            if let Some(contents) = root_contents {
                always_include.push(root_file.to_path_buf());
                Some(
                    DockerIgnore::parse(&contents, ".dockerignore")
                        .map_err(BuilderError::InvalidContext)?,
                )
            } else {
                None
            }
        } else {
            None
        };
        always_include.push(candidate);
        return Ok(ContextFilter {
            ignore,
            root_ignore,
            always_include,
        });
    }
    Ok(ContextFilter {
        ignore: DockerIgnore::empty(),
        root_ignore: None,
        always_include,
    })
}

fn read_ignore_file(root: &Path, relative: &Path) -> Result<String, BuilderError> {
    use std::io::Read;
    let full = root.join(relative);
    let canonical_root = root.canonicalize().map_err(BuilderError::IoError)?;
    let canonical_file = full.canonicalize().map_err(BuilderError::IoError)?;
    if !canonical_file.starts_with(&canonical_root) {
        return Err(BuilderError::InvalidContext(format!(
            "Ignore file '{}' escapes the build context",
            relative.display()
        )));
    }
    const MAX_IGNORE_BYTES: u64 = 1024 * 1024;
    let mut contents = String::new();
    std::fs::File::open(&full)
        .map_err(BuilderError::IoError)?
        .take(MAX_IGNORE_BYTES + 1)
        .read_to_string(&mut contents)
        .map_err(|error| {
            BuilderError::InvalidContext(format!("Cannot read '{}': {error}", relative.display()))
        })?;
    if contents.len() as u64 > MAX_IGNORE_BYTES {
        return Err(BuilderError::InvalidContext(format!(
            "Ignore file '{}' exceeds the {MAX_IGNORE_BYTES} byte limit",
            relative.display()
        )));
    }
    Ok(contents)
}

pub fn prepare_build_context(
    request: &BuildRequest,
) -> Result<(tempfile::NamedTempFile, BuildSpec), BuilderError> {
    if !request.cache_from.is_empty() {
        return Err(BuilderError::InvalidContext(
            "Worker builds do not support cache_from image imports; use a local builder or remove cache_from".to_string(),
        ));
    }
    // These inputs materialise as a generated .npmrc before archiving. Never
    // rely on application-owned ignore rules to enforce the credential boundary.
    if request
        .build_args
        .keys()
        .chain(request.build_args_buildkit.keys())
        .any(|key| matches!(key.as_str(), "NPM_TOKEN" | "NPM_RC"))
    {
        return Err(BuilderError::InvalidContext(
            "Worker builds cannot transfer generated NPM_TOKEN/NPM_RC credentials; use a prebuilt registry image until build-secret handling is supported".into(),
        ));
    }
    let root = request
        .context_path
        .canonicalize()
        .map_err(BuilderError::IoError)?;
    if !root.is_dir() {
        return Err(BuilderError::InvalidContext(format!(
            "Worker build context '{}' is not a directory",
            root.display()
        )));
    }
    let dockerfile = request
        .dockerfile_path
        .as_deref()
        .unwrap_or_else(|| Path::new("Dockerfile"));
    let dockerfile = if dockerfile.is_absolute() {
        dockerfile
            .strip_prefix(&root)
            .map_err(|_| {
                BuilderError::InvalidContext(
                    "Dockerfile is outside the worker build context".into(),
                )
            })?
            .to_path_buf()
    } else {
        dockerfile.to_path_buf()
    };
    validate_archive_path(&dockerfile).map_err(BuilderError::InvalidContext)?;
    let dockerfile_meta =
        std::fs::symlink_metadata(root.join(&dockerfile)).map_err(BuilderError::IoError)?;
    if !dockerfile_meta.is_file() || dockerfile_meta.file_type().is_symlink() {
        return Err(BuilderError::InvalidContext(
            "Worker build Dockerfile must be a regular file".into(),
        ));
    }
    // Build-argument values travel to the worker inside the spec, over the
    // node's authenticated build channel. Which values may leave the control
    // plane at all is the caller's decision -- `BuildImageJob` never passes a
    // value marked secret or a platform credential to a worker builder. Here
    // a worker additionally receives only what its Dockerfile can read, so no
    // value crosses that the build has no use for.
    let mut supplied = request.build_args.clone();
    supplied.extend(
        request
            .build_args_buildkit
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    // The cache namespace is derived by the control plane per project,
    // environment and ref, and keeps builds of different projects on the
    // same worker from reading or poisoning each other's cache mounts. It is
    // BuildKit's own argument, so it has its own field.
    let cache_namespace = supplied.remove(CACHE_MOUNT_NAMESPACE_ARG);
    let build_args = if supplied.is_empty() {
        std::collections::BTreeMap::new()
    } else {
        let contents =
            std::fs::read_to_string(root.join(&dockerfile)).map_err(BuilderError::IoError)?;
        match dockerfile_build_arg_names(&contents) {
            Some(declared) => supplied
                .into_iter()
                .filter(|(name, _)| dockerfile_reads_build_arg(&declared, name))
                .collect(),
            // An ARG names a variable reference, so which values it reads
            // cannot be told here; the caller has already limited them to
            // values that may leave the control plane.
            None => supplied.into_iter().collect(),
        }
    };
    if let Some(name) = build_args
        .keys()
        .find(|name| !is_worker_build_arg_name(name))
    {
        // Names only: the values are exactly what must not be quoted.
        return Err(BuilderError::InvalidContext(format!(
            "Worker builds cannot pass build argument '{}': it is not a valid ARG name, or is \
             a BUILDKIT_* argument a worker sets itself. Rename the variable, or build on the \
             control plane",
            name.escape_debug()
        )));
    }
    let spec = BuildSpec {
        pull_base_images: request.pull_base_images,
        version: BuildSpec::version_for(&build_args, request.pull_base_images),
        image_name: request.image_name.clone(),
        dockerfile: dockerfile.to_string_lossy().into_owned(),
        platform: request.platform.clone(),
        cache_namespace,
        build_args,
        // Only Temps' image ownership labels travel; a worker refuses others.
        labels: request
            .labels
            .iter()
            .filter(|(key, _)| key.starts_with(crate::build_protocol::IMAGE_LABEL_PREFIX))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    };
    spec.validate().map_err(BuilderError::InvalidContext)?;
    let archive_file = tempfile::NamedTempFile::new().map_err(BuilderError::IoError)?;
    let mut builder = tar::Builder::new(archive_file.reopen().map_err(BuilderError::IoError)?);
    let filter = load_context_filter(&root, &dockerfile)?;
    let mut total = 0;
    let mut entries = 0;
    append_build_context(
        &mut builder,
        &root,
        Path::new(""),
        &filter,
        &mut total,
        &mut entries,
    )?;
    builder.finish().map_err(BuilderError::IoError)?;
    drop(builder);
    if archive_file
        .as_file()
        .metadata()
        .map_err(BuilderError::IoError)?
        .len()
        > MAX_BUILD_CONTEXT_BYTES
    {
        return Err(BuilderError::ResourceLimitExceeded(format!(
            "Worker build archive exceeds {MAX_BUILD_CONTEXT_BYTES} bytes"
        )));
    }
    Ok((archive_file, spec))
}

async fn dispatch_build_event(
    line: &[u8],
    log: &mut RedactingLog,
) -> Result<Option<BuildResult>, BuilderError> {
    let event: BuildEvent = serde_json::from_slice(line).map_err(|error| {
        BuilderError::Other(format!("Worker returned an invalid build event: {error}"))
    })?;
    match event {
        BuildEvent::Log(message) => {
            log.entry(&message).await;
            Ok(None)
        }
        BuildEvent::Result(result) => Ok(Some(result)),
        BuildEvent::Failure(failure) => Err(match failure.kind {
            BuildFailureKind::Build => BuilderError::BuildFailed(failure.message),
            BuildFailureKind::Timeout | BuildFailureKind::Worker => {
                BuilderError::Other(format!("Worker build failed: {}", failure.message))
            }
        }),
    }
}

/// Read the build events a worker streams until its result or failure, logging
/// its output to `log`. The caller finishes `log`, however this ends.
async fn read_build_events(
    node_name: &str,
    response: reqwest::Response,
    log: &mut RedactingLog,
) -> Result<BuildResult, BuilderError> {
    let mut chunks = response.bytes_stream();
    let mut pending = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| {
            BuilderError::Other(format!(
                "Lost build stream from node '{}': {error}",
                node_name
            ))
        })?;
        // A transport chunk may contain many events or one huge event.
        // Check each fragment before copying it into our bounded buffer.
        for fragment in chunk.split_inclusive(|byte| *byte == b'\n') {
            let complete = fragment.last() == Some(&b'\n');
            let data = if complete {
                &fragment[..fragment.len() - 1]
            } else {
                fragment
            };
            if pending.len().saturating_add(data.len()) > MAX_BUILD_EVENT_BYTES {
                return Err(BuilderError::Other(format!(
                    "Node '{}' sent an oversized build event",
                    node_name
                )));
            }
            pending.extend_from_slice(data);
            if complete {
                if let Some(result) = dispatch_build_event(&pending, log).await? {
                    return Ok(result);
                }
                pending.clear();
            }
        }
    }
    Err(BuilderError::Other(format!(
        "Build stream from node '{}' ended without a terminal result",
        node_name
    )))
}

/// Registry credentials to forward to the worker's `POST /agent/images/pull`
/// call. Mirrors the wire shape of `temps_node_agent::RegistryCredentials` field
/// for field; `temps-deployer` does not depend on `temps-node-agent` (the same
/// reason `import_image` below builds its own request rather than sharing a
/// DTO type), so this struct only needs to serialize to the JSON body the
/// agent handler already deserializes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemotePullCredentials {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// **Never logged or included in error messages.**
    // Published as a credential, but a `String` here: this struct is
    // serialized to the agent, and `SecretString` serializes as a mask.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<temps_core::secret_string::SecretString>)]
    pub password: Option<String>,
    /// **Never logged or included in error messages.**
    // Published as a credential, but a `String` here: this struct is
    // serialized to the agent, and `SecretString` serializes as a mask.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<temps_core::secret_string::SecretString>)]
    pub identity_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_address: Option<String>,
}

/// Wire body for `POST /agent/images/pull`, mirroring
/// `temps_node_agent::PullImageRequest`.
#[derive(Serialize)]
struct RemotePullImageRequest {
    image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    credentials: Option<RemotePullCredentials>,
    /// Sent only when set, so an ordinary pull keeps its original body.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    replace_cached: bool,
}

/// Wire response from `POST /agent/images/pull`, mirroring
/// `temps_node_agent::PullImageResponse`.
#[derive(Deserialize)]
struct RemotePullImageResponse {
    image_id: String,
    #[serde(default)]
    digest: Option<String>,
}

/// What a worker holds after a pull.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePulledImage {
    pub image_id: String,
    /// The registry digest the worker reports for it (`sha256:…`). A worker
    /// that also holds the image under another repository may report that
    /// one's, on an agent of an earlier release: check that the worker knows
    /// the image by this digest before relying on it.
    pub digest: Option<String>,
}

/// Wire body for `POST /agent/images/remove`: images the control plane
/// wants gone from the node, removed there only if no container on the node
/// was created from them. At most [`crate::MAX_IMAGE_REMOVAL_BATCH`].
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoveImagesRequest {
    #[schema(value_type = Vec<Object>)]
    pub images: Vec<crate::ImageRemovalRequest>,
}

/// Path of the agent's image removal endpoint.
pub const REMOVE_IMAGES_PATH: &str = "/agent/images/remove";

/// Path of the agent's file-capability lookup for one container.
pub const FILE_CAPABILITIES_PATH: &str = "/agent/containers/{id}/file-capabilities";

/// Query of `GET /agent/containers/{id}/file-capabilities`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileCapabilitiesQuery {
    /// Absolute path inside the container (symlinks are followed).
    pub path: String,
}

/// Answer of `GET /agent/containers/{id}/file-capabilities`. A struct, not
/// a bare `Option`, so "the file has none" (`capabilities: null`) is not
/// read as "the agent sent no data".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileCapabilitiesAnswer {
    pub capabilities: Option<temps_workload::FileCapabilities>,
}

/// How long one removal batch may take on a node before the control plane
/// gives up on it. Generous: deleting layers of large images is slow, and a
/// timeout only leaves the images for the node's housekeeping.
const REMOVE_IMAGES_TIMEOUT: Duration = Duration::from_secs(120);

/// Wire body for `POST /agent/images/owned`: list the images on the node
/// that the Temps install `owner` built for its project `project_id`.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ListOwnedImagesRequest {
    /// The value of the install's [`crate::IMAGE_OWNER_LABEL`].
    pub owner: String,
    /// The value of [`crate::IMAGE_PROJECT_LABEL`]: one project's images
    /// are listed at a time, so the daemon's answer stays that size.
    pub project_id: i32,
    /// Where the previous page ended. Optional on the wire: an agent that
    /// predates it always starts at the oldest image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub after: Option<crate::ListCursor>,
}

/// Path of the agent's owned-image listing endpoint.
pub const LIST_OWNED_IMAGES_PATH: &str = "/agent/images/owned";

/// Body of `POST /agent/images/names`: the images of the node that were
/// uploaded to Temps, with their names.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UploadedImageNamesRequest {
    /// Image IDs the control plane recorded for uploads. The node also lists
    /// images with a name Temps gives only to an uploaded image.
    pub image_ids: Vec<String>,
}

/// Path of the agent's listing of uploaded images' names.
pub const UPLOADED_IMAGE_NAMES_PATH: &str = "/agent/images/names";

/// Body of `POST /agent/images/names/remove`.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RemoveImageNamesRequest {
    /// Each name with the image it must still belong to.
    #[schema(value_type = Vec<Object>)]
    pub names: Vec<crate::ImageName>,
}

/// Path of the agent's endpoint that removes names from images.
pub const REMOVE_IMAGE_NAMES_PATH: &str = "/agent/images/names/remove";

/// Largest answer about image names read from a node.
const MAX_IMAGE_NAMES_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Largest image-removal answer read from a node: 500 outcomes of a few
/// hundred bytes each, with room to spare.
const MAX_REMOVE_IMAGES_RESPONSE_BYTES: usize = 1024 * 1024;

/// Largest owned-image listing read from a node:
/// [`crate::MAX_LABELLED_IMAGES`] entries of at most a few kilobytes each.
const MAX_OWNED_IMAGES_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Response envelope from the agent API.
#[derive(Deserialize)]
struct AgentResponse<T> {
    success: bool,
    data: Option<T>,
    error: Option<String>,
    /// Set when the worker's own host policy refused the request (ADR-135).
    #[serde(default)]
    host_policy_denied: Option<temps_host_policy::HostPolicyDenialBody>,
}

/// Deploys containers to a remote node by calling its agent HTTP API.
pub struct RemoteNodeDeployer {
    /// Base URL of the agent, e.g. "https://10.100.0.2:3100"
    agent_url: String,
    /// Bearer token for authentication
    token: String,
    /// Node name (for error messages)
    node_name: String,
    /// HTTP client with timeouts
    client: reqwest::Client,
    /// Container platform of the remote node's Docker daemon
    /// (`linux/amd64`, `linux/arm64`), as recorded on the `nodes` row.
    ///
    /// This is what makes `get_native_platform` truthful for a remote node.
    /// Set via [`Self::with_platform`] by the caller that already loaded the
    /// node row, so the common path costs no extra round-trip; when it is
    /// `None` (node never reported, e.g. a pre-multi-arch agent), it can be
    /// filled in from the agent's health endpoint with
    /// [`Self::refresh_platform`].
    platform: std::sync::Arc<std::sync::OnceLock<String>>,
    build_limits: crate::build_protocol::BuildLimits,
    build_limits_version: u64,
    runtime_health_mtls: bool,
    /// How environment variables, secrets and registry credentials may reach
    /// this node. Refuses them until [`Self::with_sealing`] says otherwise.
    sealing: temps_core::sealed_request::NodeSealing,
}

/// Margin past a stop's grace period for the worker to kill the container and
/// answer.
const STOP_REQUEST_MARGIN: Duration = Duration::from_secs(60);

/// How long a connection to a worker stays silent before the worker is asked
/// whether it is still there.
const AGENT_KEEP_ALIVE: Duration = Duration::from_secs(30);

impl RemoteNodeDeployer {
    pub fn new(agent_url: String, token: String, node_name: String) -> Result<Self, DeployerError> {
        // Strict TLS by default; operators with self-signed agent certs
        // on a trusted internal network can opt in via the
        // `insecure_tls` toggle in the application settings UI.
        let client = reqwest::Client::builder()
            .tcp_keepalive(AGENT_KEEP_ALIVE)
            .timeout(Duration::from_secs(300))
            .danger_accept_invalid_certs(temps_core::tls::insecure_tls_enabled())
            .build()
            .map_err(|e| {
                DeployerError::NetworkError(format!(
                    "Failed to create HTTP client for node {}: {}",
                    node_name, e
                ))
            })?;

        Ok(Self {
            agent_url,
            token,
            node_name,
            client,
            platform: std::sync::Arc::new(std::sync::OnceLock::new()),
            build_limits: Default::default(),
            build_limits_version: 0,
            runtime_health_mtls: false,
            sealing: Default::default(),
        })
    }

    /// Construct a deployer that talks to the agent over **mutual TLS**
    /// (ADR-020 WS-2.1): the control plane presents `client_identity_pem`
    /// (its leaf cert + key, signed by the cluster CA) and pins the agent's
    /// server cert to the cluster CA (`ca_cert_pem`). Built-in roots are
    /// disabled so ONLY the cluster CA is trusted. Used for nodes whose
    /// `agent_url` is `https://`.
    pub fn new_mtls(
        agent_url: String,
        token: String,
        node_name: String,
        client_identity_pem: &str,
        ca_cert_pem: &str,
    ) -> Result<Self, DeployerError> {
        let identity =
            reqwest::Identity::from_pem(client_identity_pem.as_bytes()).map_err(|e| {
                DeployerError::NetworkError(format!(
                    "Invalid control-plane client identity for node {}: {}",
                    node_name, e
                ))
            })?;
        let ca = temps_core::tls::check_root_certificates_pem(ca_cert_pem.as_bytes())
            .map_err(|e| e.to_string())
            .and_then(|_| {
                reqwest::Certificate::from_pem(ca_cert_pem.as_bytes()).map_err(|e| e.to_string())
            })
            .map_err(|e| {
                DeployerError::NetworkError(format!(
                    "Invalid cluster CA certificate for node {}: {}",
                    node_name, e
                ))
            })?;
        let client = reqwest::Client::builder()
            .tcp_keepalive(AGENT_KEEP_ALIVE)
            .timeout(Duration::from_secs(300))
            .use_rustls_tls()
            .redirect(reqwest::redirect::Policy::none())
            .identity(identity)
            .add_root_certificate(ca)
            .tls_built_in_root_certs(false)
            .build()
            .map_err(|e| {
                DeployerError::NetworkError(format!(
                    "Failed to create mTLS client for node {}: {}",
                    node_name, e
                ))
            })?;

        Ok(Self {
            agent_url,
            token,
            node_name,
            client,
            platform: std::sync::Arc::new(std::sync::OnceLock::new()),
            build_limits: Default::default(),
            build_limits_version: 0,
            runtime_health_mtls: true,
            sealing: Default::default(),
        })
    }

    /// [`Self::new_mtls`] for an agent reached as `endpoint` says. When the
    /// endpoint dials an address other than the one the agent's certificate
    /// names (its WireGuard mesh address), the certificate is verified for
    /// `endpoint.server_name` instead of the dialed host; the cluster CA as
    /// the only root, the client identity, chain and expiry checks are the
    /// same as for a direct call.
    pub fn new_mtls_at(
        endpoint: &temps_core::node_address::NodeAgentEndpoint,
        token: String,
        node_name: String,
        client_identity_pem: &str,
        ca_cert_pem: &str,
    ) -> Result<Self, DeployerError> {
        let Some(server_name) = endpoint.server_name.as_deref() else {
            return Self::new_mtls(
                endpoint.dial_url.clone(),
                token,
                node_name,
                client_identity_pem,
                ca_cert_pem,
            );
        };
        let tls = temps_core::node_pki::node_agent_client_config(
            client_identity_pem,
            ca_cert_pem,
            server_name,
        )
        .map_err(|e| {
            DeployerError::NetworkError(format!(
                "Failed to build the mesh mTLS configuration for node {} at {}: {}",
                node_name, endpoint.dial_url, e
            ))
        })?;
        let client = reqwest::Client::builder()
            .tcp_keepalive(AGENT_KEEP_ALIVE)
            .timeout(Duration::from_secs(300))
            .redirect(reqwest::redirect::Policy::none())
            .use_preconfigured_tls(tls)
            .build()
            .map_err(|e| {
                DeployerError::NetworkError(format!(
                    "Failed to create mesh mTLS client for node {} at {}: {}",
                    node_name, endpoint.dial_url, e
                ))
            })?;

        Ok(Self {
            agent_url: endpoint.dial_url.clone(),
            token,
            node_name,
            client,
            platform: std::sync::Arc::new(std::sync::OnceLock::new()),
            build_limits: Default::default(),
            build_limits_version: 0,
            runtime_health_mtls: true,
            sealing: Default::default(),
        })
    }

    /// Runtime probes require the pinned-CA mTLS constructor. Never inherit
    /// the legacy agent client's installation-wide insecure TLS opt-in.
    pub async fn runtime_health_request<T: serde::de::DeserializeOwned>(
        &self,
        action: &str,
        body: Option<&impl serde::Serialize>,
    ) -> Result<T, DeployerError> {
        if !self.runtime_health_mtls
            || !self.agent_url.starts_with("https://")
            || !matches!(action, "" | "report")
        {
            return Err(DeployerError::NetworkError("Runtime health requires a mutually authenticated worker and a supported protocol action".into()));
        }
        let url = format!(
            "{}/agent/runtime-health{}{}",
            self.agent_url.trim_end_matches('/'),
            if action.is_empty() { "" } else { "/" },
            action
        );
        let builder = if let Some(body) = body {
            self.client.post(url).json(body)
        } else {
            self.client.get(url)
        };
        let response = builder
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| {
                DeployerError::NetworkError("Runtime health management request failed".into())
            })?;
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|length| length > 65_536)
        {
            return Err(DeployerError::NetworkError(
                "Worker runtime health protocol is unavailable or rejected the request".into(),
            ));
        }
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| {
                DeployerError::NetworkError("Worker runtime health response was interrupted".into())
            })?;
            if bytes.len() + chunk.len() > 65_536 {
                return Err(DeployerError::NetworkError(
                    "Worker runtime health response exceeded its bound".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| {
            DeployerError::NetworkError("Worker runtime health response is invalid".into())
        })
    }

    pub async fn runtime_health_revoke(
        &self,
        request: &temps_runtime_health::host::RevokeRequest,
    ) -> Result<(), DeployerError> {
        if !self.runtime_health_mtls || !self.agent_url.starts_with("https://") {
            return Err(DeployerError::NetworkError(
                "Runtime health requires a mutually authenticated worker".into(),
            ));
        }
        let response = self
            .client
            .post(format!(
                "{}/agent/runtime-health/revoke",
                self.agent_url.trim_end_matches('/')
            ))
            .bearer_auth(&self.token)
            .json(request)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| DeployerError::NetworkError("Runtime health revocation failed".into()))?;
        if response.status() != reqwest::StatusCode::NO_CONTENT {
            return Err(DeployerError::NetworkError(
                "Worker did not acknowledge runtime health revocation".into(),
            ));
        }
        Ok(())
    }

    pub async fn runtime_health_authorize(
        &self,
        request: &temps_runtime_health::host::LeaseRequest,
    ) -> Result<(), DeployerError> {
        if !self.runtime_health_mtls || !self.agent_url.starts_with("https://") {
            return Err(DeployerError::NetworkError(
                "Runtime health requires a mutually authenticated worker".into(),
            ));
        }
        let response = self
            .client
            .post(format!(
                "{}/agent/runtime-health/authorize",
                self.agent_url.trim_end_matches('/')
            ))
            .bearer_auth(&self.token)
            .json(request)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| {
                DeployerError::NetworkError("Runtime health authorization failed".into())
            })?;
        if response.status() != reqwest::StatusCode::NO_CONTENT {
            return Err(DeployerError::NetworkError(
                "Worker rejected runtime health authorization".into(),
            ));
        }
        Ok(())
    }

    /// How requests carrying values reach this node (see
    /// [`temps_core::sealed_request`]); from the node row's
    /// `request_sealing()`.
    pub fn with_sealing(mut self, sealing: temps_core::sealed_request::NodeSealing) -> Self {
        self.sealing = sealing;
        self
    }

    pub fn with_build_limits_version(mut self, version: u64) -> Self {
        self.build_limits_version = version;
        self
    }
    pub fn with_build_limits(mut self, limits: crate::build_protocol::BuildLimits) -> Self {
        self.build_limits = limits;
        self
    }

    pub fn build_queue_wait(&self) -> Duration {
        Duration::from_secs(u64::from(self.build_limits.queue_wait_seconds))
    }

    /// Record the node's container platform, as stored on its `nodes` row.
    ///
    /// A `None` or blank value leaves the platform unknown — the caller can
    /// then fall back to [`Self::refresh_platform`], which asks the agent.
    pub fn with_platform(self, platform: Option<String>) -> Self {
        if let Some(platform) = platform {
            let platform = platform.trim();
            if !platform.is_empty() {
                let _ = self
                    .platform
                    .set(crate::platform::canonicalize_platform(platform));
            }
        }
        self
    }

    /// Ask the agent for its platform and cache it.
    ///
    /// Only needed when the `nodes` row has no architecture yet (agent older
    /// than multi-arch support, or upgraded but not yet heartbeated). Returns
    /// `None` when the agent is unreachable or reports nothing usable — the
    /// caller must then decide whether to proceed, not silently assume amd64.
    pub async fn refresh_platform(&self) -> Option<String> {
        if let Some(cached) = self.platform.get() {
            return Some(cached.clone());
        }

        #[derive(Deserialize)]
        struct HealthPlatform {
            #[serde(default)]
            platform: String,
        }

        let health: HealthPlatform = match self.agent_get("/agent/health").await {
            Ok(health) => health,
            Err(e) => {
                tracing::warn!(
                    node = %self.node_name,
                    "Could not read platform from agent health endpoint: {}",
                    e
                );
                return None;
            }
        };

        let reported = health.platform.trim();
        if reported.is_empty() {
            return None;
        }

        let platform = crate::platform::canonicalize_platform(reported);
        let _ = self.platform.set(platform.clone());
        Some(platform)
    }

    /// The node's platform if known, without contacting the agent.
    pub fn platform(&self) -> Option<String> {
        self.platform.get().cloned()
    }

    /// Helper to make authenticated GET requests to the agent.
    async fn agent_get<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
    ) -> Result<T, DeployerError> {
        self.agent_get_inner(path, None).await
    }

    /// GET a container-scoped agent resource while preserving a missing
    /// runtime container as the typed, idempotent not-found outcome.
    async fn agent_get_container<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        container_id: &str,
    ) -> Result<T, DeployerError> {
        self.agent_get_inner(path, Some(container_id)).await
    }

    async fn agent_get_inner<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        missing_container_id: Option<&str>,
    ) -> Result<T, DeployerError> {
        let url = format!("{}{}", self.agent_url, path);
        let response = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| {
                DeployerError::NetworkError(format!(
                    "Failed to reach agent on node {} at {}: {}",
                    self.node_name, url, e
                ))
            })?;

        let status = response.status();
        let body: AgentResponse<T> = response.json().await.map_err(|e| {
            DeployerError::NetworkError(format!(
                "Invalid response from node {} at {}: {}",
                self.node_name, url, e
            ))
        })?;

        // ADR-135: the worker's own host policy refused. Kept typed, so the
        // caller answers with the same 403 a control plane refusal gives.
        if let Some(source) = body
            .host_policy_denied
            .clone()
            .and_then(temps_host_policy::HostPolicyDenialBody::into_denied)
        {
            return Err(DeployerError::HostPolicyDenied { source });
        }

        if status == reqwest::StatusCode::NOT_FOUND {
            if let Some(container_id) = missing_container_id {
                return Err(DeployerError::ContainerNotFound(format!(
                    "container {} was not found on node {} at {}: {}",
                    container_id,
                    self.node_name,
                    url,
                    body.error.unwrap_or_else(|| "not found".to_string())
                )));
            }
        }

        if !body.success {
            return Err(DeployerError::DeploymentFailed(format!(
                "Agent on node {} returned error ({}): {}",
                self.node_name,
                status,
                body.error.unwrap_or_default()
            )));
        }

        body.data.ok_or_else(|| {
            DeployerError::DeploymentFailed(format!(
                "Agent on node {} returned success but no data at {}",
                self.node_name, url
            ))
        })
    }

    /// Helper to make authenticated POST requests to the agent.
    async fn agent_post<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, DeployerError> {
        self.agent_post_body(path, body, false).await
    }

    /// Attach `body` to a request: encrypted to the node when it carries
    /// values, so nothing is sent at all if it cannot be, otherwise as JSON.
    fn with_body<B: Serialize + ?Sized>(
        &self,
        request: reqwest::RequestBuilder,
        path: &str,
        body: &B,
        carries_values: bool,
    ) -> Result<reqwest::RequestBuilder, temps_core::sealed_request::SealRequestError> {
        if !carries_values {
            return Ok(request.json(body));
        }
        let sealed = self.sealing.seal_json(&self.node_name, path, body)?;
        Ok(request
            .header(
                reqwest::header::CONTENT_TYPE,
                temps_core::sealed_request::SEALED_REQUEST_CONTENT_TYPE,
            )
            .body(sealed))
    }

    async fn agent_post_body<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
        carries_values: bool,
    ) -> Result<T, DeployerError> {
        self.agent_post_inner(path, body, carries_values, None, None)
            .await
    }

    /// POST to a container-scoped agent resource, preserving a missing runtime
    /// container as the typed not-found outcome.
    async fn agent_post_container<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
        container_id: &str,
    ) -> Result<T, DeployerError> {
        self.agent_post_inner(path, body, false, Some(container_id), None)
            .await
    }

    async fn agent_post_inner<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
        carries_values: bool,
        missing_container_id: Option<&str>,
        request_timeout: Option<Duration>,
    ) -> Result<T, DeployerError> {
        let url = format!("{}{}", self.agent_url, path);
        let mut post = self.client.post(&url).bearer_auth(&self.token);
        if let Some(request_timeout) = request_timeout {
            post = post.timeout(request_timeout);
        }
        let request = self
            .with_body(post, path, body, carries_values)
            .map_err(|error| DeployerError::DeploymentFailed(error.to_string()))?;
        let response = request.send().await.map_err(|e| {
            DeployerError::NetworkError(format!(
                "Failed to reach agent on node {} at {}: {}",
                self.node_name, url, e
            ))
        })?;

        let status = response.status();
        if carries_values && status == reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE {
            return Err(DeployerError::DeploymentFailed(
                temps_core::sealed_request::older_agent_message(&self.node_name),
            ));
        }
        let newer = match path {
            "/agent/v2/containers/deploy" => Some("container entrypoint overrides"),
            "/agent/v3/containers/deploy" => Some("a read-only root filesystem"),
            _ => None,
        };
        if let Some(feature) = newer.filter(|_| {
            matches!(
                status,
                reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
            )
        }) {
            return Err(DeployerError::DeploymentFailed(format!(
                "Node {} does not support {feature}; upgrade its worker agent before deploying this container",
                self.node_name
            )));
        }
        let body: AgentResponse<T> = response.json().await.map_err(|e| {
            DeployerError::NetworkError(format!(
                "Invalid response from node {} at {}: {}",
                self.node_name, url, e
            ))
        })?;

        // ADR-135: the worker's own host policy refused. Kept typed, so the
        // caller answers with the same 403 a control plane refusal gives.
        if let Some(source) = body
            .host_policy_denied
            .clone()
            .and_then(temps_host_policy::HostPolicyDenialBody::into_denied)
        {
            return Err(DeployerError::HostPolicyDenied { source });
        }

        if status == reqwest::StatusCode::NOT_FOUND {
            if let Some(container_id) = missing_container_id {
                return Err(DeployerError::ContainerNotFound(format!(
                    "container {} was not found on node {} at {}: {}",
                    container_id,
                    self.node_name,
                    url,
                    body.error.unwrap_or_else(|| "not found".to_string())
                )));
            }
        }

        if !body.success {
            return Err(DeployerError::DeploymentFailed(format!(
                "Agent on node {} returned error ({}): {}",
                self.node_name,
                status,
                body.error.unwrap_or_default()
            )));
        }

        body.data.ok_or_else(|| {
            DeployerError::DeploymentFailed(format!(
                "Agent on node {} returned success but no data at {}",
                self.node_name, url
            ))
        })
    }

    /// Helper to make authenticated DELETE requests to the agent.
    async fn agent_delete(&self, path: &str) -> Result<(), DeployerError> {
        let url = format!("{}{}", self.agent_url, path);
        let response = self
            .client
            .delete(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| {
                DeployerError::NetworkError(format!(
                    "Failed to reach agent on node {} at {}: {}",
                    self.node_name, url, e
                ))
            })?;
        let status = response.status();

        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(DeployerError::ContainerNotFound(format!(
                "container at {} was not found on node {}",
                url, self.node_name
            )));
        }

        let body: AgentResponse<String> = response.json().await.map_err(|e| {
            DeployerError::NetworkError(format!(
                "Invalid response from node {} at {}: {}",
                self.node_name, url, e
            ))
        })?;

        if !body.success {
            return Err(DeployerError::DeploymentFailed(format!(
                "Agent on node {} returned error: {}",
                self.node_name,
                body.error.unwrap_or_default()
            )));
        }

        Ok(())
    }

    /// POST `body` to one of the agent's image endpoints and read its answer,
    /// bounded to `limit` bytes. An agent that predates the endpoint answers
    /// with the router's bare 404/405: a typed error saying to upgrade it.
    async fn agent_image_call<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        limit: usize,
        what: &str,
    ) -> Result<T, DeployerError> {
        let location = format!("node {}", self.node_name);
        let fail = |reason: String| DeployerError::ImageRemoval {
            location: location.clone(),
            reason,
        };
        let url = format!("{}{}", self.agent_url, path);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .timeout(REMOVE_IMAGES_TIMEOUT)
            .json(body)
            .send()
            .await
            .map_err(|error| fail(format!("failed to reach the agent at {url}: {error}")))?;
        let status = response.status();
        if matches!(
            status,
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
        ) {
            return Err(fail(format!(
                "its agent does not support {what} (HTTP {status}); upgrade the worker \
                 agent, or manage the images on that host"
            )));
        }
        let envelope: AgentResponse<T> = bounded_json(response, &format!("{what} at {url}"), limit)
            .await
            .map_err(|error| fail(format!("{error} (HTTP {status})")))?;
        if !envelope.success {
            return Err(fail(format!(
                "the agent answered HTTP {status}: {}",
                envelope.error.unwrap_or_default()
            )));
        }
        envelope
            .data
            .ok_or_else(|| fail(format!("the agent at {url} returned success but no data")))
    }

    /// Get the node name this deployer targets.
    pub fn node_name(&self) -> &str {
        &self.node_name
    }

    /// Get the agent URL.
    pub fn agent_url(&self) -> &str {
        &self.agent_url
    }

    /// The bearer token used to authenticate with the agent. Exposed so
    /// the control plane can build a `Sec-WebSocket` upgrade request that
    /// matches the rest of the agent API auth.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Run a one-shot command in a container on the remote node and
    /// collect stdout/stderr + exit code. Mirrors the CP's local
    /// `exec_command` handler so the CP can pick the right path by
    /// `node_id` without a behavior change for callers.
    pub async fn exec_command(
        &self,
        container_id: &str,
        command: Vec<String>,
        timeout_seconds: Option<u64>,
    ) -> Result<RemoteExecResult, DeployerError> {
        let body = serde_json::json!({
            "command": command,
            "timeout_seconds": timeout_seconds,
        });
        // Sealed: a command line can hold anything its author typed.
        self.agent_post_body(
            &format!("/agent/containers/{}/exec", container_id),
            &body,
            true,
        )
        .await
    }

    /// Stream `image` out of this node's Docker daemon as a `docker save`
    /// tar, via `GET /agent/images/export`.
    ///
    /// Used to hand a worker-built image to the node that will run it. The
    /// bytes flow through the control plane's process straight into the
    /// target's import request; nothing is written to its disk and no Docker
    /// daemon is involved on the control plane.
    pub async fn export_image_stream(
        &self,
        image: &str,
    ) -> Result<ImageImportStream, BuilderError> {
        let url = format!("{}/agent/images/export", self.agent_url);
        let response = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .timeout(IMAGE_EXPORT_REQUEST_TIMEOUT)
            .query(&[("image", image)])
            .send()
            .await
            .map_err(|error| {
                BuilderError::Other(format!(
                    "Cannot export image '{image}' from node '{}': {error}",
                    self.node_name
                ))
            })?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(BuilderError::ImageNotFound(format!(
                "'{image}' is not present on node '{}'",
                self.node_name
            )));
        }
        if !status.is_success() {
            let detail = agent_error_detail(response).await;
            return Err(BuilderError::Other(format!(
                "Node '{}' refused to export image '{image}' (HTTP {status}): {detail}",
                self.node_name
            )));
        }
        let node_name = self.node_name.clone();
        Ok(Box::pin(response.bytes_stream().map_err(move |error| {
            std::io::Error::other(format!(
                "Image export stream from node '{node_name}' failed: {error}"
            ))
        })))
    }

    /// Ask this worker to pull `image` directly from its registry via
    /// `POST /agent/images/pull`, instead of the control plane `docker save`-ing
    /// the image and streaming a tar to [`ImageBuilder::import_image`].
    ///
    /// This is the path used for registry-sourced deploys so a control-plane
    /// process with no Docker client of its own (the control-plane serve
    /// profile) can still get an image onto a worker node — the worker does
    /// all the Docker work itself. Returns the image ID and registry digest
    /// the worker's Docker daemon reports.
    ///
    /// Uses a request-scoped timeout matching the worker's own 30-minute pull
    /// deadline, mirroring [`Self::import_image`]'s handling of its long-running
    /// transfer.
    pub async fn pull_image_from_registry(
        &self,
        image: &str,
        credentials: Option<RemotePullCredentials>,
    ) -> Result<RemotePulledImage, DeployerError> {
        self.pull_image(image, credentials, false).await
    }

    /// [`Self::pull_image_from_registry`], pulling even when the worker
    /// already holds `image`: for a cached copy found to be for another
    /// architecture. An agent that predates this keeps its cached copy, so
    /// the caller must check the image's platform again afterwards.
    pub async fn pull_image_replacing_cached(
        &self,
        image: &str,
        credentials: Option<RemotePullCredentials>,
    ) -> Result<RemotePulledImage, DeployerError> {
        self.pull_image(image, credentials, true).await
    }

    async fn pull_image(
        &self,
        image: &str,
        credentials: Option<RemotePullCredentials>,
        replace_cached: bool,
    ) -> Result<RemotePulledImage, DeployerError> {
        tracing::info!(
            node = %self.node_name,
            image = %image,
            has_credentials = credentials.is_some(),
            replace_cached,
            "Requesting remote pull from registry"
        );

        let request = RemotePullImageRequest {
            image: image.to_string(),
            credentials,
            replace_cached,
        };

        let path = "/agent/images/pull";
        let url = format!("{}{path}", self.agent_url);
        let carries_values = request.credentials.is_some();
        let response = self
            .with_body(
                self.client
                    .post(&url)
                    .bearer_auth(&self.token)
                    .timeout(IMAGE_PULL_REQUEST_TIMEOUT),
                path,
                &request,
                carries_values,
            )
            .map_err(|error| DeployerError::DeploymentFailed(error.to_string()))?
            .send()
            .await
            .map_err(|e| {
                DeployerError::NetworkError(format!(
                    "Failed to reach agent on node {} at {}: {}",
                    self.node_name, url, e
                ))
            })?;

        let status = response.status();
        if carries_values && status == reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE {
            return Err(DeployerError::DeploymentFailed(
                temps_core::sealed_request::older_agent_message(&self.node_name),
            ));
        }
        let body: AgentResponse<RemotePullImageResponse> = response.json().await.map_err(|e| {
            DeployerError::NetworkError(format!(
                "Invalid response from node {} during image pull at {}: {}",
                self.node_name, url, e
            ))
        })?;

        if !body.success {
            return Err(DeployerError::DeploymentFailed(format!(
                "Image pull for '{}' failed on node {} ({}): {}",
                image,
                self.node_name,
                status,
                body.error.unwrap_or_default()
            )));
        }

        let data = body.data.ok_or_else(|| {
            DeployerError::DeploymentFailed(format!(
                "Agent on node {} returned success but no data pulling '{}' at {}",
                self.node_name, image, url
            ))
        })?;

        tracing::info!(
            node = %self.node_name,
            image = %image,
            image_id = %data.image_id,
            "Image pulled successfully on remote node"
        );

        Ok(RemotePulledImage {
            image_id: data.image_id,
            digest: data.digest,
        })
    }
}

/// Wire-compatible mirror of the agent's `AgentExecResponse`. Lives in the
/// deployer crate so the CP service layer can depend on it without pulling
/// in `temps-node-agent`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RemoteExecResult {
    pub exit_code: Option<i64>,
    pub stdout: String,
    pub stderr: String,
}

#[async_trait]
impl ContainerDeployer for RemoteNodeDeployer {
    async fn exec_in_container(
        &self,
        container_id: &str,
        command: Vec<String>,
        timeout: std::time::Duration,
    ) -> Result<crate::ExecResult, DeployerError> {
        let result = tokio::time::timeout(
            timeout,
            self.agent_post_body::<_, RemoteExecResult>(
                &format!("/agent/containers/{container_id}/health-exec"),
                &serde_json::json!({ "command": command, "timeout_seconds": timeout.as_secs().max(1) }),
                true,
            ),
        )
        .await
        .map_err(|_| DeployerError::ExecTimeout {
            container_id: container_id.to_string(),
            timeout_secs: timeout.as_secs(),
        })??;
        let exit_code = result.exit_code.ok_or_else(|| DeployerError::ExecFailed {
            container_id: container_id.to_string(),
            reason: "worker returned no exec exit code; upgrade the worker agent".to_string(),
        })?;
        let mut output = Vec::with_capacity(crate::MAX_EXEC_OUTPUT_BYTES);
        let mut truncated = crate::append_exec_output(&mut output, result.stdout.as_bytes());
        truncated |= crate::append_exec_output(&mut output, result.stderr.as_bytes());
        Ok(crate::ExecResult {
            exit_code,
            output: crate::exec_output_string(&output),
            truncated,
        })
    }

    async fn deploy_container(
        &self,
        request: DeployRequest,
    ) -> Result<DeployResult, DeployerError> {
        // Older workers ignore unknown JSON fields. Use a route they cannot
        // accept whenever ENTRYPOINT is set (including an explicit clear),
        // and never retry that request against the legacy route. The same
        // goes for a read-only root filesystem.
        let path = if request.read_only_root.is_some() {
            "/agent/v3/containers/deploy"
        } else if request.entrypoint.is_some() {
            "/agent/v2/containers/deploy"
        } else {
            "/agent/containers/deploy"
        };
        // Always sealed: values are in the environment, the secrets, and
        // potentially the command and entrypoint. Deciding field by field is how
        // a value ends up readable on the wire.
        self.agent_post_body(path, &request, true).await
    }

    async fn start_container(&self, container_id: &str) -> Result<(), DeployerError> {
        let _: String = self
            .agent_post(
                &format!("/agent/containers/{}/start", container_id),
                &serde_json::json!({}),
            )
            .await?;
        Ok(())
    }

    async fn stop_container(&self, container_id: &str) -> Result<(), DeployerError> {
        let _: String = self
            .agent_post_container(
                &format!("/agent/containers/{}/stop", container_id),
                &serde_json::json!({}),
                container_id,
            )
            .await?;
        Ok(())
    }

    /// The worker applies the grace period itself. An agent older than this
    /// field ignores it and stops with its default 10 s.
    async fn stop_container_with_grace(
        &self,
        container_id: &str,
        grace: std::time::Duration,
    ) -> Result<(), DeployerError> {
        // The agent answers once the container has exited, so the request
        // must outlast the grace period, not the client's 300 s default.
        let request_timeout = grace
            .saturating_add(STOP_REQUEST_MARGIN)
            .max(Duration::from_secs(300));
        let _: String = self
            .agent_post_inner(
                &format!("/agent/containers/{}/stop", container_id),
                &crate::StopContainerRequest {
                    grace_seconds: Some(grace.as_secs()),
                },
                false,
                Some(container_id),
                Some(request_timeout),
            )
            .await?;
        Ok(())
    }

    async fn pause_container(&self, _container_id: &str) -> Result<(), DeployerError> {
        Err(DeployerError::Other(
            "Pause not supported on remote nodes".into(),
        ))
    }

    async fn resume_container(&self, _container_id: &str) -> Result<(), DeployerError> {
        Err(DeployerError::Other(
            "Resume not supported on remote nodes".into(),
        ))
    }

    async fn remove_container(&self, container_id: &str) -> Result<(), DeployerError> {
        self.agent_delete(&format!("/agent/containers/{}", container_id))
            .await
    }

    async fn get_container_info(&self, container_id: &str) -> Result<ContainerInfo, DeployerError> {
        self.agent_get_container(
            &format!("/agent/containers/{}/info", container_id),
            container_id,
        )
        .await
    }

    async fn get_container_stats(
        &self,
        container_id: &str,
    ) -> Result<ContainerStats, DeployerError> {
        self.agent_get_container(
            &format!("/agent/containers/{}/stats", container_id),
            container_id,
        )
        .await
    }

    async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DeployerError> {
        self.agent_get("/agent/containers").await
    }

    async fn get_container_logs(&self, container_id: &str) -> Result<String, DeployerError> {
        self.agent_get_container(
            &format!("/agent/containers/{}/logs", container_id),
            container_id,
        )
        .await
    }

    /// An agent built before this endpoint answers 404 without a JSON body,
    /// which is an `Err`: the caller treats it as "unknown", never "none".
    async fn file_capabilities(
        &self,
        container_id: &str,
        path: &str,
    ) -> Result<Option<temps_workload::FileCapabilities>, DeployerError> {
        let route = FILE_CAPABILITIES_PATH.replace("{id}", &urlencoding::encode(container_id));
        let answer: FileCapabilitiesAnswer = self
            .agent_get_container(
                &format!("{route}?path={}", urlencoding::encode(path)),
                container_id,
            )
            .await
            .map_err(|error| {
                DeployerError::file_capabilities(
                    container_id,
                    path,
                    format!("node {}", self.node_name),
                    error.to_string(),
                )
            })?;
        Ok(answer.capabilities)
    }

    async fn stream_container_logs(
        &self,
        container_id: &str,
    ) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, DeployerError> {
        let url = format!(
            "{}/agent/containers/{}/logs/stream?follow=true&tail=all",
            self.agent_url,
            urlencoding::encode(container_id)
        );
        let response = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| {
                DeployerError::NetworkError(format!(
                    "Failed to start log stream for container {} on node {} at {}: {}",
                    container_id, self.node_name, url, e
                ))
            })?;

        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|e| format!("response body could not be read: {e}"));
            return Err(DeployerError::DeploymentFailed(format!(
                "Agent on node {} rejected log stream for container {} ({}): {}",
                self.node_name, container_id, status, body
            )));
        }

        let node_name = self.node_name.clone();
        let container_id = container_id.to_string();
        let stream = response.bytes_stream().map(move |chunk| match chunk {
            Ok(bytes) => String::from_utf8_lossy(&bytes).replace('\0', ""),
            Err(e) => format!(
                "Log stream transport error for container {} on node {}: {}",
                container_id, node_name, e
            ),
        });

        Ok(Box::new(Box::pin(stream)))
    }

    async fn image_exists(&self, image_name: &str) -> Result<bool, DeployerError> {
        self.agent_get(&format!(
            "/agent/images/{}/exists",
            urlencoding::encode(image_name)
        ))
        .await
    }

    async fn remove_unused_images(
        &self,
        requests: &[crate::ImageRemovalRequest],
    ) -> Result<Vec<crate::ImageRemovalOutcome>, DeployerError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let outcomes: Vec<crate::ImageRemovalOutcome> = self
            .agent_image_call(
                REMOVE_IMAGES_PATH,
                &RemoveImagesRequest {
                    images: requests.to_vec(),
                },
                MAX_REMOVE_IMAGES_RESPONSE_BYTES,
                "removing images",
            )
            .await?;
        if outcomes.len() != requests.len() {
            return Err(DeployerError::ImageRemoval {
                location: format!("node {}", self.node_name),
                reason: format!(
                    "the agent returned {} outcomes for {} images",
                    outcomes.len(),
                    requests.len()
                ),
            });
        }
        Ok(outcomes)
    }

    async fn list_owned_images(
        &self,
        owner: &str,
        project_id: i32,
        after: Option<&crate::ListCursor>,
    ) -> Result<crate::LabelledImages, DeployerError> {
        self.agent_image_call(
            LIST_OWNED_IMAGES_PATH,
            &ListOwnedImagesRequest {
                owner: owner.to_string(),
                project_id,
                after: after.cloned(),
            },
            MAX_OWNED_IMAGES_RESPONSE_BYTES,
            "listing images",
        )
        .await
    }

    async fn names_of_uploads(
        &self,
        image_ids: &[String],
    ) -> Result<Vec<crate::NamedImage>, DeployerError> {
        self.agent_image_call(
            UPLOADED_IMAGE_NAMES_PATH,
            &UploadedImageNamesRequest {
                image_ids: image_ids.to_vec(),
            },
            MAX_IMAGE_NAMES_RESPONSE_BYTES,
            "listing the names of uploaded images",
        )
        .await
    }

    async fn remove_image_names(
        &self,
        names: &[crate::ImageName],
    ) -> Result<Vec<crate::NameRemoval>, DeployerError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let answers: Vec<crate::NameRemoval> = self
            .agent_image_call(
                REMOVE_IMAGE_NAMES_PATH,
                &RemoveImageNamesRequest {
                    names: names.to_vec(),
                },
                MAX_IMAGE_NAMES_RESPONSE_BYTES,
                "removing names of images",
            )
            .await?;
        if answers.len() != names.len() {
            return Err(DeployerError::ImageRemoval {
                location: format!("node {}", self.node_name),
                reason: format!(
                    "the agent returned {} answers for {} image names",
                    answers.len(),
                    names.len()
                ),
            });
        }
        Ok(answers)
    }
}

/// Whether a build node has a free build slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildCapacity {
    /// A slot is free, so a build starts at once.
    Free,
    /// The node did not say (an agent that predates the report, or one that
    /// did not answer). Callers proceed: a build then reports its own failure.
    Unknown,
    /// Every slot stayed taken for the whole wait, so a build would queue.
    Busy,
}

/// Poll `probe` (the node's free build slots, `None` when unknown) every
/// `interval` until a slot is free or `max_wait` has passed. Returns the
/// outcome and how long it waited.
///
/// `max_wait` bounds the whole call, probes included: once a probe has seen
/// the node busy, a later probe still in flight when the window runs out is
/// dropped and the node is reported busy. The first probe is always allowed
/// to answer (it is what tells busy from unknown, so a zero window still
/// checks once), bounded only by the probe's own timeout.
pub async fn wait_for_free_build_slot<F, Fut>(
    mut probe: F,
    max_wait: Duration,
    interval: Duration,
) -> (BuildCapacity, Duration)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<u32>>,
{
    let started = tokio::time::Instant::now();
    let mut seen_busy = false;
    loop {
        let answer = if seen_busy {
            let remaining = max_wait.saturating_sub(started.elapsed());
            match tokio::time::timeout(remaining, probe()).await {
                Ok(answer) => answer,
                Err(_) => return (BuildCapacity::Busy, started.elapsed()),
            }
        } else {
            probe().await
        };
        match answer {
            None => return (BuildCapacity::Unknown, started.elapsed()),
            Some(free) if free > 0 => return (BuildCapacity::Free, started.elapsed()),
            Some(_) => seen_busy = true,
        }
        let waited = started.elapsed();
        if waited >= max_wait {
            return (BuildCapacity::Busy, waited);
        }
        tokio::time::sleep(interval.min(max_wait - waited)).await;
    }
}

impl RemoteNodeDeployer {
    /// Wait up to `max_wait` for this node to have a free build slot.
    ///
    /// The agent queues builds itself; this lets the caller decide what to do
    /// with a node that stays busy (build elsewhere) before a context is
    /// archived and uploaded to it.
    pub async fn wait_for_build_capacity(&self, max_wait: Duration) -> (BuildCapacity, Duration) {
        #[derive(Deserialize)]
        struct HealthSlots {
            #[serde(default)]
            build_slots_available: Option<u32>,
            #[serde(default)]
            build_concurrency_limit: Option<u32>,
        }
        wait_for_free_build_slot(
            || async {
                match tokio::time::timeout(
                    Duration::from_secs(10),
                    self.agent_get::<HealthSlots>("/agent/health"),
                )
                .await
                {
                    Ok(Ok(health)) => {
                        match (health.build_slots_available, health.build_concurrency_limit) {
                            // A settings change must not wait for a build to update
                            // the agent before that build can pass this probe.
                            (Some(free), Some(limit)) => Some(
                                u32::from(self.build_limits.concurrency)
                                    .saturating_sub(limit.saturating_sub(free)),
                            ),
                            (free, None) => free,
                            (None, Some(_)) => None,
                        }
                    }
                    Ok(Err(_)) | Err(_) => None,
                }
            },
            max_wait,
            BUILD_CAPACITY_POLL_INTERVAL,
        )
        .await
    }
}

/// `error` followed by its causes. A request that fails because its own body
/// broke off says so only in a cause.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        text.push_str(": ");
        text.push_str(&next.to_string());
        cause = next.source();
    }
    text
}

#[async_trait]
impl ImageBuilder for RemoteNodeDeployer {
    async fn fetch_registry_image(
        &self,
        reference: &str,
        tag: &str,
        credentials: Option<RemotePullCredentials>,
    ) -> Result<(), BuilderError> {
        #[derive(Serialize)]
        struct Request<'a> {
            reference: &'a str,
            tag: &'a str,
            credentials: Option<RemotePullCredentials>,
        }
        let path = "/agent/images/fetch";
        let carries_values = credentials.is_some();
        let response = self
            .with_body(
                self.client
                    .post(format!("{}{path}", self.agent_url))
                    .bearer_auth(&self.token)
                    .timeout(IMAGE_IMPORT_REQUEST_TIMEOUT),
                path,
                &Request {
                    reference,
                    tag,
                    credentials,
                },
                carries_values,
            )
            .map_err(|error| BuilderError::Other(error.to_string()))?
            .send()
            .await
            .map_err(|error| {
                BuilderError::Other(format!(
                    "Registry transfer on node '{}': {error}",
                    self.node_name
                ))
            })?;
        if carries_values && response.status() == reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE {
            return Err(BuilderError::Other(
                temps_core::sealed_request::older_agent_message(&self.node_name),
            ));
        }
        if !response.status().is_success() {
            let status = response.status();
            let detail = agent_error_detail(response).await;
            return Err(BuilderError::Other(format!(
                "Registry transfer on node '{}' returned HTTP {status}: {detail}",
                self.node_name
            )));
        }
        let response: AgentResponse<bool> =
            bounded_agent_json(response, "Registry transfer").await?;
        if !response.success || response.data != Some(true) {
            return Err(BuilderError::Other(format!(
                "Registry transfer on node '{}' did not confirm success",
                self.node_name
            )));
        }
        Ok(())
    }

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
        let BuildRequestWithCallback {
            request,
            log_callback,
            output_secrets,
        } = request;
        // The job refuses this earlier with a fuller explanation. This guards
        // the rule itself: secret values never leave the control plane.
        if !request.build_secrets.is_empty() {
            return Err(BuilderError::Other(format!(
                "Worker node '{}' cannot build image '{}' with secret mounts: secret values never \
                 leave the control plane.",
                self.node_name, request.image_name
            )));
        }
        if self.build_limits != crate::build_protocol::BuildLimits::default() {
            #[derive(Deserialize)]
            struct Support {
                #[serde(default)]
                build_limits_supported: bool,
            }
            let supported = matches!(
                tokio::time::timeout(
                    Duration::from_secs(5),
                    self.agent_get::<Support>("/agent/health")
                )
                .await,
                Ok(Ok(Support {
                    build_limits_supported: true
                }))
            );
            if let Some(callback) = &log_callback {
                callback(if supported {
                    format!("Builder '{}': concurrency {}, queue wait {}s, build deadline {}s", self.node_name, self.build_limits.concurrency, self.build_limits.queue_wait_seconds, self.build_limits.build_timeout_seconds)
                } else {
                    format!("Builder '{}' has not confirmed custom limit support; an older agent retains fixed limits. Upgrade its Temps agent to enforce this node's settings", self.node_name)
                }).await;
            }
        }
        let node_name = self.node_name.clone();
        let (archive, spec) = tokio::task::spawn_blocking(move || prepare_build_context(&request))
            .await
            .map_err(|error| {
                BuilderError::Other(format!(
                    "Build context archive task for node '{node_name}' failed: {error}"
                ))
            })??;
        let size = archive
            .as_file()
            .metadata()
            .map_err(BuilderError::IoError)?
            .len();
        let file = tokio::fs::File::from_std(archive.reopen().map_err(BuilderError::IoError)?);
        let stream = tokio_util::codec::FramedRead::new(file, tokio_util::codec::BytesCodec::new());
        let body = reqwest::Body::wrap_stream(stream.map_ok(|bytes| bytes.freeze()));
        let context = reqwest::multipart::Part::stream_with_length(body, size)
            .file_name("context.tar")
            .mime_str("application/x-tar")
            .map_err(|error| {
                BuilderError::Other(format!("Cannot encode worker build context: {error}"))
            })?;
        let spec_json = serde_json::to_string(&spec).map_err(|error| {
            BuilderError::Other(format!("Cannot encode worker build spec: {error}"))
        })?;
        if spec_json.len() > MAX_BUILD_SPEC_BYTES {
            return Err(BuilderError::ResourceLimitExceeded(format!(
                "Worker build spec for node '{}' is {} bytes, more than the {} bytes a worker \
                 accepts; reduce the size of the build-argument values",
                self.node_name,
                spec_json.len(),
                MAX_BUILD_SPEC_BYTES
            )));
        }
        // Only `build_args` can hold a value: the rest of the spec is the image
        // name, the Dockerfile path, the platform and a namespace derived from
        // ids. So a spec without them stays plain, and older agents keep
        // building it. The context stays a plain stream: it is the checkout.
        let carries_values = !spec.build_args.is_empty();
        let form = if carries_values {
            let sealed_spec = self
                .sealing
                .seal(&self.node_name, BUILD_PATH, spec_json.as_bytes())
                .map_err(|error| BuilderError::Other(error.to_string()))?;
            reqwest::multipart::Form::new()
                .part(
                    SEALED_BUILD_SPEC_FIELD,
                    reqwest::multipart::Part::bytes(sealed_spec),
                )
                .part("context", context)
        } else {
            reqwest::multipart::Form::new()
                .text("spec", spec_json)
                .part("context", context)
        };
        let url = format!("{}{BUILD_PATH}", self.agent_url);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .header("x-temps-build-concurrency", self.build_limits.concurrency)
            .header("x-temps-build-limits-version", self.build_limits_version)
            .header(
                "x-temps-build-queue-seconds",
                self.build_limits.queue_wait_seconds,
            )
            .header(
                "x-temps-build-timeout-seconds",
                self.build_limits.build_timeout_seconds,
            )
            // Older agents ignore the new headers and retain fixed deadlines.
            // Keep their transport allowance while newer agents enforce shorter
            // configured deadlines themselves.
            .timeout(
                Duration::from_secs(
                    1800 + u64::from(self.build_limits.queue_wait_seconds)
                        + u64::from(self.build_limits.build_timeout_seconds)
                        + 60,
                )
                .max(IMAGE_BUILD_REQUEST_TIMEOUT),
            )
            .multipart(form)
            .send()
            .await
            .map_err(|error| {
                BuilderError::Other(format!(
                    "Cannot start build on node '{}': {error}",
                    self.node_name
                ))
            })?;
        // The archive must remain alive until reqwest has uploaded its file.
        drop(archive);
        if !response.status().is_success() {
            let status = response.status();
            let detail = agent_error_detail(response).await;
            // An agent from before sealing insists on a plain `spec` part.
            if carries_values && detail.contains("Expected spec field first") {
                return Err(BuilderError::Other(
                    temps_core::sealed_request::older_agent_message(&self.node_name),
                ));
            }
            // An agent refuses the versions it predates.
            let upgrade = if detail.contains("Unsupported worker build protocol version") {
                ". This worker runs an older Temps agent that cannot build with these options \
                 (build arguments, or fresh base images); upgrade Temps on the worker"
            } else {
                ""
            };
            // The agent answers 503 when no build slot became free within its
            // queue window. Nothing was built, which is what lets a caller
            // that can build elsewhere do so.
            if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
                return Err(BuilderError::Busy(format!(
                    "Worker '{}' had no free build slot (HTTP {status}): {detail}",
                    self.node_name
                )));
            }
            return Err(BuilderError::Other(format!(
                "Worker '{}' refused image build (HTTP {status}): {detail}{upgrade}",
                self.node_name
            )));
        }
        // A worker never receives a secret value, but its output is masked
        // like a local build's before it reaches the deployment log.
        let mut log = RedactingLog::new(&output_secrets.redactor, log_callback);
        let result = read_build_events(&self.node_name, response, &mut log).await;
        log.finish().await;
        result
    }

    async fn import_image(&self, image_path: PathBuf, tag: &str) -> Result<String, BuilderError> {
        tracing::info!(
            node = %self.node_name,
            image = %tag,
            "Transferring image tar to remote node"
        );

        let file = tokio::fs::File::open(&image_path).await.map_err(|e| {
            BuilderError::IoError(std::io::Error::new(
                e.kind(),
                format!("Failed to open image tar {:?}: {}", image_path, e),
            ))
        })?;

        let file_size = file
            .metadata()
            .await
            .map_err(|source| {
                BuilderError::IoError(std::io::Error::new(
                    source.kind(),
                    format!(
                        "Failed to read image archive metadata for {:?}: {source}",
                        image_path
                    ),
                ))
            })?
            .len();

        let stream = tokio_util::codec::FramedRead::new(file, tokio_util::codec::BytesCodec::new());
        let body = reqwest::Body::wrap_stream(stream.map_ok(|b| b.freeze()));

        let url = format!("{}/agent/images/import", self.agent_url);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .timeout(IMAGE_IMPORT_REQUEST_TIMEOUT)
            .header("content-type", "application/x-tar")
            .header(reqwest::header::CONTENT_LENGTH, file_size)
            .header("x-image-tag", tag)
            .body(body)
            .send()
            .await
            .map_err(|e| {
                BuilderError::Other(format!(
                    "Failed to transfer image to node {} at {}: {}",
                    self.node_name, url, e
                ))
            })?;

        let status = response.status();
        let resp_body: AgentResponse<String> = response.json().await.map_err(|e| {
            BuilderError::Other(format!(
                "Invalid response from node {} during image import: {}",
                self.node_name, e
            ))
        })?;

        if !resp_body.success {
            return Err(BuilderError::Other(format!(
                "Image import failed on node {} ({}): {}",
                self.node_name,
                status,
                resp_body.error.unwrap_or_default()
            )));
        }

        tracing::info!(
            node = %self.node_name,
            image = %tag,
            size_mb = format!("{:.1}", file_size as f64 / 1_048_576.0),
            "Image transferred successfully"
        );

        Ok(resp_body.data.unwrap_or_else(|| tag.to_string()))
    }

    async fn export_image_stream(&self, image: &str) -> Result<ImageImportStream, BuilderError> {
        RemoteNodeDeployer::export_image_stream(self, image).await
    }

    /// Forward a byte stream to `POST /agent/images/import` without staging
    /// it on local disk. The agent enforces its own size limit on the stream.
    async fn import_image_stream(
        &self,
        stream: ImageImportStream,
        tag: &str,
    ) -> Result<String, BuilderError> {
        let url = format!("{}/agent/images/import", self.agent_url);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .timeout(IMAGE_IMPORT_REQUEST_TIMEOUT)
            .header("content-type", "application/x-tar")
            .header("x-image-tag", tag)
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await
            .map_err(|error| {
                BuilderError::Other(format!(
                    "Failed to stream image '{tag}' to node {} at {url}: {}",
                    self.node_name,
                    with_causes(&error)
                ))
            })?;
        let status = response.status();
        if !status.is_success() {
            let detail = agent_error_detail(response).await;
            return Err(BuilderError::Other(format!(
                "Image import failed on node {} ({status}): {detail}",
                self.node_name
            )));
        }
        let body: AgentResponse<String> = bounded_agent_json(
            response,
            &format!("Image '{tag}' import on node '{}'", self.node_name),
        )
        .await?;
        if !body.success {
            return Err(BuilderError::Other(format!(
                "Image import failed on node {} ({status}): {}",
                self.node_name,
                body.error.unwrap_or_default()
            )));
        }
        Ok(body.data.unwrap_or_else(|| tag.to_string()))
    }

    async fn save_image(&self, _image_name: &str, _output_path: &Path) -> Result<(), BuilderError> {
        Err(BuilderError::Other(
            "Save image not supported on remote nodes — images are saved on the control plane"
                .into(),
        ))
    }

    async fn export_path_stream(
        &self,
        image_name: &str,
        source_path: &str,
    ) -> Result<ImageImportStream, BuilderError> {
        let url = format!("{}/agent/images/extract", self.agent_url);
        let response = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .timeout(IMAGE_EXPORT_REQUEST_TIMEOUT)
            .query(&[("image", image_name), ("path", source_path)])
            .send()
            .await
            .map_err(|error| {
                BuilderError::Other(format!(
                    "Cannot export path '{source_path}' of image '{image_name}' from node '{}': {error}",
                    self.node_name
                ))
            })?;
        let status = response.status();
        if !status.is_success() {
            let detail = agent_error_detail(response).await;
            let message = format!(
                "Node '{}' refused to export path '{source_path}' of image '{image_name}' (HTTP {status}): {detail}",
                self.node_name
            );
            return Err(match status {
                reqwest::StatusCode::NOT_FOUND => BuilderError::ImageNotFound(message),
                reqwest::StatusCode::PAYLOAD_TOO_LARGE => {
                    BuilderError::ResourceLimitExceeded(message)
                }
                _ => BuilderError::Other(message),
            });
        }
        let node_name = self.node_name.clone();
        Ok(Box::pin(response.bytes_stream().map_err(move |error| {
            std::io::Error::other(format!(
                "Path export stream from node '{node_name}' failed: {error}"
            ))
        })))
    }

    async fn scan_image_vulnerabilities(
        &self,
        image_name: &str,
        expected_image_id: Option<&str>,
    ) -> Result<Option<ImageScanReport>, BuilderError> {
        let response = self
            .client
            .post(format!("{}/agent/images/scan", self.agent_url))
            .bearer_auth(&self.token)
            .timeout(IMAGE_SCAN_REQUEST_TIMEOUT)
            .json(&ImageScanRequest {
                image: image_name.to_string(),
                expected_image_id: expected_image_id.map(str::to_string),
                // This control plane stores and shows such a scan as what it
                // is (`vulnerability_scans.database_refresh_error`).
                accepts_stale_database: true,
            })
            .send()
            .await
            .map_err(|error| {
                BuilderError::Other(format!(
                    "Cannot scan image '{image_name}' on node '{}': {error}",
                    self.node_name
                ))
            })?;
        let status = response.status();
        if !status.is_success() {
            // An agent that predates the endpoint answers with the router's
            // empty 404 or 405. A node that has the endpoint but not the
            // image answers 404 with a problem body, which is a real failure.
            let is_problem = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.contains("json"));
            let route_missing = matches!(
                status,
                reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
            ) && !is_problem;
            let detail = agent_error_detail(response).await;
            if route_missing {
                tracing::debug!(
                    node = %self.node_name,
                    "Node does not serve /agent/images/scan (HTTP {status}); scanning locally"
                );
                return Ok(None);
            }
            return Err(match status {
                reqwest::StatusCode::NOT_FOUND => BuilderError::ImageNotFound(format!(
                    "Node '{}' has no image '{image_name}' to scan: {detail}",
                    self.node_name
                )),
                _ => BuilderError::Other(format!(
                    "Node '{}' could not scan image '{image_name}' (HTTP {status}): {detail}",
                    self.node_name
                )),
            });
        }
        let operation = format!("Scan image '{image_name}' on node '{}'", self.node_name);
        let report: ImageScanReport =
            bounded_json(response, &operation, MAX_SCAN_REPORT_BYTES).await?;
        if report.findings.len() > MAX_SCAN_FINDINGS {
            return Err(BuilderError::ResourceLimitExceeded(format!(
                "{operation}: report lists {} findings, more than the {MAX_SCAN_FINDINGS} limit",
                report.findings.len()
            )));
        }
        Ok(Some(report))
    }

    /// Extract from an image that lives on this worker.
    ///
    /// The worker only streams the raw archive; it is unpacked here under the
    /// same byte, entry, depth and file-type limits as a local extraction, so
    /// what lands on the control plane is validated by the control plane.
    async fn extract_from_image(
        &self,
        image_name: &str,
        source_path: &str,
        destination_path: &Path,
    ) -> Result<(), BuilderError> {
        let stream = ImageBuilder::export_path_stream(self, image_name, source_path).await?;
        crate::docker::unpack_static_archive_stream(
            stream,
            image_name,
            source_path,
            destination_path,
        )
        .await
    }

    async fn list_images(&self) -> Result<Vec<String>, BuilderError> {
        Err(BuilderError::Other(
            "List images not supported on remote nodes".into(),
        ))
    }

    async fn remove_image(&self, _image_name: &str) -> Result<(), BuilderError> {
        Err(BuilderError::Other(
            "Remove image not supported on remote nodes".into(),
        ))
    }

    async fn image_identity(
        &self,
        image_name: &str,
    ) -> Result<crate::LocalImageIdentity, BuilderError> {
        let info = self.inspect_image(image_name).await?;
        Ok(crate::LocalImageIdentity {
            id: info.id,
            repo_digests: info.repo_digests,
        })
    }

    async fn inspect_image(&self, image_name: &str) -> Result<ImageInfo, BuilderError> {
        let response = self
            .client
            .get(format!("{}/agent/images/inspect", self.agent_url))
            .bearer_auth(&self.token)
            .query(&[("image", image_name)])
            .timeout(Duration::from_secs(35))
            .send()
            .await
            .map_err(|error| {
                BuilderError::Other(format!(
                    "Cannot inspect image '{image_name}' on node '{}': {error}",
                    self.node_name
                ))
            })?;
        if !response.status().is_success() {
            return Err(BuilderError::Other(format!(
                "Node '{}' refused inspection of '{image_name}': {}",
                self.node_name,
                agent_error_detail(response).await
            )));
        }
        bounded_agent_json(
            response,
            &format!("Inspect image '{image_name}' on node '{}'", self.node_name),
        )
        .await
    }

    fn get_native_platform(&self) -> String {
        // Known from the node row (or a health-endpoint refresh). Falling back
        // to the control plane's own platform when it isn't known keeps the
        // historical behaviour for pre-multi-arch agents: assume compatible
        // rather than block the deploy. Callers that need certainty check
        // `platform()` for `None` and warn.
        self.platform
            .get()
            .cloned()
            .unwrap_or_else(crate::platform::native_platform)
    }
}

/// Why a worker did not compile a plugin.
#[derive(Debug)]
pub enum PluginBuildAttemptError {
    /// This worker cannot take the build (no Docker, busy, an agent that
    /// predates plugin builds, or unreachable). Nothing was compiled; another
    /// worker can be tried.
    NotAvailable(String),
    /// The worker took the build and it failed.
    Failed(String),
}

impl RemoteNodeDeployer {
    /// Compile a plugin on this worker. `archive` is a tar of the source tree;
    /// the compiled binary is written to `output`, at most `max_binary_bytes`.
    pub async fn build_plugin(
        &self,
        archive: &std::path::Path,
        bun_target: &str,
        output: &std::path::Path,
        max_binary_bytes: u64,
    ) -> Result<(), PluginBuildAttemptError> {
        use PluginBuildAttemptError::{Failed, NotAvailable};
        let node = &self.node_name;
        let size = tokio::fs::metadata(archive)
            .await
            .map_err(|error| Failed(format!("read the source archive: {error}")))?
            .len();
        let file = tokio::fs::File::open(archive)
            .await
            .map_err(|error| Failed(format!("open the source archive: {error}")))?;
        let stream = tokio_util::codec::FramedRead::new(file, tokio_util::codec::BytesCodec::new());
        let body = reqwest::Body::wrap_stream(stream.map_ok(|bytes| bytes.freeze()));
        let url = format!("{}/agent/plugins/build", self.agent_url);
        let response = self
            .client
            .post(&url)
            .query(&[("target", bun_target)])
            .bearer_auth(&self.token)
            .header(reqwest::header::CONTENT_LENGTH, size)
            .header(reqwest::header::CONTENT_TYPE, "application/x-tar")
            .timeout(Duration::from_secs(1800))
            .body(body)
            .send()
            .await
            .map_err(|error| NotAvailable(format!("worker '{node}' did not answer: {error}")))?;
        let status = response.status();
        if !status.is_success() {
            let detail = agent_error_detail(response).await;
            return Err(match status {
                reqwest::StatusCode::NOT_FOUND
                | reqwest::StatusCode::METHOD_NOT_ALLOWED
                | reqwest::StatusCode::NOT_IMPLEMENTED
                | reqwest::StatusCode::SERVICE_UNAVAILABLE => NotAvailable(format!(
                    "worker '{node}' cannot build plugins (HTTP {status}): {detail}"
                )),
                _ => Failed(format!(
                    "worker '{node}' failed the build (HTTP {status}): {detail}"
                )),
            });
        }
        if response
            .content_length()
            .is_some_and(|length| length > max_binary_bytes)
        {
            return Err(Failed(format!(
                "worker '{node}' returned a binary larger than {max_binary_bytes} bytes"
            )));
        }
        let expected = response.content_length();
        let mut destination = tokio::fs::File::create(output)
            .await
            .map_err(|error| Failed(format!("create {}: {error}", output.display())))?;
        let mut received: u64 = 0;
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(|error| {
                Failed(format!(
                    "lost the binary stream from worker '{node}': {error}"
                ))
            })?;
            received += chunk.len() as u64;
            if received > max_binary_bytes {
                return Err(Failed(format!(
                    "worker '{node}' returned a binary larger than {max_binary_bytes} bytes"
                )));
            }
            tokio::io::AsyncWriteExt::write_all(&mut destination, &chunk)
                .await
                .map_err(|error| Failed(format!("write {}: {error}", output.display())))?;
        }
        tokio::io::AsyncWriteExt::flush(&mut destination)
            .await
            .map_err(|error| Failed(format!("flush {}: {error}", output.display())))?;
        if received == 0 || expected.is_some_and(|expected| expected != received) {
            return Err(Failed(format!(
                "worker '{node}' sent an incomplete binary ({received} bytes)"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cluster CA that holds no certificate is reported when the client is
    /// built, not left to fail every connection to the node later.
    #[test]
    fn an_mtls_deployer_refuses_a_malformed_cluster_ca() {
        let ca = temps_core::node_pki::generate_cluster_ca().expect("generate test CA");
        let csr = temps_core::node_pki::generate_node_keypair_csr(
            "temps-control-plane",
            &["temps-control-plane".to_string()],
        )
        .expect("generate control-plane identity");
        let signed = temps_core::node_pki::sign_node_csr(
            &ca.cert_pem,
            &ca.key_pem,
            &csr.csr_pem,
            &["temps-control-plane".to_string()],
        )
        .expect("sign control-plane identity");
        let identity_pem = format!("{}{}", signed.cert_pem, csr.key_pem);

        let error = RemoteNodeDeployer::new_mtls(
            "https://worker.internal:3100".to_string(),
            "node-token".to_string(),
            "worker-1".to_string(),
            &identity_pem,
            "not-a-pem-certificate",
        )
        .err()
        .expect("a malformed cluster CA must be refused");
        assert!(
            error
                .to_string()
                .contains("Invalid cluster CA certificate for node worker-1: no PEM certificate"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn worker_error_body_stops_reading_at_limit_without_waiting_for_eof() {
        let chunks = futures::stream::iter([
            Ok::<_, std::io::Error>(bytes::Bytes::from(vec![b'x'; MAX_AGENT_ERROR_BYTES - 1])),
            Ok(bytes::Bytes::from_static(b"yz")),
        ])
        .chain(futures::stream::pending());
        let response =
            reqwest::Response::from(http::Response::new(reqwest::Body::wrap_stream(chunks)));
        let detail = tokio::time::timeout(Duration::from_secs(1), agent_error_detail(response))
            .await
            .expect("must not wait for EOF after reaching the cap");
        assert_eq!(detail.len(), MAX_AGENT_ERROR_BYTES);
        assert!(detail.ends_with('y'));
    }

    #[tokio::test]
    async fn worker_success_status_error_envelope_is_bounded_before_json_parsing() {
        let chunks = futures::stream::iter([
            Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                b"{\"success\":false,\"error\":\"",
            )),
            Ok(bytes::Bytes::from(vec![b'x'; MAX_BUILD_EVENT_BYTES])),
        ])
        .chain(futures::stream::pending());
        let response =
            reqwest::Response::from(http::Response::new(reqwest::Body::wrap_stream(chunks)));
        assert!(response.status().is_success());
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            bounded_agent_json::<AgentResponse<String>>(response, "worker import"),
        )
        .await
        .expect("must reject before EOF");
        assert!(matches!(
            result,
            Err(BuilderError::ResourceLimitExceeded(_))
        ));
    }

    #[test]
    fn worker_build_refuses_generated_credentials_without_dockerignore() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("Dockerfile"),
            "FROM scratch\nCOPY . /app\n",
        )
        .unwrap();
        std::fs::write(
            source.path().join(".npmrc"),
            "//registry.npmjs.org/:_authToken=synthetic-secret",
        )
        .unwrap();
        for name in ["NPM_TOKEN", "NPM_RC"] {
            for buildkit in [false, true] {
                let mut request = context_request(source.path(), None);
                let args = if buildkit {
                    &mut request.build_args_buildkit
                } else {
                    &mut request.build_args
                };
                args.insert(name.into(), "synthetic-secret".into());
                let error = prepare_build_context(&request)
                    .err()
                    .expect("must reject before archive upload");
                assert!(matches!(error, BuilderError::InvalidContext(_)));
                assert!(!error.to_string().contains("synthetic-secret"));
            }
        }
    }

    #[test]
    fn worker_context_archive_excludes_git_metadata() {
        let source = tempfile::tempdir().expect("source");
        std::fs::write(source.path().join("Dockerfile"), "FROM scratch\n").expect("Dockerfile");
        std::fs::create_dir(source.path().join(".git")).expect("git metadata");
        std::fs::write(
            source.path().join(".git/config"),
            "credential=must-not-transfer",
        )
        .expect("git config");
        let request = BuildRequest {
            pull_base_images: false,
            labels: Default::default(),
            registry_credentials: Default::default(),
            build_secrets: Default::default(),
            cache_from: Vec::new(),
            image_name: "app:latest".to_string(),
            context_path: source.path().to_path_buf(),
            dockerfile_path: None,
            build_args: Default::default(),
            build_args_buildkit: Default::default(),
            platform: Some("linux/amd64".to_string()),
            log_path: source.path().join("build.log"),
        };
        let (archive, spec) = prepare_build_context(&request).expect("archive context");
        assert_eq!(spec.dockerfile, "Dockerfile");
        let mut tar = tar::Archive::new(archive.reopen().expect("reopen archive"));
        let paths: Vec<_> = tar
            .entries()
            .expect("entries")
            .map(|entry| entry.expect("entry").path().expect("path").into_owned())
            .collect();
        assert!(paths.iter().any(|path| path == Path::new("Dockerfile")));
        assert!(!paths
            .iter()
            .any(|path| path.to_string_lossy().contains(".git")));
    }

    #[test]
    fn worker_build_discards_unconsumed_sensitive_arguments() {
        let source = tempfile::tempdir().expect("source");
        std::fs::write(
            source.path().join("Dockerfile"),
            "FROM scratch\nCOPY app /app\n",
        )
        .expect("Dockerfile");
        std::fs::write(source.path().join("app"), "hello").expect("app");
        let mut request = context_request(source.path(), None);
        request
            .build_args
            .insert("TEMPS_API_TOKEN".into(), "must-not-transfer".into());
        let (archive, spec) = prepare_build_context(&request).expect("archive context");
        let spec_json = serde_json::to_string(&spec).expect("serialize spec");
        assert!(!spec_json.contains("must-not-transfer"));
        let mut tar = tar::Archive::new(archive.reopen().expect("reopen archive"));
        for entry in tar.entries().expect("entries") {
            let mut entry = entry.expect("entry");
            let mut body = String::new();
            use std::io::Read;
            entry.read_to_string(&mut body).expect("entry body");
            assert!(!body.contains("must-not-transfer"));
        }
    }

    /// Issue #1344: a Dockerfile's `ARG` receives its value on a worker,
    /// exactly as `docker build --build-arg` would give it locally. Only the
    /// values the Dockerfile reads are sent, in the spec and nowhere else.
    #[test]
    fn worker_build_transfers_values_the_dockerfile_declares() {
        let source = tempfile::tempdir().expect("source");
        std::fs::write(
            source.path().join("Dockerfile"),
            "# syntax=docker/dockerfile:1\nARG NODE_VERSION=22\nFROM node:${NODE_VERSION}\n\
             ARG API_URL \\\n    BUILD_LABEL=local\nONBUILD ARG LATER\n\
             RUN echo \"$API_URL\" > /api-url\n",
        )
        .expect("Dockerfile");
        std::fs::write(source.path().join("app"), "hello").expect("app");
        let mut request = context_request(source.path(), None);
        for (name, value) in [
            ("API_URL", "https://api.example.test/v1"),
            ("BUILD_LABEL", "synthetic-label"),
            ("UNREAD_RUNTIME_VALUE", "must-not-transfer"),
            (CACHE_MOUNT_NAMESPACE_ARG, "ns-app-main"),
        ] {
            request.build_args.insert(name.into(), value.into());
        }
        request
            .build_args_buildkit
            .insert("LATER".into(), "from-buildkit-map".into());

        let (archive, spec) = prepare_build_context(&request).expect("accepted");
        assert_eq!(
            spec.version,
            crate::build_protocol::BUILD_PROTOCOL_VERSION_BUILD_ARGS
        );
        assert_eq!(spec.cache_namespace.as_deref(), Some("ns-app-main"));
        assert_eq!(
            spec.build_args,
            std::collections::BTreeMap::from([
                (
                    "API_URL".to_string(),
                    "https://api.example.test/v1".to_string()
                ),
                ("BUILD_LABEL".to_string(), "synthetic-label".to_string()),
                ("LATER".to_string(), "from-buildkit-map".to_string()),
            ])
        );
        spec.validate().expect("a worker accepts the spec");
        let spec_json = serde_json::to_string(&spec).expect("serialize spec");
        assert!(!spec_json.contains("must-not-transfer"), "{spec_json}");
        // Values travel in the spec only, never in the uploaded context.
        let mut tar = tar::Archive::new(archive.reopen().expect("reopen archive"));
        for entry in tar.entries().expect("entries") {
            let mut entry = entry.expect("entry");
            let mut body = String::new();
            use std::io::Read;
            entry.read_to_string(&mut body).expect("entry body");
            for value in ["api.example.test", "synthetic-label", "must-not-transfer"] {
                assert!(!body.contains(value), "context carries '{value}'");
            }
        }
    }

    /// A value whose Dockerfile does not read it stays on the control plane,
    /// and a build with no value to send still speaks protocol v1, so a worker
    /// that has not been upgraded keeps building it.
    #[test]
    fn worker_build_sends_no_value_the_dockerfile_does_not_read() {
        let source = tempfile::tempdir().expect("source");
        // ARG names are case-sensitive: `temps_api_token` does not read
        // `TEMPS_API_TOKEN`. A continued RUN line is not an ARG.
        std::fs::write(
            source.path().join("Dockerfile"),
            "FROM scratch\nARG temps_api_token\nRUN echo build \\\n  ARG UNRELATED\n",
        )
        .expect("Dockerfile");
        for buildkit in [false, true] {
            let mut request = context_request(source.path(), None);
            let args = if buildkit {
                &mut request.build_args_buildkit
            } else {
                &mut request.build_args
            };
            args.insert("TEMPS_API_TOKEN".into(), "must-not-transfer".into());
            args.insert("UNRELATED".into(), "must-not-transfer".into());
            let (_archive, spec) = prepare_build_context(&request).expect("accepted");
            assert!(spec.build_args.is_empty());
            assert_eq!(spec.version, crate::build_protocol::BUILD_PROTOCOL_VERSION);
            let spec_json = serde_json::to_string(&spec).expect("serialize spec");
            assert!(!spec_json.contains("must-not-transfer"), "{spec_json}");
            assert!(!spec_json.contains("build_args"), "{spec_json}");
        }
    }

    /// Only version 3 says so, which an older worker refuses instead of
    /// building with the images it has.
    #[test]
    fn a_worker_is_told_to_pull_base_images() {
        let source = tempfile::tempdir().expect("source");
        std::fs::write(source.path().join("Dockerfile"), "FROM node:22\n").expect("Dockerfile");
        let mut request = context_request(source.path(), None);
        for (pull, version) in [(false, 1), (true, 3)] {
            request.pull_base_images = pull;
            let (_, spec) = prepare_build_context(&request).expect("spec");
            let sent = serde_json::to_string(&spec).expect("serialize");
            let received: BuildSpec = serde_json::from_str(&sent).expect("deserialize");
            assert_eq!(received.version, version);
            assert_eq!(received.pull_base_images, pull);
            assert_eq!(sent.contains("pull_base_images"), pull);
        }
    }

    /// BuildKit's own arguments change how a worker builds (its frontend
    /// image, cache export), so they are refused by name before anything is
    /// uploaded, and the refusal never quotes the value.
    #[test]
    fn worker_build_refuses_buildkit_and_invalid_argument_names() {
        let source = tempfile::tempdir().expect("source");
        std::fs::write(
            source.path().join("Dockerfile"),
            "FROM scratch\nARG BUILDKIT_SYNTAX\n",
        )
        .expect("Dockerfile");
        let mut request = context_request(source.path(), None);
        request.build_args.insert(
            "BUILDKIT_SYNTAX".into(),
            "registry.example.test/frontend".into(),
        );
        match prepare_build_context(&request) {
            Err(BuilderError::InvalidContext(message)) => {
                assert!(message.starts_with("Worker builds cannot"), "{message}");
                assert!(message.contains("BUILDKIT_SYNTAX"), "{message}");
                assert!(!message.contains("registry.example.test"), "{message}");
            }
            other => panic!("expected InvalidContext, got {:?}", other.map(|_| ())),
        }
    }

    #[cfg(unix)]
    #[test]
    fn worker_context_archive_rejects_symlinks() {
        let source = tempfile::tempdir().expect("source");
        std::fs::write(source.path().join("Dockerfile"), "FROM scratch\n").expect("Dockerfile");
        std::os::unix::fs::symlink("/etc/passwd", source.path().join("linked")).expect("symlink");
        let request = BuildRequest {
            pull_base_images: false,
            labels: Default::default(),
            registry_credentials: Default::default(),
            build_secrets: Default::default(),
            cache_from: Vec::new(),
            image_name: "app:latest".to_string(),
            context_path: source.path().to_path_buf(),
            dockerfile_path: None,
            build_args: Default::default(),
            build_args_buildkit: Default::default(),
            platform: None,
            log_path: source.path().join("build.log"),
        };
        assert!(matches!(
            prepare_build_context(&request),
            Err(BuilderError::InvalidContext(_))
        ));
    }

    fn archive_paths(request: &BuildRequest) -> Vec<String> {
        let (archive, _spec) = prepare_build_context(request).expect("archive context");
        let mut tar = tar::Archive::new(archive.reopen().expect("reopen archive"));
        tar.entries()
            .expect("entries")
            .map(|entry| {
                entry
                    .expect("entry")
                    .path()
                    .expect("path")
                    .to_string_lossy()
                    .trim_end_matches('/')
                    .to_string()
            })
            .collect()
    }

    fn context_request(root: &Path, dockerfile: Option<PathBuf>) -> BuildRequest {
        BuildRequest {
            pull_base_images: false,
            labels: Default::default(),
            registry_credentials: Default::default(),
            build_secrets: Default::default(),
            cache_from: Vec::new(),
            image_name: "app:latest".to_string(),
            context_path: root.to_path_buf(),
            dockerfile_path: dockerfile,
            build_args: Default::default(),
            build_args_buildkit: Default::default(),
            platform: None,
            log_path: root.join("build.log"),
        }
    }

    /// The control plane's cache namespace always reaches the worker, in its
    /// own field; a value the Dockerfile does not read stays here.
    #[test]
    fn worker_build_spec_carries_only_the_cache_namespace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Dockerfile"),
            "FROM scratch\nRUN --mount=type=cache,target=/cache true\n",
        )
        .unwrap();
        let namespace = "0123456789abcdef".repeat(4);
        let mut request = context_request(dir.path(), None);
        request
            .build_args
            .insert(CACHE_MOUNT_NAMESPACE_ARG.into(), namespace.clone());
        request
            .build_args
            .insert("DATABASE_URL".into(), "must-not-transfer".into());
        let (_archive, spec) = prepare_build_context(&request).expect("accepted");
        assert_eq!(spec.cache_namespace.as_deref(), Some(namespace.as_str()));
        let wire = serde_json::to_string(&spec).expect("serialize spec");
        assert!(wire.contains(&namespace), "{wire}");
        assert!(!wire.contains("must-not-transfer"), "{wire}");

        // No namespace planned (an older control-plane path): none is sent.
        let (_archive, spec) =
            prepare_build_context(&context_request(dir.path(), None)).expect("accepted");
        assert!(spec.cache_namespace.is_none());

        // A namespace a worker would refuse is refused here first.
        let mut request = context_request(dir.path(), None);
        request
            .build_args
            .insert(CACHE_MOUNT_NAMESPACE_ARG.into(), "ns with space".into());
        assert!(matches!(
            prepare_build_context(&request),
            Err(BuilderError::InvalidContext(_))
        ));
    }

    /// Files the project keeps out of its image must not leave the control
    /// plane at all — `.env` files are the canonical case.
    #[test]
    fn worker_context_refuses_unsupported_image_cache_import() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Dockerfile"), "FROM scratch").unwrap();
        let mut request = context_request(dir.path(), None);
        request.cache_from.push("app:previous".into());
        let error = prepare_build_context(&request).err().unwrap();
        assert!(error.to_string().contains("cache_from"));
    }

    #[cfg(unix)]
    #[test]
    fn worker_context_archive_applies_dockerignore() {
        let source = tempfile::tempdir().expect("source");
        let root = source.path();
        std::fs::write(root.join("Dockerfile"), "FROM scratch\n").expect("Dockerfile");
        std::fs::write(
            root.join(".dockerignore"),
            ".env\nnode_modules\nDockerfile\nconfig\n!config/public.json\n",
        )
        .expect("dockerignore");
        std::fs::write(root.join(".env"), "SECRET=must-not-transfer").expect(".env");
        std::fs::write(root.join("main.js"), "console.log(1)").expect("source");
        std::fs::create_dir(root.join("node_modules")).expect("node_modules");
        // An ignored symlink is skipped rather than failing the build.
        std::os::unix::fs::symlink("/etc/passwd", root.join("node_modules/linked"))
            .expect("symlink");
        std::fs::create_dir(root.join("config")).expect("config");
        std::fs::write(root.join("config/private.json"), "{}").expect("private");
        std::fs::write(root.join("config/public.json"), "{}").expect("public");

        let paths = archive_paths(&context_request(root, None));

        for kept in [
            "Dockerfile",
            ".dockerignore",
            "main.js",
            "config/public.json",
        ] {
            assert!(
                paths.iter().any(|path| path == kept),
                "{kept} missing: {paths:?}"
            );
        }
        for dropped in [".env", "node_modules", "config/private.json"] {
            assert!(
                !paths.iter().any(|path| path.starts_with(dropped)),
                "{dropped} transferred: {paths:?}"
            );
        }
    }

    #[test]
    fn worker_workspace_archive_intersects_root_and_specific_rules() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        for directory in ["apps/web", "private-data", "app-private", "src", "docs"] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        for file in [
            "apps/web/Dockerfile",
            "private-data/secret",
            "app-private/secret",
            "src/keep.ts",
            "src/drop.ts",
            "docs/readme",
        ] {
            std::fs::write(root.join(file), "fixture").unwrap();
        }
        std::fs::write(
            root.join(".dockerignore"),
            "private-data\nsrc\n!src/keep.ts\n!app-private\n",
        )
        .unwrap();
        std::fs::write(
            root.join("apps/web/Dockerfile.dockerignore"),
            format!("{WORKSPACE_ROOT_IGNORE_MARKER}\napp-private\n!private-data\n!src\n"),
        )
        .unwrap();
        let paths = archive_paths(&context_request(
            root,
            Some(PathBuf::from("apps/web/Dockerfile")),
        ));
        for kept in [
            "apps/web/Dockerfile",
            "apps/web/Dockerfile.dockerignore",
            ".dockerignore",
            "src/keep.ts",
            "docs/readme",
        ] {
            assert!(
                paths.iter().any(|path| path == kept),
                "missing {kept}: {paths:?}"
            );
        }
        for excluded in ["private-data/secret", "app-private/secret", "src/drop.ts"] {
            assert!(
                !paths.iter().any(|path| path == excluded),
                "exposed {excluded}"
            );
        }
    }

    #[test]
    fn workspace_archive_rejects_invalid_root_rules_even_with_specific_ignore() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Dockerfile"), "FROM scratch").unwrap();
        std::fs::write(
            source.path().join("Dockerfile.dockerignore"),
            WORKSPACE_ROOT_IGNORE_MARKER,
        )
        .unwrap();
        std::fs::write(source.path().join(".dockerignore"), "[broken").unwrap();
        assert!(matches!(
            prepare_build_context(&context_request(source.path(), None)),
            Err(BuilderError::InvalidContext(_))
        ));
    }

    /// BuildKit's `<Dockerfile>.dockerignore` wins over the root file.
    #[test]
    fn worker_context_archive_prefers_dockerfile_specific_ignore() {
        let source = tempfile::tempdir().expect("source");
        let root = source.path();
        std::fs::create_dir(root.join("deploy")).expect("deploy dir");
        std::fs::write(root.join("deploy/app.Dockerfile"), "FROM scratch\n").expect("Dockerfile");
        std::fs::write(
            root.join("deploy/app.Dockerfile.dockerignore"),
            "fixtures\n",
        )
        .expect("specific ignore");
        std::fs::write(root.join(".dockerignore"), "src\n").expect("root ignore");
        std::fs::create_dir(root.join("src")).expect("src");
        std::fs::write(root.join("src/main.rs"), "fn main() {}").expect("main");
        std::fs::create_dir(root.join("fixtures")).expect("fixtures");
        std::fs::write(root.join("fixtures/dump.sql"), "--").expect("fixture");

        let paths = archive_paths(&context_request(
            root,
            Some(PathBuf::from("deploy/app.Dockerfile")),
        ));

        assert!(paths.iter().any(|path| path == "src/main.rs"), "{paths:?}");
        assert!(
            paths.iter().any(|path| path == "deploy/app.Dockerfile"),
            "{paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.starts_with("fixtures")),
            "{paths:?}"
        );
    }

    #[test]
    fn worker_context_archive_rejects_invalid_dockerignore() {
        let source = tempfile::tempdir().expect("source");
        std::fs::write(source.path().join("Dockerfile"), "FROM scratch\n").expect("Dockerfile");
        std::fs::write(source.path().join(".dockerignore"), "[broken\n").expect("ignore");
        match prepare_build_context(&context_request(source.path(), None)) {
            Err(BuilderError::InvalidContext(message)) => {
                assert!(message.contains(".dockerignore line 1"), "{message}")
            }
            other => panic!("expected InvalidContext, got {:?}", other.map(|_| ())),
        }
    }

    /// Serve one raw HTTP response and return the request head it received.
    async fn spawn_one_shot_agent(
        status_line: &'static str,
        content_type: &'static str,
        body: &[u8],
    ) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let body = body.to_vec();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock agent");
        let address = listener.local_addr().expect("mock agent address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            // Drain the whole request (a build uploads a multipart body) so
            // the client is not reset mid-upload before it reads the reply.
            let mut request = Vec::new();
            let mut buf = vec![0_u8; 4096];
            while let Ok(Ok(n)) =
                tokio::time::timeout(std::time::Duration::from_millis(200), stream.read(&mut buf))
                    .await
            {
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let head = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.expect("write head");
            stream.write_all(&body).await.expect("write body");
            let _ = stream.shutdown().await;
            String::from_utf8_lossy(&request).to_string()
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn export_image_stream_yields_the_agent_tar_bytes() {
        let (url, server) = spawn_one_shot_agent("200 OK", "application/x-tar", b"tar-bytes").await;
        let deployer =
            RemoteNodeDeployer::new(url, "token".into(), "builder-1".into()).expect("deployer");

        let stream = deployer
            .export_image_stream("temps-app:abc")
            .await
            .expect("export starts");
        let bytes: Vec<u8> = stream
            .map_ok(|chunk| chunk.to_vec())
            .try_concat()
            .await
            .expect("stream completes");

        assert_eq!(bytes, b"tar-bytes");
        let request = server.await.expect("server task");
        assert!(
            request.starts_with("GET /agent/images/export?image=temps-app%3Aabc "),
            "{request}"
        );
        assert!(request
            .to_lowercase()
            .contains("authorization: bearer token"));
    }

    /// A container-archive tar rooted at `dist/`, as Docker returns for a
    /// download of `/app/dist`. Leaked so the one-shot agent can serve it.
    fn container_archive(entries: &[(&str, tar::EntryType, &[u8])]) -> &'static [u8] {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, entry_type, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*entry_type);
            header.set_path(path).expect("tar path");
            header.set_mode(if entry_type.is_dir() { 0o755 } else { 0o644 });
            header.set_size(if entry_type.is_file() {
                content.len() as u64
            } else {
                0
            });
            if entry_type.is_symlink() {
                header.set_link_name("/etc/passwd").expect("link name");
            }
            header.set_cksum();
            builder.append(&header, *content).expect("append tar entry");
        }
        Box::leak(builder.into_inner().expect("finish tar").into_boxed_slice())
    }

    #[tokio::test]
    async fn extract_from_image_unpacks_the_worker_archive_into_destination() {
        let archive = container_archive(&[
            ("dist/", tar::EntryType::Directory, b""),
            (
                "dist/index.html",
                tar::EntryType::Regular,
                b"<html>ok</html>",
            ),
            ("dist/assets/", tar::EntryType::Directory, b""),
            (
                "dist/assets/app.js",
                tar::EntryType::Regular,
                b"console.log(1)",
            ),
        ]);
        let (url, server) = spawn_one_shot_agent("200 OK", "application/x-tar", archive).await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();
        let workspace = tempfile::TempDir::new().unwrap();
        let destination = workspace.path().join("static");

        remote
            .extract_from_image("temps-site:abc", "/app/dist", &destination)
            .await
            .expect("worker archive unpacks");

        assert_eq!(
            std::fs::read(destination.join("index.html")).unwrap(),
            b"<html>ok</html>"
        );
        assert_eq!(
            std::fs::read(destination.join("assets/app.js")).unwrap(),
            b"console.log(1)"
        );
        let request = server.await.unwrap();
        assert!(
            request.starts_with(
                "GET /agent/images/extract?image=temps-site%3Aabc&path=%2Fapp%2Fdist "
            ),
            "{request}"
        );
        assert!(request
            .to_lowercase()
            .contains("authorization: bearer node-token"));
    }

    #[tokio::test]
    async fn extract_from_image_rejects_unsafe_worker_archive_entries() {
        // The worker is not trusted to have filtered its own archive: a
        // symlink must be refused by the control plane's unpacker.
        let archive = container_archive(&[
            ("dist/", tar::EntryType::Directory, b""),
            ("dist/index.html", tar::EntryType::Symlink, b""),
        ]);
        let (url, _server) = spawn_one_shot_agent("200 OK", "application/x-tar", archive).await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();
        let workspace = tempfile::TempDir::new().unwrap();
        let destination = workspace.path().join("static");

        let error = remote
            .extract_from_image("temps-site:abc", "/app/dist", &destination)
            .await
            .expect_err("symlinks from a worker must be rejected");

        assert!(matches!(error, BuilderError::InvalidContext(_)), "{error}");
        assert!(error.to_string().contains("temps-site:abc"), "{error}");
        assert!(
            !destination.exists(),
            "nothing may be published on rejection"
        );
    }

    #[tokio::test]
    async fn extract_from_image_maps_missing_image_to_image_not_found() {
        let (url, _server) = spawn_one_shot_agent(
            "404 Not Found",
            "application/problem+json",
            br#"{"title":"Image not found","status":404,"detail":"Worker image not found: Image 'temps-site:abc' is not present on this node"}"#,
        )
        .await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();
        let workspace = tempfile::TempDir::new().unwrap();

        let error = remote
            .extract_from_image("temps-site:abc", "/app/dist", &workspace.path().join("out"))
            .await
            .expect_err("missing image must fail");

        assert!(matches!(error, BuilderError::ImageNotFound(_)), "{error}");
        let message = error.to_string();
        assert!(message.contains("builder-1"), "{message}");
        assert!(message.contains("/app/dist"), "{message}");
    }

    #[tokio::test]
    async fn extract_from_image_maps_oversized_export_to_resource_limit() {
        let (url, _server) = spawn_one_shot_agent(
            "413 Payload Too Large",
            "application/problem+json",
            br#"{"title":"Image resource limit","status":413,"detail":"too large"}"#,
        )
        .await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();
        let workspace = tempfile::TempDir::new().unwrap();

        let error = remote
            .extract_from_image("temps-site:abc", "/app/dist", &workspace.path().join("out"))
            .await
            .expect_err("oversized export must fail");

        assert!(
            matches!(error, BuilderError::ResourceLimitExceeded(_)),
            "{error}"
        );
    }

    #[tokio::test]
    async fn worker_image_inspection_uses_authenticated_owner_endpoint() {
        let (url, server) = spawn_one_shot_agent("200 OK", "application/json", br#"{"id":"sha256:test","architecture":"arm64","os":"linux","platform":"linux/arm64","size_bytes":1,"tags":["app:1"],"created":null,"working_dir":null}"#).await;
        let remote = RemoteNodeDeployer::new(url, "test-token".into(), "builder".into()).unwrap();
        let info = remote.inspect_image("app:1").await.unwrap();
        assert_eq!(info.platform, "linux/arm64");
        let request = server.await.unwrap();
        assert!(request.starts_with("GET /agent/images/inspect?image=app%3A1 "));
        assert!(request
            .to_lowercase()
            .contains("authorization: bearer test-token"));
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_a_build_slot_returns_as_soon_as_one_frees() {
        let answers = std::sync::Mutex::new(vec![Some(0), Some(0), Some(1)].into_iter());
        let (capacity, waited) = wait_for_free_build_slot(
            || {
                let next = answers.lock().unwrap().next().flatten();
                async move { next }
            },
            Duration::from_secs(300),
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(capacity, BuildCapacity::Free);
        assert_eq!(waited, Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_stays_busy_is_reported_busy_after_the_whole_window() {
        let probes = std::sync::atomic::AtomicUsize::new(0);
        let (capacity, waited) = wait_for_free_build_slot(
            || {
                probes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Some(0) }
            },
            Duration::from_secs(12),
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(capacity, BuildCapacity::Busy);
        assert_eq!(waited, Duration::from_secs(12));
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_final_probe_cannot_stretch_the_wait_past_its_window() {
        // First probe answers busy at once; the second starts at 5s and
        // would only answer at 14s, past the 12s window.
        let probes = std::sync::atomic::AtomicUsize::new(0);
        let (capacity, waited) = wait_for_free_build_slot(
            || {
                let n = probes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if n > 0 {
                        tokio::time::sleep(Duration::from_secs(9)).await;
                    }
                    Some(0)
                }
            },
            Duration::from_secs(12),
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(capacity, BuildCapacity::Busy);
        assert_eq!(waited, Duration::from_secs(12));
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_does_not_report_capacity_is_never_waited_on() {
        let (capacity, waited) = wait_for_free_build_slot(
            || async { None },
            Duration::from_secs(300),
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(capacity, BuildCapacity::Unknown);
        assert_eq!(waited, Duration::ZERO);
    }

    #[tokio::test]
    async fn wait_for_build_capacity_reads_the_health_report() {
        let (url, server) = spawn_one_shot_agent(
            "200 OK",
            "application/json",
            br#"{"success":true,"data":{"cpu_percent":1.0,"build_slots_available":0},"error":null}"#,
        )
        .await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();

        let (capacity, _) = remote.wait_for_build_capacity(Duration::ZERO).await;

        assert_eq!(capacity, BuildCapacity::Busy);
        let request = server.await.unwrap();
        assert!(request.starts_with("GET /agent/health "), "{request}");
    }

    #[tokio::test]
    async fn capacity_probe_applies_changed_limits_before_the_next_build() {
        for (reported_cap, free, requested_cap, expected) in [
            (1, 0, 2, BuildCapacity::Free),
            (3, 1, 1, BuildCapacity::Busy),
            (3, 1, 3, BuildCapacity::Free),
        ] {
            let body = serde_json::to_vec(&serde_json::json!({
                "success": true,
                "data": {"build_slots_available": free, "build_concurrency_limit": reported_cap},
                "error": null,
            }))
            .unwrap();
            let (url, server) = spawn_one_shot_agent("200 OK", "application/json", &body).await;
            let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder".into())
                .unwrap()
                .with_build_limits(crate::build_protocol::BuildLimits {
                    concurrency: requested_cap,
                    ..Default::default()
                });
            let (capacity, _) = remote.wait_for_build_capacity(Duration::ZERO).await;
            assert_eq!(
                capacity, expected,
                "reported={reported_cap}, free={free}, requested={requested_cap}"
            );
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn wait_for_build_capacity_treats_an_older_agent_as_unknown() {
        let (url, _server) = spawn_one_shot_agent(
            "200 OK",
            "application/json",
            br#"{"success":true,"data":{"cpu_percent":1.0,"platform":"linux/amd64"},"error":null}"#,
        )
        .await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();

        let (capacity, _) = remote
            .wait_for_build_capacity(Duration::from_secs(60))
            .await;

        assert_eq!(capacity, BuildCapacity::Unknown);
    }

    #[tokio::test]
    async fn inspection_from_an_older_agent_reports_no_image_config() {
        let (url, _server) = spawn_one_shot_agent("200 OK", "application/json", br#"{"id":"sha256:test","architecture":"arm64","os":"linux","platform":"linux/arm64","size_bytes":1,"tags":["app:1"],"created":null,"working_dir":null}"#).await;
        let remote = RemoteNodeDeployer::new(url, "test-token".into(), "builder".into()).unwrap();
        let info = remote.inspect_image("app:1").await.unwrap();
        assert!(
            info.config.is_none(),
            "an agent that does not report the config must read as unknown, not as empty"
        );
    }

    #[tokio::test]
    async fn identity_carries_the_registry_digests_the_node_reports() {
        for (body, digests) in [
            (
                br#"{"id":"sha256:test","architecture":"arm64","os":"linux","platform":"linux/arm64","size_bytes":1,"tags":[],"created":null,"working_dir":null,"repo_digests":["registry.example.test/app@sha256:abc"]}"#.as_slice(),
                vec!["registry.example.test/app@sha256:abc".to_string()],
            ),
            // An agent that predates the field.
            (
                br#"{"id":"sha256:test","architecture":"arm64","os":"linux","platform":"linux/arm64","size_bytes":1,"tags":[],"created":null,"working_dir":null}"#.as_slice(),
                Vec::new(),
            ),
        ] {
            let (url, _server) = spawn_one_shot_agent("200 OK", "application/json", body).await;
            let remote = RemoteNodeDeployer::new(url, "test-token".into(), "worker".into()).unwrap();
            let identity = remote.image_identity("app:1").await.unwrap();
            assert_eq!(identity.id, "sha256:test");
            assert_eq!(identity.repo_digests, digests);
        }
    }

    #[tokio::test]
    async fn inspection_carries_the_image_config_the_node_reports() {
        let (url, _server) = spawn_one_shot_agent("200 OK", "application/json", br#"{"id":"sha256:test","architecture":"arm64","os":"linux","platform":"linux/arm64","size_bytes":1,"tags":["app:1"],"created":null,"working_dir":"/app","config":{"exposed_ports":[8080],"user":"app","env":["A=1"],"entrypoint":["/app/server"]}}"#).await;
        let remote = RemoteNodeDeployer::new(url, "test-token".into(), "builder".into()).unwrap();
        let info = remote.inspect_image("app:1").await.unwrap();
        let config = info.config.expect("reported");
        assert_eq!(config.exposed_ports, vec![8080]);
        assert_eq!(config.user.as_deref(), Some("app"));
        assert_eq!(config.entrypoint, vec!["/app/server".to_string()]);
    }

    #[tokio::test]
    async fn scan_posts_the_expected_image_id_to_the_owning_node() {
        let body = serde_json::to_vec(&ImageScanReport {
            image_id: "sha256:built".into(),
            scanner: "trivy".into(),
            scanner_version: Some("0.58.1".into()),
            database_updated_at: None,
            database_refresh_error: None,
            stale_database: None,
            java_database_updated_at: None,
            findings: Vec::new(),
        })
        .unwrap();
        let body: &'static [u8] = Box::leak(body.into_boxed_slice());
        let (url, server) = spawn_one_shot_agent("200 OK", "application/json", body).await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();

        let report = remote
            .scan_image_vulnerabilities("app:1", Some("sha256:built"))
            .await
            .unwrap()
            .expect("the node scanned");

        assert_eq!(report.scanner_version.as_deref(), Some("0.58.1"));
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /agent/images/scan "), "{request}");
        assert!(request
            .to_lowercase()
            .contains("authorization: bearer node-token"));
        assert!(request.contains(r#""image":"app:1""#), "{request}");
        assert!(
            request.contains(r#""expected_image_id":"sha256:built""#),
            "{request}"
        );
        assert!(
            request.contains(r#""accepts_stale_database":true"#),
            "the node fails a scan made with an old database for a caller that does not say \
             it can record one: {request}"
        );
    }

    /// An agent that predates the endpoint answers with the router's bare
    /// 404: the caller must scan another way, not report a failed scan.
    #[tokio::test]
    async fn scan_against_an_agent_without_the_endpoint_is_not_an_error() {
        let (url, _server) = spawn_one_shot_agent("404 Not Found", "text/plain", b"").await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();

        let outcome = remote.scan_image_vulnerabilities("app:1", None).await;

        assert!(matches!(outcome, Ok(None)), "{outcome:?}");
    }

    /// A node that serves the endpoint but lacks the image is a real answer.
    #[tokio::test]
    async fn scan_of_an_image_the_node_lacks_is_image_not_found() {
        let (url, _server) = spawn_one_shot_agent(
            "404 Not Found",
            "application/problem+json",
            br#"{"title":"Image not found","status":404,"detail":"Image 'app:1' is not present on this node"}"#,
        )
        .await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();

        let error = remote
            .scan_image_vulnerabilities("app:1", None)
            .await
            .expect_err("missing image");

        assert!(matches!(error, BuilderError::ImageNotFound(_)), "{error}");
        assert!(error.to_string().contains("builder-1"), "{error}");
    }

    /// A node that now serves a different image under the tag is refused.
    #[tokio::test]
    async fn scan_identity_conflict_is_an_error_naming_the_node() {
        let (url, _server) = spawn_one_shot_agent(
            "409 Conflict",
            "application/problem+json",
            br#"{"title":"Image identity mismatch","status":409,"detail":"tag names another image"}"#,
        )
        .await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();

        let error = remote
            .scan_image_vulnerabilities("app:1", Some("sha256:built"))
            .await
            .expect_err("identity conflict");

        assert!(matches!(error, BuilderError::Other(_)), "{error}");
        assert!(error.to_string().contains("409"), "{error}");
    }

    /// A node cannot make the control plane buffer or store an arbitrary
    /// number of findings.
    #[tokio::test]
    async fn scan_report_over_the_finding_limit_is_refused() {
        let finding = serde_json::json!({
            "vulnerability_id": "CVE-2000-0001",
            "package_name": "p",
            "installed_version": "1",
            "severity": "LOW",
            "title": "t",
        });
        let body = serde_json::to_vec(&serde_json::json!({
            "image_id": "sha256:built",
            "scanner": "trivy",
            "findings": vec![finding; MAX_SCAN_FINDINGS + 1],
        }))
        .unwrap();
        let body: &'static [u8] = Box::leak(body.into_boxed_slice());
        let (url, _server) = spawn_one_shot_agent("200 OK", "application/json", body).await;
        let remote = RemoteNodeDeployer::new(url, "node-token".into(), "builder-1".into()).unwrap();

        let error = remote
            .scan_image_vulnerabilities("app:1", None)
            .await
            .expect_err("too many findings");

        assert!(
            matches!(error, BuilderError::ResourceLimitExceeded(_)),
            "{error}"
        );
    }

    #[tokio::test]
    async fn export_image_stream_maps_missing_image_to_image_not_found() {
        let (url, _server) = spawn_one_shot_agent(
            "404 Not Found",
            "application/json",
            br#"{"success":false,"data":null,"error":"No such image"}"#,
        )
        .await;
        let deployer =
            RemoteNodeDeployer::new(url, "token".into(), "builder-1".into()).expect("deployer");

        match deployer.export_image_stream("temps-app:abc").await {
            Err(BuilderError::ImageNotFound(message)) => {
                assert!(message.contains("builder-1"), "{message}")
            }
            Err(other) => panic!("expected ImageNotFound, got {other}"),
            Ok(_) => panic!("expected ImageNotFound, got a stream"),
        }
    }

    #[tokio::test]
    async fn worker_build_refusal_quotes_the_agent_reason() {
        let (url, _server) = spawn_one_shot_agent(
            "400 Bad Request",
            "application/json",
            br#"{"success":false,"data":null,"error":"Dockerfile 'Dockerfile' is absent from the uploaded context"}"#,
        )
        .await;
        let deployer =
            RemoteNodeDeployer::new(url, "token".into(), "builder-1".into()).expect("deployer");
        let source = tempfile::tempdir().expect("source");
        std::fs::write(source.path().join("Dockerfile"), "FROM scratch\n").expect("Dockerfile");

        let error = deployer
            .build_image(context_request(source.path(), None))
            .await
            .expect_err("agent refused");

        let message = error.to_string();
        assert!(message.contains("HTTP 400"), "{message}");
        assert!(
            message.contains("absent from the uploaded context"),
            "{message}"
        );
    }

    /// A worker with no free build slot refuses with 503 before building
    /// anything. That is a distinct, typed answer so a caller that can build
    /// elsewhere may, instead of failing the deployment.
    #[tokio::test]
    async fn worker_build_with_no_free_slot_is_a_typed_busy_refusal() {
        let (url, _server) = spawn_one_shot_agent(
            "503 Service Unavailable",
            "application/problem+json",
            br#"{"title":"Image operation unavailable","status":503,"detail":"Builder is busy: no build slot became free within 600s"}"#,
        )
        .await;
        let deployer =
            RemoteNodeDeployer::new(url, "token".into(), "builder-1".into()).expect("deployer");
        let source = tempfile::tempdir().expect("source");
        std::fs::write(source.path().join("Dockerfile"), "FROM scratch\n").expect("Dockerfile");

        let error = deployer
            .build_image(context_request(source.path(), None))
            .await
            .expect_err("agent was busy");

        match error {
            BuilderError::Busy(message) => {
                assert!(message.contains("builder-1"), "{message}");
                assert!(message.contains("Builder is busy"), "{message}");
            }
            other => panic!("expected Busy, got {other}"),
        }
    }

    /// The agent may spend up to 30 minutes admitting a build (the queue wait
    /// is part of that window) and then 30 more building it; the client must
    /// not cut the request off before the worker's own deadlines.
    #[test]
    fn worker_build_request_outlasts_admission_plus_build() {
        let admission_and_build = Duration::from_secs(2 * 30 * 60);
        assert!(IMAGE_BUILD_REQUEST_TIMEOUT > admission_and_build);
    }

    #[test]
    fn test_remote_node_deployer_creation() {
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "test-token".to_string(),
            "worker-1".to_string(),
        );
        assert!(deployer.is_ok());
        let deployer = deployer.unwrap();
        assert_eq!(deployer.node_name(), "worker-1");
        assert_eq!(deployer.agent_url(), "https://10.100.0.2:3100");
    }

    #[test]
    fn test_remote_node_deployer_accessors() {
        let deployer = RemoteNodeDeployer::new(
            "https://worker-3.internal:3100".to_string(),
            "secret-token".to_string(),
            "worker-3".to_string(),
        )
        .unwrap();
        assert_eq!(deployer.node_name(), "worker-3");
        assert_eq!(deployer.agent_url(), "https://worker-3.internal:3100");
    }

    #[tokio::test]
    async fn remove_container_maps_agent_not_found_to_typed_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock agent");
        let address = listener.local_addr().expect("mock agent address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await.expect("read request");
            let body = r#"{"success":false,"data":null,"error":"container missing"}"#;
            let response = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        });

        let deployer = RemoteNodeDeployer::new(
            format!("http://{address}"),
            "test-token".to_string(),
            "worker-test".to_string(),
        )
        .expect("create remote deployer");
        let result = deployer.remove_container("already-gone").await;
        assert!(matches!(result, Err(DeployerError::ContainerNotFound(_))));
        server.await.expect("mock agent task");
    }

    /// Answer one request with `status_line` and `body`, handing the raw
    /// request back once it has been answered.
    async fn one_shot_agent(
        status_line: &'static str,
        body: &'static str,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock agent");
        let address = listener.local_addr().expect("mock agent address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            // One read may return only part of the request: read the head,
            // then exactly the body its Content-Length announces.
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let head_end = loop {
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break end + 4;
                }
                let read = stream.read(&mut buffer).await.expect("read request head");
                assert!(read > 0, "connection closed before the request head ended");
                request.extend_from_slice(&buffer[..read]);
            };
            let head = String::from_utf8_lossy(&request[..head_end]).to_ascii_lowercase();
            let body_len = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() < head_end + body_len {
                let read = stream.read(&mut buffer).await.expect("read request body");
                assert!(read > 0, "connection closed before the request body ended");
                request.extend_from_slice(&buffer[..read]);
            }
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            String::from_utf8_lossy(&request).into_owned()
        });
        (address, server)
    }

    fn test_remote(address: std::net::SocketAddr) -> RemoteNodeDeployer {
        RemoteNodeDeployer::new(
            format!("http://{address}"),
            "test-token".to_string(),
            "worker-test".to_string(),
        )
        .expect("create remote deployer")
    }

    #[tokio::test]
    async fn remove_unused_images_posts_the_batch_and_returns_the_agents_outcomes() {
        let (address, server) = one_shot_agent(
            "200 OK",
            r#"{"success":true,"data":[{"reference":"app-1:latest","status":"removed","image_id":"sha256:aa"},{"reference":"app-2:latest","status":"absent"}],"error":null}"#,
        )
        .await;
        let outcomes = test_remote(address)
            .remove_unused_images(&[
                crate::ImageRemovalRequest::new("app-1:latest", Some("sha256:aa".to_string())),
                crate::ImageRemovalRequest::new("app-2:latest", None),
            ])
            .await
            .expect("outcomes from the agent");
        let request = server.await.expect("mock agent task");

        assert!(
            request.starts_with("POST /agent/images/remove "),
            "{request}"
        );
        assert!(
            request.contains(r#""expected_image_id":"sha256:aa""#),
            "{request}"
        );
        assert!(outcomes[0].status.is_removed());
        assert_eq!(outcomes[1].status, crate::ImageRemovalStatus::Absent);
    }

    #[tokio::test]
    async fn list_owned_images_asks_for_this_owner_and_returns_the_listing() {
        let (address, server) = one_shot_agent(
            "200 OK",
            r#"{"success":true,"data":{"images":[{"image_id":"sha256:aa","tags":["app-1:latest"],"labels":{"sh.temps.image.project_id":"7"},"created":10,"in_use_by":"c0ffee"}],"unlisted":2},"error":null}"#,
        )
        .await;
        let listed = test_remote(address)
            .list_owned_images(
                "install-a.marker-b",
                7,
                Some(&crate::ListCursor {
                    created: 9,
                    image_id: "sha256:99".to_string(),
                }),
            )
            .await
            .expect("the agent's listing");
        let request = server.await.expect("mock agent task");

        assert!(
            request.starts_with("POST /agent/images/owned "),
            "{request}"
        );
        assert!(
            request.contains(r#""owner":"install-a.marker-b""#),
            "{request}"
        );
        assert!(request.contains(r#""project_id":7"#), "{request}");
        assert!(
            request.contains(r#""after":{"created":9,"image_id":"sha256:99"}"#),
            "{request}"
        );
        assert_eq!(listed.unlisted, 2);
        assert_eq!(listed.images[0].in_use_by.as_deref(), Some("c0ffee"));
    }

    #[tokio::test]
    async fn names_of_uploads_are_asked_for_and_removed_through_the_agent() {
        let (address, server) = one_shot_agent(
            "200 OK",
            r#"{"success":true,"data":[{"image_id":"sha256:aa","names":["app:1"]}],"error":null}"#,
        )
        .await;
        let images = test_remote(address)
            .names_of_uploads(&["sha256:aa".to_string()])
            .await
            .expect("the agent's images");
        let request = server.await.expect("mock agent task");
        assert!(
            request.starts_with("POST /agent/images/names "),
            "{request}"
        );
        assert!(
            request.contains(r#"{"image_ids":["sha256:aa"]}"#),
            "{request}"
        );
        assert_eq!(images[0].names, ["app:1"]);

        let name = crate::ImageName {
            name: "app:1".to_string(),
            image_id: "sha256:aa".to_string(),
            deployments: Vec::new(),
        };
        let (address, server) = one_shot_agent(
            "200 OK",
            r#"{"success":true,"data":[{"status":"in_use","container":"web"}],"error":null}"#,
        )
        .await;
        let answers = test_remote(address)
            .remove_image_names(std::slice::from_ref(&name))
            .await
            .expect("the agent's answers");
        let request = server.await.expect("mock agent task");
        assert!(
            request.starts_with("POST /agent/images/names/remove "),
            "{request}"
        );
        assert!(
            request.contains(r#"{"names":[{"name":"app:1","image_id":"sha256:aa"}]}"#),
            "{request}"
        );
        assert_eq!(
            answers,
            [crate::NameRemoval::InUse {
                container: "web".to_string()
            }]
        );

        // An answer that does not say what happened to every name is none.
        let (address, server) =
            one_shot_agent("200 OK", r#"{"success":true,"data":[],"error":null}"#).await;
        let short = test_remote(address).remove_image_names(&[name]).await;
        server.abort();
        assert!(
            matches!(short, Err(DeployerError::ImageRemoval { .. })),
            "{short:?}"
        );
    }

    /// A node cannot make the control plane buffer an arbitrary answer.
    #[tokio::test]
    async fn an_oversized_agent_answer_is_refused_before_it_is_parsed() {
        let huge: &'static str = Box::leak(
            format!(
                r#"{{"success":true,"data":[{{"reference":"{}","status":"absent"}}],"error":null}}"#,
                "x".repeat(MAX_REMOVE_IMAGES_RESPONSE_BYTES + 1)
            )
            .into_boxed_str(),
        );
        let (address, server) = one_shot_agent("200 OK", huge).await;
        let result = test_remote(address)
            .remove_unused_images(&[crate::ImageRemovalRequest::new("app-1:latest", None)])
            .await;
        server.abort();
        assert!(
            matches!(result, Err(DeployerError::ImageRemoval { .. })),
            "{result:?}"
        );
    }

    /// An agent from before the endpoint answers with the router's bare 404:
    /// a typed error that says to upgrade, not a JSON parse failure.
    #[tokio::test]
    async fn remove_unused_images_on_an_older_agent_says_to_upgrade_it() {
        let (address, server) = one_shot_agent("404 Not Found", "").await;
        let result = test_remote(address)
            .remove_unused_images(&[crate::ImageRemovalRequest::new("app-1:latest", None)])
            .await;
        server.await.expect("mock agent task");

        match result {
            Err(DeployerError::ImageRemoval { location, reason }) => {
                assert_eq!(location, "node worker-test");
                assert!(reason.contains("upgrade the worker agent"), "{reason}");
            }
            other => panic!("expected an image removal error, got {other:?}"),
        }
    }

    /// Answer one request on a local port with `status_line` and a failed
    /// agent envelope, and return the agent's address.
    async fn one_shot_agent_failure(
        status_line: &'static str,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock agent");
        let address = listener.local_addr().expect("mock agent address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await.expect("read request");
            let body = r#"{"success":false,"data":null,"error":"scripted failure"}"#;
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        });
        (address, server)
    }

    /// #1806: a superseded replica on a worker gets the project's stop
    /// timeout, carried in the stop request's body.
    #[tokio::test]
    async fn graceful_stop_sends_the_grace_period_to_the_worker() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock agent");
        let address = listener.local_addr().expect("mock agent address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 2048];
            while !String::from_utf8_lossy(&request).contains("grace_seconds") {
                let read = stream.read(&mut buffer).await.expect("read request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let body = r#"{"success":true,"data":"stopped","error":null}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            String::from_utf8_lossy(&request).to_string()
        });
        let deployer = RemoteNodeDeployer::new(
            format!("http://{address}"),
            "test-token".to_string(),
            "worker-test".to_string(),
        )
        .expect("create remote deployer");

        deployer
            .stop_container_with_grace("old-replica", Duration::from_secs(90))
            .await
            .expect("stop succeeds");

        let request = server.await.expect("mock agent task");
        assert!(
            request.starts_with("POST /agent/containers/old-replica/stop"),
            "{request}"
        );
        assert!(request.contains(r#"{"grace_seconds":90}"#), "{request}");
    }

    #[test]
    fn an_empty_stop_body_from_an_older_control_plane_still_parses() {
        let request: crate::StopContainerRequest =
            serde_json::from_str("{}").expect("empty body parses");
        assert_eq!(request.grace_seconds, None);
    }

    #[tokio::test]
    async fn stop_container_maps_agent_not_found_to_typed_error() {
        let (address, server) = one_shot_agent_failure("404 Not Found").await;
        let deployer = RemoteNodeDeployer::new(
            format!("http://{address}"),
            "test-token".to_string(),
            "worker-test".to_string(),
        )
        .expect("create remote deployer");
        let result = deployer.stop_container("already-gone").await;
        match result {
            Err(DeployerError::ContainerNotFound(message)) => {
                assert!(message.contains("already-gone"), "{message}");
                assert!(message.contains("worker-test"), "{message}");
            }
            other => panic!("expected ContainerNotFound, got {other:?}"),
        }
        server.await.expect("mock agent task");
    }

    /// Anything but a 404 may mean the container is still running, and must
    /// not read as "it is gone".
    #[tokio::test]
    async fn stop_container_keeps_agent_failure_distinct_from_not_found() {
        let (address, server) = one_shot_agent_failure("500 Internal Server Error").await;
        let deployer = RemoteNodeDeployer::new(
            format!("http://{address}"),
            "test-token".to_string(),
            "worker-test".to_string(),
        )
        .expect("create remote deployer");
        let result = deployer.stop_container("still-running").await;
        assert!(
            matches!(result, Err(DeployerError::DeploymentFailed(_))),
            "{result:?}"
        );
        server.await.expect("mock agent task");
    }

    #[tokio::test]
    async fn get_container_info_maps_agent_not_found_to_typed_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock agent");
        let address = listener.local_addr().expect("mock agent address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await.expect("read request");
            let body = r#"{"success":false,"data":null,"error":"container missing"}"#;
            let response = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        });

        let deployer = RemoteNodeDeployer::new(
            format!("http://{address}"),
            "test-token".to_string(),
            "worker-test".to_string(),
        )
        .expect("create remote deployer");
        let result = deployer.get_container_info("already-gone").await;
        assert!(matches!(result, Err(DeployerError::ContainerNotFound(_))));
        server.await.expect("mock agent task");
    }

    /// Live **REAL DEPLOYMENT** over mTLS: drives the production
    /// `RemoteNodeDeployer::deploy_container` to actually create + start a
    /// container on the worker's Docker through the mutual-TLS channel — the
    /// genuine end-to-end deploy path, not just a control-plane round-trip.
    /// Gated on `TEMPS_MTLS_DEPLOY_IMAGE` (the image, which MUST already be
    /// present in the worker's Docker, e.g. pre-pulled) plus the same
    /// `TEMPS_MTLS_*` connection env. Run inside a cluster container.
    #[tokio::test]
    async fn test_mtls_real_deploy_live() {
        let image = match std::env::var("TEMPS_MTLS_DEPLOY_IMAGE") {
            Ok(i) => i,
            Err(_) => {
                eprintln!("TEMPS_MTLS_DEPLOY_IMAGE not set — skipping real mTLS deploy test");
                return;
            }
        };
        let (url, token, cert, key, ca) = match (
            std::env::var("TEMPS_MTLS_AGENT_URL"),
            std::env::var("TEMPS_MTLS_TOKEN"),
            std::env::var("TEMPS_MTLS_CERT"),
            std::env::var("TEMPS_MTLS_KEY"),
            std::env::var("TEMPS_MTLS_CA"),
        ) {
            (Ok(u), Ok(t), Ok(c), Ok(k), Ok(a)) => (u, t, c, k, a),
            _ => {
                eprintln!("TEMPS_MTLS_* not set — skipping real mTLS deploy test");
                return;
            }
        };
        let cert_pem = std::fs::read_to_string(&cert).expect("read client cert PEM");
        let key_pem = std::fs::read_to_string(&key).expect("read client key PEM");
        let ca_pem = std::fs::read_to_string(&ca).expect("read cluster CA PEM");
        let identity = format!("{}\n{}", cert_pem.trim(), key_pem.trim());

        let deployer = RemoteNodeDeployer::new_mtls(
            url.clone(),
            token,
            "mtls-deploy-probe".to_string(),
            &identity,
            &ca_pem,
        )
        .expect("build mTLS deployer");

        // Deployed containers run with cap_drop:ALL + no-new-privileges, so the
        // probe image must be unprivileged-friendly (no startup chown, high
        // port). Port + command are env-configurable to fit such an image.
        let container_port: u16 = std::env::var("TEMPS_MTLS_DEPLOY_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(80);
        let command = std::env::var("TEMPS_MTLS_DEPLOY_CMD")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.split(' ').map(|x| x.to_string()).collect::<Vec<_>>());

        let name = "mtls-deploy-probe".to_string();
        let req = DeployRequest {
            image_name: image.clone(),
            container_name: name.clone(),
            environment_vars: std::collections::HashMap::new(),
            secrets: std::collections::HashMap::new(),
            port_mappings: vec![crate::PortMapping {
                host_port: 18080,
                container_port,
                protocol: crate::Protocol::Tcp,
                host_ip: None,
            }],
            network_name: None,
            extra_networks: Vec::new(),
            resource_limits: crate::ResourceLimits::default(),
            restart_policy: crate::RestartPolicy::Never,
            log_path: std::path::PathBuf::from("/tmp/mtls-deploy-probe.log"),
            command,
            entrypoint: None,
            log_config: None,
            labels: std::collections::HashMap::new(),
            project_slug: None,
            control_plane_grants_socket: false,
            allowed_capabilities: Vec::new(),
            read_only_root: None,
            cluster_dns_hosts: Vec::new(),
        };

        let result = deployer
            .deploy_container(req)
            .await
            .expect("deploy_container over mTLS must succeed");
        eprintln!(
            "✓ REAL deploy over mTLS: image={} container_id={} status={:?} host_port={}",
            image, result.container_id, result.status, result.host_port
        );
        assert!(
            !result.container_id.is_empty(),
            "expected a real container id"
        );
    }

    /// Live end-to-end check of the control-plane reqwest+rustls **mutual TLS**
    /// client against a real agent serving mTLS (ADR-020 WS-2.1). Unlike the
    /// curl-based `verify-mtls.sh` harness (which proves the *agent* side), this
    /// drives the exact production client path — `new_mtls` loading a CA-signed
    /// client identity, pinning the cluster CA, completing the rustls handshake,
    /// and round-tripping an authenticated request. Skips gracefully unless the
    /// `TEMPS_MTLS_*` env is set (so normal `cargo test` runs are unaffected);
    /// run it inside a cluster container that can reach the agent. A client cert
    /// SAN is irrelevant here (client certs aren't hostname-checked), so any
    /// CA-signed leaf faithfully stands in for the control plane's identity.
    #[tokio::test]
    async fn test_mtls_deploy_channel_live() {
        let (url, token, cert, key, ca) = match (
            std::env::var("TEMPS_MTLS_AGENT_URL"),
            std::env::var("TEMPS_MTLS_TOKEN"),
            std::env::var("TEMPS_MTLS_CERT"),
            std::env::var("TEMPS_MTLS_KEY"),
            std::env::var("TEMPS_MTLS_CA"),
        ) {
            (Ok(u), Ok(t), Ok(c), Ok(k), Ok(a)) => (u, t, c, k, a),
            _ => {
                eprintln!("TEMPS_MTLS_* not set — skipping live mTLS deploy-channel test");
                return;
            }
        };

        let cert_pem = std::fs::read_to_string(&cert).expect("read client cert PEM");
        let key_pem = std::fs::read_to_string(&key).expect("read client key PEM");
        let ca_pem = std::fs::read_to_string(&ca).expect("read cluster CA PEM");
        // reqwest's PEM Identity wants the cert chain followed by the key — the
        // same layout `cluster_ca::cp_client_identity` produces in production.
        let identity = format!("{}\n{}", cert_pem.trim(), key_pem.trim());

        let deployer = RemoteNodeDeployer::new_mtls(
            url.clone(),
            token,
            "mtls-live-test".to_string(),
            &identity,
            &ca_pem,
        )
        .expect("build mTLS deployer");

        // A lightweight authenticated read that fully round-trips the mutual-TLS
        // channel: TLS handshake (server cert validated against the pinned CA +
        // our client cert presented), bearer auth, JSON response.
        let containers = deployer
            .list_containers()
            .await
            .expect("list_containers over mTLS must succeed");
        eprintln!(
            "✓ mTLS deploy channel live: agent {} returned {} container(s)",
            url,
            containers.len()
        );
    }

    #[tokio::test]
    async fn test_pause_container_not_supported() {
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "token".to_string(),
            "worker-1".to_string(),
        )
        .unwrap();
        let result = deployer.pause_container("test-container").await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), DeployerError::Other(_)));
    }

    #[tokio::test]
    async fn test_resume_container_not_supported() {
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "token".to_string(),
            "worker-1".to_string(),
        )
        .unwrap();
        let result = deployer.resume_container("test-container").await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), DeployerError::Other(_)));
    }

    #[tokio::test]
    async fn test_get_container_stats_returns_network_error_for_unreachable_agent() {
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "token".to_string(),
            "worker-1".to_string(),
        )
        .unwrap();
        let result = deployer.get_container_stats("test-container").await;
        // Stats now hit the real `/agent/containers/{id}/stats` endpoint.
        // With an unreachable address the call must surface a network error
        // (used to be a hard-coded "not supported" before the endpoint
        // existed).
        assert!(matches!(
            result.unwrap_err(),
            DeployerError::NetworkError(_)
        ));
    }

    #[tokio::test]
    async fn test_list_containers_not_supported() {
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "token".to_string(),
            "worker-1".to_string(),
        )
        .unwrap();
        let result = deployer.list_containers().await;
        assert!(result.is_err());
    }

    /// A refused build argument is refused before the deployer contacts the
    /// worker at all (the agent address here is unroutable).
    #[tokio::test]
    async fn test_worker_build_refuses_invalid_build_argument_before_upload() {
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "token".to_string(),
            "worker-1".to_string(),
        )
        .unwrap();
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("Dockerfile"),
            "FROM scratch\nARG BUILDKIT_INLINE_CACHE\n",
        )
        .unwrap();
        let result = deployer
            .build_image(BuildRequest {
                pull_base_images: false,
                labels: Default::default(),
                registry_credentials: Default::default(),
                build_secrets: Default::default(),
                cache_from: Vec::new(),
                image_name: "test:latest".to_string(),
                context_path: source.path().to_path_buf(),
                dockerfile_path: None,
                build_args: std::collections::HashMap::from([(
                    "BUILDKIT_INLINE_CACHE".into(),
                    "1".into(),
                )]),
                build_args_buildkit: std::collections::HashMap::new(),
                platform: None,
                log_path: source.path().join("build.log"),
            })
            .await;
        assert!(matches!(result, Err(BuilderError::InvalidContext(_))));
    }

    /// Secret values never leave the control plane: a request carrying them
    /// is refused before the deployer contacts the worker at all.
    #[tokio::test]
    async fn test_worker_build_refuses_build_secrets_before_upload() {
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "token".to_string(),
            "worker-1".to_string(),
        )
        .unwrap();
        let source = tempfile::tempdir().unwrap();
        let result = deployer
            .build_image(BuildRequest {
                pull_base_images: false,
                labels: Default::default(),
                registry_credentials: Default::default(),
                build_secrets: crate::BuildSecrets::new(
                    [("API_KEY".to_string(), "secret-value-1725".to_string())].into(),
                ),
                cache_from: Vec::new(),
                image_name: "test:latest".to_string(),
                context_path: source.path().to_path_buf(),
                dockerfile_path: None,
                build_args: std::collections::HashMap::new(),
                build_args_buildkit: std::collections::HashMap::new(),
                platform: None,
                log_path: source.path().join("build.log"),
            })
            .await;
        let Err(error) = result else {
            panic!("a worker must not accept build secrets");
        };
        let message = error.to_string();
        assert!(message.contains("worker-1"), "{message}");
        assert!(!message.contains("secret-value-1725"), "{message}");
    }

    #[tokio::test]
    async fn test_import_image_missing_file_returns_error() {
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "token".to_string(),
            "worker-1".to_string(),
        )
        .unwrap();
        let result = deployer
            .import_image(PathBuf::from("/tmp/nonexistent-image.tar"), "test:latest")
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_save_image_not_supported() {
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "token".to_string(),
            "worker-1".to_string(),
        )
        .unwrap();
        let result = deployer
            .save_image("test:latest", Path::new("/tmp/out.tar"))
            .await;
        assert!(result.is_err());
    }

    #[test]
    fn test_get_native_platform() {
        // No platform known yet: fall back to the control plane's own, which
        // is what the historical hardcoded value effectively assumed.
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "token".to_string(),
            "worker-1".to_string(),
        )
        .unwrap();
        assert_eq!(
            deployer.get_native_platform(),
            crate::platform::native_platform()
        );
        assert_eq!(deployer.platform(), None);
    }

    /// The whole point of the change: a node's platform must be reported
    /// truthfully, not assumed to be the control plane's.
    #[test]
    fn test_with_platform_reports_the_nodes_architecture() {
        let deployer = RemoteNodeDeployer::new(
            "https://10.100.0.2:3100".to_string(),
            "token".to_string(),
            "worker-arm".to_string(),
        )
        .unwrap()
        .with_platform(Some("linux/arm64".to_string()));

        assert_eq!(deployer.get_native_platform(), "linux/arm64");
        assert_eq!(deployer.platform().as_deref(), Some("linux/arm64"));
    }

    #[test]
    fn test_with_platform_canonicalizes_and_ignores_blanks() {
        let make = |platform: Option<&str>| {
            RemoteNodeDeployer::new(
                "https://10.100.0.2:3100".to_string(),
                "token".to_string(),
                "worker-1".to_string(),
            )
            .unwrap()
            .with_platform(platform.map(|p| p.to_string()))
        };

        // Docker's kernel spelling is normalized to the OCI one.
        assert_eq!(
            make(Some("linux/aarch64")).platform().as_deref(),
            Some("linux/arm64")
        );
        // Blank/whitespace means "unknown", not a platform named "".
        assert_eq!(make(Some("   ")).platform(), None);
        assert_eq!(make(None).platform(), None);
    }

    /// Spawn a throwaway HTTP server that answers `GET /agent/health` like a
    /// real agent would. Returns its base URL.
    ///
    /// Hand-rolled rather than pulled from a framework: this crate has no HTTP
    /// server dependency and one canned response doesn't justify adding one.
    async fn spawn_fake_agent(body: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = body.to_string();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    // Read (and discard) the request head; we only ever serve
                    // one route.
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        format!("http://{}", addr)
    }

    /// A fake agent like [`spawn_fake_agent`] that serves mutual TLS with a
    /// leaf the cluster CA issued for `sans`, requiring a client certificate
    /// from the same CA, as the real agent does. Listens on loopback, which
    /// the leaf does not name -- the stand-in for a node's mesh address.
    async fn spawn_fake_mtls_agent(
        ca: &temps_core::node_pki::ClusterCa,
        sans: &[String],
        body: &'static str,
    ) -> std::net::SocketAddr {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use std::sync::Arc;

        let csr = temps_core::node_pki::generate_node_keypair_csr("worker", sans).unwrap();
        let leaf =
            temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, sans)
                .unwrap();
        let provider = temps_core::tls_provider::crypto_provider();
        let chain = CertificateDer::pem_slice_iter(leaf.cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_slice(csr.key_pem.as_bytes()).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        for root in CertificateDer::pem_slice_iter(ca.cert_pem.as_bytes()) {
            roots.add(root.unwrap()).unwrap();
        }
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            provider.clone(),
        )
        .build()
        .unwrap();
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain, key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let Ok(mut stream) = acceptor.accept(socket).await else {
                        return;
                    };
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }

    const FAKE_HEALTH: &str = r#"{"success":true,"data":{"cpu_percent":1.0,"memory_used_bytes":1,"memory_total_bytes":2,"disk_used_bytes":1,"disk_total_bytes":2,"running_containers":0,"platform":"linux/amd64"},"error":null}"#;

    /// The control plane's client identity, as `cluster_ca::cp_client_identity`
    /// builds it.
    fn control_plane_identity(ca: &temps_core::node_pki::ClusterCa) -> String {
        let csr =
            temps_core::node_pki::generate_node_keypair_csr("temps-control-plane", &[]).unwrap();
        let signed =
            temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &[])
                .unwrap();
        format!("{}\n{}", signed.cert_pem, csr.key_pem)
    }

    #[tokio::test]
    async fn an_agent_dialed_on_another_address_is_verified_for_its_registered_host() {
        let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
        let identity = control_plane_identity(&ca);
        let registered = "203.0.113.10".to_string();
        let addr = spawn_fake_mtls_agent(&ca, std::slice::from_ref(&registered), FAKE_HEALTH).await;
        let endpoint = |server_name: Option<&str>| temps_core::node_address::NodeAgentEndpoint {
            dial_url: format!("https://{addr}"),
            server_name: server_name.map(str::to_owned),
        };
        let deployer = |endpoint| {
            RemoteNodeDeployer::new_mtls_at(
                &endpoint,
                "token".into(),
                "worker".into(),
                &identity,
                &ca.cert_pem,
            )
            .unwrap()
        };

        let via_mesh = deployer(endpoint(Some(&registered)));
        assert_eq!(via_mesh.agent_url(), format!("https://{addr}"));
        assert_eq!(
            via_mesh.refresh_platform().await.as_deref(),
            Some("linux/amd64"),
            "the dialed address differs from the leaf's, the registered host verifies"
        );

        // Another node's address does not verify, and neither does the dialed
        // address itself (a direct call, verified for 127.0.0.1).
        assert_eq!(
            deployer(endpoint(Some("198.51.100.20")))
                .refresh_platform()
                .await,
            None
        );
        assert_eq!(deployer(endpoint(None)).refresh_platform().await, None);
    }

    #[tokio::test]
    async fn test_refresh_platform_reads_agent_health() {
        // A node that never reported its architecture at registration time —
        // the pre-multi-arch agent case — can still be identified by asking it.
        let url = spawn_fake_agent(
            r#"{"success":true,"data":{"cpu_percent":1.0,"memory_used_bytes":1,"memory_total_bytes":2,"disk_used_bytes":1,"disk_total_bytes":2,"running_containers":0,"platform":"linux/aarch64"},"error":null}"#,
        )
        .await;

        let deployer =
            RemoteNodeDeployer::new(url, "token".to_string(), "worker-arm".to_string()).unwrap();

        assert_eq!(
            deployer.refresh_platform().await.as_deref(),
            Some("linux/arm64")
        );
        // Cached afterwards, so the deploy path pays at most one round-trip.
        assert_eq!(deployer.platform().as_deref(), Some("linux/arm64"));
        assert_eq!(deployer.get_native_platform(), "linux/arm64");
    }

    #[tokio::test]
    async fn test_refresh_platform_returns_none_when_agent_omits_it() {
        // An agent too old to report a platform must leave us with `None` —
        // "unknown" — never a guess that would silently pass a compatibility
        // check.
        let url = spawn_fake_agent(
            r#"{"success":true,"data":{"cpu_percent":1.0,"memory_used_bytes":1,"memory_total_bytes":2,"disk_used_bytes":1,"disk_total_bytes":2,"running_containers":0,"platform":""},"error":null}"#,
        )
        .await;

        let deployer =
            RemoteNodeDeployer::new(url, "token".to_string(), "legacy-worker".to_string()).unwrap();

        assert_eq!(deployer.refresh_platform().await, None);
        assert_eq!(deployer.platform(), None);
    }

    #[tokio::test]
    async fn test_refresh_platform_returns_none_when_agent_unreachable() {
        let deployer = RemoteNodeDeployer::new(
            "http://127.0.0.1:1".to_string(),
            "token".to_string(),
            "dead-worker".to_string(),
        )
        .unwrap();

        assert_eq!(deployer.refresh_platform().await, None);
    }

    #[tokio::test]
    async fn test_with_platform_wins_over_agent_query() {
        // When the node row already carries the architecture we must not spend
        // a round-trip; point the deployer at a server that would answer with
        // a different value and verify it is never consulted.
        let url = spawn_fake_agent(
            r#"{"success":true,"data":{"cpu_percent":1.0,"memory_used_bytes":1,"memory_total_bytes":2,"disk_used_bytes":1,"disk_total_bytes":2,"running_containers":0,"platform":"linux/amd64"},"error":null}"#,
        )
        .await;

        let deployer = RemoteNodeDeployer::new(url, "token".to_string(), "worker-arm".to_string())
            .unwrap()
            .with_platform(Some("linux/arm64".to_string()));

        assert_eq!(
            deployer.refresh_platform().await.as_deref(),
            Some("linux/arm64")
        );
    }

    /// A node's private key and how a client seals to it.
    fn test_node_key() -> (String, temps_core::sealed_request::NodeSealing) {
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        (
            private,
            temps_core::sealed_request::NodeSealing::Key(public),
        )
    }

    fn startup_request(entrypoint: Option<Vec<String>>) -> DeployRequest {
        DeployRequest {
            image_name: "example:test".into(),
            container_name: "startup-test".into(),
            environment_vars: Default::default(),
            secrets: Default::default(),
            port_mappings: vec![],
            network_name: None,
            extra_networks: vec![],
            resource_limits: Default::default(),
            restart_policy: Default::default(),
            log_path: PathBuf::from("/tmp/startup-test.log"),
            command: None,
            entrypoint,
            log_config: None,
            labels: Default::default(),
            project_slug: None,
            control_plane_grants_socket: false,
            allowed_capabilities: Vec::new(),
            read_only_root: None,
            cluster_dns_hosts: Vec::new(),
        }
    }

    #[tokio::test]
    async fn entrypoint_overrides_use_versioned_worker_deployment_route() {
        for entrypoint in [None, Some(vec![]), Some(vec!["/custom-entrypoint".into()])] {
            let (url, server) = spawn_one_shot_agent("200 OK", "application/json",
                br#"{"success":true,"data":{"container_id":"test-id","container_name":"startup-test","container_port":8080,"host_port":30000,"status":"Running"},"error":null}"#).await;
            let (private, sealing) = test_node_key();
            let deployer = RemoteNodeDeployer::new(url, "token".into(), "worker".into())
                .unwrap()
                .with_sealing(sealing);
            let request = startup_request(entrypoint.clone());
            deployer.deploy_container(request).await.unwrap();
            let wire = server.await.unwrap();
            let path = if entrypoint.is_some() {
                "/agent/v2/containers/deploy"
            } else {
                "/agent/containers/deploy"
            };
            assert!(
                wire.starts_with(&format!("POST {path} HTTP/1.1")),
                "wrong deployment protocol"
            );
            let sealed = wire.split("\r\n\r\n").nth(1).unwrap();
            let opened =
                temps_core::sealed_request::open_request(&private, path, sealed.as_bytes())
                    .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&opened).unwrap();
            assert_eq!(body["entrypoint"], serde_json::json!(entrypoint));
        }
    }

    #[tokio::test]
    async fn a_read_only_root_goes_only_to_a_worker_that_applies_it() {
        let mut request = startup_request(Some(vec!["/custom-entrypoint".into()]));
        request.read_only_root = temps_workload::ReadOnlyRoot::parse(&["/data"]).ok();

        let (url, server) = spawn_one_shot_agent("200 OK", "application/json",
            br#"{"success":true,"data":{"container_id":"test-id","container_name":"startup-test","container_port":8080,"host_port":30000,"status":"Running"},"error":null}"#).await;
        let (private, sealing) = test_node_key();
        RemoteNodeDeployer::new(url, "token".into(), "worker".into())
            .unwrap()
            .with_sealing(sealing)
            .deploy_container(request.clone())
            .await
            .unwrap();
        let wire = server.await.unwrap();
        let path = "/agent/v3/containers/deploy";
        assert!(wire.starts_with(&format!("POST {path} HTTP/1.1")), "{wire}");
        let sealed = wire.split("\r\n\r\n").nth(1).unwrap();
        let opened =
            temps_core::sealed_request::open_request(&private, path, sealed.as_bytes()).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&opened).unwrap();
        assert_eq!(body["read_only_root"], serde_json::json!(["/data"]));
        assert_eq!(
            body["entrypoint"],
            serde_json::json!(["/custom-entrypoint"])
        );

        // An older worker has no such route: refused, never started writable.
        let (url, _server) = spawn_one_shot_agent("404 Not Found", "text/plain", b"").await;
        let error = RemoteNodeDeployer::new(url, "token".into(), "legacy-worker".into())
            .unwrap()
            .with_sealing(test_node_key().1)
            .deploy_container(request)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("legacy-worker does not support a read-only root filesystem"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn entrypoint_overrides_require_upgrading_legacy_workers() {
        for entrypoint in [vec![], vec!["/custom-entrypoint".into()]] {
            let (url, server) = spawn_one_shot_agent("404 Not Found", "text/plain", b"").await;
            let deployer = RemoteNodeDeployer::new(url, "token".into(), "legacy-worker".into())
                .unwrap()
                .with_sealing(test_node_key().1);
            let error = deployer
                .deploy_container(startup_request(Some(entrypoint)))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("upgrade"), "{error}");
            assert!(error.to_string().contains("legacy-worker"), "{error}");
            assert!(server
                .await
                .unwrap()
                .starts_with("POST /agent/v2/containers/deploy "));
        }
    }

    #[tokio::test]
    async fn test_deploy_container_unreachable_returns_network_error() {
        let deployer = RemoteNodeDeployer::new(
            "https://192.0.2.1:3100".to_string(), // Non-routable address
            "token".to_string(),
            "test-node".to_string(),
        )
        .unwrap()
        .with_sealing(test_node_key().1);

        let request = DeployRequest {
            image_name: "nginx:latest".to_string(),
            container_name: "test-container".to_string(),
            environment_vars: std::collections::HashMap::new(),
            secrets: std::collections::HashMap::new(),
            port_mappings: vec![],
            network_name: None,
            extra_networks: Vec::new(),
            resource_limits: crate::ResourceLimits::default(),
            restart_policy: crate::RestartPolicy::default(),
            log_path: PathBuf::from("/tmp/deploy.log"),
            command: None,
            entrypoint: None,
            log_config: None,
            labels: std::collections::HashMap::new(),
            project_slug: None,
            control_plane_grants_socket: false,
            allowed_capabilities: Vec::new(),
            read_only_root: None,
            cluster_dns_hosts: Vec::new(),
        };

        let result = deployer.deploy_container(request).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            DeployerError::NetworkError(msg) => {
                assert!(
                    msg.contains("test-node"),
                    "Error should mention node name: {}",
                    msg
                );
            }
            other => panic!("Expected NetworkError, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn pull_image_from_registry_returns_image_id_on_success() {
        let url = spawn_fake_agent(
            r#"{"success":true,"data":{"image_id":"sha256:abc123","digest":"sha256:def456"},"error":null}"#,
        )
        .await;

        let deployer =
            RemoteNodeDeployer::new(url, "token".to_string(), "worker-1".to_string()).unwrap();

        let pulled = deployer
            .pull_image_from_registry("ghcr.io/acme/app:v1", None)
            .await
            .expect("pull should succeed against a mock agent reporting success");

        assert_eq!(pulled.image_id, "sha256:abc123");
        assert_eq!(pulled.digest.as_deref(), Some("sha256:def456"));
    }

    /// Serves one pull with success and returns the raw request it received.
    async fn capture_one_pull_request() -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock agent");
        let address = listener.local_addr().expect("mock agent address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut request = Vec::new();
            let mut buf = [0_u8; 4096];
            loop {
                let read = stream.read(&mut buf).await.expect("read request");
                request.extend_from_slice(&buf[..read]);
                let text = String::from_utf8_lossy(&request).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
                if read == 0 {
                    break;
                }
            }
            let body = r#"{"success":true,"data":{"image_id":"sha256:abc123","digest":null},"error":null}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            String::from_utf8_lossy(&request).to_string()
        });
        (format!("http://{address}"), server)
    }

    /// An ordinary pull keeps the body older agents know; only a pull over a
    /// cached image for another architecture asks the agent to pull anyway.
    #[tokio::test]
    async fn only_a_replacing_pull_asks_the_agent_to_skip_its_cached_image() {
        let (url, server) = capture_one_pull_request().await;
        let deployer =
            RemoteNodeDeployer::new(url, "token".to_string(), "worker-1".to_string()).unwrap();
        deployer
            .pull_image_from_registry("ghcr.io/acme/app:v1", None)
            .await
            .expect("ordinary pull");
        let ordinary = server.await.expect("mock agent task");
        assert!(!ordinary.contains("replace_cached"), "{ordinary}");

        let (url, server) = capture_one_pull_request().await;
        let deployer =
            RemoteNodeDeployer::new(url, "token".to_string(), "worker-1".to_string()).unwrap();
        deployer
            .pull_image_replacing_cached("ghcr.io/acme/app:v1", None)
            .await
            .expect("replacing pull");
        let replacing = server.await.expect("mock agent task");
        assert!(
            replacing.contains(r#""replace_cached":true"#),
            "{replacing}"
        );
    }

    #[tokio::test]
    async fn pull_image_from_registry_maps_agent_error_to_deployment_failed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock agent");
        let address = listener.local_addr().expect("mock agent address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut buf = [0_u8; 2048];
            let _ = stream.read(&mut buf).await.expect("read request");
            let body = r#"{"success":false,"data":null,"error":"registry authentication failed"}"#;
            let response = format!(
                "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        });

        let deployer = RemoteNodeDeployer::new(
            format!("http://{address}"),
            "test-token".to_string(),
            "worker-1".to_string(),
        )
        .expect("create remote deployer");

        let result = deployer
            .pull_image_from_registry("ghcr.io/private/app:latest", None)
            .await;

        match result {
            Err(DeployerError::DeploymentFailed(msg)) => {
                assert!(
                    msg.contains("registry authentication failed"),
                    "error should surface the agent's message: {msg}"
                );
            }
            other => panic!("Expected DeploymentFailed, got {:?}", other),
        }
        server.await.expect("mock agent task");
    }

    #[tokio::test]
    async fn pull_image_from_registry_unreachable_returns_network_error() {
        let deployer = RemoteNodeDeployer::new(
            "https://192.0.2.1:3100".to_string(), // Non-routable (TEST-NET-1) address
            "token".to_string(),
            "test-node".to_string(),
        )
        .unwrap();

        let result = deployer
            .pull_image_from_registry("ghcr.io/acme/app:v1", None)
            .await;

        match result {
            Err(DeployerError::NetworkError(msg)) => {
                assert!(
                    msg.contains("test-node"),
                    "Error should mention node name: {}",
                    msg
                );
            }
            other => panic!("Expected NetworkError, got {:?}", other),
        }
    }
    #[tokio::test]
    async fn health_probe_remote_exec_passes_arguments_and_bounds_captured_output() {
        let body: &'static [u8] = Box::leak(serde_json::to_vec(&serde_json::json!({"success": true, "data": { "exit_code": 0, "stdout": "x".repeat(8192), "stderr": "error context" }, "error": null})).unwrap().into_boxed_slice());
        let (url, server) = spawn_one_shot_agent("200 OK", "application/json", body).await;
        let (private, sealing) = test_node_key();
        let remote = RemoteNodeDeployer::new(url, "token".into(), "worker".into())
            .unwrap()
            .with_sealing(sealing);
        let result = remote
            .exec_in_container(
                "worker-container",
                vec!["redis-cli".into(), "ping".into()],
                std::time::Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.truncated);
        assert_eq!(result.output.len(), crate::MAX_EXEC_OUTPUT_BYTES);
        let request = server.await.unwrap();
        assert!(request.contains("/agent/containers/worker-container/health-exec"));
        let opened = temps_core::sealed_request::open_request(
            &private,
            "/agent/containers/worker-container/health-exec",
            request.split("\r\n\r\n").nth(1).unwrap().as_bytes(),
        )
        .unwrap();
        let opened = String::from_utf8(opened).unwrap();
        assert!(opened.contains("redis-cli"));
        assert!(opened.contains("timeout_seconds"));
    }

    #[tokio::test]
    async fn health_probe_remote_exec_requires_an_exit_code_and_times_out() {
        let (url, server) = spawn_one_shot_agent(
            "200 OK",
            "application/json",
            br#"{"success":true,"data":{"exit_code":null,"stdout":"","stderr":""},"error":null}"#,
        )
        .await;
        let remote = RemoteNodeDeployer::new(url, "token".into(), "worker".into())
            .unwrap()
            .with_sealing(test_node_key().1);
        assert!(remote
            .exec_in_container(
                "worker-container",
                vec!["check".into()],
                std::time::Duration::from_secs(2)
            )
            .await
            .is_err());
        server.await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let remote = RemoteNodeDeployer::new(url, "token".into(), "worker".into())
            .unwrap()
            .with_sealing(test_node_key().1);
        assert!(matches!(
            remote
                .exec_in_container(
                    "worker-container",
                    vec!["check".into()],
                    std::time::Duration::from_millis(20)
                )
                .await,
            Err(DeployerError::ExecTimeout { .. })
        ));
        server.abort();
    }

    /// ADR-135: a worker that denies `container_exec` refuses exec health
    /// probes too. The probe fails with the typed refusal naming the worker
    /// and the capability, not a generic exec error.
    #[tokio::test]
    async fn an_exec_health_probe_refused_by_the_workers_host_policy_says_why() {
        let (url, server) = spawn_one_shot_agent(
            "403 Forbidden",
            "application/json",
            br#"{"success":false,"data":null,"error":"refused","host_policy_denied":{"capability":"container_exec","node":"worker-1"}}"#,
        )
        .await;
        let remote = RemoteNodeDeployer::new(url, "token".into(), "worker-1".into())
            .unwrap()
            .with_sealing(test_node_key().1);
        let result = remote
            .exec_in_container(
                "worker-container",
                vec!["check".into()],
                std::time::Duration::from_secs(2),
            )
            .await;
        match result {
            Err(DeployerError::HostPolicyDenied { source }) => {
                assert_eq!(
                    source.capability,
                    temps_host_policy::HostCapability::ContainerExec
                );
                assert_eq!(source.node, "worker-1");
            }
            other => panic!("expected the worker's host policy refusal, got {other:?}"),
        }
        let request = server.await.unwrap();
        assert!(request.contains("/agent/containers/worker-container/health-exec"));
    }
}
