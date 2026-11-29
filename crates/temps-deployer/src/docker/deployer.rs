// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The `ContainerDeployer` impl of [`DockerRuntime`] and the container
//! inspection and stats helpers it relies on.

use super::guards::{CreatedContainerCleanup, ProbeExecCleanup};
use super::log_tail::{DockerLogTail, MAX_CONTAINER_LOG_BYTES};
use super::{docker_socket_bind_for, DockerRuntime};
use crate::traefik_labels::TEMPS_DEPLOY_ID_LABEL;
use crate::{
    ContainerDeployer, ContainerInfo, ContainerNameConflict, ContainerStatus, DeployRequest,
    DeployResult, DeployerError, PortMapping, Protocol,
};
use async_trait::async_trait;
use bollard::{
    query_parameters::{
        InspectContainerOptions, ListContainersOptions, LogsOptions, RemoveContainerOptions,
        StartContainerOptions, StopContainerOptions,
    },
    Docker,
};
use futures::{StreamExt, TryStreamExt};
use std::collections::HashMap;
use std::path::PathBuf;
use temps_workload_docker::secrets::{
    image_owner, validate_secret_dir_name, write_secrets_to_host_dir,
};
use tracing::{debug, info, warn};

/// Grace period between SIGTERM and SIGKILL for a stop that names none: the
/// platform default a project's stop timeout falls back to.
const DEFAULT_STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// bollard's own client timeout, which also bounds `POST /containers/{id}/stop`.
const DEFAULT_DOCKER_CLIENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Margin past the grace period for the daemon to kill the container and answer.
const STOP_REQUEST_MARGIN: std::time::Duration = std::time::Duration::from_secs(60);

/// Docker takes the grace period as whole seconds in an `i32`.
fn stop_grace_seconds(grace: std::time::Duration) -> i32 {
    i32::try_from(grace.as_secs()).unwrap_or(i32::MAX)
}

/// The client for one stop request. The daemon answers a stop only once the
/// container has exited, which with a long grace period is well past bollard's
/// two-minute default: without a longer timeout the request would fail while
/// the container is still draining. Only this request gets it, so a hung daemon
/// still fails every other call in two minutes.
fn stop_request_client(docker: &bollard::Docker, grace: std::time::Duration) -> bollard::Docker {
    let needed = grace.saturating_add(STOP_REQUEST_MARGIN);
    docker
        .clone()
        .with_timeout(needed.max(DEFAULT_DOCKER_CLIENT_TIMEOUT))
}

fn start_error(container_id: &str, source: bollard::errors::Error) -> DeployerError {
    DeployerError::DeploymentFailed(format!(
        "Failed to start container {container_id}: {source}"
    ))
}

/// A failed stop as a deployer error. Only Docker's 404 means the container is
/// gone, and so not running; any other failure may have left it running.
fn stop_error(container_id: &str, error: bollard::errors::Error) -> DeployerError {
    match error {
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            message,
        } => DeployerError::ContainerNotFound(format!(
            "Container {container_id} not found: {message}"
        )),
        other => DeployerError::Other(format!("Failed to stop container {container_id}: {other}")),
    }
}

/// A failed inspect as a deployer error. Only Docker's 404 means the
/// container is gone: callers record a container as removed on
/// [`DeployerError::ContainerNotFound`], so a daemon error, timeout or
/// unreadable response must never be reported that way.
fn inspect_error(container_id: &str, error: bollard::errors::Error) -> DeployerError {
    match error {
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            message,
        } => DeployerError::ContainerNotFound(format!(
            "Container {container_id} not found: {message}"
        )),
        other => DeployerError::Other(format!(
            "Failed to inspect container {container_id}: {other}"
        )),
    }
}

/// A container found by exact name, with the labels that say who owns it.
struct NamedContainer {
    id: String,
    labels: HashMap<String, String>,
}

/// Refuse to replace `existing` when it is labelled as another deployment's
/// container.
///
/// Deployment slugs are container names, so two deployments that were given
/// the same slug would otherwise remove each other's containers. A container
/// with no deployment label (not created for a deployment) is replaced as
/// before, and so is one from the same deployment (a retry).
fn ensure_replaceable(
    request: &DeployRequest,
    existing: &NamedContainer,
) -> Result<(), DeployerError> {
    let deployment_of = |labels: &HashMap<String, String>| {
        labels
            .get(TEMPS_DEPLOY_ID_LABEL)
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
    };
    let Some(existing_deployment_id) = deployment_of(&existing.labels) else {
        return Ok(());
    };
    let requested = deployment_of(&request.labels);
    if requested.as_deref() == Some(existing_deployment_id.as_str()) {
        return Ok(());
    }
    warn!(
        container_name = %request.container_name,
        existing_container_id = %existing.id,
        existing_deployment_id = %existing_deployment_id,
        requested_deployment = requested.as_deref().unwrap_or("<none>"),
        "refusing to replace a container that belongs to another deployment"
    );
    Err(DeployerError::ContainerNameOwnedByAnotherDeployment(
        Box::new(ContainerNameConflict {
            container_name: request.container_name.clone(),
            existing_container_id: existing.id.clone(),
            existing_deployment_id,
            requested_deployment: requested.unwrap_or_else(|| "<none>".to_string()),
        }),
    ))
}

fn parse_inspected_port_mappings(
    ports: HashMap<String, Option<Vec<bollard::models::PortBinding>>>,
) -> Vec<PortMapping> {
    let mut mappings = Vec::new();
    for (port_key, bindings) in ports {
        let Some((container_port, protocol)) = port_key.split_once('/') else {
            continue;
        };
        let Ok(container_port) = container_port.parse() else {
            continue;
        };
        let protocol = match protocol {
            "tcp" => Protocol::Tcp,
            "udp" => Protocol::Udp,
            _ => continue,
        };
        for binding in bindings.unwrap_or_default() {
            let Some(host_port) = binding
                .host_port
                .as_deref()
                .and_then(|port| port.parse().ok())
            else {
                continue;
            };
            mappings.push(PortMapping {
                host_port,
                container_port,
                protocol: protocol.clone(),
                host_ip: binding.host_ip,
            });
        }
    }
    mappings
}

/// Map a POSIX exit code (>= 128 means "killed by signal N - 128") to a human
/// signal name. Returns None for normal-range exit codes.
fn signal_name_from_exit_code(code: i64) -> Option<&'static str> {
    if !(128..=192).contains(&code) {
        return None;
    }
    match (code - 128) as i32 {
        1 => Some("SIGHUP"),
        2 => Some("SIGINT"),
        3 => Some("SIGQUIT"),
        4 => Some("SIGILL"),
        6 => Some("SIGABRT"),
        8 => Some("SIGFPE"),
        9 => Some("SIGKILL"),
        11 => Some("SIGSEGV"),
        13 => Some("SIGPIPE"),
        14 => Some("SIGALRM"),
        15 => Some("SIGTERM"),
        _ => None,
    }
}

/// Build a short human-readable explanation of why a container is in its
/// current state. Returns None for containers that are still running, have
/// never been started, or exited cleanly with status 0 and no Docker error.
pub(crate) fn build_exit_reason(
    status: &ContainerStatus,
    oom_killed: Option<bool>,
    exit_code: Option<i64>,
    error: Option<&str>,
) -> Option<String> {
    let is_terminal = matches!(
        status,
        ContainerStatus::Exited | ContainerStatus::Dead | ContainerStatus::Stopped
    );
    if !is_terminal {
        return None;
    }
    if oom_killed == Some(true) {
        return Some(match exit_code {
            Some(code) => format!("OOMKilled (exit code {})", code),
            None => "OOMKilled".to_string(),
        });
    }
    if let Some(err) = error.filter(|e| !e.is_empty()) {
        return Some(match exit_code {
            Some(code) => format!("Error (exit code {}): {}", code, err),
            None => format!("Error: {}", err),
        });
    }
    match exit_code {
        Some(0) => None,
        Some(code) => Some(match signal_name_from_exit_code(code) {
            Some(sig) => format!("Killed by {} (exit code {})", sig, code),
            None => format!("Exit code {}", code),
        }),
        None => None,
    }
}

/// Sample container stats twice ~1s apart so the CPU delta formula has a real
/// window to work with. Docker's `one_shot: true` returns immediately but
/// leaves `precpu_stats` empty, which makes the single-sample CPU math
/// collapse to ~0% for any container that's been running long enough that
/// (cumulative_cpu_time / system_time_since_boot) rounds to zero. The 1s
/// interval matches the Docker CLI default.
/// Bytes read and written, summed over every device in a container's
/// `blkio_stats.io_service_bytes_recursive` (cgroup v1 reports `Read` and
/// `Write`, v2 reports `read` and `write`; the other operations are ignored).
fn block_io_bytes(entries: &[bollard::models::ContainerBlkioStatEntry]) -> (u64, u64) {
    let mut read = 0u64;
    let mut written = 0u64;
    for entry in entries {
        let value = entry.value.unwrap_or(0);
        match entry.op.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("read") => read = read.saturating_add(value),
            Some("write") => written = written.saturating_add(value),
            _ => {}
        }
    }
    (read, written)
}

async fn sample_container_stats_twice(
    docker: &Docker,
    container_id: &str,
) -> Result<
    (
        bollard::models::ContainerStatsResponse,
        bollard::models::ContainerStatsResponse,
    ),
    bollard::errors::Error,
> {
    use bollard::query_parameters::StatsOptions;

    let opts = StatsOptions {
        stream: false,
        one_shot: true,
    };

    let mut first_stream = docker.stats(container_id, Some(opts.clone()));
    let first = first_stream
        .try_next()
        .await?
        .ok_or_else(|| bollard::errors::Error::IOError {
            err: std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "first stats sample produced no frames",
            ),
        })?;
    drop(first_stream);

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    let mut second_stream = docker.stats(container_id, Some(opts));
    let second =
        second_stream
            .try_next()
            .await?
            .ok_or_else(|| bollard::errors::Error::IOError {
                err: std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "second stats sample produced no frames",
                ),
            })?;

    Ok((first, second))
}

/// Compute the Docker-CLI-equivalent CPU percent from two consecutive stats
/// samples.
///
/// Formula (matches `docker stats`):
/// ```text
/// cpu_delta    = current.total_usage     - previous.total_usage
/// system_delta = current.system_cpu_usage - previous.system_cpu_usage
/// percent      = (cpu_delta / system_delta) * online_cpus * 100
/// ```
///
/// Returns `None` when counters are missing or the delta is zero/negative
/// (container just started, stopped, or clock skew). A fully pinned 4-core
/// container correctly reads as 400% — we deliberately do NOT clamp to 100,
/// because the UI shows "CPU x.x% / N cores" and capping the numerator hides
/// real over-saturation.
fn cpu_percent_from_samples(
    current: &bollard::models::ContainerStatsResponse,
    previous: &bollard::models::ContainerStatsResponse,
) -> Option<f64> {
    let cur_cpu = current.cpu_stats.as_ref()?;
    let prev_cpu = previous.cpu_stats.as_ref()?;

    let cur_total = cur_cpu.cpu_usage.as_ref()?.total_usage? as i128;
    let prev_total = prev_cpu.cpu_usage.as_ref()?.total_usage? as i128;
    let cur_system = cur_cpu.system_cpu_usage? as i128;
    let prev_system = prev_cpu.system_cpu_usage? as i128;

    let cpu_delta = cur_total - prev_total;
    let system_delta = cur_system - prev_system;

    if cpu_delta <= 0 || system_delta <= 0 {
        return None;
    }

    let cpus = cur_cpu.online_cpus.unwrap_or(1).max(1) as f64;
    let percent = (cpu_delta as f64 / system_delta as f64) * cpus * 100.0;
    if percent.is_finite() && percent >= 0.0 {
        Some(percent)
    } else {
        None
    }
}

/// Subtract reclaimable page cache from raw memory usage so the number
/// matches `docker stats`'s "MEM USAGE" column.
///
/// Docker reports `usage` straight from cgroups, which includes the page
/// cache. A Postgres container with an 8 GB working set + 8 GB of file
/// cache reads back as `usage == limit` on a 16 GB cap even though only
/// half of that is real RSS. The Docker CLI compensates by subtracting:
/// - cgroup v2: `stats.inactive_file`
/// - cgroup v1: `stats.cache`
///
/// We prefer `inactive_file` (cgroup v2 is the modern default) and fall
/// back to `cache`. If neither key is present, return the raw usage —
/// better to slightly over-report than to crash on a missing field.
fn memory_usage_excluding_cache(mem: &bollard::models::ContainerMemoryStats) -> Option<u64> {
    let raw_usage = mem.usage?;
    let cache = mem
        .stats
        .as_ref()
        .and_then(|s| s.get("inactive_file").or_else(|| s.get("cache")).copied());
    match cache {
        Some(c) if c <= raw_usage => Some(raw_usage - c),
        _ => Some(raw_usage),
    }
}

/// Remove `volume`, the one a removed deployment container's uploaded secrets
/// lived in, when it carries Temps' secrets label
/// ([`temps_workload_docker::secrets::SECRETS_VOLUME_LABEL`]): a volume an
/// image declares at `/run/secrets` itself is left. Failure is logged.
async fn remove_secrets_volume(docker: &Docker, volume: &str) {
    let labelled = match docker.inspect_volume(volume).await {
        Ok(inspected) => inspected
            .labels
            .contains_key(temps_workload_docker::secrets::SECRETS_VOLUME_LABEL),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => return,
        Err(error) => {
            warn!(volume, %error, "Could not inspect the uploaded secrets volume to remove it");
            return;
        }
    };
    if !labelled {
        return;
    }
    if let Err(error) = docker
        .remove_volume(
            volume,
            None::<bollard::query_parameters::RemoveVolumeOptions>,
        )
        .await
    {
        warn!(
            volume,
            %error,
            "Could not remove the volume a removed container's uploaded secrets lived in; \
             remove it with `docker volume rm {volume}`"
        );
    }
}

/// How long a deploy attempt's secrets directory sits untouched before it
/// counts as stranded: far longer than writing it and creating the container
/// that mounts it take.
const STRANDED_SECRETS_AFTER: std::time::Duration = std::time::Duration::from_secs(15 * 60);

impl DockerRuntime {
    /// Remove the secrets directories earlier deploy attempts of
    /// `container_name` wrote and no container mounts.
    ///
    /// Each attempt writes `<name>-creating-<hex>`, and only the container
    /// that mounts it says which one is in use; an attempt interrupted before
    /// its create (a crash no guard survives) leaves a directory nothing else
    /// names. One goes only when its suffix is exactly an attempt's (so
    /// another deployment whose name merely starts with this one's is never
    /// matched), no container on the daemon mounts it, and it has been
    /// untouched for [`STRANDED_SECRETS_AFTER`]: a deploy of the same name may
    /// be between writing its directory and creating its container right now.
    /// Failures are logged.
    async fn remove_stranded_secret_dirs(&self, docker: &Docker, container_name: &str) {
        let prefix = format!(
            "{container_name}{}",
            temps_workload_docker::staging::STAGING_MARKER
        );
        // Filesystem work, off the async runtime.
        let root = self.secrets_root.clone();
        let candidates = tokio::task::spawn_blocking(move || {
            let Ok(entries) = std::fs::read_dir(&root) else {
                return Vec::new();
            };
            let stale = |path: &std::path::Path| {
                std::fs::metadata(path)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age >= STRANDED_SECRETS_AFTER)
            };
            entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    let suffix = name.strip_prefix(&prefix)?;
                    (!suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then(|| entry.path())
                })
                .filter(|path| path.is_dir() && stale(path))
                .collect::<Vec<PathBuf>>()
        })
        .await
        .unwrap_or_default();
        if candidates.is_empty() {
            return;
        }
        let listed = match docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                ..Default::default()
            }))
            .await
        {
            Ok(listed) => listed,
            Err(error) => {
                warn!(
                    container_name = %container_name,
                    %error,
                    "Could not list containers to find stranded secrets directories"
                );
                return;
            }
        };
        let mounted: std::collections::HashSet<PathBuf> = listed
            .iter()
            .flat_map(|container| container.mounts.iter().flatten())
            .filter_map(|mount| mount.source.as_deref().map(PathBuf::from))
            .collect();
        for dir in candidates.into_iter().filter(|dir| !mounted.contains(dir)) {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => info!(
                    container_name = %container_name,
                    dir = %dir.display(),
                    "Removed a secrets directory an interrupted deploy left"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!(
                    container_name = %container_name,
                    dir = %dir.display(),
                    "Failed to remove a secrets directory an interrupted deploy left: {e}"
                ),
            }
        }
    }

    /// Per-container directory that holds plaintext secret files for bind-mounting
    /// into `/run/secrets`. Lives outside `TempDir` because Docker keeps the
    /// directory open for the container lifetime; cleanup happens in
    /// `remove_container`.
    ///
    /// Lives under `secrets_root` (defaults to `$TEMPS_DATA_DIR/secrets`)
    /// rather than `/tmp` so the bind mount survives a host reboot —
    /// `/tmp` is tmpfs on most Linux distros and gets wiped, leaving
    /// containers with empty `/run/secrets` until the next redeploy.
    fn secrets_host_dir(&self, container_name: &str) -> std::io::Result<PathBuf> {
        validate_secret_dir_name(container_name)?;
        Ok(self.secrets_root.join(container_name))
    }

    /// Resolves the numeric (uid, gid) that the container will run as,
    /// by inspecting the image's `Config.User`. Used to `chown` the
    /// bind-mounted secrets directory so the app can read its secret
    /// files even when the image runs as a non-root user (e.g. distroless
    /// nonroot = 65532:65532).
    ///
    /// Falls back to `(0, 0)` — matching Docker's default when no USER is
    /// set — on inspect failure or when the USER is a named user we can't
    /// resolve without reading `/etc/passwd` from inside the image. Named
    /// users are logged as a warning so it's obvious why secrets might be
    /// unreadable for images like `node:alpine` (USER=node).
    async fn resolve_image_user(&self, image_name: &str) -> (u32, u32) {
        let Some(docker) = self.docker.cloned() else {
            // No local daemon — control-plane profile. Secret ownership
            // defaults to root; the actual deploy runs on a worker node.
            return (0, 0);
        };
        image_owner(&docker, image_name).await
    }

    async fn cleanup_created_container_after_error(
        &self,
        container_id: &str,
        error: DeployerError,
    ) -> DeployerError {
        if let Err(cleanup_error) = self.remove_container(container_id).await {
            tracing::warn!(
                container = %container_id,
                error = %cleanup_error,
                "failed to remove container after deploy error"
            );
            // Self-hosted operators have no support channel: a stale container
            // squatting the name will break every retry, so say so in the
            // error they actually see instead of only in the server log.
            return DeployerError::DeploymentFailed(format!(
                "{} (cleanup also failed: container {} could not be removed and \
                 may need `docker rm -f {}` before retrying)",
                error, container_id, container_id
            ));
        }
        error
    }

    fn map_container_status(status: &str) -> ContainerStatus {
        match status {
            "created" => ContainerStatus::Created,
            "running" => ContainerStatus::Running,
            "paused" => ContainerStatus::Paused,
            "restarting" => ContainerStatus::Running,
            "removing" => ContainerStatus::Stopped,
            "exited" => ContainerStatus::Exited,
            "dead" => ContainerStatus::Dead,
            _ => ContainerStatus::Stopped,
        }
    }

    fn workload_restart_policy(policy: &crate::RestartPolicy) -> temps_workload::RestartPolicy {
        match policy {
            crate::RestartPolicy::Never => temps_workload::RestartPolicy::Never,
            crate::RestartPolicy::Always => temps_workload::RestartPolicy::Always,
            crate::RestartPolicy::OnFailure => temps_workload::RestartPolicy::OnFailure,
            crate::RestartPolicy::UnlessStopped => temps_workload::RestartPolicy::UnlessStopped,
        }
    }

    /// Find a container by its name
    /// Returns the container ID if found, or None if not found
    #[cfg(test)]
    pub(super) async fn find_container_by_name(
        &self,
        container_name: &str,
    ) -> Result<Option<String>, DeployerError> {
        Ok(self
            .find_named_container(container_name)
            .await?
            .map(|existing| existing.id))
    }

    /// Find a container (running or stopped) whose name is exactly
    /// `container_name`, with its labels.
    async fn find_named_container(
        &self,
        container_name: &str,
    ) -> Result<Option<NamedContainer>, DeployerError> {
        let mut filters = HashMap::new();
        filters.insert("name".to_string(), vec![container_name.to_string()]);

        let options = Some(ListContainersOptions {
            all: true, // Include stopped containers
            filters: Some(filters),
            ..Default::default()
        });

        let containers = self
            .require_docker()?
            .list_containers(options)
            .await
            .map_err(|e| DeployerError::Other(format!("Failed to list containers: {}", e)))?;

        // Docker's name filter matches substrings and prefixes names with "/",
        // so compare the exact name without it.
        for container in containers {
            let exact = container.names.as_ref().is_some_and(|names| {
                names
                    .iter()
                    .any(|name| name.trim_start_matches('/') == container_name)
            });
            if !exact {
                continue;
            }
            if let Some(id) = container.id {
                return Ok(Some(NamedContainer {
                    id,
                    labels: container.labels.unwrap_or_default(),
                }));
            }
        }

        Ok(None)
    }
}

#[async_trait]
impl ContainerDeployer for DockerRuntime {
    async fn exec_in_container(
        &self,
        container_id: &str,
        command: Vec<String>,
        timeout: std::time::Duration,
    ) -> Result<crate::ExecResult, DeployerError> {
        let docker = self.require_docker()?;
        let failure = |reason: String| DeployerError::ExecFailed {
            container_id: container_id.to_string(),
            reason,
        };
        if command.is_empty() || command[0].is_empty() || timeout.is_zero() {
            return Err(failure(
                "command and positive timeout are required".to_string(),
            ));
        }
        let operation = async {
            let exec = docker
                .create_exec(
                    container_id,
                    bollard::models::ExecConfig {
                        attach_stdout: Some(true),
                        attach_stderr: Some(true),
                        cmd: Some(command),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| failure(e.to_string()))?;
            // Creating an exec does not start it. Pin Docker's canonical container
            // identity before the first start await, so cleanup cannot stop a
            // replacement that later acquires the same operator-facing name.
            let prepared = docker
                .inspect_exec(&exec.id)
                .await
                .map_err(|error| failure(error.to_string()))?;
            let pinned_id = prepared
                .container_id
                .filter(|id| {
                    id.len() == 64
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
                .ok_or_else(|| {
                    failure("probe exec did not report a canonical container ID".into())
                })?;
            let mut cleanup = ProbeExecCleanup::new(docker.clone(), pinned_id);
            let bollard::exec::StartExecResults::Attached { mut output, .. } = docker
                .start_exec(&exec.id, None::<bollard::exec::StartExecOptions>)
                .await
                .map_err(|e| failure(e.to_string()))?
            else {
                return Err(failure("probe exec unexpectedly detached".to_string()));
            };
            let mut captured = Vec::with_capacity(crate::MAX_EXEC_OUTPUT_BYTES);
            let mut truncated = false;
            while let Some(frame) = output.next().await {
                let frame = frame.map_err(|e| failure(e.to_string()))?;
                // This exec has no TTY, so Docker multiplexes every frame. bollard
                // reports the leftovers of a stream cut mid-frame as `Console` at
                // EOF rather than as an error, and a probe must not read that
                // ambiguous ending as a clean one.
                if matches!(frame, bollard::container::LogOutput::Console { .. }) {
                    return Err(failure(
                        "command output stream ended in the middle of a frame".to_string(),
                    ));
                }
                truncated |= crate::append_exec_output(&mut captured, frame.as_ref());
            }
            let inspect = docker
                .inspect_exec(&exec.id)
                .await
                .map_err(|e| failure(e.to_string()))?;
            if inspect.running != Some(false) {
                return Err(failure(
                    "command completion could not be confirmed".to_string(),
                ));
            }
            // Positive stopped state is the only proof that no command remains.
            cleanup.disarm();
            let exit_code = inspect
                .exit_code
                .ok_or_else(|| failure("completed command has no exit code".to_string()))?;
            Ok(crate::ExecResult {
                exit_code,
                output: crate::exec_output_string(&captured),
                truncated,
            })
        };
        match tokio::time::timeout(timeout, operation).await {
            Ok(result) => result,
            Err(_) => {
                // Dropping the armed guard also handles an outer deadline, task
                // cancellation, a broken output stream or ambiguous inspection.
                Err(DeployerError::ExecTimeout {
                    container_id: container_id.to_string(),
                    timeout_secs: timeout.as_secs(),
                })
            }
        }
    }

    async fn deploy_container(
        &self,
        request: DeployRequest,
    ) -> Result<DeployResult, DeployerError> {
        info!(
            "Deploying container {} from image {}",
            request.container_name, request.image_name
        );

        self.ensure_network_exists().await?;

        // A container already holding this name is removed and replaced only
        // when it belongs to the same deployment (a retried deploy). One
        // labelled with another deployment is never touched: replacing it
        // would silently destroy that deployment's running app.
        match self.find_named_container(&request.container_name).await {
            Ok(Some(existing)) => {
                ensure_replaceable(&request, &existing)?;
                info!(
                    "🔄 Container {} already exists ({}), removing it before redeployment",
                    request.container_name, existing.id
                );

                // Stop the container if it's running
                if let Err(e) = self.stop_container(&existing.id).await {
                    warn!(
                        "⚠️  Failed to stop existing container {}: {}",
                        existing.id, e
                    );
                }

                // Remove the container
                if let Err(e) = self.remove_container(&existing.id).await {
                    return Err(DeployerError::DeploymentFailed(format!(
                        "Failed to remove existing container {}: {}",
                        existing.id, e
                    )));
                }

                info!("✅ Removed existing container {}", existing.id);
            }
            Ok(None) => {
                debug!("No existing container with name {}", request.container_name);
            }
            Err(e) => {
                warn!("⚠️  Error checking for existing container: {}", e);
            }
        }

        // ADR-055 phase 1: the request is built by the Docker driver from an
        // instance spec. The golden captures in
        // `tests/golden_container_create.rs` pin it to the request this
        // function built by hand before.
        let ports: Vec<temps_workload::PortBinding> = request
            .port_mappings
            .iter()
            .map(|port_mapping| {
                let binding = self.host_port_binding(port_mapping);
                temps_workload::PortBinding {
                    container_port: port_mapping.container_port,
                    protocol: match port_mapping.protocol {
                        crate::Protocol::Tcp => temps_workload::PortProtocol::Tcp,
                        crate::Protocol::Udp => temps_workload::PortProtocol::Udp,
                    },
                    host_ip: binding.host_ip.unwrap_or_default(),
                    host_port: binding.host_port.and_then(|p| p.parse().ok()),
                }
            })
            .collect();

        // When secrets are present, materialize them as files in a per-container
        // host directory (mode 0700) and bind-mount that directory into the
        // container at /run/secrets (read-only). A containerized control
        // plane cannot do that — the daemon resolves the bind source on the
        // host, where the directory does not exist — so it uploads the files
        // into the created container instead (see `upload_secrets` below).
        //
        // The bind matches how Docker Swarm
        // delivers secrets: directory is created by the mount itself, so it
        // works with any image (no requirement that /run/secrets pre-exist),
        // and files are visible from container start (no race with start).
        //
        // Trade-off vs tmpfs: plaintext lives on the host filesystem under
        // `secrets_root` ($TEMPS_DATA_DIR/secrets by default) until the
        // container is removed. We deliberately use a persistent path
        // rather than `std::env::temp_dir()` so the bind mount survives a
        // host reboot — `/tmp` is tmpfs on most Linux distros, and the
        // mount would otherwise point at an empty directory after a
        // restart, forcing a redeploy. The directory is mode 0700
        // root-owned; individual files are mode 0400. Cleanup is handled
        // in `remove_container`.
        let (secrets_bind, secrets_dir) = if request.secrets.is_empty() || self.upload_secrets {
            (None, None)
        } else {
            // One directory per deploy attempt, not per container name: two
            // overlapping deploys of one name must never share (and so never
            // delete) each other's files. Removal finds it from the
            // container's own `/run/secrets` mount.
            let host_dir = self
                .secrets_host_dir(&temps_workload_docker::staging::staging_name(
                    &request.container_name,
                ))
                .map_err(|e| DeployerError::SecretMountFailed {
                    container_name: request.container_name.clone(),
                    reason: format!("derive host dir: {}", e),
                })?;
            // Resolve the image's USER so we can chown the secret files to
            // the uid that the container will actually run as — otherwise
            // mode-0400 root-owned files are unreadable by nonroot images.
            let owner = self.resolve_image_user(&request.image_name).await;
            if let Err(e) = write_secrets_to_host_dir(&host_dir, &request.secrets, Some(owner)) {
                // A write that failed partway (a full disk) may have left
                // some files: nothing else ever names this attempt's
                // directory, so it goes now.
                temps_workload_docker::secrets::remove_secrets_dir(&host_dir);
                return Err(DeployerError::SecretMountFailed {
                    container_name: request.container_name.clone(),
                    reason: format!("write host dir {}: {}", host_dir.display(), e),
                });
            }
            // Docker bind-mount syntax: "<host_path>:<container_path>:<options>"
            (
                Some(format!("{}:/run/secrets:ro", host_dir.display())),
                Some(host_dir),
            )
        };

        let dns_for_container = self.dns_for_container();

        // ADR 045: this host's own grant decides, not the caller. The control
        // plane only says "this is project X"; the answer comes from the
        // environment of the process creating the container.
        let docker_socket_bind = docker_socket_bind_for(
            &self.docker_socket_grant,
            request.project_slug.as_deref(),
            request.control_plane_grants_socket,
        );
        if docker_socket_bind.is_some() {
            // Carries a stable `event` field so host-side log shipping can
            // select these lines without pattern-matching prose. The control
            // plane's audit record for the same mount is written from this
            // host's *self-report* and is therefore not tamper-evident against
            // a compromise of this host; this line is the independent,
            // host-local record of the same fact (ADR 045).
            warn!(
                event = "docker_socket_mounted",
                container_name = %request.container_name,
                project_slug = request.project_slug.as_deref().unwrap_or("<unknown>"),
                "Mounting the host Docker socket into this container: the project is named in \
                 {}. It is root-equivalent on this host.",
                temps_core::docker_socket_grant::DOCKER_SOCKET_PROJECTS_ENV
            );
        }

        // A limit of 0 is the explicit "uncapped" sentinel: leave Docker's
        // memory cap unset so the container runs unlimited. Swap is capped at
        // the memory limit so the advertised hard cap is real (Docker would
        // otherwise let a "512 MB" app reach ~1 GiB of memory+swap).
        let memory_bytes = request
            .resource_limits
            .memory_limit_mb
            .filter(|&mb| mb > 0)
            .map(|mb| mb as i64 * 1024 * 1024);
        let spec = temps_workload::InstanceSpec {
            owner: temps_workload::WorkloadRef::new(temps_workload::WorkloadKind::Deployment, 0),
            name: request.container_name.clone(),
            image: request.image_name.clone(),
            platform: None,
            env: request
                .environment_vars
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            // Delivered through `secrets_bind`, prepared above, or uploaded
            // once the container exists.
            secret_files: Vec::new(),
            command: request.command.clone(),
            entrypoint: request.entrypoint.clone(),
            workdir: None,
            user: None,
            ports,
            restart: Self::workload_restart_policy(&request.restart_policy),
            limits: temps_workload::InstanceLimits {
                nano_cpus: request
                    .resource_limits
                    .cpu_limit
                    .map(|cores| (cores * 1_000_000_000.0) as i64),
                memory_bytes,
                memory_swap_bytes: memory_bytes,
                pids: None,
                disk_mb: None,
                ..temps_workload::InstanceLimits::default()
            },
            log_rotation: request
                .log_config
                .as_ref()
                .map(|lc| temps_workload::LogRotation {
                    max_size: lc.max_size.clone(),
                    max_file: lc.max_file,
                }),
            // Used by the log aggregator for container discovery.
            labels: request
                .labels
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            security: if docker_socket_bind.is_some() {
                temps_workload::SecurityProfile::HostPrivileged
            } else {
                temps_workload::SecurityProfile::Trusted
            },
            // The project's allow-listed opt-in, added after `cap_drop: ALL`.
            // Empty (the default) keeps the request unchanged.
            capabilities: request.allowed_capabilities.clone(),
        };
        let attachments = temps_workload::Attachments {
            network: temps_workload::NetworkAttachment {
                primary: Some(self.network_name.clone()),
                dns: dns_for_container,
                ..Default::default()
            },
            volumes: Vec::new(),
        };
        // Secrets first, then the socket: binds are collected, never
        // assigned, so neither can drop the other.
        let binds: Vec<String> = secrets_bind
            .into_iter()
            .chain(docker_socket_bind.map(str::to_string))
            .collect();

        // Create container — require the daemon here (as late as possible).
        // If Docker is unavailable, ensure_network_exists() above already
        // returned DockerUnavailable; this call is the guard for paths that
        // skip network creation (e.g. when it already exists).
        let docker = match self.require_docker() {
            Ok(docker) => docker,
            Err(error) => {
                if let Some(dir) = &secrets_dir {
                    temps_workload_docker::secrets::remove_secrets_dir(dir);
                }
                return Err(error);
            }
        };
        // Until this function returns the container, nothing else knows it
        // or the secrets written for it exist: a deploy cancelled (or a
        // create failed) from here on deletes them. Nothing between writing
        // the secrets and here awaits, so a cancelled deploy cannot leave
        // them unguarded.
        let mut created = CreatedContainerCleanup::new(docker.clone(), secrets_dir);
        // With steps after the create (uploaded secrets, extra networks), the
        // container is built under a staging name and takes its real name
        // just before it starts: a deploy interrupted in between (a crash no
        // guard survives) leaves nothing under the name that recovery would
        // start half-configured (see `temps_workload_docker::staging`).
        let staged = (self.upload_secrets && !request.secrets.is_empty())
            || !request.extra_networks.is_empty()
            || self.overlay_network_name().is_some();
        let staging_spec;
        let create_spec = if staged {
            staging_spec = temps_workload::InstanceSpec {
                name: temps_workload_docker::staging::staging_name(&request.container_name),
                ..spec.clone()
            };
            &staging_spec
        } else {
            &spec
        };
        // Uploaded secrets go in a volume of the container's own, never its
        // writable layer, which `docker commit` and `docker export` carry.
        let mounts = if self.upload_secrets && !request.secrets.is_empty() {
            vec![temps_workload_docker::secrets::uploaded_secrets_mount()]
        } else {
            Vec::new()
        };
        let container = temps_workload_docker::DockerDriver::new(docker.as_ref().clone())
            .create_with_mounts(create_spec, &attachments, binds, mounts)
            .await
            .map_err(|e| {
                let reason = match e {
                    temps_workload::DriverError::Runtime { reason, .. } => reason,
                    other => other.to_string(),
                };
                DeployerError::DeploymentFailed(format!("Failed to create container: {}", reason))
            })?;
        created.created(&container.id);

        // Secrets go in before anything can start the container: one that
        // runs without them is worse than none.
        if self.upload_secrets && !request.secrets.is_empty() {
            // The created container can name its user (`USER node`); resolve
            // it from the container's own account files.
            let uploaded =
                match temps_workload_docker::secrets::container_owner(&docker, &container.id).await
                {
                    Ok(owner) => {
                        temps_workload_docker::secrets::upload_secrets(
                            &docker,
                            &container.id,
                            &request.secrets,
                            owner,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
            if let Err(error) = uploaded {
                return Err(self
                    .cleanup_created_container_after_error(
                        &container.id,
                        DeployerError::SecretMountFailed {
                            container_name: request.container_name.clone(),
                            reason: error.to_string(),
                        },
                    )
                    .await);
            }
        }

        // Write the host-owned receipt before the candidate can be assigned a
        // runtime probe. Failure must not leave an untracked application.
        if let Err(error) = crate::runtime_health::record_creation(
            &docker,
            &crate::runtime_health::data_root(),
            &container.id,
            &request,
        )
        .await
        {
            return Err(self
                .cleanup_created_container_after_error(
                    &container.id,
                    DeployerError::DeploymentFailed(format!(
                        "Cannot persist runtime health ownership receipt: {error}"
                    )),
                )
                .await);
        }

        // Multi-host overlay: best-effort additional attach to `temps-overlay`
        // (or whatever the operator configured). Containers always boot with
        // their primary network interface (`temps-app-network`); the overlay
        // attachment is purely additive and silently no-ops when the overlay
        // network isn't present yet on this node.
        if let Err(e) = self.maybe_attach_overlay(&container.id).await {
            return Err(self
                .cleanup_created_container_after_error(&container.id, e)
                .await);
        }

        if let Err(e) = self
            .attach_required_networks(&container.id, &request.extra_networks)
            .await
        {
            return Err(self
                .cleanup_created_container_after_error(&container.id, e)
                .await);
        }

        if staged {
            if let Err(error) = temps_workload_docker::staging::rename_to_final(
                &docker,
                &container.id,
                &request.container_name,
            )
            .await
            {
                return Err(self
                    .cleanup_created_container_after_error(
                        &container.id,
                        DeployerError::DeploymentFailed(format!(
                            "Cannot give the finished container its name '{}': {error}",
                            request.container_name
                        )),
                    )
                    .await);
            }
        }

        // Start container
        if let Err(e) = docker
            .start_container(&container.id, None::<StartContainerOptions>)
            .await
            .map_err(|e| {
                DeployerError::DeploymentFailed(format!("Failed to start container: {}", e))
            })
        {
            return Err(self
                .cleanup_created_container_after_error(&container.id, e)
                .await);
        }

        // Only a deployment that binds host secrets can have left a stranded
        // directory of its own.
        if !self.upload_secrets && !request.secrets.is_empty() {
            self.remove_stranded_secret_dirs(&docker, &request.container_name)
                .await;
        }

        // Install overlay peer routes inside the container's netns.
        // Must run *after* start_container — `docker inspect` only
        // reports a non-zero PID for a running container, and route
        // injection uses `nsenter -t <pid> -n ip route ...`.
        self.install_overlay_peer_routes(&container.id).await;

        // Get the first port mapping for the result
        let (container_port, requested_host_port) = request
            .port_mappings
            .first()
            .map(|pm| (pm.container_port, pm.host_port))
            .unwrap_or((0, 0));

        // When host_port was 0 (Docker picks), inspect the container to get the actual port
        let host_port = if requested_host_port == 0 && container_port > 0 {
            let inspect = match docker
                .inspect_container(&container.id, None::<InspectContainerOptions>)
                .await
                .map_err(|e| {
                    DeployerError::DeploymentFailed(format!(
                        "Failed to inspect container {} for port mapping: {}",
                        container.id, e
                    ))
                }) {
                Ok(inspect) => inspect,
                Err(e) => {
                    return Err(self
                        .cleanup_created_container_after_error(&container.id, e)
                        .await);
                }
            };

            let port_key = format!("{}/tcp", container_port);
            match inspect
                .network_settings
                .and_then(|ns| ns.ports)
                .and_then(|ports| ports.get(&port_key).cloned())
                .flatten()
                .and_then(|bindings| bindings.first().cloned())
                .and_then(|binding| binding.host_port)
                .and_then(|p| p.parse::<u16>().ok())
                .ok_or_else(|| {
                    DeployerError::DeploymentFailed(format!(
                        "Container {} has no host port binding for {}",
                        container.id, port_key
                    ))
                }) {
                Ok(host_port) => host_port,
                Err(e) => {
                    return Err(self
                        .cleanup_created_container_after_error(&container.id, e)
                        .await);
                }
            }
        } else {
            requested_host_port
        };

        created.disarm();
        Ok(DeployResult {
            container_id: container.id,
            container_name: request.container_name,
            container_port,
            host_port,
            status: ContainerStatus::Running,
            docker_socket_mounted: docker_socket_bind.is_some(),
        })
    }

    async fn start_container(&self, container_id: &str) -> Result<(), DeployerError> {
        self.require_docker()?
            .start_container(container_id, None::<StartContainerOptions>)
            .await
            .map_err(|e| start_error(container_id, e))?;
        Ok(())
    }

    async fn stop_container(&self, container_id: &str) -> Result<(), DeployerError> {
        self.stop_container_with_grace(container_id, DEFAULT_STOP_GRACE)
            .await
    }

    async fn stop_container_with_grace(
        &self,
        container_id: &str,
        grace: std::time::Duration,
    ) -> Result<(), DeployerError> {
        let docker = self.require_docker()?;
        stop_request_client(&docker, grace)
            .stop_container(
                container_id,
                Some(StopContainerOptions {
                    t: Some(stop_grace_seconds(grace)),
                    signal: None,
                }),
            )
            .await
            .map_err(|error| stop_error(container_id, error))?;
        Ok(())
    }

    async fn pause_container(&self, container_id: &str) -> Result<(), DeployerError> {
        self.require_docker()?
            .pause_container(container_id)
            .await
            .map_err(|e| DeployerError::Other(format!("Failed to pause container: {}", e)))?;
        Ok(())
    }

    async fn resume_container(&self, container_id: &str) -> Result<(), DeployerError> {
        self.require_docker()?
            .unpause_container(container_id)
            .await
            .map_err(|e| DeployerError::Other(format!("Failed to resume container: {}", e)))?;
        Ok(())
    }

    async fn remove_container(&self, container_id: &str) -> Result<(), DeployerError> {
        let docker = self.require_docker()?;

        // Inspect before removal: only the container's own record names its
        // secrets volume and secrets directory, and it is gone once the
        // container is. A container already gone (404) has nothing left to
        // find; any other failure stops here, so a retry can still find them
        // rather than leave plaintext secrets behind.
        let inspected = match docker
            .inspect_container(container_id, None::<InspectContainerOptions>)
            .await
        {
            Ok(inspected) => Some(inspected),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => None,
            Err(error) => {
                return Err(DeployerError::Other(format!(
                    "Cannot remove container '{container_id}' yet: inspecting it first failed, \
                     and without that its uploaded secrets volume and secrets directory could \
                     not be found afterwards; retry the removal: {error}"
                )))
            }
        };
        let immutable_id = inspected
            .as_ref()
            .and_then(|container| container.id.clone())
            .unwrap_or_else(|| container_id.to_string());
        // The secrets directory this container mounts, when it is one of
        // ours: each deploy attempt writes its own.
        let mounted_secrets = inspected
            .as_ref()
            .and_then(|container| container.mounts.as_ref())
            .and_then(|mounts| {
                mounts
                    .iter()
                    .find(|mount| mount.destination.as_deref() == Some("/run/secrets"))
            })
            .and_then(|mount| mount.source.as_deref())
            .map(PathBuf::from)
            .filter(|dir| dir.starts_with(&self.secrets_root) && *dir != self.secrets_root);
        // The volume its uploaded secrets live in, if any. Only that one goes
        // with the container: any other anonymous volume (an image's
        // `VOLUME /data`) may hold application data an operator recovers.
        let secrets_volume = inspected
            .as_ref()
            .and_then(|container| container.mounts.as_ref())
            .and_then(|mounts| {
                mounts.iter().find(|mount| {
                    mount.destination.as_deref() == Some("/run/secrets")
                        && mount.typ.as_deref() == Some("volume")
                })
            })
            .and_then(|mount| mount.name.clone());
        let container_name = inspected
            .and_then(|container| container.name)
            .map(|name| name.trim_start_matches('/').to_string());

        let removal_result = docker
            .remove_container(
                container_id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|error| match error {
                bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    message,
                } => DeployerError::ContainerNotFound(message),
                other => DeployerError::Other(format!("Failed to remove container: {other}")),
            });

        let should_cleanup_secrets = matches!(
            &removal_result,
            Ok(()) | Err(DeployerError::ContainerNotFound(_))
        );
        if should_cleanup_secrets {
            if let Some(volume) = &secrets_volume {
                remove_secrets_volume(&docker, volume).await;
            }
            crate::runtime_health::forget_creation(
                &crate::runtime_health::data_root(),
                &immutable_id,
            );
            if let (Some(name), Some(_)) = (&container_name, &mounted_secrets) {
                self.remove_stranded_secret_dirs(&docker, name).await;
            }
            if let Some(dir) = mounted_secrets {
                if let Err(e) = std::fs::remove_dir_all(&dir) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        warn!(
                            "Failed to clean up secrets host dir {}: {}",
                            dir.display(),
                            e
                        );
                    }
                }
            } else if let Some(name) = container_name {
                // A container deployed before secrets went per attempt.
                match self.secrets_host_dir(&name) {
                    Ok(dir) if dir.exists() => {
                        if let Err(e) = std::fs::remove_dir_all(&dir) {
                            warn!(
                                "Failed to clean up secrets host dir {}: {}",
                                dir.display(),
                                e
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(error) => warn!(
                        container_name = %name,
                        %error,
                        "Skipping secrets host dir cleanup for invalid container name"
                    ),
                }
            }
        }

        removal_result?;

        Ok(())
    }

    async fn get_container_info(&self, container_id: &str) -> Result<ContainerInfo, DeployerError> {
        let container = self
            .require_docker()?
            .inspect_container(container_id, None::<InspectContainerOptions>)
            .await
            .map_err(|error| inspect_error(container_id, error))?;

        // Pull host_config out before state/config so we can read the CPU
        // limit (nano_cpus) without re-borrowing the moved container value.
        let host_config = container.host_config.clone();
        let state = container.state.unwrap_or_default();
        let config = container.config.unwrap_or_default();
        let container_labels = config.labels.clone().unwrap_or_default();

        // Parse environment variables
        let env_vars = config
            .env
            .unwrap_or_default()
            .into_iter()
            .filter_map(|env_str| {
                let parts: Vec<&str> = env_str.splitn(2, '=').collect();
                if parts.len() == 2 {
                    Some((parts[0].to_string(), parts[1].to_string()))
                } else {
                    None
                }
            })
            .collect();

        // Parse port mappings
        let port_mappings = container
            .network_settings
            .and_then(|ns| ns.ports)
            .map(parse_inspected_port_mappings)
            .unwrap_or_default();

        let status =
            Self::map_container_status(&state.status.map(|s| s.to_string()).unwrap_or_default());

        // Capture exit metadata so the API/UI can show *why* a container is
        // gone instead of a bare "Exited". Docker only populates these once
        // the container has actually exited; for running containers they
        // remain None.
        let oom_killed = state.oom_killed;
        let exit_code_i64 = state.exit_code;
        let exit_code: Option<i32> = exit_code_i64.and_then(|c| i32::try_from(c).ok());
        // Trim Docker's empty-string "no error" sentinel; only surface a real message.
        let error_message = state.error.and_then(|e| {
            let trimmed = e.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });
        // FinishedAt comes back as RFC3339; "0001-01-01T00:00:00Z" means
        // never-finished, which we treat as None.
        let parse_docker_ts = |s: &str| -> Option<chrono::DateTime<chrono::Utc>> {
            if s.is_empty() || s.starts_with("0001-01-01") {
                None
            } else {
                chrono::DateTime::parse_from_rfc3339(s)
                    .ok()
                    .map(|dt| dt.with_timezone(&chrono::Utc))
            }
        };
        let finished_at = state.finished_at.as_deref().and_then(parse_docker_ts);
        let started_at = state.started_at.as_deref().and_then(parse_docker_ts);

        // Translate Docker's nano_cpus to whole-core units so the UI can
        // render "0.5 / 1.0 cores" without doing the divide. None when no
        // limit was set on the container (host_config absent or nano_cpus 0).
        let cpu_limit_cores = host_config
            .as_ref()
            .and_then(|hc| hc.nano_cpus)
            .filter(|nc| *nc > 0)
            .map(|nc| nc as f64 / 1_000_000_000.0);

        let exit_reason =
            build_exit_reason(&status, oom_killed, exit_code_i64, error_message.as_deref());

        Ok(ContainerInfo {
            container_id: container.id.unwrap_or_default(),
            container_name: container
                .name
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_string(),
            image_name: config.image.unwrap_or_default(),
            status,
            created_at: container
                .created
                .and_then(|dt| {
                    chrono::DateTime::from_timestamp(dt.unix_timestamp(), dt.nanosecond())
                })
                .unwrap_or_else(chrono::Utc::now),
            ports: port_mappings,
            environment_vars: env_vars,
            restart_count: container.restart_count,
            labels: container_labels,
            exit_code,
            exit_reason,
            oom_killed,
            error_message,
            finished_at,
            started_at,
            cpu_limit_cores,
        })
    }

    async fn get_container_stats(
        &self,
        container_id: &str,
    ) -> Result<crate::ContainerStats, DeployerError> {
        // Get container info first to get the name and cpu_limit
        let container_info = self.get_container_info(container_id).await?;

        // Sample twice ~1s apart so CPU% has a real delta window — Docker's
        // `one_shot: true` doesn't populate `precpu_stats`, so the
        // single-sample math collapses to (cumulative cpu time / system time
        // since boot) which is ~0% for any long-running container. This is
        // the same pattern `docker stats` uses internally.
        let docker = self.require_docker()?;
        let (first, second) = sample_container_stats_twice(&docker, container_id)
            .await
            .map_err(|e| DeployerError::Other(format!("Failed to get container stats: {}", e)))?;

        let cpu_percent = cpu_percent_from_samples(&second, &first).unwrap_or(0.0);

        // Host core count at sample time. For a container with no CPU limit
        // this is its real ceiling — `cpu_utilization_percent()` needs it to
        // avoid treating one saturated core on a multi-core host as 100%.
        let online_cpus = second
            .cpu_stats
            .as_ref()
            .and_then(|cpu| cpu.online_cpus)
            .filter(|cpus| *cpus > 0);

        // Memory: subtract page cache (matches `docker stats` MEM USAGE).
        // cgroup v2 → `inactive_file`, cgroup v1 → `cache`. Both are
        // reclaimable file pages that the kernel counts as `usage` but
        // shouldn't show up as the container's working set.
        let memory_stats = second.memory_stats.as_ref();
        let memory_bytes = memory_stats
            .and_then(memory_usage_excluding_cache)
            .unwrap_or(0);
        let memory_limit_bytes = memory_stats.and_then(|ms| ms.limit);

        let memory_percent = match memory_limit_bytes {
            Some(limit) if limit > 0 => {
                Some(((memory_bytes as f64 / limit as f64) * 100.0).clamp(0.0, 100.0))
            }
            _ => None,
        };

        // Extract network stats from the latest sample.
        let default_networks = Default::default();
        let networks_stats = second.networks.as_ref().unwrap_or(&default_networks);
        let (network_rx_bytes, network_tx_bytes) =
            if let Some(net_stat) = networks_stats.values().next() {
                (
                    net_stat.rx_bytes.unwrap_or(0),
                    net_stat.tx_bytes.unwrap_or(0),
                )
            } else {
                (0, 0)
            };

        let (block_read_bytes, block_write_bytes) = second
            .blkio_stats
            .as_ref()
            .and_then(|blkio| blkio.io_service_bytes_recursive.as_deref())
            .map(block_io_bytes)
            .unzip();

        Ok(crate::ContainerStats {
            container_id: container_info.container_id,
            container_name: container_info.container_name,
            cpu_percent,
            cpu_limit_cores: container_info.cpu_limit_cores,
            online_cpus,
            memory_bytes,
            memory_limit_bytes,
            memory_percent,
            network_rx_bytes,
            network_tx_bytes,
            block_read_bytes,
            block_write_bytes,
            restart_count: container_info.restart_count,
            started_at: container_info.started_at,
            timestamp: chrono::Utc::now(),
        })
    }

    async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DeployerError> {
        let containers = self
            .require_docker()?
            .list_containers(Some(ListContainersOptions {
                all: true,
                ..Default::default()
            }))
            .await
            .map_err(|e| DeployerError::Other(format!("Failed to list containers: {}", e)))?;

        let mut container_infos = Vec::new();

        for container in containers {
            if let Some(id) = container.id {
                match self.get_container_info(&id).await {
                    Ok(info) => container_infos.push(info),
                    Err(e) => warn!("Failed to get info for container {}: {}", id, e),
                }
            }
        }

        Ok(container_infos)
    }

    async fn get_container_logs(&self, container_id: &str) -> Result<String, DeployerError> {
        let docker = self.require_docker()?;
        let mut logs_stream = docker.logs(
            container_id,
            Some(LogsOptions {
                stdout: true,
                stderr: true,
                tail: "10000".to_string(),
                ..Default::default()
            }),
        );
        let mut logs = DockerLogTail::new(MAX_CONTAINER_LOG_BYTES);

        while let Some(chunk) = logs_stream.try_next().await.map_err(|error| {
            DeployerError::Other(format!(
                "Failed to read logs for container '{container_id}': {error}"
            ))
        })? {
            logs.push(chunk.into_bytes());
        }

        Ok(logs.into_string())
    }

    async fn file_capabilities(
        &self,
        container_id: &str,
        path: &str,
    ) -> Result<Option<temps_workload::FileCapabilities>, DeployerError> {
        use super::file_capabilities::{valid_lookup_path, MAX_SYMLINK_HOPS};
        let failed = |path: &str, reason: String| {
            DeployerError::file_capabilities(container_id, path, "the local Docker daemon", reason)
        };
        let invalid =
            |path: &str| failed(path, "the path is not absolute or is too long".to_string());
        if !valid_lookup_path(path) {
            return Err(invalid(path));
        }
        let docker = self.require_docker()?;
        // Docker cleans a `..` in the requested path lexically, so resolve
        // the path itself first, as the kernel did when it ran it
        // (`/app/dir/../real` with `/app/dir -> /opt/bin` is `/opt/real`).
        // A path without `..` needs no directory checks.
        let mut current = resolve_in_container(&docker, container_id, path, "/", path)
            .await
            .map_err(|(at, reason)| failed(&at, reason))?;
        for _ in 0..=MAX_SYMLINK_HOPS {
            if !valid_lookup_path(&current) {
                return Err(invalid(&current));
            }
            let head = read_archive_head(&docker, container_id, &current)
                .await
                .map_err(|reason| failed(&current, reason))?;
            if let Some(target) = head.link_name.as_deref() {
                current = resolve_in_container(&docker, container_id, &current, &current, target)
                    .await
                    .map_err(|(at, reason)| failed(&at, reason))?;
                continue;
            }
            return match head.capability_xattr() {
                None => Ok(None),
                Some(raw) => temps_workload::decode_file_capabilities(raw)
                    .map(Some)
                    .ok_or_else(|| {
                        failed(
                            &current,
                            "its security.capability value is not capability data".to_string(),
                        )
                    }),
            };
        }
        Err(failed(
            path,
            format!("more than {MAX_SYMLINK_HOPS} symlinks to follow"),
        ))
    }

    async fn stream_container_logs(
        &self,
        container_id: &str,
    ) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, DeployerError> {
        let docker = self.require_docker()?;
        let logs_stream = docker
            .logs(
                container_id,
                Some(LogsOptions {
                    stdout: true,
                    stderr: true,
                    follow: true,
                    ..Default::default()
                }),
            )
            .map(|chunk| match chunk {
                Ok(c) => String::from_utf8_lossy(&c.into_bytes()).to_string(),
                Err(e) => format!("Error reading logs: {}", e),
            });

        Ok(Box::new(Box::pin(logs_stream)))
    }

    async fn image_exists(&self, image_name: &str) -> Result<bool, DeployerError> {
        match self.require_docker()?.inspect_image(image_name).await {
            Ok(_) => Ok(true),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(false),
            Err(e) => Err(DeployerError::Other(format!(
                "Failed to check image '{}': {}",
                image_name, e
            ))),
        }
    }

    async fn remove_unused_images(
        &self,
        requests: &[crate::ImageRemovalRequest],
    ) -> Result<Vec<crate::ImageRemovalOutcome>, DeployerError> {
        let docker = self.require_docker()?;
        temps_docker_util::remove_unused_images(&docker, requests)
            .await
            .map_err(|source| DeployerError::ImageInventory {
                location: "the local Docker daemon".to_string(),
                operation: "remove images",
                source: Box::new(source),
            })
    }

    async fn list_owned_images(
        &self,
        owner: &str,
        project_id: i32,
        after: Option<&crate::ListCursor>,
    ) -> Result<crate::LabelledImages, DeployerError> {
        let docker = self.require_docker()?;
        let project = project_id.to_string();
        temps_docker_util::list_labelled_images(
            &docker,
            &[
                (crate::IMAGE_OWNER_LABEL, owner),
                (crate::IMAGE_PROJECT_LABEL, project.as_str()),
            ],
            crate::build_protocol::IMAGE_LABEL_PREFIX,
            true,
            after,
        )
        .await
        .map_err(|source| DeployerError::ImageInventory {
            location: "the local Docker daemon".to_string(),
            operation: "list a deleted project's images",
            source: Box::new(source),
        })
    }
}

/// Where `target`, the target of a symlink at `link` (or an absolute path,
/// with `link` `/`), leads inside a container, resolving `..` the way the
/// kernel does ([`super::file_capabilities::resolve_link`]). `subject` names
/// the path in an error, which is the path it concerns and the reason.
async fn resolve_in_container(
    docker: &std::sync::Arc<Docker>,
    container_id: &str,
    subject: &str,
    link: &str,
    target: &str,
) -> Result<String, (String, String)> {
    use super::file_capabilities::{resolve_link, ResolveLinkError, MAX_PARENT_LOOKUPS};
    resolve_link(link, target, |directory| {
        let docker = docker.clone();
        async move {
            read_archive_head(&docker, container_id, &directory)
                .await
                .map(|head| head.link_name)
        }
    })
    .await
    .map_err(|error| match error {
        ResolveLinkError::Lookup { path, error } => (path, error),
        ResolveLinkError::TooManyLookups => (
            subject.to_string(),
            format!("resolving it needs more than {MAX_PARENT_LOOKUPS} directory checks"),
        ),
    })
}

/// The leading headers of Docker's one-entry archive of `path` in a
/// container (a file, a directory or a symlink, which is not followed).
/// Reads only until the entry's header is complete, never more than
/// `MAX_HEAD_BYTES`: the stream, and the file body or directory contents
/// behind the header, is dropped as soon as it is. Errors are the reason.
async fn read_archive_head(
    docker: &Docker,
    container_id: &str,
    path: &str,
) -> Result<super::file_capabilities::TarHead, String> {
    use super::file_capabilities::{
        parse_tar_head, valid_lookup_path, TarHeadError, MAX_HEAD_BYTES,
    };
    if !valid_lookup_path(path) {
        return Err("the path is not absolute or is too long".to_string());
    }
    let mut stream = docker.download_from_container(
        container_id,
        Some(
            bollard::query_parameters::DownloadFromContainerOptionsBuilder::new()
                .path(path)
                .build(),
        ),
    );
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match parse_tar_head(&buf) {
            Ok(head) => return Ok(head),
            Err(TarHeadError::Incomplete) if buf.len() < MAX_HEAD_BYTES => {}
            Err(TarHeadError::Incomplete) => {
                return Err(format!("its archive headers exceed {MAX_HEAD_BYTES} bytes"))
            }
            Err(TarHeadError::Malformed(what)) => {
                return Err(format!("unreadable archive ({what})"))
            }
            Err(TarHeadError::Empty) => return Err("the archive has no entry".to_string()),
        }
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
            .await
            .map_err(|_| "Docker did not answer within 10s".to_string())?;
        match chunk {
            Some(Ok(bytes)) => {
                let room = MAX_HEAD_BYTES.saturating_sub(buf.len());
                buf.extend_from_slice(&bytes[..bytes.len().min(room)]);
            }
            Some(Err(error)) => return Err(error.to_string()),
            None => return Err("the archive ended before the file's header".to_string()),
        }
    }
}

#[cfg(test)]
mod tests;
