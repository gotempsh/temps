// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Handing a sandbox's workspace back to Temps when the sandbox goes away.
//!
//! The sandbox user owns its workspace: every start chowns it to that user,
//! so the tools inside can write. Temps itself then works on the same
//! directory from outside: it removes it when a sandbox is destroyed, and
//! replaces it when a workspace is restored. Running as root, Temps can do
//! that whatever the owner. Running unprivileged (its own container image
//! runs as a non-root user without `CAP_CHOWN`), it cannot even delete a file
//! the sandbox wrote, and every destroyed sandbox would leave its working
//! tree on disk for good.
//!
//! So a destroy hands the files back first. The sandbox's own image chowns
//! the workspace to Temps' user and gives that user write access to every
//! directory in it (the sandbox may have made one read-only, and its new
//! owner still could not delete its entries), in a short-lived container
//! that mounts the workspace exactly as the sandbox did, has no network, and
//! holds only the capabilities that needs. Temps' own process never needs a
//! privilege for it.

use super::*;
use std::time::Duration;

/// Label on the short-lived container, so a leftover one is recognisable.
pub(super) const RECLAIM_LABEL: &str = "sh.temps.sandbox.workspace-reclaim";

/// How long a hand-back may take before it is abandoned. A chown over a
/// large `node_modules` takes seconds; the destroy must not hang on it.
const RECLAIM_TIMEOUT: Duration = Duration::from_secs(120);

/// The user and group this process runs as, from the owner of `/proc/self`.
/// `None` where that does not exist (not Linux).
pub(super) fn process_owner() -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .ok()
        .map(|metadata| (metadata.uid(), metadata.gid()))
}

/// Whether a process running as `owner` needs the workspace handed back. Root
/// can already remove and replace anything there.
pub(super) fn needs_hand_back(owner: Option<(u32, u32)>) -> Option<(u32, u32)> {
    owner.filter(|(uid, _)| *uid != 0)
}

/// How a sandbox container got its workspace: a `Binds` entry or a `Mounts`
/// entry (a volume narrowed to the sandbox's directory).
#[derive(Debug, Clone, PartialEq)]
pub(super) enum WorkspaceSource {
    Bind(String),
    Mount(Box<bollard::models::Mount>),
}

/// The image to run the reclaim helper from: the provider's own configured
/// sandbox image (Temps' preset, or the operator's custom image), never the
/// sandbox's. A sandbox's image is whatever its caller chose, and the helper
/// runs as root with more capabilities than the sandbox had (`CHOWN`,
/// `DAC_READ_SEARCH`), so that image's `sh` and `chown` must not be what
/// runs them. `None` when no image is configured.
pub(super) fn reclaim_image(configured_image: &str) -> Option<String> {
    let image = configured_image.trim();
    (!image.is_empty()).then(|| image.to_string())
}

/// The workspace source of an inspected sandbox container, if it has one.
pub(super) fn workspace_source(
    info: &bollard::models::ContainerInspectResponse,
) -> Option<WorkspaceSource> {
    let host = info.host_config.as_ref()?;
    if let Some(mount) = host
        .mounts
        .iter()
        .flatten()
        .find(|mount| mount.target.as_deref() == Some(CONTAINER_WORK_DIR))
    {
        return Some(WorkspaceSource::Mount(Box::new(mount.clone())));
    }
    host.binds
        .iter()
        .flatten()
        .find(|bind| bind.split(':').nth(1) == Some(CONTAINER_WORK_DIR))
        .map(|bind| WorkspaceSource::Bind(bind.clone()))
}

/// What the reclaim helper runs on a workspace that is kept (a sandbox
/// rebuilt over it): chown everything to `$1` without following links.
/// Modes are left as the sandbox set them.
const RECLAIM_SCRIPT: &str = "chown -hR -- \"$1\" \"$2\"";

/// What it runs on a workspace about to be deleted: the chown, then let the
/// new owner read, write and enter every directory, since a directory the
/// sandbox made read-only cannot have its entries removed even by its owner.
/// `chmod -R` changes a link's target only for the starting point, which is
/// the mount itself, and skips links it meets below it. File modes change
/// too, which does not matter for files about to be removed.
const RECLAIM_FOR_REMOVAL_SCRIPT: &str = "chown -hR -- \"$1\" \"$2\" && chmod -R u+rwX -- \"$2\"";

/// Memory, swap and CPU caps for the reclaim helper: the sandbox's own, so
/// its teardown never takes more than the sandbox had, or these defaults when
/// the sandbox had none. A recursive chown needs little of either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReclaimLimits {
    pub memory: i64,
    pub memory_swap: i64,
    pub nano_cpus: i64,
}

/// The helper's memory when the sandbox set none: 256 MiB.
const DEFAULT_RECLAIM_MEMORY: i64 = 256 * 1024 * 1024;
/// The helper's CPU when the sandbox set none: one core.
const DEFAULT_RECLAIM_NANO_CPUS: i64 = 1_000_000_000;

/// The limits the sandbox in `info` ran under, for its reclaim helper.
pub(super) fn reclaim_limits(info: &bollard::models::ContainerInspectResponse) -> ReclaimLimits {
    let host = info.host_config.as_ref();
    let positive = |value: Option<i64>| value.filter(|value| *value > 0);
    let memory = positive(host.and_then(|host| host.memory)).unwrap_or(DEFAULT_RECLAIM_MEMORY);
    ReclaimLimits {
        memory,
        // No swap beyond the memory cap unless the sandbox allowed some.
        memory_swap: positive(host.and_then(|host| host.memory_swap)).unwrap_or(memory),
        nano_cpus: positive(host.and_then(|host| host.nano_cpus))
            .unwrap_or(DEFAULT_RECLAIM_NANO_CPUS),
    }
}

/// The container that hands `source` back to `owner`, run from `image`;
/// `for_removal` when the workspace is deleted next, which also unlocks its
/// directories ([`RECLAIM_FOR_REMOVAL_SCRIPT`]).
pub(super) fn reclaim_container(
    image: &str,
    source: WorkspaceSource,
    owner: (u32, u32),
    for_removal: bool,
    limits: ReclaimLimits,
) -> bollard::models::ContainerCreateBody {
    let (uid, gid) = owner;
    // CHOWN to change owners; DAC_READ_SEARCH to descend into directories the
    // sandbox user made private; FOWNER, for a removal only, to change the
    // modes of files root does not own.
    let mut capabilities = vec!["CHOWN".to_string(), "DAC_READ_SEARCH".to_string()];
    if for_removal {
        capabilities.push("FOWNER".to_string());
    }
    let script = if for_removal {
        RECLAIM_FOR_REMOVAL_SCRIPT
    } else {
        RECLAIM_SCRIPT
    };
    let mut host_config = bollard::models::HostConfig {
        network_mode: Some("none".into()),
        readonly_rootfs: Some(true),
        cap_drop: Some(vec!["ALL".into()]),
        cap_add: Some(capabilities),
        security_opt: Some(vec!["no-new-privileges:true".into()]),
        pids_limit: Some(16),
        // No more than the sandbox itself had.
        memory: Some(limits.memory),
        memory_swap: Some(limits.memory_swap),
        nano_cpus: Some(limits.nano_cpus),
        ..Default::default()
    };
    match source {
        WorkspaceSource::Bind(bind) => host_config.binds = Some(vec![bind]),
        WorkspaceSource::Mount(mut mount) => {
            mount.read_only = Some(false);
            host_config.mounts = Some(vec![*mount]);
        }
    }
    bollard::models::ContainerCreateBody {
        image: Some(image.into()),
        user: Some("0:0".into()),
        // `-h`: a link the sandbox left is re-owned itself, never followed.
        entrypoint: Some(vec!["sh".into(), "-c".into(), script.into()]),
        cmd: Some(vec![
            "reclaim".into(),
            format!("{uid}:{gid}"),
            CONTAINER_WORK_DIR.into(),
        ]),
        network_disabled: Some(true),
        labels: Some(HashMap::from([(RECLAIM_LABEL.into(), "true".into())])),
        host_config: Some(host_config),
        ..Default::default()
    }
}

/// The reclaim helper container `name`. [`Self::remove`] removes it; when the
/// destroy is dropped first, `Drop` removes it on a spawned task.
struct ReclaimHelper {
    docker: Arc<Docker>,
    name: Option<String>,
}

impl ReclaimHelper {
    /// Remove the helper, and only then disarm: a removal cancelled while it
    /// is pending is retried from `Drop`.
    async fn remove(mut self) {
        if let Some(name) = self.name.as_deref() {
            remove_reclaim_helper(&self.docker, name).await;
        }
        self.name = None;
    }
}

impl Drop for ReclaimHelper {
    fn drop(&mut self) {
        let Some(name) = self.name.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let docker = self.docker.clone();
                runtime.spawn(async move { remove_reclaim_helper(&docker, &name).await });
            }
            Err(_) => tracing::warn!(
                "Workspace reclaim helper '{}' was left by a cancelled sandbox destroy and no \
                 runtime is left to remove it; remove it with `docker rm -f {}` (it carries the \
                 label {})",
                name,
                name,
                RECLAIM_LABEL
            ),
        }
    }
}

/// Force-remove reclaim helper `name`. One that was never created is fine.
async fn remove_reclaim_helper(docker: &Docker, name: &str) {
    match docker
        .remove_container(
            name,
            Some(bollard::query_parameters::RemoveContainerOptions {
                force: true,
                v: true,
                ..Default::default()
            }),
        )
        .await
    {
        Ok(())
        | Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => {}
        Err(error) => tracing::warn!(
            "Could not remove workspace reclaim helper '{}' ({}); remove it with \
             `docker rm -f {}`",
            name,
            error,
            name
        ),
    }
}

impl DockerSandboxProvider {
    /// Hand `handle`'s workspace back to this process's user before its
    /// container is removed, when this process is not root. `for_removal`
    /// when the destroy purges it, so its directories are unlocked as well.
    ///
    /// Best effort and bounded: a failure is logged with what is left behind,
    /// and the destroy goes on, since the sandbox is going either way.
    pub(super) async fn hand_back_workspace(&self, handle: &SandboxHandle, for_removal: bool) {
        let Some(owner) = needs_hand_back(process_owner()) else {
            return;
        };
        let Some(info) = self.stopped_sandbox(handle).await else {
            return;
        };
        let (Some(source), Some(image)) = (
            workspace_source(&info),
            reclaim_image(&self.config.resolved_image()),
        ) else {
            return;
        };

        let name = format!("temps-workspace-reclaim-{}", uuid::Uuid::new_v4().simple());
        let body = reclaim_container(&image, source, owner, for_removal, reclaim_limits(&info));
        // Removes the helper on every path, including a destroy that is
        // cancelled (a caller's timeout) while the helper runs.
        let helper = ReclaimHelper {
            docker: self.docker.clone(),
            name: Some(name.clone()),
        };
        // The helper image is usually present already: a create with a
        // per-run image starts pulling it (see `create.rs`). A host that
        // lost it gets it back within the same budget.
        let reclaim = async {
            let status = self.ensure_image_present(&image, |_| {}).await;
            if !matches!(status.state, crate::ImagePrepareState::Ready) {
                return Err(format!(
                    "its helper image '{image}' is not available ({})",
                    status
                        .error
                        .unwrap_or_else(|| "the pull did not finish".to_string())
                ));
            }
            self.run_to_completion(&name, body).await
        };
        let outcome = tokio::time::timeout(RECLAIM_TIMEOUT, reclaim)
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "did not finish within {}s",
                    RECLAIM_TIMEOUT.as_secs()
                ))
            });
        helper.remove().await;
        match outcome {
            Ok(()) => tracing::debug!(
                sandbox = %handle.sandbox_name,
                "handed the sandbox workspace back to uid {}:{}", owner.0, owner.1
            ),
            Err(reason) => tracing::warn!(
                sandbox = %handle.sandbox_name,
                "Could not hand the sandbox workspace back to uid {}:{} ({}); Temps may be \
                 unable to remove or replace files the sandbox wrote, and they stay on disk",
                owner.0,
                owner.1,
                reason
            ),
        }
    }

    /// The inspected sandbox, once nothing in it runs any more: a process
    /// still running could write to the workspace after the helper passed,
    /// leaving files Temps cannot remove. A sandbox the graceful stop did not
    /// stop is killed; `None` (logged) when it cannot be inspected or still
    /// runs.
    async fn stopped_sandbox(
        &self,
        handle: &SandboxHandle,
    ) -> Option<bollard::models::ContainerInspectResponse> {
        let inspect = || {
            self.docker.inspect_container(
                &handle.sandbox_id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
        };
        let running = |info: &bollard::models::ContainerInspectResponse| {
            info.state
                .as_ref()
                .and_then(|state| state.running)
                .unwrap_or(false)
        };
        let info = match inspect().await {
            Ok(info) => info,
            Err(error) => {
                tracing::debug!(
                    sandbox = %handle.sandbox_name,
                    %error,
                    "sandbox container not inspectable; its workspace is not handed back"
                );
                return None;
            }
        };
        if !running(&info) {
            return Some(info);
        }
        if let Err(error) = self
            .docker
            .kill_container(
                &handle.sandbox_id,
                None::<bollard::query_parameters::KillContainerOptions>,
            )
            .await
        {
            tracing::warn!(
                sandbox = %handle.sandbox_name,
                %error,
                "Sandbox still running after its stop and could not be killed; its workspace \
                 is not handed back while it can still write to it"
            );
            return None;
        }
        match inspect().await {
            Ok(info) if !running(&info) => Some(info),
            Ok(_) | Err(_) => {
                tracing::warn!(
                    sandbox = %handle.sandbox_name,
                    "Sandbox still running after being killed; its workspace is not handed back \
                     while it can still write to it"
                );
                None
            }
        }
    }

    /// Create, start and wait for container `name`; `Err` says which step
    /// failed, or the exit code.
    async fn run_to_completion(
        &self,
        name: &str,
        body: bollard::models::ContainerCreateBody,
    ) -> Result<(), String> {
        use futures::StreamExt;

        self.docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(name)
                        .build(),
                ),
                body,
            )
            .await
            .map_err(|error| format!("create {name}: {error}"))?;
        self.docker
            .start_container(
                name,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .map_err(|error| format!("start {name}: {error}"))?;
        let mut wait = self.docker.wait_container(
            name,
            None::<bollard::query_parameters::WaitContainerOptions>,
        );
        match wait.next().await {
            Some(Ok(response)) if response.status_code == 0 => Ok(()),
            Some(Ok(response)) => Err(format!("chown exited {}", response.status_code)),
            Some(Err(bollard::errors::Error::DockerContainerWaitError { code, error })) => {
                Err(format!("chown exited {code}: {error}"))
            }
            Some(Err(error)) => Err(format!("wait for {name}: {error}")),
            None => Err(format!("wait for {name}: no exit status")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspected(
        binds: Option<Vec<String>>,
        mounts: Option<Vec<bollard::models::Mount>>,
    ) -> bollard::models::ContainerInspectResponse {
        bollard::models::ContainerInspectResponse {
            host_config: Some(bollard::models::HostConfig {
                binds,
                mounts,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn volume_mount() -> bollard::models::Mount {
        bollard::models::Mount {
            typ: Some(bollard::models::MountType::VOLUME),
            source: Some("temps_data".into()),
            target: Some(CONTAINER_WORK_DIR.into()),
            volume_options: Some(bollard::models::MountVolumeOptions {
                subpath: Some("standalone-sandboxes/sbx_7120".into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn root_never_needs_the_workspace_handed_back() {
        assert_eq!(needs_hand_back(Some((0, 0))), None);
        assert_eq!(needs_hand_back(None), None);
        assert_eq!(needs_hand_back(Some((1001, 1001))), Some((1001, 1001)));
    }

    #[test]
    fn process_owner_is_this_process_on_linux() {
        if cfg!(target_os = "linux") {
            assert!(process_owner().is_some());
        }
    }

    #[test]
    fn workspace_from_a_volume_mount_is_found_with_its_subpath() {
        let info = inspected(
            Some(vec![format!("home-vol:{SANDBOX_HOME}")]),
            Some(vec![volume_mount()]),
        );

        assert_eq!(
            workspace_source(&info),
            Some(WorkspaceSource::Mount(Box::new(volume_mount())))
        );
    }

    #[test]
    fn workspace_from_a_host_bind_is_found() {
        let bind = format!("/srv/temps/standalone-sandboxes/sbx_7120:{CONTAINER_WORK_DIR}");
        let info = inspected(
            Some(vec![format!("home-vol:{SANDBOX_HOME}"), bind.clone()]),
            None,
        );

        assert_eq!(workspace_source(&info), Some(WorkspaceSource::Bind(bind)));
    }

    #[test]
    fn a_container_without_a_workspace_has_nothing_to_hand_back() {
        let info = inspected(Some(vec![format!("home-vol:{SANDBOX_HOME}")]), None);

        assert_eq!(workspace_source(&info), None);
        assert_eq!(
            workspace_source(&bollard::models::ContainerInspectResponse::default()),
            None
        );
    }

    /// The helper runs as root with `CHOWN` and `DAC_READ_SEARCH`, so it
    /// runs from the provider's configured image, never the image a caller
    /// chose for the sandbox.
    #[test]
    fn the_reclaim_helper_runs_from_the_configured_image_not_the_sandboxes() {
        assert_eq!(
            reclaim_image("ghcr.io/gotempsh/temps-sandbox-base:0.1.0").as_deref(),
            Some("ghcr.io/gotempsh/temps-sandbox-base:0.1.0")
        );
        assert_eq!(reclaim_image("  "), None);
    }

    #[test]
    fn reclaim_container_chowns_only_the_workspace_with_minimal_privilege() {
        let body = reclaim_container(
            "sandbox-image:1",
            WorkspaceSource::Mount(Box::new(volume_mount())),
            (1001, 1001),
            true,
            reclaim_limits(&bollard::models::ContainerInspectResponse::default()),
        );

        assert_eq!(body.image.as_deref(), Some("sandbox-image:1"));
        assert_eq!(body.user.as_deref(), Some("0:0"));
        assert_eq!(
            body.entrypoint,
            Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                RECLAIM_FOR_REMOVAL_SCRIPT.to_string()
            ])
        );
        assert_eq!(
            body.cmd,
            Some(vec![
                "reclaim".to_string(),
                "1001:1001".to_string(),
                CONTAINER_WORK_DIR.to_string(),
            ])
        );
        assert_eq!(body.network_disabled, Some(true));
        let host = body.host_config.expect("host config");
        assert_eq!(host.network_mode.as_deref(), Some("none"));
        assert_eq!(host.readonly_rootfs, Some(true));
        assert_eq!(host.cap_drop, Some(vec!["ALL".to_string()]));
        assert_eq!(
            host.cap_add,
            Some(vec![
                "CHOWN".to_string(),
                "DAC_READ_SEARCH".to_string(),
                "FOWNER".to_string()
            ])
        );
        assert_eq!(host.privileged, None);
        assert_eq!(host.binds, None);
        let mounts = host.mounts.expect("the workspace mount");
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].target.as_deref(), Some(CONTAINER_WORK_DIR));
        assert_eq!(
            mounts[0]
                .volume_options
                .as_ref()
                .and_then(|options| options.subpath.as_deref()),
            Some("standalone-sandboxes/sbx_7120")
        );
    }

    #[test]
    fn the_reclaim_script_leaves_a_read_only_tree_removable_by_its_new_owner() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let root = tempfile::tempdir().expect("temp dir");
        let workspace = root.path().join("workspace");
        let locked = workspace.join("locked");
        std::fs::create_dir_all(&locked).expect("create tree");
        std::fs::write(locked.join("file"), b"x").expect("write file");
        std::fs::set_permissions(locked.join("file"), std::fs::Permissions::from_mode(0o444))
            .expect("chmod file");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555))
            .expect("chmod dir");
        let metadata = std::fs::metadata(&workspace).expect("stat");
        let owner = format!("{}:{}", metadata.uid(), metadata.gid());

        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(RECLAIM_FOR_REMOVAL_SCRIPT)
            .arg("reclaim")
            .arg(&owner)
            .arg(&workspace)
            .status()
            .expect("run sh");

        assert!(status.success(), "reclaim script failed: {status}");
        let mode = std::fs::metadata(&locked)
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o700, 0o700, "directory mode {mode:o}");
        std::fs::remove_dir_all(&workspace).expect("the handed-back tree is removable");
    }

    #[tokio::test]
    async fn a_reclaim_helper_dropped_before_removal_is_removed() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("fake daemon");
        fake.respond(
            temps_docker_capture::Method::DELETE,
            "/containers/temps-workspace-reclaim-x",
            204,
            serde_json::Value::Null,
        );

        drop(ReclaimHelper {
            docker: Arc::new(fake.docker()),
            name: Some("temps-workspace-reclaim-x".to_string()),
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !fake.calls().iter().any(|call| {
            call.method == "DELETE" && call.path == "/containers/temps-workspace-reclaim-x"
        }) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no removal after drop: {:?}",
                fake.calls()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_removed_reclaim_helper_is_not_removed_again_on_drop() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("fake daemon");
        fake.respond(
            temps_docker_capture::Method::DELETE,
            "/containers/temps-workspace-reclaim-y",
            204,
            serde_json::Value::Null,
        );

        ReclaimHelper {
            docker: Arc::new(fake.docker()),
            name: Some("temps-workspace-reclaim-y".to_string()),
        }
        .remove()
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        let removals = fake
            .calls()
            .iter()
            .filter(|call| call.method == "DELETE")
            .count();
        assert_eq!(removals, 1, "{:?}", fake.calls());
    }

    #[test]
    fn a_kept_workspace_is_only_chowned_without_fowner() {
        let body = reclaim_container(
            "sandbox-image:1",
            WorkspaceSource::Mount(Box::new(volume_mount())),
            (1001, 1001),
            false,
            reclaim_limits(&bollard::models::ContainerInspectResponse::default()),
        );

        assert_eq!(
            body.entrypoint,
            Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                RECLAIM_SCRIPT.to_string()
            ])
        );
        assert!(!RECLAIM_SCRIPT.contains("chmod"), "{RECLAIM_SCRIPT}");
        assert_eq!(
            body.host_config.expect("host config").cap_add,
            Some(vec!["CHOWN".to_string(), "DAC_READ_SEARCH".to_string()])
        );
    }

    #[test]
    fn the_reclaim_script_for_a_kept_workspace_leaves_modes_alone() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let root = tempfile::tempdir().expect("temp dir");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("create workspace");
        let artifact = workspace.join("artifact");
        std::fs::write(&artifact, b"x").expect("write file");
        std::fs::set_permissions(&artifact, std::fs::Permissions::from_mode(0o444))
            .expect("chmod file");
        let metadata = std::fs::metadata(&workspace).expect("stat");
        let owner = format!("{}:{}", metadata.uid(), metadata.gid());

        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(RECLAIM_SCRIPT)
            .arg("reclaim")
            .arg(&owner)
            .arg(&workspace)
            .status()
            .expect("run sh");

        assert!(status.success(), "reclaim script failed: {status}");
        let mode = std::fs::metadata(&artifact)
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o444, "artifact mode {mode:o}");
    }

    #[test]
    fn the_reclaim_helper_gets_the_sandbox_limits_or_small_defaults() {
        let capped = bollard::models::ContainerInspectResponse {
            host_config: Some(bollard::models::HostConfig {
                memory: Some(512 * 1024 * 1024),
                memory_swap: Some(512 * 1024 * 1024),
                nano_cpus: Some(500_000_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = reclaim_container(
            "img",
            WorkspaceSource::Bind(format!("/srv/w:{CONTAINER_WORK_DIR}")),
            (1001, 1001),
            true,
            reclaim_limits(&capped),
        );
        let host = body.host_config.expect("host config");
        assert_eq!(host.memory, Some(512 * 1024 * 1024));
        assert_eq!(host.memory_swap, Some(512 * 1024 * 1024));
        assert_eq!(host.nano_cpus, Some(500_000_000));

        let defaults = reclaim_limits(&bollard::models::ContainerInspectResponse::default());
        assert_eq!(
            defaults,
            ReclaimLimits {
                memory: DEFAULT_RECLAIM_MEMORY,
                memory_swap: DEFAULT_RECLAIM_MEMORY,
                nano_cpus: DEFAULT_RECLAIM_NANO_CPUS,
            }
        );
    }

    fn reclaim_handle() -> SandboxHandle {
        SandboxHandle {
            node_id: None,
            sandbox_id: "sbx-still-running".into(),
            sandbox_name: "still-running".into(),
            work_dir: std::path::PathBuf::from(CONTAINER_WORK_DIR),
            backend: super::super::SandboxBackend::Docker,
            image: String::new(),
            conditions: vec![],
        }
    }

    #[tokio::test]
    async fn a_sandbox_that_cannot_be_stopped_is_not_handed_back_while_it_runs() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("fake daemon");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/sbx-still-running/json",
            200,
            serde_json::json!({ "Id": "sbx-still-running", "State": { "Running": true } }),
        );
        fake.respond(
            temps_docker_capture::Method::POST,
            "/containers/sbx-still-running/kill",
            500,
            serde_json::json!({ "message": "daemon busy" }),
        );
        let provider =
            DockerSandboxProvider::new(Arc::new(fake.docker()), DockerSandboxConfig::default());

        assert!(provider.stopped_sandbox(&reclaim_handle()).await.is_none());
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| call.path == "/containers/create"),
            "no helper runs beside a live sandbox: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn a_stopped_sandbox_is_handed_back_without_being_killed() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("fake daemon");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/sbx-still-running/json",
            200,
            serde_json::json!({ "Id": "sbx-still-running", "State": { "Running": false } }),
        );
        let provider =
            DockerSandboxProvider::new(Arc::new(fake.docker()), DockerSandboxConfig::default());

        assert!(provider.stopped_sandbox(&reclaim_handle()).await.is_some());
        assert!(!fake.calls().iter().any(|call| call.path.ends_with("/kill")));
    }

    /// A sandbox created from a caller's image is handed back by a helper
    /// run from the provider's configured image: the caller's image never
    /// runs as root with the helper's capabilities.
    #[tokio::test]
    async fn the_reclaim_helper_never_runs_the_callers_image() {
        if needs_hand_back(process_owner()).is_none() {
            println!("running as root: no hand-back to observe, skipping");
            return;
        }
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("fake daemon");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/sbx-still-running/json",
            200,
            serde_json::json!({
                "Id": "sbx-still-running",
                "Image": "sha256:callerimage",
                "State": { "Running": false },
                "Config": { "Image": "registry.example.test/caller/custom:1" },
                "HostConfig": { "Binds": [format!("/srv/w:{CONTAINER_WORK_DIR}")] },
            }),
        );
        fake.respond(
            temps_docker_capture::Method::GET,
            "/images/",
            200,
            serde_json::json!({ "Id": "sha256:configured" }),
        );
        fake.allow_create("temps-workspace-reclaim");
        let config = DockerSandboxConfig::default();
        let configured = config.resolved_image();
        let provider = DockerSandboxProvider::new(Arc::new(fake.docker()), config);

        provider.hand_back_workspace(&reclaim_handle(), true).await;

        let created = fake.creates();
        let helper = created
            .iter()
            .find(|create| {
                create
                    .name
                    .as_deref()
                    .is_some_and(|name| name.starts_with("temps-workspace-reclaim"))
            })
            .expect("the helper was created");
        assert_eq!(helper.body["Image"], serde_json::json!(configured));
    }

    #[test]
    fn reclaim_container_reuses_a_host_bind_as_is() {
        let bind = format!("/srv/w:{CONTAINER_WORK_DIR}");

        let body = reclaim_container(
            "img",
            WorkspaceSource::Bind(bind.clone()),
            (1001, 1002),
            true,
            reclaim_limits(&bollard::models::ContainerInspectResponse::default()),
        );

        let host = body.host_config.expect("host config");
        assert_eq!(host.binds, Some(vec![bind]));
        assert_eq!(host.mounts, None);
        assert_eq!(body.cmd.expect("cmd")[1], "1001:1002");
    }
}
