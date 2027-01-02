// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keeps running sandboxes on the drives this node holds.

use std::path::{Path, PathBuf};

use temps_workload_drives::{graft, DriveMountStatus};

use super::*;

/// One bind of a drive in a running container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DriveBind {
    pub source: PathBuf,
    pub target: PathBuf,
    pub read_only: bool,
}

/// The binds of `mounts` that come from one of `drive_mounts`.
pub(super) fn drive_binds_of(
    mounts: &[bollard::models::MountPoint],
    drive_mounts: &[PathBuf],
) -> Vec<DriveBind> {
    mounts
        .iter()
        .filter_map(|mount| {
            let source = Path::new(mount.source.as_deref()?);
            let target = mount.destination.as_deref()?;
            drive_mounts
                .iter()
                .any(|held| held == source)
                .then(|| DriveBind {
                    source: source.to_path_buf(),
                    target: PathBuf::from(target),
                    read_only: mount.rw == Some(false),
                })
        })
        .collect()
}

impl DockerSandboxProvider {
    /// A sandbox that was running when this node replaced a drive's mount
    /// still holds the old one. Gives every running sandbox the mount this
    /// node holds now; one that already has it is left alone.
    ///
    /// Costs one container listing per sync, and one inspect per sandbox
    /// that binds a drive.
    pub(super) async fn hand_drives_to_running_sandboxes(&self, statuses: &[DriveMountStatus]) {
        let drive_mounts: Vec<PathBuf> = statuses
            .iter()
            .filter(|status| status.mounted)
            .filter_map(|status| self.drives.mount_point(status.drive_id))
            .collect();
        if drive_mounts.is_empty() {
            return;
        }
        let listed = self
            .docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: false,
                filters: Some(HashMap::from([(
                    "label".to_string(),
                    vec![format!("{SANDBOX_CONTAINER_LABEL}=true")],
                )])),
                ..Default::default()
            }))
            .await;
        let containers = match listed {
            Ok(containers) => containers,
            Err(error) => {
                tracing::warn!(%error, "running sandboxes could not be listed to check their drives");
                return;
            }
        };
        for container in containers {
            let binds = drive_binds_of(
                container.mounts.as_deref().unwrap_or_default(),
                &drive_mounts,
            );
            let (false, Some(id)) = (binds.is_empty(), container.id.as_deref()) else {
                continue;
            };
            let pid = match self.docker.inspect_container(id, None).await {
                Ok(inspected) => inspected.state.and_then(|state| state.pid),
                Err(error) => {
                    tracing::warn!(container = %id, %error, "sandbox could not be inspected to check its drives");
                    continue;
                }
            };
            let Some(pid) = pid
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 0)
            else {
                continue;
            };
            for bind in binds {
                // `None` also when its mounts cannot be read (this node is not
                // root): nothing can be put into them either.
                let Some(place) =
                    graft::outdated_mount(&bind.source, pid, &bind.target, bind.read_only).await
                else {
                    continue;
                };
                match graft::graft(&bind.source, pid, &place, bind.read_only).await {
                    Ok(()) => tracing::info!(
                        container = %id,
                        path = %bind.target.display(),
                        "running sandbox given the drive's new mount"
                    ),
                    Err(error) => {
                        tracing::warn!(container = %id, %error, "running sandbox keeps a drive mount that should be replaced")
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(source: &str, destination: &str, rw: bool) -> bollard::models::MountPoint {
        bollard::models::MountPoint {
            source: Some(source.to_string()),
            destination: Some(destination.to_string()),
            rw: Some(rw),
            ..Default::default()
        }
    }

    #[test]
    fn only_binds_of_a_held_drive_are_picked_with_their_mode() {
        let held = vec![PathBuf::from("/data/drives/mounts/7")];
        let mounts = [
            mount("/data/sandboxes/a/work", "/workspace", true),
            mount("/data/drives/mounts/7", "/mnt/drives/shared", true),
            mount("/data/drives/mounts/7", "/data/in", false),
            mount("/data/drives/mounts/8", "/mnt/drives/other", true),
            bollard::models::MountPoint::default(),
        ];
        assert_eq!(
            drive_binds_of(&mounts, &held),
            vec![
                DriveBind {
                    source: PathBuf::from("/data/drives/mounts/7"),
                    target: PathBuf::from("/mnt/drives/shared"),
                    read_only: false,
                },
                DriveBind {
                    source: PathBuf::from("/data/drives/mounts/7"),
                    target: PathBuf::from("/data/in"),
                    read_only: true,
                },
            ]
        );
        assert!(drive_binds_of(&mounts, &[]).is_empty());
    }
}
