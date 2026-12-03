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

    /// Whether its container wrote files that are not repository content.
    pub fn holds_application_data(&self, repository: &Path, is_root: bool) -> bool {
        self.writable && self.source.holds_application_data(repository, is_root)
    }

    /// Set when the source is gone, so whatever was in it is too.
    pub fn lost_warning(&self) -> Option<String> {
        (!self.source.path.exists()).then(|| {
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

/// Whether a host path lies in a directory Temps checks source out to.
pub(super) fn is_checkout_path(path: &Path) -> bool {
    path.components().any(|component| {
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
    /// Whether there is something to copy.
    pub fn is_on_disk(&self) -> bool {
        fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.is_file()
                || (metadata.is_dir()
                    && fs::read_dir(&self.path).map_or(true, |mut dir| dir.next().is_some()))
        })
    }

    fn open_parent(&self) -> io::Result<(Dir, &OsStr)> {
        let (Some(parent), Some(name)) = (self.path.parent(), self.path.file_name()) else {
            return Err(io::Error::other("it has no parent directory"));
        };
        Ok((Dir::open(parent)?, name))
    }

    /// Fail while the previous stack still runs when its files cannot all be
    /// read or are more than Temps copies, rather than start the new stack
    /// without them.
    pub fn check_readable(
        &self,
        written: &str,
        storage: &Path,
        budget: &mut CaptureBudget,
    ) -> Result<(), ComposeError> {
        let check = |budget: &mut CaptureBudget| -> io::Result<()> {
            let (parent, name) = self.open_parent()?;
            match parent.entry(name)? {
                Some(entry) if entry.kind == Kind::Directory => {
                    check_dir(&parent.open_dir(name)?, budget)
                }
                Some(entry) if entry.kind == Kind::File => {
                    budget.add(entry.size)?;
                    parent.open_file(name).map(|_| ())
                }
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
        fs::symlink_metadata(&self.path).is_ok_and(|metadata| metadata.is_dir())
    }

    fn holds_application_data(&self, repository: &Path, is_root: bool) -> bool {
        let check = || -> io::Result<bool> {
            let (parent, name) = self.open_parent()?;
            match parent.entry(name)? {
                Some(entry) if entry.kind == Kind::Directory => {
                    self.dir_holds_application_data(&parent.open_dir(name)?, repository, is_root)
                }
                Some(entry) => Ok(entry.kind == Kind::File && self.written_since(&entry)),
                None => Ok(false),
            }
        };
        // What cannot be read counts as application data.
        check().unwrap_or(true)
    }

    fn dir_holds_application_data(
        &self,
        dir: &Dir,
        repository: &Path,
        is_root: bool,
    ) -> io::Result<bool> {
        for name in dir.names()? {
            if is_root && name.to_str().is_some_and(excluded_at_root) {
                continue;
            }
            let Some(entry) = dir.entry(&name)? else {
                continue;
            };
            let repository = repository.join(&name);
            let found = match entry.kind {
                Kind::Directory => {
                    self.dir_holds_application_data(&dir.open_dir(&name)?, &repository, false)?
                }
                Kind::File => {
                    fs::symlink_metadata(&repository).is_err() || self.written_since(&entry)
                }
                Kind::Link => fs::symlink_metadata(&repository).is_err(),
                Kind::Other => false,
            };
            if found {
                return Ok(true);
            }
        }
        Ok(false)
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
                    && (fs::symlink_metadata(staged).is_err() || self.written_since(&entry)) =>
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
            let in_repository = fs::symlink_metadata(&staged).ok();
            match entry.kind {
                Kind::Directory => {
                    budget.add(0)?;
                    let child = target.create_dir(&name, entry.mode | 0o700)?;
                    child.set_owner(entry.uid, entry.gid);
                    self.copy_dir(&source.open_dir(&name)?, &child, &staged, false, budget)?;
                }
                // A database whose changes are in its journal goes with it.
                Kind::File
                    if in_repository.is_none()
                        || self.written_since(&entry)
                        || source.has_journal(&name)? =>
                {
                    budget.add(entry.size)?;
                    copy_file(source, &name, &entry, target, &name)?;
                }
                Kind::Link if in_repository.is_none() => {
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

    /// The checkout was written before the container was created, so anything
    /// newer was written by the application.
    fn written_since(&self, entry: &Entry) -> bool {
        entry.modified >= self.created
    }
}

fn check_dir(dir: &Dir, budget: &mut CaptureBudget) -> io::Result<()> {
    for name in dir.names()? {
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
                check_dir(&dir.open_dir(&name).map_err(described)?, budget)?;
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
