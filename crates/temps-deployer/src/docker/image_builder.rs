// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The `ImageBuilder` impl of [`DockerRuntime`] and the build-context packing
//! it relies on.

use super::build_dns::BuildDnsWatch;
use super::build_failure::build_stream_error_text;
use super::build_history::SecretHistoryCleanup;
use super::build_limits::describe_build_memory_request;
use super::build_output::{BuildOutput, StreamKey};
use super::guards::{combine_extraction_and_cleanup, DockerContainerCleanupGuard};
use super::secret_mounts::emit_buildkit_status;
use super::static_archive::{
    static_archive_root, unpack_static_archive_stream, MAX_STATIC_ARCHIVE_STREAM_BYTES,
};
use super::DockerRuntime;
use crate::build_timings::BuildStepTimer;
use crate::{BuildRequest, BuildResult, BuilderError, ImageBuilder, ImageImportStream};
use async_trait::async_trait;
use bollard::{
    query_parameters::{BuilderVersion, TagImageOptions},
    Docker,
};
use futures::StreamExt;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tempfile::TempDir;
use temps_network::primary_endpoint::NODE_ENDPOINT_HOST;
use tokio::io::AsyncWriteExt;
use tracing::{debug, error, info, warn};

/// Write the build context under `root` into `archive` the way the Docker
/// CLI sends it: paths the Dockerfile's ignore rules exclude are left out,
/// symlinks are archived as links, and every entry is owned by root.
///
/// The CLI rewrites every context entry to uid/gid 0 before uploading it.
/// Without that, the archive carries whatever user owns the checkout on this
/// host, and BuildKit keeps those ids when it unpacks a tarball context, so a
/// `COPY . .` lands files owned by an unrelated uid in the build stage. Git
/// then refuses to touch the copied `.git` ("detected dubious ownership"):
/// `go build` fails with `error obtaining VCS status: exit status 128`, and a
/// `git describe` / `git rev-parse` in a Makefile fails the same way.
///
/// `.git` follows the ignore rules like any other path, as it does with the
/// CLI: builds that read VCS metadata need it, and a `.dockerignore` entry
/// keeps it out of builds that don't. File modes and modification times are
/// kept, and entries are written in name order so the archive does not
/// depend on directory iteration order.
fn append_local_build_context<W: Write>(
    archive: &mut tar::Builder<W>,
    root: &Path,
    relative: &Path,
    filter: &crate::remote::ContextFilter,
) -> Result<(), BuilderError> {
    let mut entries = std::fs::read_dir(root.join(relative))
        .map_err(BuilderError::IoError)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(BuilderError::IoError)?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = relative.join(entry.file_name());
        let file_type = entry.file_type().map_err(BuilderError::IoError)?;
        let included = filter.includes(&path);
        if file_type.is_dir() {
            if included {
                append_root_owned_entry(archive, &entry.path(), &path)?;
            }
            if included || filter.must_descend(&path) {
                append_local_build_context(archive, root, &path, filter)?;
            }
        } else if included {
            if !file_type.is_file() && !file_type.is_symlink() {
                return Err(BuilderError::InvalidContext(format!(
                    "Unsupported build context entry '{}'",
                    path.display()
                )));
            }
            append_root_owned_entry(archive, &entry.path(), &path)?;
        }
    }
    Ok(())
}

/// Append one context entry as `name`, owned by uid/gid 0. A symlink is
/// archived as a link, so nothing outside the checkout is read through it.
fn append_root_owned_entry<W: Write>(
    archive: &mut tar::Builder<W>,
    source: &Path,
    name: &Path,
) -> Result<(), BuilderError> {
    let metadata = std::fs::symlink_metadata(source).map_err(BuilderError::IoError)?;
    let mut header = tar::Header::new_gnu();
    header.set_metadata_in_mode(&metadata, tar::HeaderMode::Complete);
    header.set_uid(0);
    header.set_gid(0);
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(source).map_err(BuilderError::IoError)?;
        header.set_size(0);
        archive
            .append_link(&mut header, name, target)
            .map_err(BuilderError::IoError)
    } else if metadata.is_dir() {
        archive
            .append_data(&mut header, name, std::io::empty())
            .map_err(BuilderError::IoError)
    } else {
        let file = std::fs::File::open(source).map_err(BuilderError::IoError)?;
        archive
            .append_data(&mut header, name, file)
            .map_err(BuilderError::IoError)
    }
}

/// Makes BuildKit store what a later build can reuse in the image itself.
const INLINE_CACHE_ARG: &str = "BUILDKIT_INLINE_CACHE";

pub(super) fn docker_build_args(
    request: &BuildRequest,
    use_buildkit: bool,
) -> HashMap<String, String> {
    merged_build_args(
        &request.build_args,
        &request.build_args_buildkit,
        use_buildkit,
    )
}

fn merged_build_args(
    build_args: &HashMap<String, String>,
    buildkit_args: &HashMap<String, String>,
    use_buildkit: bool,
) -> HashMap<String, String> {
    let mut args = build_args.clone();
    if use_buildkit {
        args.extend(buildkit_args.clone());
        // Make images usable as cache_from seeds on another builder. Inline
        // metadata travels with the image; cache mounts remain local.
        args.entry(INLINE_CACHE_ARG.to_string())
            .or_insert_with(|| "1".to_string());
    }
    args.retain(|_, value| !value.is_empty());
    args
}

/// Every set of arguments Docker may be given for a build with `build_args`
/// and `buildkit_args`. Which one it is depends on the machine that builds:
/// with BuildKit (the first), without it, or on a worker without it, which
/// is sent both maps as one.
pub fn possible_build_args(
    build_args: &HashMap<String, String>,
    buildkit_args: &HashMap<String, String>,
) -> [HashMap<String, String>; 3] {
    let mut as_one = build_args.clone();
    as_one.extend(buildkit_args.clone());
    [
        merged_build_args(build_args, buildkit_args, true),
        merged_build_args(build_args, buildkit_args, false),
        merged_build_args(&as_one, &HashMap::new(), false),
    ]
}

/// Label every image Temps builds carries, whoever asked for the build.
pub const BUILT_BY_LABEL: (&str, &str) = ("built-by", "temps");

/// The labels for `request`'s image: the caller's, then `built-by=temps`,
/// which a caller cannot override.
pub(super) fn image_labels(request: &BuildRequest) -> HashMap<String, String> {
    let mut labels = request.labels.clone();
    labels.insert(BUILT_BY_LABEL.0.to_string(), BUILT_BY_LABEL.1.to_string());
    labels
}

fn split_repository_and_tag(image: &str) -> (&str, &str) {
    match image.rsplit_once(':') {
        Some((repository, image_tag)) if !image_tag.contains('/') => (repository, image_tag),
        _ => (image, "latest"),
    }
}

/// Which of an image's manifests [`manifest_platforms`] reports.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ManifestScope {
    /// Only those whose content is all present: what this daemon can run.
    Available,
    /// Every one the image's index declares, downloaded or not: what a pull
    /// of the same reference can fetch for each architecture.
    Declared,
}

/// The platforms of `manifests`: image manifests, never attestations, limited
/// to the locally runnable ones for [`ManifestScope::Available`]. A manifest
/// list pulled for one architecture still lists the others, unavailable.
fn manifest_platforms(
    manifests: &[bollard::models::ImageManifestSummary],
    scope: ManifestScope,
) -> Vec<String> {
    let mut platforms: Vec<String> = Vec::new();
    for manifest in manifests {
        if (scope == ManifestScope::Available && !manifest.available)
            || manifest.kind != Some(bollard::models::ImageManifestSummaryKindEnum::IMAGE)
        {
            continue;
        }
        let Some(platform) = manifest.image_data.as_ref().map(|data| &data.platform) else {
            continue;
        };
        push_platform(
            &mut platforms,
            platform.os.as_deref(),
            platform.architecture.as_deref(),
            platform.variant.as_deref(),
        );
    }
    platforms
}

/// The platforms a registry index offers, as Docker's distribution inspect
/// reports them. Build attestations are listed as `unknown/unknown`; they are
/// not images and are skipped.
fn registry_index_platforms(platforms: &[bollard::models::OciPlatform]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for platform in platforms {
        push_platform(
            &mut found,
            platform.os.as_deref(),
            platform.architecture.as_deref(),
            platform.variant.as_deref(),
        );
    }
    found
}

/// Append the canonical form of `os`/`architecture`/`variant` to `platforms`
/// unless it is incomplete, `unknown`, or already there.
fn push_platform(
    platforms: &mut Vec<String>,
    os: Option<&str>,
    architecture: Option<&str>,
    variant: Option<&str>,
) {
    let (Some(os), Some(architecture)) = (
        os.map(str::trim).filter(|os| !os.is_empty()),
        architecture.map(str::trim).filter(|arch| !arch.is_empty()),
    ) else {
        return;
    };
    if os == "unknown" || architecture == "unknown" {
        return;
    }
    let architecture = match variant.map(str::trim) {
        Some(variant) if !variant.is_empty() => format!("{architecture}/{variant}"),
        _ => architecture.to_string(),
    };
    let platform = crate::platform::normalize_platform(os, &architecture);
    if !platforms.contains(&platform) {
        platforms.push(platform);
    }
}

/// How long the daemon may take to start answering an image archive request.
///
/// bollard's client timeout covers the wait for response headers, and it is two
/// minutes unless set. The daemon may send none on `POST /images/load` until it
/// starts reporting on the load, nor on `GET /images/{name}/get` until the
/// archive starts, which for a large image can take longer. Slightly exceeds
/// the worker's 30-minute deadline so that deadline reports the failure with its
/// context, while a stuck request still ends and releases its worker slot.
const IMAGE_ARCHIVE_CLIENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(31 * 60);

/// A client for one image archive request. Only that request gets the long
/// timeout: a hung daemon must still fail every other call in two minutes.
fn image_archive_client(docker: &Docker) -> Docker {
    docker.clone().with_timeout(IMAGE_ARCHIVE_CLIENT_TIMEOUT)
}

async fn import_stream_into_docker(
    docker: &Docker,
    image_stream: ImageImportStream,
    tag: &str,
) -> Result<String, BuilderError> {
    let import_stream = image_archive_client(docker).import_image_stream(
        bollard::query_parameters::ImportImageOptions {
            quiet: false,
            ..Default::default()
        },
        image_stream,
        None,
    );

    let mut image_id = None;
    let mut stream = std::pin::Pin::new(Box::new(import_stream));

    while let Some(result) = futures::StreamExt::next(&mut stream).await {
        match result {
            Ok(info) => {
                if let Some(stream_msg) = info.stream {
                    info!(message = %stream_msg.trim(), "Docker image import progress");
                    if stream_msg.contains("Loaded image:") {
                        image_id = stream_msg
                            .split("Loaded image: ")
                            .nth(1)
                            .map(|value| value.trim().to_string());
                    }
                }
            }
            Err(error) => {
                return Err(BuilderError::Other(format!(
                    "Failed to import image '{tag}' into Docker: {error}"
                )));
            }
        }
    }

    let image_id = image_id.ok_or_else(|| {
        BuilderError::Other(format!(
            "Docker completed the import for image '{tag}' without reporting an image ID"
        ))
    })?;

    let (repository, image_tag) = split_repository_and_tag(tag);

    docker
        .tag_image(
            &image_id,
            Some(TagImageOptions {
                repo: Some(repository.to_string()),
                tag: Some(image_tag.to_string()),
            }),
        )
        .await
        .map_err(|error| {
            BuilderError::Other(format!(
                "Failed to tag imported Docker image '{tag}' from ID '{image_id}': {error}"
            ))
        })?;

    Ok(image_id)
}

/// Stream `file` in fixed-size chunks, keeping `dir` (which contains it)
/// alive until the stream ends or is dropped, so the staged archive is
/// deleted exactly when the transfer finishes.
fn stream_file_owning_dir(file: tokio::fs::File, dir: TempDir) -> ImageImportStream {
    use tokio::io::AsyncReadExt;
    const CHUNK_BYTES: usize = 64 * 1024;
    Box::pin(futures::stream::unfold(
        Some((file, dir)),
        |state| async move {
            let (mut file, dir) = state?;
            let mut buffer = vec![0_u8; CHUNK_BYTES];
            match file.read(&mut buffer).await {
                Ok(0) => None,
                Ok(read) => {
                    buffer.truncate(read);
                    Some((Ok(bytes::Bytes::from(buffer)), Some((file, dir))))
                }
                Err(error) => Some((Err(error), None)),
            }
        },
    ))
}

impl DockerRuntime {
    /// The platforms of the local index `image_name` (image `image_id`)
    /// resolves to, within `scope`. Empty when the daemon keeps no index for
    /// it (the classic image store) or cannot list it.
    async fn indexed_platforms(
        &self,
        image_name: &str,
        image_id: &str,
        scope: ManifestScope,
    ) -> Vec<String> {
        let Ok(docker) = self.require_docker_for_build() else {
            return Vec::new();
        };
        let filters = std::collections::HashMap::from([("reference", vec![image_name])]);
        let options = bollard::query_parameters::ListImagesOptionsBuilder::new()
            .filters(&filters)
            .manifests(true)
            .build();
        let listed = match docker.list_images(Some(options)).await {
            Ok(listed) => listed,
            Err(error) => {
                debug!(
                    image = %image_name,
                    %error,
                    "Could not list the image's manifests"
                );
                return Vec::new();
            }
        };
        listed
            .iter()
            .find(|summary| summary.id == image_id)
            .and_then(|summary| summary.manifests.as_deref())
            .map(|manifests| manifest_platforms(manifests, scope))
            .unwrap_or_default()
    }

    async fn create_tar_context_body(
        &self,
        context_path: PathBuf,
        dockerfile_path: Option<PathBuf>,
    ) -> Result<ImageImportStream, BuilderError> {
        let file = self
            .write_tar_context_file(context_path, dockerfile_path)
            .await?;
        // Read back in bounded chunks rather than a Vec.
        let file = tokio::fs::File::from_std(file);
        Ok(Box::pin(
            tokio_util::codec::FramedRead::new(file, tokio_util::codec::BytesCodec::new())
                .map(|result| result.map(|chunk| chunk.freeze())),
        ))
    }

    /// The build context as a tar, in a file without a name: the kernel frees
    /// its space when the last descriptor closes, even if this process is
    /// killed. Positioned at its start.
    pub(super) async fn write_tar_context_file(
        &self,
        context_path: PathBuf,
        dockerfile_path: Option<PathBuf>,
    ) -> Result<std::fs::File, BuilderError> {
        let scratch_dir = self.scratch_dir.clone();
        tokio::task::spawn_blocking(move || {
            let file = Self::context_file(scratch_dir.as_deref())?;
            let dockerfile = dockerfile_path
                .as_deref()
                .and_then(|path| path.strip_prefix(&context_path).ok())
                .unwrap_or_else(|| Path::new("Dockerfile"));
            let filter = crate::remote::load_context_filter(&context_path, dockerfile)?;
            let mut archive = tar::Builder::new(file);
            append_local_build_context(&mut archive, &context_path, Path::new(""), &filter)?;
            let mut file = archive.into_inner().map_err(BuilderError::IoError)?;
            std::io::Seek::rewind(&mut file).map_err(BuilderError::IoError)?;
            Ok::<_, BuilderError>(file)
        })
        .await
        .map_err(|error| BuilderError::Other(format!("Build context tar task failed: {error}")))?
    }

    /// The context holds the whole checkout, so it goes to disk with it: the
    /// OS temp directory is RAM on many distributions.
    fn context_file(scratch_dir: Option<&Path>) -> Result<std::fs::File, BuilderError> {
        let Some(directory) = scratch_dir else {
            return tempfile::tempfile().map_err(BuilderError::IoError);
        };
        let scratch_error = |source| BuilderError::ScratchUnavailable {
            path: directory.display().to_string(),
            source,
        };
        let mut create = std::fs::DirBuilder::new();
        create.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut create, 0o700);
        create.create(directory).map_err(scratch_error)?;
        tempfile::tempfile_in(directory).map_err(scratch_error)
    }

    /// Detect the native platform for Docker builds.
    ///
    /// Prefers the daemon platform learned by [`Self::refresh_daemon_platform`]
    /// and falls back to this binary's architecture until that succeeds. The
    /// fallback is never cached, so a daemon that comes up late (or recovers)
    /// is picked up by the next refresh — see the build paths, which refresh
    /// before using this.
    pub(super) fn detect_native_platform(&self) -> String {
        self.daemon_platform
            .get()
            .cloned()
            .unwrap_or_else(crate::platform::native_platform)
    }

    /// Create (never start) a container from `image_name` so its filesystem
    /// can be read through the container-archive API. The returned guard
    /// removes it, including when the caller is cancelled.
    async fn create_extraction_container(
        docker: &Arc<Docker>,
        image_name: &str,
        source_path: &str,
    ) -> Result<DockerContainerCleanupGuard, BuilderError> {
        let container_config = bollard::models::ContainerCreateBody {
            image: Some(image_name.to_string()),
            cmd: Some(vec!["/bin/sh".to_string()]),
            tty: Some(true),
            ..Default::default()
        };
        let container = docker
            .create_container(
                Some(bollard::query_parameters::CreateContainerOptionsBuilder::new().build()),
                container_config,
            )
            .await
            .map_err(|error| {
                BuilderError::Other(format!(
                    "Failed to create container from image '{image_name}' to read path '{source_path}': {error}"
                ))
            })?;
        Ok(DockerContainerCleanupGuard::new(
            docker.clone(),
            container.id,
            image_name,
            source_path,
        ))
    }
}

#[async_trait]
impl ImageBuilder for DockerRuntime {
    async fn fetch_registry_image(
        &self,
        reference: &str,
        tag: &str,
        credentials: Option<crate::remote::RemotePullCredentials>,
    ) -> Result<(), BuilderError> {
        let docker = self.docker.require()?;
        let auth = credentials.map(|c| bollard::auth::DockerCredentials {
            username: c.username,
            password: c.password,
            identitytoken: c.identity_token,
            serveraddress: c.server_address,
            ..Default::default()
        });
        let mut stream = docker.create_image(
            Some(bollard::query_parameters::CreateImageOptions {
                from_image: Some(reference.into()),
                ..Default::default()
            }),
            None,
            auth,
        );
        while let Some(event) = stream.next().await {
            let event = event.map_err(|error| {
                BuilderError::Other(format!("Pull of '{reference}' failed: {error}"))
            })?;
            if event.error_detail.is_some() {
                return Err(BuilderError::Other(format!(
                    "Registry refused pull of '{reference}'"
                )));
            }
        }
        // The pull itself stored the image under `reference`. A digest cannot
        // be used as a tag, so tagging it as itself would fail.
        if tag == reference {
            return Ok(());
        }
        self.tag_image(reference, tag).await
    }

    async fn build_image(&self, request: BuildRequest) -> Result<BuildResult, BuilderError> {
        // Cheap when already known (a `OnceLock` read); one `docker info` when
        // discovery failed earlier. Doing it here means a daemon that wasn't up
        // at boot — or a `DOCKER_HOST` pointing at another architecture — is
        // reflected in the platform this build defaults to.
        let _ = self.refresh_daemon_platform().await;

        // BuildKit is automatically detected and enabled if supported by Docker daemon
        // The standard Docker build API will use BuildKit when available (Docker 18.09+)
        info!(
            "Building image {} (BuildKit: {})",
            request.image_name,
            if self.use_buildkit {
                "enabled"
            } else {
                "disabled"
            }
        );

        // Gate on the build concurrency semaphore when one is configured.
        // The permit is held for the entire build duration — dropped at end
        // of function via `_build_permit` so the next queued build can
        // start as soon as this one finishes (success OR failure). When no
        // semaphore is set (worker nodes, tests), builds run unbounded as
        // before.
        let _build_permit = if let Some(gate) = self.build_limits.gate() {
            if gate.is_full() {
                info!(
                    "Build for {} queued: all build slots in use, waiting for a slot",
                    request.image_name
                );
            }
            Some(gate.acquire().await)
        } else {
            None
        };

        let start_time = Instant::now();

        self.ensure_network_exists()
            .await
            .map_err(|e| BuilderError::Other(format!("Network setup failed: {}", e)))?;

        info!(
            "Building image {} from context: {:?}",
            request.image_name, request.context_path
        );

        if !request.build_secrets.is_empty() {
            return self
                .build_image_with_secret_mounts(request, None, Default::default(), start_time)
                .await;
        }

        // Create tar archive body from build context
        let tar_body = self
            .create_tar_context_body(
                request.context_path.clone(),
                request.dockerfile_path.clone(),
            )
            .await?;

        // Prepare build options using Bollard
        let build_args = docker_build_args(&request, self.use_buildkit);

        // Resolve effective build caps from settings (or fall back to the
        // legacy 50%-of-host heuristic when no override is set). The memory
        // value is reduced to what the API accepts, with a warning, in
        // `effective_build_memory`.
        let configured_caps = self.build_limits.resource_caps();
        let (memory_bytes, cpu_quota_us, cpu_period_us) =
            Self::resolve_build_resource_caps_for(configured_caps);
        let memory_i32 = self.effective_build_memory(
            memory_bytes,
            configured_caps.is_some(),
            &request.image_name,
        );
        info!(
            "{}",
            describe_build_memory_request(&request.image_name, memory_i32, self.use_buildkit)
        );

        let labels = image_labels(&request);
        let docker = self.require_docker_for_build()?;
        let extrahosts = build_extra_hosts(&docker, &request.image_name, &build_args).await;
        let build_options = bollard::query_parameters::BuildImageOptions {
            dockerfile: request
                .dockerfile_path
                .as_ref()
                .and_then(|p| p.strip_prefix(&request.context_path).ok())
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| "Dockerfile".to_string()),
            t: Some(request.image_name.clone()),
            buildargs: Some(build_args),
            cachefrom: Some(request.cache_from.clone()),
            labels: Some(labels),
            extrahosts,
            networkmode: if self.use_buildkit {
                // BuildKit only supports "default", "host", or "none"
                Some("host".to_string())
            } else {
                // Legacy builder supports custom networks
                Some(self.network_name.clone())
            },
            platform: request
                .platform
                .clone()
                .unwrap_or_else(|| self.detect_native_platform()),
            memory: Some(memory_i32),
            cpuquota: Some(cpu_quota_us),
            cpuperiod: Some(cpu_period_us),
            version: if self.use_buildkit {
                BuilderVersion::BuilderBuildKit
            } else {
                BuilderVersion::BuilderV1
            },
            session: if self.use_buildkit {
                // Generate unique session ID for BuildKit to avoid conflicts
                Some(uuid::Uuid::new_v4().to_string())
            } else {
                None
            },
            ..Default::default()
        };

        // Open log file for streaming
        let mut log_file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&request.log_path)
            .await
            .map_err(BuilderError::IoError)?;

        let build_start = self.sample_build_start();
        // The configured registry's credentials, so a `FROM` image in a
        // private registry can be pulled: the daemon does not read the host's
        // `docker login` for an API build.
        let mut build_stream = docker.build_image(
            build_options,
            request.registry_credentials.docker_credentials(),
            Some(bollard::body_try_stream(tar_body)),
        );

        // Stream build output and write to log
        let mut step_timer = BuildStepTimer::new();
        let mut dns_watch = BuildDnsWatch::default();
        let mut build_error = None;
        while let Some(build_info) = build_stream.next().await {
            match build_info {
                Ok(info) => {
                    if let Some(stream) = info.stream {
                        let _ = log_file.write_all(stream.as_bytes()).await;
                        debug!("Build: {}", stream.trim());
                        dns_watch.observe_stream(&stream);
                    }
                    if let Some(bollard::models::BuildInfoAux::BuildKit(ref res)) = info.aux {
                        step_timer.observe_vertices(&res.vertexes);
                        for log in &res.logs {
                            dns_watch.observe(
                                &log.vertex,
                                log.stream,
                                &String::from_utf8_lossy(&log.msg),
                            );
                        }
                    }
                    if let Some(error_detail) = info.error_detail {
                        let error = error_detail
                            .message
                            .unwrap_or_else(|| "Unknown build error".to_string());
                        error!("Build error: {}", error);
                        let _ = log_file
                            .write_all(format!("ERROR: {}\n", error).as_bytes())
                            .await;
                        let (err, log_notes) = self.classify_build_failure(
                            error,
                            &build_start,
                            i64::from(memory_i32),
                            &dns_watch,
                        );
                        if let Some(line) = log_notes {
                            let _ = log_file.write_all(line.as_bytes()).await;
                        }
                        build_error = Some(err);
                        break;
                    }
                }
                Err(e) => {
                    // `BuilderError::BuildFailed` adds the "Build failed:"
                    // prefix itself; passing it in too doubled it.
                    let error_text = build_stream_error_text(&e);
                    error!("Build failed: {}", error_text);
                    let _ = log_file
                        .write_all(format!("ERROR: Build failed: {}\n", error_text).as_bytes())
                        .await;
                    let (err, log_notes) = self.classify_build_failure(
                        error_text,
                        &build_start,
                        i64::from(memory_i32),
                        &dns_watch,
                    );
                    if let Some(line) = log_notes {
                        let _ = log_file.write_all(line.as_bytes()).await;
                    }
                    build_error = Some(err);
                    break;
                }
            }
        }

        if let Some(summary) = step_timer.summary(start_time.elapsed()) {
            info!(image = %request.image_name, "Build step timings\n{}", summary.trim_end());
            let _ = log_file.write_all(summary.as_bytes()).await;
        }
        let _ = log_file.flush().await;

        if let Some(error) = build_error {
            return Err(error);
        }

        let build_duration = start_time.elapsed().as_millis() as u64;

        // Get image info for size
        let images = docker
            .list_images(Some(bollard::query_parameters::ListImagesOptions {
                filters: {
                    let mut filters = HashMap::new();
                    filters.insert("reference".to_string(), vec![request.image_name.clone()]);
                    Some(filters)
                },
                ..Default::default()
            }))
            .await
            .map_err(|e| BuilderError::Other(format!("Failed to get image info: {}", e)))?;

        let image = images
            .first()
            .ok_or_else(|| BuilderError::Other("Built image not found".to_string()))?;

        Ok(BuildResult {
            image_id: image.id.clone(),
            image_name: request.image_name,
            size_bytes: image.size as u64,
            build_duration_ms: build_duration,
        })
    }

    async fn build_image_with_callback(
        &self,
        request_with_callback: crate::BuildRequestWithCallback,
    ) -> Result<BuildResult, BuilderError> {
        // See `build_image`: refresh before defaulting to a platform.
        let _ = self.refresh_daemon_platform().await;

        let request = request_with_callback.request;
        let log_callback = request_with_callback.log_callback;
        let output_secrets = request_with_callback.output_secrets;

        // BuildKit is automatically detected and enabled if supported by Docker daemon
        // The standard Docker build API will use BuildKit when available (Docker 18.09+)
        info!(
            "Building image {} with callback (BuildKit: {})",
            request.image_name,
            if self.use_buildkit {
                "enabled"
            } else {
                "disabled"
            }
        );

        // Gate on the build concurrency semaphore (see build_image above for
        // the rationale). This is the path the workflow executor actually
        // uses, so the semaphore would be ineffective without this branch.
        let _build_permit = if let Some(gate) = self.build_limits.gate() {
            if gate.is_full() {
                info!(
                    "Build for {} queued: all build slots in use, waiting for a slot",
                    request.image_name
                );
                if let Some(ref cb) = log_callback {
                    cb("[BUILD QUEUED] Waiting for an available build slot...".to_string()).await;
                }
            }
            Some(gate.acquire().await)
        } else {
            None
        };

        let start_time = Instant::now();

        self.ensure_network_exists()
            .await
            .map_err(|e| BuilderError::Other(format!("Network setup failed: {}", e)))?;

        info!(
            "Building image {} from context: {:?} with log callback",
            request.image_name, request.context_path
        );

        if !request.build_secrets.is_empty() {
            return self
                .build_image_with_secret_mounts(request, log_callback, output_secrets, start_time)
                .await;
        }

        // Create tar archive body from build context
        let tar_body = self
            .create_tar_context_body(
                request.context_path.clone(),
                request.dockerfile_path.clone(),
            )
            .await?;

        // Prepare build options using Bollard
        let build_args = docker_build_args(&request, self.use_buildkit);

        let configured_caps = self.build_limits.resource_caps();
        let (memory_bytes, cpu_quota_us, cpu_period_us) =
            Self::resolve_build_resource_caps_for(configured_caps);
        let memory_i32 = self.effective_build_memory(
            memory_bytes,
            configured_caps.is_some(),
            &request.image_name,
        );
        info!(
            "{}",
            describe_build_memory_request(&request.image_name, memory_i32, self.use_buildkit)
        );

        let labels = image_labels(&request);

        let docker = self.require_docker_for_build()?;
        let extrahosts = build_extra_hosts(&docker, &request.image_name, &build_args).await;
        let build_options = bollard::query_parameters::BuildImageOptions {
            dockerfile: request
                .dockerfile_path
                .as_ref()
                .and_then(|p| p.strip_prefix(&request.context_path).ok())
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| "Dockerfile".to_string()),
            t: Some(request.image_name.clone()),
            buildargs: Some(build_args),
            cachefrom: Some(request.cache_from.clone()),
            labels: Some(labels),
            extrahosts,
            networkmode: if self.use_buildkit {
                // BuildKit only supports "default", "host", or "none"
                Some("default".to_string())
            } else {
                // Legacy builder supports custom networks
                Some(self.network_name.clone())
            },
            platform: request
                .platform
                .clone()
                .unwrap_or_else(|| self.detect_native_platform()),
            memory: Some(memory_i32),
            cpuquota: Some(cpu_quota_us),
            cpuperiod: Some(cpu_period_us),
            version: if self.use_buildkit {
                BuilderVersion::BuilderBuildKit
            } else {
                BuilderVersion::BuilderV1
            },
            session: if self.use_buildkit {
                // Generate unique session ID for BuildKit to avoid conflicts
                Some(uuid::Uuid::new_v4().to_string())
            } else {
                None
            },
            ..Default::default()
        };

        // Every sink of the build's output masks its secret values.
        let mut output = BuildOutput::open(
            &request.log_path,
            log_callback,
            output_secrets.redactor.clone(),
        )
        .await?;
        let legacy_stream: StreamKey = (String::new(), 0);

        // Execute build using Bollard
        let build_start = self.sample_build_start();
        let history_cleanup = self
            .use_buildkit
            .then(|| SecretHistoryCleanup::new(&request, &output_secrets));
        // The configured registry's credentials, so a `FROM` image in a
        // private registry can be pulled: the daemon does not read the host's
        // `docker login` for an API build.
        let mut build_stream = docker.build_image(
            build_options,
            request.registry_credentials.docker_credentials(),
            Some(bollard::body_try_stream(tar_body)),
        );

        // Stream build output and write to log and callback
        let mut step_timer = BuildStepTimer::redacting(output_secrets.redactor.clone());
        let mut dns_watch = BuildDnsWatch::default();
        let mut build_error = None;
        while let Some(build_info) = build_stream.next().await {
            match build_info {
                Ok(info) => {
                    if let Some(stream) = info.stream {
                        dns_watch.observe_stream(&stream);
                        output.chunk(legacy_stream.clone(), &stream).await;
                    }
                    if let Some(bollard::models::BuildInfoAux::BuildKit(ref res)) = info.aux {
                        step_timer.observe_vertices(&res.vertexes);
                    }
                    if let Some(error_detail) = info.error_detail {
                        output.finish().await;
                        let error = output
                            .redact(
                                &error_detail
                                    .message
                                    .unwrap_or_else(|| "Unknown build error".to_string()),
                            )
                            .into_owned();
                        error!("Build error: {}", error);
                        output.line(&format!("ERROR: {}\n", error)).await;

                        let (err, log_notes) = self.classify_build_failure(
                            error,
                            &build_start,
                            i64::from(memory_i32),
                            &dns_watch,
                        );
                        if let Some(line) = log_notes {
                            output.line(&line).await;
                        }
                        build_error = Some(err);
                        break;
                    }
                    if let Some(bollard::models::BuildInfoAux::BuildKit(res)) = info.aux {
                        step_timer.observe_vertices(&res.vertexes);
                        emit_buildkit_status(&res, &mut output, &mut dns_watch).await;
                    }
                }
                Err(e) => {
                    // `BuilderError::BuildFailed` adds the "Build failed:"
                    // prefix itself; passing it in too doubled it.
                    output.finish().await;
                    let error_text = output.redact(&build_stream_error_text(&e)).into_owned();
                    error!("Build failed: {}", error_text);
                    output
                        .line(&format!("ERROR: Build failed: {}\n", error_text))
                        .await;

                    let (err, log_notes) = self.classify_build_failure(
                        error_text,
                        &build_start,
                        i64::from(memory_i32),
                        &dns_watch,
                    );
                    if let Some(line) = log_notes {
                        output.line(&line).await;
                    }
                    build_error = Some(err);
                    break;
                }
            }
        }
        drop(build_stream);
        output.finish().await;

        if let Some(summary) = step_timer.summary(start_time.elapsed()) {
            let summary = output.redact(&summary).into_owned();
            info!(image = %request.image_name, "Build step timings\n{}", summary.trim_end());
            // One deployment log entry per line, like the build output.
            output.lines(&summary).await;
        }
        if let Some(history_cleanup) = history_cleanup {
            history_cleanup.report(&mut output).await;
        }
        output.finish().await;

        if let Some(error) = build_error {
            return Err(error);
        }

        let build_duration = start_time.elapsed().as_millis() as u64;

        // Get image info
        let images = docker
            .list_images(Some(bollard::query_parameters::ListImagesOptions {
                filters: {
                    let mut filters = HashMap::new();
                    filters.insert("reference".to_string(), vec![request.image_name.clone()]);
                    Some(filters)
                },
                ..Default::default()
            }))
            .await
            .map_err(|e| BuilderError::Other(format!("Failed to get image info: {}", e)))?;

        let image = images
            .first()
            .ok_or_else(|| BuilderError::Other("Built image not found".to_string()))?;

        Ok(BuildResult {
            image_id: image.id.clone(),
            image_name: request.image_name,
            size_bytes: image.size as u64,
            build_duration_ms: build_duration,
        })
    }

    async fn import_image(&self, image_path: PathBuf, tag: &str) -> Result<String, BuilderError> {
        info!("Importing image from {:?} with tag: {}", image_path, tag);

        let file = tokio::fs::File::open(&image_path)
            .await
            .map_err(BuilderError::IoError)?;

        let byte_stream: ImageImportStream = Box::pin(
            tokio_util::codec::FramedRead::new(file, tokio_util::codec::BytesCodec::new())
                .map(|result| result.map(|bytes| bytes.freeze())),
        );

        let docker = self.require_docker_for_build()?;
        import_stream_into_docker(&docker, byte_stream, tag).await
    }

    async fn import_image_stream(
        &self,
        image_stream: ImageImportStream,
        tag: &str,
    ) -> Result<String, BuilderError> {
        info!(image = %tag, "Importing streamed image into Docker");
        let docker = self.require_docker_for_build()?;
        import_stream_into_docker(&docker, image_stream, tag).await
    }

    async fn export_image_stream(
        &self,
        image_name: &str,
    ) -> Result<crate::ImageImportStream, BuilderError> {
        info!(image = %image_name, "Streaming image export from Docker");
        let docker = self.require_docker_for_build()?;
        // Fail with a typed not-found before a 200 is sent: `export_image`
        // only reports a missing image once the stream is polled.
        match docker.inspect_image(image_name).await {
            Ok(_) => {}
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Err(BuilderError::ImageNotFound(image_name.to_string())),
            Err(error) => {
                return Err(BuilderError::Other(format!(
                    "Failed to inspect image '{image_name}' before export: {error}"
                )))
            }
        }
        let name = image_name.to_string();
        Ok(Box::pin(
            image_archive_client(&docker)
                .export_image(image_name)
                .map(move |chunk| {
                    chunk.map_err(|error| {
                        std::io::Error::other(format!("Failed to export image '{name}': {error}"))
                    })
                }),
        ))
    }

    async fn tag_image(&self, source: &str, tag: &str) -> Result<(), BuilderError> {
        let (repo, image_tag) = split_repository_and_tag(tag);
        self.require_docker_for_build()?
            .tag_image(
                source,
                Some(TagImageOptions {
                    repo: Some(repo.into()),
                    tag: Some(image_tag.into()),
                }),
            )
            .await
            .map_err(|error| {
                BuilderError::Other(format!("Cannot tag image '{source}' as '{tag}': {error}"))
            })
    }

    async fn save_image(&self, image_name: &str, output_path: &Path) -> Result<(), BuilderError> {
        info!("Exporting image '{}' to {:?}", image_name, output_path);

        let docker = self.require_docker_for_build()?;
        let stream = image_archive_client(&docker).export_image(image_name);

        let mut file = tokio::fs::File::create(output_path).await.map_err(|e| {
            BuilderError::IoError(std::io::Error::new(
                e.kind(),
                format!("Failed to create tar file {:?}: {}", output_path, e),
            ))
        })?;

        let mut stream = std::pin::Pin::new(Box::new(stream));

        while let Some(chunk) = StreamExt::next(&mut stream).await {
            let bytes = chunk.map_err(|e| {
                BuilderError::Other(format!("Failed to export image '{}': {}", image_name, e))
            })?;
            file.write_all(&bytes).await.map_err(|e| {
                BuilderError::IoError(std::io::Error::new(
                    e.kind(),
                    format!("Failed to write image tar: {}", e),
                ))
            })?;
        }

        file.flush().await.map_err(BuilderError::IoError)?;

        let metadata = tokio::fs::metadata(output_path)
            .await
            .map_err(BuilderError::IoError)?;
        info!(
            "Exported image '{}' ({:.1} MB)",
            image_name,
            metadata.len() as f64 / 1_048_576.0
        );

        Ok(())
    }

    async fn extract_from_image(
        &self,
        image_name: &str,
        source_path: &str,
        destination_path: &Path,
    ) -> Result<(), BuilderError> {
        let docker = self.require_docker_for_build()?;
        // Reject a path with no final component before touching the daemon.
        static_archive_root(source_path, image_name)?;

        // Skip pull for local images (temps-* are built locally, not from a registry)
        if !image_name.starts_with("temps-") {
            let _ = docker
                .create_image(
                    Some(bollard::query_parameters::CreateImageOptions {
                        from_image: Some(image_name.to_string()),
                        ..Default::default()
                    }),
                    None,
                    None,
                )
                .for_each(|_| async {})
                .await;
        }

        let mut cleanup_guard =
            Self::create_extraction_container(&docker, image_name, source_path).await?;
        let container_id = cleanup_guard.container_id.clone();

        let response_stream = docker.download_from_container(
            &container_id,
            Some(bollard::query_parameters::DownloadFromContainerOptions {
                path: source_path.to_string(),
            }),
        );
        let operation = unpack_static_archive_stream(
            response_stream,
            image_name,
            source_path,
            destination_path,
        )
        .await;
        let cleanup = cleanup_guard.cleanup().await;
        combine_extraction_and_cleanup(operation, cleanup, &container_id, image_name, source_path)
    }

    /// Stream `source_path` out of a locally present image as the raw
    /// container-archive tar, for a control plane that unpacks it itself.
    ///
    /// Never pulls: the agent serves this for images it built, and a request
    /// naming anything else is answered with `ImageNotFound` rather than
    /// fetching an arbitrary reference onto the node. The archive is staged in
    /// an owner-only temp directory under the same byte bound as local
    /// extraction, so the temporary container is removed before the first
    /// byte is sent and a slow reader cannot keep it alive.
    async fn export_path_stream(
        &self,
        image_name: &str,
        source_path: &str,
    ) -> Result<ImageImportStream, BuilderError> {
        let docker = self.require_docker_for_build()?;
        static_archive_root(source_path, image_name)?;
        match docker.inspect_image(image_name).await {
            Ok(_) => {}
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                return Err(BuilderError::ImageNotFound(format!(
                    "'{image_name}' is not present on this node"
                )))
            }
            Err(error) => {
                return Err(BuilderError::Other(format!(
                    "Cannot inspect image '{image_name}' before exporting path '{source_path}': {error}"
                )))
            }
        }

        let temp_dir = TempDir::new().map_err(|error| {
            BuilderError::IoError(std::io::Error::new(
                error.kind(),
                format!(
                    "Failed to create temporary directory to export path '{source_path}' from image '{image_name}': {error}"
                ),
            ))
        })?;
        let archive_path = temp_dir.path().join("path-export.tar");

        let mut cleanup_guard =
            Self::create_extraction_container(&docker, image_name, source_path).await?;
        let container_id = cleanup_guard.container_id.clone();
        let download = docker.download_from_container(
            &container_id,
            Some(bollard::query_parameters::DownloadFromContainerOptions {
                path: source_path.to_string(),
            }),
        );
        let operation = Self::write_bounded_byte_stream(
            download,
            &archive_path,
            MAX_STATIC_ARCHIVE_STREAM_BYTES,
            image_name,
            source_path,
        )
        .await
        .map(|_| ());
        let cleanup = cleanup_guard.cleanup().await;
        combine_extraction_and_cleanup(operation, cleanup, &container_id, image_name, source_path)?;

        let file = tokio::fs::File::open(&archive_path).await.map_err(|error| {
            BuilderError::IoError(std::io::Error::new(
                error.kind(),
                format!(
                    "Failed to reopen exported archive {} for image '{image_name}' path '{source_path}': {error}",
                    archive_path.display()
                ),
            ))
        })?;
        Ok(stream_file_owning_dir(file, temp_dir))
    }

    async fn list_images(&self) -> Result<Vec<String>, BuilderError> {
        let images = self
            .require_docker_for_build()?
            .list_images(Some(bollard::query_parameters::ListImagesOptions {
                all: true,
                ..Default::default()
            }))
            .await
            .map_err(|e| BuilderError::Other(format!("Failed to list images: {}", e)))?;

        let mut all_tags = Vec::new();
        for img in images {
            // repo_tags is Vec<String> in this version of bollard
            all_tags.extend(img.repo_tags);
        }
        Ok(all_tags)
    }

    async fn remove_image(&self, image_name: &str) -> Result<(), BuilderError> {
        // The returned future used to be bound to `_stream` and dropped
        // without ever being awaited, so nothing was sent to the daemon and
        // every caller got a silent `Ok(())` while the image stayed put.
        let deleted = self
            .require_docker_for_build()?
            .remove_image(
                image_name,
                Some(bollard::query_parameters::RemoveImageOptions {
                    force: true,
                    ..Default::default()
                }),
                None,
            )
            .await
            .map_err(|e| {
                BuilderError::Other(format!("Failed to remove image '{}': {}", image_name, e))
            })?;

        debug!(
            "Removed image '{}' ({} layer(s) affected)",
            image_name,
            deleted.len()
        );

        Ok(())
    }

    async fn image_identity(
        &self,
        image_name: &str,
    ) -> Result<crate::LocalImageIdentity, BuilderError> {
        let docker = self.require_docker_for_build()?;
        let inspect = docker.inspect_image(image_name).await.map_err(|e| {
            BuilderError::ImageNotFound(format!("Failed to inspect image '{}': {}", image_name, e))
        })?;
        Ok(crate::LocalImageIdentity {
            id: inspect.id.unwrap_or_default(),
            repo_digests: inspect.repo_digests.unwrap_or_default(),
        })
    }

    /// Lists the image's manifests (Docker's multi-platform image store) and
    /// reports each architecture whose content is fully present locally. A
    /// daemon without that store lists no manifests, and an image it cannot
    /// list is answered by inspection: one platform, as before.
    async fn image_platforms(&self, image_name: &str) -> Result<Vec<String>, BuilderError> {
        let inspected = self.inspect_image(image_name).await?;
        let platforms = self
            .indexed_platforms(image_name, &inspected.id, ManifestScope::Available)
            .await;
        if platforms.is_empty() {
            return Ok(vec![inspected.platform]);
        }
        Ok(platforms)
    }

    /// The pulled index is read first: the containerd image store keeps a
    /// pulled tag's whole manifest list, including the architectures it did
    /// not download, so no registry round-trip is needed. The classic store
    /// keeps only the platform it pulled, and an image this daemon does not
    /// hold has no local index at all; both are answered by the registry.
    async fn registry_image_platforms(
        &self,
        image_name: &str,
        credentials: Option<crate::remote::RemotePullCredentials>,
    ) -> Result<Vec<String>, BuilderError> {
        if let Ok(inspected) = self.inspect_image(image_name).await {
            let declared = self
                .indexed_platforms(image_name, &inspected.id, ManifestScope::Declared)
                .await;
            if !declared.is_empty() {
                return Ok(declared);
            }
        }

        let docker = self.require_docker_for_build()?;
        let auth = credentials.map(|c| bollard::auth::DockerCredentials {
            username: c.username,
            password: c.password,
            identitytoken: c.identity_token,
            serveraddress: c.server_address,
            ..Default::default()
        });
        let distribution = docker
            .inspect_registry_image(image_name, auth)
            .await
            .map_err(|e| {
                BuilderError::Other(format!(
                    "Failed to read the registry index of '{}': {}",
                    image_name, e
                ))
            })?;
        Ok(registry_index_platforms(&distribution.platforms))
    }

    async fn inspect_image(&self, image_name: &str) -> Result<crate::ImageInfo, BuilderError> {
        let docker = self.require_docker_for_build()?;
        let inspect = docker.inspect_image(image_name).await.map_err(|e| {
            BuilderError::ImageNotFound(format!("Failed to inspect image '{}': {}", image_name, e))
        })?;

        let architecture = inspect
            .architecture
            .unwrap_or_else(|| "unknown".to_string());
        let os = inspect.os.unwrap_or_else(|| "linux".to_string());
        // ARM images carry the variant in a separate field: an ARMv6 image is
        // `architecture = "arm"`, `variant = "v6"`. Dropping the variant turns
        // it into a bare `arm`, which normalizes to v7 — so a correctly built
        // ARMv6 image would look like a mismatch and be rejected.
        let platform = match inspect.variant.as_deref().map(str::trim) {
            Some(variant) if !variant.is_empty() => {
                crate::platform::normalize_platform(&os, &format!("{}/{}", architecture, variant))
            }
            _ => crate::platform::normalize_platform(&os, &architecture),
        };

        let size_bytes = inspect.size.map(|s| s as u64).unwrap_or(0);

        // Get tags from repo_tags
        let tags = inspect.repo_tags.unwrap_or_default();

        let created = inspect.created.and_then(|dt| {
            chrono::DateTime::from_timestamp(dt.unix_timestamp(), dt.nanosecond())
                .map(|c| c.to_rfc3339())
        });

        // Extract WORKDIR from the image config
        let working_dir = inspect
            .config
            .as_ref()
            .and_then(|c| c.working_dir.clone())
            .filter(|w| !w.is_empty());

        let config = inspect.config.as_ref().map(|c| {
            let exposed = c.exposed_ports.clone().unwrap_or_default();
            crate::ImageConfig::from_raw(
                &exposed,
                c.user.as_deref(),
                c.env.as_deref().unwrap_or_default(),
                c.entrypoint.as_deref().unwrap_or_default(),
            )
        });

        Ok(crate::ImageInfo {
            id: inspect.id.unwrap_or_default(),
            architecture,
            os,
            platform,
            size_bytes,
            tags,
            created,
            working_dir,
            config,
            repo_digests: inspect.repo_digests.unwrap_or_default(),
        })
    }

    fn get_native_platform(&self) -> String {
        self.detect_native_platform()
    }

    fn discovered_platform(&self) -> Option<String> {
        self.daemon_platform.get().cloned()
    }

    async fn ensure_platform_discovered(&self) -> Option<String> {
        self.refresh_daemon_platform().await
    }
}

#[cfg(test)]
mod tests;

/// Hosts added to every build's `/etc/hosts`. A build reaches Temps (to
/// upload source maps, say) through the same `host.docker.internal` address
/// a deployed container is given when no external URL is reachable; Docker
/// resolves that name on its own only on Docker Desktop, so it is mapped to
/// the host gateway here, as it is for deployed containers.
const BUILD_EXTRA_HOSTS: &str = "host.docker.internal:host-gateway";

/// Whether a build's arguments name this node's PostgreSQL HA primary
/// endpoint. A build cannot resolve that name: the build API takes a single
/// extra host and it is [`BUILD_EXTRA_HOSTS`], which a Dockerfile may use
/// in ways the arguments do not show. The arguments keep the name rather
/// than a node's address, so an image that bakes a value in stays valid on
/// every node.
pub(super) fn names_node_endpoint(build_args: &HashMap<String, String>) -> bool {
    build_args
        .values()
        .any(|value| value.contains(NODE_ENDPOINT_HOST))
}

/// The build's extra host (`host.docker.internal`), or none on a daemon that
/// cannot resolve the host gateway: BuildKit fails the whole build there.
async fn build_extra_hosts(
    docker: &Docker,
    image_name: &str,
    build_args: &HashMap<String, String>,
) -> Option<String> {
    if names_node_endpoint(build_args) {
        info!(
            image = %image_name,
            "This build's arguments name {NODE_ENDPOINT_HOST}, which a build step cannot \
             resolve: a step that connects to the database at build time reaches it through \
             the members POSTGRES_URL lists after the endpoint"
        );
    }
    if temps_workload_docker::host_gateway_resolves(docker).await {
        return Some(BUILD_EXTRA_HOSTS.to_string());
    }
    warn!(
        image = %image_name,
        "Docker's default bridge network is disabled on this host, so host.docker.internal is \
         not mapped in the build: a build step that calls the Temps API on that name will not \
         reach it. Set an external URL builds can reach, or enable Docker's default bridge network"
    );
    None
}
