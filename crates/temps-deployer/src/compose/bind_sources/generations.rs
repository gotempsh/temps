// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Lifetime of the per-deployment copies of read-only repository content.
//!
//! A copy is removed only when no container, running or stopped, mounts it, so
//! a stopped or paused deployment can be started again and a failed one kept
//! for its logs stays intact. Whatever cannot be established keeps the copy.

use std::path::{Path, PathBuf};
use std::time::Duration;

use bollard::models::MountPoint;
use tracing::warn;

use super::super::{ComposeError, ComposeExecutor};
use super::previous::{host_source, CONTAINER_LIST_TIMEOUT};
use super::{remove_tree_if_present, storage_error, STARTED_MARKER};

/// A copy whose stack never started belongs to a preparation that may still be
/// waiting to start; an older one was abandoned (the process was killed).
const ABANDONED_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Every host path a container on this daemon mounts.
struct MountedPaths(Vec<String>);

impl MountedPaths {
    /// Generation names are unique, so matching the directory name also
    /// recognizes a path the daemon reports under a different root.
    fn include(&self, generation: &str) -> bool {
        self.0.iter().any(|path| {
            Path::new(path)
                .components()
                .any(|component| component.as_os_str() == generation)
        })
    }
}

impl ComposeExecutor {
    async fn mounted_paths(&self) -> Result<MountedPaths, ComposeError> {
        let mounts = self.mounts(true).await?;
        Ok(MountedPaths(
            mounts
                .into_iter()
                .filter_map(|mount| mount.source)
                .collect(),
        ))
    }

    /// What containers mount: `stopped` ones too, or only the others.
    pub(super) async fn mounts(&self, stopped: bool) -> Result<Vec<MountPoint>, ComposeError> {
        let docker = self.require_docker()?;
        let options = bollard::query_parameters::ListContainersOptions {
            all: stopped,
            ..Default::default()
        };
        let containers = tokio::time::timeout(
            CONTAINER_LIST_TIMEOUT,
            docker.list_containers(Some(options)),
        )
        .await
        .map_err(|_| {
            ComposeError::Docker(format!(
                "listing container mounts took longer than {}s",
                CONTAINER_LIST_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|error| ComposeError::Docker(format!("list_containers: {error}")))?;
        Ok(containers
            .into_iter()
            .flat_map(|container| container.mounts.unwrap_or_default())
            .collect())
    }

    /// Host paths that containers which are not stopped mount.
    pub(super) async fn paths_in_use(&self) -> Result<Vec<PathBuf>, ComposeError> {
        let mounts = self.mounts(false).await?;
        let devices = self.volume_devices(&mounts).await?;
        Ok(mounts
            .iter()
            .filter_map(|mount| host_source(mount, &devices))
            .collect())
    }

    /// Remove one generation that will not start, unless something mounts it.
    async fn discard_file_generation(
        &self,
        project_name: &str,
        generation: &str,
    ) -> Result<(), ComposeError> {
        let dir = self.file_generation_dir(project_name, generation);
        if !dir.exists() || self.mounted_paths().await?.include(generation) {
            return Ok(());
        }
        remove_tree_if_present(&dir).await
    }

    /// [`Self::discard_file_generation`], only logging a failure: pruning
    /// removes it later.
    pub(in crate::compose) async fn discard_file_generation_or_defer(
        &self,
        project_name: &str,
        generation: &str,
    ) {
        if let Err(error) = self.discard_file_generation(project_name, generation).await {
            warn!(
                project = %project_name,
                generation = %generation,
                error = %error,
                "Removing the repository files copied for a stack that will not start was deferred"
            );
        }
    }

    /// Remove every copy of this project no container mounts, except `keep`.
    pub(in crate::compose) async fn prune_file_generations(
        &self,
        project_name: &str,
        keep: Option<&str>,
    ) -> Result<(), ComposeError> {
        let project_dir = self.compose_files_dir(project_name);
        let candidates = self.removable_generations(&project_dir, keep).await?;
        if candidates.is_empty() {
            return Ok(());
        }
        let mounted = self.mounted_paths().await?;
        for (generation, dir) in candidates {
            if !mounted.include(&generation) {
                remove_tree_if_present(&dir).await?;
            }
        }
        Ok(())
    }

    /// [`Self::prune_file_generations`] after the outcome of the deployment is
    /// decided: the copies only cost disk space, so a failure is logged.
    pub(in crate::compose) async fn prune_file_generations_or_defer(
        &self,
        project_name: &str,
        keep: Option<&str>,
    ) {
        if let Err(error) = self.prune_file_generations(project_name, keep).await {
            warn!(
                project = %project_name,
                error = %error,
                "Removing obsolete copies of mounted repository files was deferred"
            );
        }
    }

    async fn removable_generations(
        &self,
        project_dir: &Path,
        keep: Option<&str>,
    ) -> Result<Vec<(String, PathBuf)>, ComposeError> {
        let mut entries = match tokio::fs::read_dir(project_dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(storage_error(project_dir, error)),
        };
        let mut removable = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|error| storage_error(project_dir, error))?
        {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if keep == Some(name.as_str()) {
                continue;
            }
            let path = entry.path();
            let started = path.join(STARTED_MARKER).exists();
            let abandoned = entry
                .metadata()
                .await
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| {
                    modified
                        .elapsed()
                        .is_ok_and(|elapsed| elapsed > ABANDONED_AFTER)
                });
            if started || abandoned {
                removable.push((name, path));
            }
        }
        Ok(removable)
    }
}
