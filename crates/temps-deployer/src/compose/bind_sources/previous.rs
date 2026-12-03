// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Volumes of a running stack that an earlier version mounted from a checkout.
//!
//! Such a stack keeps working until its checkout is removed: at that point its
//! files are gone, and Docker recreates the missing directory empty when the
//! container restarts. What is still on disk (a worker keeps the checkout of
//! the running generation, and a restarted container writes to the recreated
//! directory) may be the only copy of the application's data, so it is copied
//! into the volume's new storage. The original is never changed or removed.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use tracing::warn;

use super::super::{ComposeError, ComposeExecutor, COMPOSE_PROJECT_LABEL};
use super::capture::{excluded_at_root, CaptureBudget};
use super::nofollow::{Dir, Entry, Kind};
use super::storage::{staged_content, stored_content};
use super::storage_error;

/// How long listing containers may take before it is treated as failed.
pub(super) const CONTAINER_LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// A bind mount of the running stack whose source is in a checkout.
#[derive(Debug, Clone)]
pub(super) struct PreviousMount {
    service: String,
    target: String,
    /// The source as written in the Compose file it came from, when the
    /// container says where that was.
    relative: Option<String>,
    writable: bool,
    source: PreviousSource,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PreviousSource {
    pub path: PathBuf,
    /// When the container that mounts it was created, in seconds since the
    /// epoch. Its checkout was written before that.
    created: i64,
}

impl PreviousMount {
    /// Whether this is the volume now read from `key`, mounted by `services`
    /// as `(service, target)`. The same source is the same volume wherever it
    /// is mounted.
    pub fn is_volume(&self, key: &str, services: &[(&str, &str)]) -> bool {
        match &self.relative {
            Some(relative) => relative == key,
            None => services.contains(&(self.service.as_str(), self.target.as_str())),
        }
    }

    /// Whether its container could write to it.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Set when the source is gone, so whatever was in it is too.
    pub fn lost_warning(&self) -> Option<String> {
        self.source.is_gone().then(|| {
            format!(
                "service '{}' of the running stack mounts '{}' from the checkout of an earlier \
                 deployment, which was removed when that deployment ended: files there were lost. \
                 This deployment stores it outside the checkout",
                self.service, self.target
            )
        })
    }

    pub fn still_on_disk(&self) -> Option<&PreviousSource> {
        self.source.is_on_disk().then_some(&self.source)
    }
}

/// How many leading components of a host path name a directory Temps checks
/// source out into. Containers can mount what is below it, never the directory
/// itself.
fn checkouts_dir_len(path: &Path) -> Option<usize> {
    path.components()
        .position(|component| {
            let Component::Normal(name) = component else {
                return false;
            };
            name == "temps-deployments"
                || name == "deployment-scratch"
                || name == "compose-stacks"
                || name
                    .to_str()
                    .is_some_and(|name| name.starts_with("uploaded-source-"))
        })
        .map(|position| position + 1)
}

/// Whether a host path lies in a directory Temps checks source out to.
pub(super) fn is_checkout_path(path: &Path) -> bool {
    checkouts_dir_len(path).is_some()
}

/// A mount source as this process sees it: Docker Desktop reports host paths
/// under the mount point they have in its virtual machine.
fn host_path(source: &str) -> PathBuf {
    match Path::new(source).strip_prefix("/host_mnt") {
        Ok(path) => Path::new("/").join(path),
        Err(_) => PathBuf::from(source),
    }
}

impl ComposeExecutor {
    /// Bind mounts from a checkout in the project's current containers.
    pub(super) async fn previous_checkout_mounts(
        &self,
        project_name: &str,
    ) -> Result<Vec<PreviousMount>, ComposeError> {
        let Ok(docker) = self.require_docker() else {
            return Ok(Vec::new());
        };
        let filters = HashMap::from([(
            "label".to_string(),
            vec![format!("{COMPOSE_PROJECT_LABEL}={project_name}")],
        )]);
        let options = bollard::query_parameters::ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        };
        let containers = tokio::time::timeout(
            CONTAINER_LIST_TIMEOUT,
            docker.list_containers(Some(options)),
        )
        .await
        .map_err(|_| {
            ComposeError::Docker(format!(
                "listing the containers of '{project_name}' took longer than {}s",
                CONTAINER_LIST_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|error| {
            ComposeError::Docker(format!("list_containers for '{project_name}': {error}"))
        })?;
        let mut mounts = Vec::new();
        for container in containers {
            let service = container
                .labels
                .as_ref()
                .and_then(|labels| labels.get("com.docker.compose.service"))
                .cloned();
            let Some(service) = service else {
                continue;
            };
            let working_dir = container
                .labels
                .as_ref()
                .and_then(|labels| labels.get("com.docker.compose.project.working_dir"))
                .map(|dir| host_path(dir));
            for mount in container.mounts.unwrap_or_default() {
                let bind = mount.typ.as_deref() == Some("bind");
                let (Some(source), Some(target), true) = (mount.source, mount.destination, bind)
                else {
                    continue;
                };
                let path = host_path(&source);
                if is_checkout_path(&path) {
                    let relative = working_dir
                        .as_ref()
                        .and_then(|dir| path.strip_prefix(dir).ok())
                        .map(|relative| {
                            ComposeExecutor::lexically_normalize(&relative.to_string_lossy())
                        });
                    mounts.push(PreviousMount {
                        service: service.clone(),
                        target: super::normalize_target(&target),
                        relative,
                        // Unknown counts as writable.
                        writable: mount.rw != Some(false),
                        source: PreviousSource {
                            path,
                            created: container.created.unwrap_or_default(),
                        },
                    });
                }
            }
        }
        // Containers of several deployments may be left; the newest is what
        // the application wrote last.
        mounts.sort_by_key(|mount| std::cmp::Reverse(mount.source.created));
        Ok(mounts)
    }

    /// Docker never changes the device of a named volume that exists, and
    /// Compose keeps using the volume. Refuse while the previous stack runs
    /// rather than start one whose volume is in a removed checkout. Temps does
    /// not remove the volume itself: whether its files were saved is for the
    /// operator to say.
    pub(super) async fn refuse_volume_in_checkout(
        &self,
        project_name: &str,
        model: &yaml_serde::Value,
        volume: &str,
        location: &Path,
    ) -> Result<(), ComposeError> {
        let Ok(docker) = self.require_docker() else {
            return Ok(());
        };
        let name = model
            .get("volumes")
            .and_then(|volumes| volumes.get(volume))
            .and_then(|definition| definition.get("name"))
            .and_then(yaml_serde::Value::as_str)
            .map_or_else(|| format!("{project_name}_{volume}"), str::to_string);
        let existing = match tokio::time::timeout(
            CONTAINER_LIST_TIMEOUT,
            docker.inspect_volume(&name),
        )
        .await
        {
            Ok(Ok(existing)) => existing,
            Ok(Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            })) => return Ok(()),
            Ok(Err(error)) => {
                return Err(ComposeError::Docker(format!(
                    "inspect_volume '{name}' for '{project_name}': {error}"
                )))
            }
            Err(_) => {
                return Err(ComposeError::Docker(format!(
                    "inspecting volume '{name}' of '{project_name}' took longer than {}s",
                    CONTAINER_LIST_TIMEOUT.as_secs()
                )))
            }
        };
        let device = existing.options.get("device").cloned().unwrap_or_default();
        if !is_checkout_path(&host_path(&device)) {
            return Ok(());
        }
        Err(storage_error(
            Path::new(&device),
            format!(
                "named volume '{volume}' was created with that directory, in the checkout of an \
                 earlier deployment, and Docker keeps using it. The running stack was left as it \
                 is. Stop the environment, copy what is still in that directory to {}, remove the \
                 volume with 'docker volume rm {name}' (which does not delete the directory) and \
                 deploy again",
                location.display()
            ),
        ))
    }

    /// Compose services whose containers mount a deployment checkout that no
    /// longer exists, as `(project, service, target)`: stacks started by a
    /// version that mounted the checkout itself. Redeploying moves their
    /// volumes; until then a restart gives them an empty directory.
    pub async fn services_mounting_removed_checkouts(
        &self,
    ) -> Result<Vec<(String, String, String)>, ComposeError> {
        let docker = self.require_docker()?;
        let filters = HashMap::from([(
            "label".to_string(),
            vec![
                "sh.temps.managed=true".to_string(),
                COMPOSE_PROJECT_LABEL.to_string(),
            ],
        )]);
        let options = bollard::query_parameters::ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        };
        let containers = tokio::time::timeout(
            CONTAINER_LIST_TIMEOUT,
            docker.list_containers(Some(options)),
        )
        .await
        .map_err(|_| {
            ComposeError::Docker(format!(
                "listing Compose containers took longer than {}s",
                CONTAINER_LIST_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|error| {
            ComposeError::Docker(format!("list_containers for Compose stacks: {error}"))
        })?;
        let mut affected = Vec::new();
        for container in containers {
            let labels = container.labels.unwrap_or_default();
            let (Some(project), Some(service)) = (
                labels.get(COMPOSE_PROJECT_LABEL),
                labels.get("com.docker.compose.service"),
            ) else {
                continue;
            };
            for mount in container.mounts.unwrap_or_default() {
                let (Some(source), Some(target)) = (mount.source, mount.destination) else {
                    continue;
                };
                let path = host_path(&source);
                if is_checkout_path(&path) && !path.exists() {
                    affected.push((project.clone(), service.clone(), target));
                }
            }
        }
        affected.sort();
        affected.dedup();
        Ok(affected)
    }

    /// Name every such service in the server log, once at startup: the stacks
    /// keep running, so nothing else says their volumes are gone.
    pub async fn warn_about_removed_checkouts(&self) {
        match self.services_mounting_removed_checkouts().await {
            Ok(affected) => {
                for (project, service, target) in affected {
                    warn!(
                        %project,
                        %service,
                        volume = %target,
                        "This Compose service mounts the checkout of an earlier deployment, which \
                         was removed: its files there are gone, and a container restart gives it \
                         an empty directory. Redeploy the environment to store the volume outside \
                         the checkout"
                    );
                }
            }
            Err(ComposeError::DockerUnavailable(_)) => {}
            Err(error) => {
                warn!(%error, "Could not check Compose services for removed checkouts")
            }
        }
    }
}

impl PreviousSource {
    /// Whether there is something to copy, as far as can be told: what cannot
    /// be looked at is for [`Self::check_readable`] to refuse.
    pub fn is_on_disk(&self) -> bool {
        match self.inspect() {
            Ok(Some((parent, name, entry))) => match entry.kind {
                Kind::Directory => parent
                    .open_dir(name)
                    .and_then(|dir| dir.names())
                    .map_or(true, |names| !names.is_empty()),
                Kind::File | Kind::Link => true,
                Kind::Other => false,
            },
            Ok(None) => false,
            Err(_) => true,
        }
    }

    /// Whether the checkout it was in, or the path in it, no longer exists.
    fn is_gone(&self) -> bool {
        matches!(self.inspect(), Ok(None))
    }

    /// The source, and the directory it is in. `None` when it does not exist.
    fn inspect(&self) -> io::Result<Option<(Dir, &OsStr, Entry)>> {
        let found = self.open_parent().and_then(|(parent, name)| {
            let entry = parent.entry(name)?;
            Ok(entry.map(|entry| (parent, name, entry)))
        });
        match found {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            found => found,
        }
    }

    /// Open the directory the source is in. A container may have mounted
    /// anything below the directory checkouts are in and left links there, so
    /// from that point on none is followed.
    fn open_parent(&self) -> io::Result<(Dir, &OsStr)> {
        let (Some(parent), Some(name)) = (self.path.parent(), self.path.file_name()) else {
            return Err(io::Error::other("it has no parent directory"));
        };
        let trusted = checkouts_dir_len(parent)
            .ok_or_else(|| io::Error::other("it is not in a deployment checkout"))?;
        let trusted_path: PathBuf = parent.components().take(trusted).collect();
        let mut dir = Dir::open(&trusted_path)?;
        for component in parent.components().skip(trusted) {
            let Component::Normal(component) = component else {
                return Err(io::Error::other("its path is not normalized"));
            };
            dir = dir.open_dir(component)?;
        }
        Ok((dir, name))
    }

    /// Fail while the previous stack still runs when its files cannot all be
    /// read or are more than Temps copies, rather than start the new stack
    /// without them.
    pub fn check_readable(
        &self,
        written: &str,
        storage: &Path,
        is_root: bool,
        budget: &mut CaptureBudget,
    ) -> Result<(), ComposeError> {
        let check = |budget: &mut CaptureBudget| -> io::Result<()> {
            let (parent, name) = self.open_parent()?;
            match parent.entry(name)? {
                Some(entry) if entry.kind == Kind::Directory => {
                    check_dir(&parent.open_dir(name)?, is_root, budget)
                }
                Some(entry) if entry.kind == Kind::File => {
                    budget.add(entry.size)?;
                    parent.open_file(name).map(|_| ())
                }
                Some(entry) if entry.kind == Kind::Link => Err(io::Error::other(
                    "it is a symbolic link, which Temps does not follow there",
                )),
                Some(_) | None => Ok(()),
            }
        };
        check(budget).map_err(|error| {
            storage_error(
                &self.path,
                format!(
                    "volume '{written}' of the running stack is stored there, in the checkout of \
                     an earlier deployment, and Temps cannot copy it to its permanent place: \
                     {error}. Copy that directory to {} and deploy again",
                    storage.display()
                ),
            )
        })
    }

    /// Whether the source is a directory.
    pub fn is_dir(&self) -> bool {
        matches!(
            self.inspect(),
            Ok(Some((_, _, entry))) if entry.kind == Kind::Directory
        )
    }

    /// Copy the previous file into `parent` as `name`. It wins over the
    /// repository's when the application wrote it.
    pub fn copy_file_into(
        &self,
        parent: &Dir,
        name: &OsStr,
        staged: &Path,
        budget: &mut CaptureBudget,
    ) -> io::Result<()> {
        let (source, source_name) = self.open_parent()?;
        match source.entry(source_name)? {
            Some(entry)
                if entry.kind == Kind::File
                    && self.is_application_file(&source, source_name, &entry, staged)? =>
            {
                budget.add(entry.size)?;
                copy_file(&source, source_name, &entry, parent, name)
            }
            Some(_) | None => Ok(()),
        }
    }

    /// Copy the previous directory into `target`: every file the repository
    /// does not have, and its own version of those the application wrote.
    pub fn copy_dir_into(
        &self,
        target: &Dir,
        staged: &Path,
        is_root: bool,
        budget: &mut CaptureBudget,
    ) -> io::Result<()> {
        let (parent, name) = self.open_parent()?;
        match parent.entry(name)? {
            Some(entry) if entry.kind == Kind::Directory => {
                let source = parent.open_dir(name)?;
                target.set_owner(entry.uid, entry.gid);
                target.set_mode(entry.mode | 0o700)?;
                self.copy_dir(&source, target, staged, is_root, budget)
            }
            Some(_) | None => Ok(()),
        }
    }

    fn copy_dir(
        &self,
        source: &Dir,
        target: &Dir,
        staged: &Path,
        is_root: bool,
        budget: &mut CaptureBudget,
    ) -> io::Result<()> {
        for name in source.names()? {
            if is_root && name.to_str().is_some_and(excluded_at_root) {
                continue;
            }
            let Some(entry) = source.entry(&name)? else {
                continue;
            };
            let staged = staged.join(&name);
            match entry.kind {
                Kind::Directory => {
                    budget.add(0)?;
                    let child = target.create_dir(&name, entry.mode | 0o700)?;
                    child.set_owner(entry.uid, entry.gid);
                    self.copy_dir(&source.open_dir(&name)?, &child, &staged, false, budget)?;
                }
                Kind::File if self.is_application_file(source, &name, &entry, &staged)? => {
                    budget.add(entry.size)?;
                    copy_file(source, &name, &entry, target, &name)?;
                }
                Kind::Link if self.is_application_file(source, &name, &entry, &staged)? => {
                    budget.add(0)?;
                    target.create_link(&source.read_link(&name)?, &name)?;
                }
                // The repository's version replaces an unchanged file, and
                // sockets and pipes mean nothing without their process.
                Kind::File | Kind::Link | Kind::Other => {}
            }
        }
        Ok(())
    }

    /// Whether a file or link is to be copied rather than taken from the
    /// repository, which has `staged` in its place. The checkout was written
    /// before the container was created, so whatever changed later was changed
    /// by the application. One that is still the same as the repository's is
    /// taken from there, and keeps following it.
    fn is_application_file(
        &self,
        dir: &Dir,
        name: &OsStr,
        entry: &Entry,
        staged: &Path,
    ) -> io::Result<bool> {
        let staged_metadata = match fs::symlink_metadata(staged) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            // A parent that is a file in the repository.
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => return Ok(true),
            Err(error) => return Err(error),
        };
        // A database whose changes are in its journal goes with it.
        if entry.kind == Kind::File && dir.has_journal(name)? {
            return Ok(true);
        }
        if entry.changed < self.created && entry.modified < self.created {
            return Ok(false);
        }
        if staged_metadata.is_dir() {
            return Ok(true);
        }
        Ok(stored_content(dir, name, entry)? != staged_content(staged, &staged_metadata)?.content)
    }
}

/// `is_root` as for [`PreviousSource::copy_dir_into`]: what is not copied is
/// not counted either.
fn check_dir(dir: &Dir, is_root: bool, budget: &mut CaptureBudget) -> io::Result<()> {
    for name in dir.names()? {
        if is_root && name.to_str().is_some_and(excluded_at_root) {
            continue;
        }
        let Some(entry) = dir.entry(&name)? else {
            continue;
        };
        let described = |error: io::Error| {
            io::Error::new(
                error.kind(),
                format!("'{}': {error}", name.to_string_lossy()),
            )
        };
        match entry.kind {
            Kind::Directory => {
                budget.add(0)?;
                check_dir(&dir.open_dir(&name).map_err(described)?, false, budget)?;
            }
            Kind::File => {
                budget.add(entry.size)?;
                match dir.open_file(&name) {
                    Ok(_) => {}
                    // The stack is still running and may delete files.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(described(error)),
                }
            }
            Kind::Link => budget.add(0)?,
            Kind::Other => {}
        }
    }
    Ok(())
}

fn copy_file(
    source: &Dir,
    source_name: &OsStr,
    entry: &Entry,
    target: &Dir,
    name: &OsStr,
) -> io::Result<()> {
    let mut reader = source.open_file(source_name)?;
    let temporary = OsString::from(format!(".temps-seed-{}", uuid::Uuid::new_v4().simple()));
    let mut file = target.create_file(&temporary)?;
    let result = io::copy(&mut reader, &mut file).and_then(|_| {
        // Containers run as many users; only root can give files away.
        let _ = std::os::unix::fs::fchown(&file, Some(entry.uid), Some(entry.gid));
        file.set_permissions(fs::Permissions::from_mode(entry.mode))?;
        if let Ok(seconds) = u64::try_from(entry.modified) {
            if let Err(error) =
                file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
            {
                warn!(%error, "Could not keep the modification time of a copied volume file");
            }
        }
        file.sync_all()?;
        target.rename(&temporary, name)
    });
    if result.is_err() {
        let _ = target.remove(&temporary);
    }
    result
}
