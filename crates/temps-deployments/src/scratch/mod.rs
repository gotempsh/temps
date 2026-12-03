// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-deployment scratch directories: repository checkouts, extracted
//! uploaded source and image archives on their way to another node.
//!
//! They live under the Temps data directory, on disk. `/tmp` is RAM on many
//! distributions (systemd's `tmp.mount`), where a large checkout competes with
//! the workloads for memory.
//!
//! A [`DeploymentScratchDir`] is owned by the job that created it, not found
//! again through the workflow context: whatever path a workflow leaves by, the
//! directory is removed when the job cleans up or is dropped, and nothing in
//! its place. What a killed process leaves behind is reported by the sweep.

mod fs_at;
/// Only on Linux: elsewhere there is nothing to tell who uses a directory.
#[cfg(target_os = "linux")]
pub mod sweep;

use fs_at::{Dir, Identity, Removal};
use rustix::fs::Mode;
use serde::Serialize;
use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;
use thiserror::Error;

/// Directory under the data directory that holds every scratch directory.
pub use temps_deployer::SCRATCH_DIR_NAME;

/// Held locked (`flock`) for as long as a scratch directory is in use, so any
/// process that can see the directory can tell an abandoned one from a live
/// one. The kernel releases it when the owner dies, however it dies.
pub(crate) const LOCK_FILE_NAME: &str = ".temps-scratch.lock";

#[derive(Debug, Error)]
pub enum ScratchError {
    #[error("Cannot use '{path}' for deployment scratch space: it is not a directory")]
    RootNotADirectory { path: String },

    #[error("Failed to prepare deployment scratch space '{path}': {source}")]
    PrepareRoot {
        path: String,
        source: std::io::Error,
    },

    #[error(
        "Failed to create scratch directory '{path}' for deployment {deployment_id}: {source}"
    )]
    Create {
        deployment_id: i32,
        path: String,
        source: std::io::Error,
    },

    #[error("The system clock is before 1970, so no scratch directory can be named for deployment {deployment_id}")]
    ClockBeforeEpoch { deployment_id: i32 },

    #[error("Refusing to remove '{path}': it is not the deployment scratch directory that was created there")]
    Replaced { path: String },

    #[error("Failed to remove deployment scratch directory '{path}': {source}")]
    Remove {
        path: String,
        source: std::io::Error,
    },

    #[error("Task {operation} deployment scratch directory '{path}' did not finish: {reason}")]
    TaskFailed {
        operation: &'static str,
        path: String,
        reason: String,
    },
}

/// Process-wide debug toggle: when set, deployment scratch directories are
/// left on disk instead of being removed, so an operator can inspect a failed
/// or successful download. This is an operational debug knob
/// (restart-to-change, not per-tenant config), not business configuration --
/// see `TEMPS_DEPLOYMENT_KEEP_TEMP_FILES` in the environment variable
/// reference.
///
/// It disables cleanup on every path, including successful deployments and
/// the sweep of old directories in `/tmp`, so leaving it set fills the disk. The
/// first check emits a one-time warning so an operator who set it for a debug
/// session and forgot to unset it sees it in the server logs, not only in a
/// single deployment's log.
pub(crate) fn keep_deployment_temp_files() -> bool {
    static WARNED: std::sync::Once = std::sync::Once::new();
    #[allow(
        clippy::disallowed_methods,
        reason = "documented host-level operator policy: TEMPS_DEPLOYMENT_KEEP_TEMP_FILES debug toggle (docs/reference/environment-variables.md)"
    )]
    let keep = std::env::var("TEMPS_DEPLOYMENT_KEEP_TEMP_FILES").is_ok();
    if keep {
        WARNED.call_once(|| {
            tracing::warn!(
                "TEMPS_DEPLOYMENT_KEEP_TEMP_FILES is set -- deployment checkouts under \
                 {SCRATCH_DIR_NAME}/ in the Temps data directory will NOT be cleaned up, \
                 including for successful deployments. This must not remain set in production."
            );
        });
    }
    keep
}

/// The directory scratch directories are created in.
#[derive(Debug, Clone)]
pub struct DeploymentScratchRoot {
    path: PathBuf,
}

impl DeploymentScratchRoot {
    /// `<data_dir>/deployment-scratch`. Nothing is created until the first
    /// [`Self::create`].
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(SCRATCH_DIR_NAME),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Create an empty scratch directory for `deployment_id`.
    pub async fn create(&self, deployment_id: i32) -> Result<DeploymentScratchDir, ScratchError> {
        self.create_dir(deployment_id, keep_deployment_temp_files())
            .await
    }

    /// Like [`Self::create`], for files that help nobody debug a deployment
    /// (a copy of an image): removed even when
    /// `TEMPS_DEPLOYMENT_KEEP_TEMP_FILES` is set.
    pub async fn create_transient(
        &self,
        deployment_id: i32,
    ) -> Result<DeploymentScratchDir, ScratchError> {
        self.create_dir(deployment_id, false).await
    }

    async fn create_dir(
        &self,
        deployment_id: i32,
        keep: bool,
    ) -> Result<DeploymentScratchDir, ScratchError> {
        let root = self.path.clone();
        tokio::task::spawn_blocking(move || create_dir(&root, deployment_id, keep))
            .await
            .map_err(|error| ScratchError::TaskFailed {
                operation: "creating",
                path: self.path.display().to_string(),
                reason: error.to_string(),
            })?
    }
}

/// What an operator finds in the lock file of a directory left on disk.
#[derive(Serialize)]
struct LockInfo {
    deployment_id: i32,
    pid: u32,
}

fn create_dir(
    root: &Path,
    deployment_id: i32,
    keep: bool,
) -> Result<DeploymentScratchDir, ScratchError> {
    let root = prepare_root(root)?;
    let created_at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| ScratchError::ClockBeforeEpoch { deployment_id })?
        .as_secs();
    // Deployment ID and second alone are not unique: two processes sharing
    // the data directory can start the same deployment ID in one second.
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let name = OsString::from(format!(
        "deployment-{deployment_id}-{created_at}-{}",
        &nonce[..12]
    ));
    let path = root.join(&name);
    let create_error = |source| ScratchError::Create {
        deployment_id,
        path: path.display().to_string(),
        source,
    };
    let root_dir = Dir::open_path(&root).map_err(create_error)?;
    root_dir
        .create_dir(&name, Mode::RWXU)
        .map_err(create_error)?;
    let prepared = root_dir
        .open(&name)
        .and_then(|created| Ok((created.identity(), lock_new_dir(&path, deployment_id)?)));
    let (identity, lock) = match prepared {
        Ok(prepared) => prepared,
        Err(source) => {
            // Nothing but the lock can be in it.
            let lock = OsStr::new(LOCK_FILE_NAME);
            let _ = root_dir.open(&name).and_then(|dir| dir.remove_file(lock));
            if let Err(cleanup) = root_dir.remove_dir(&name) {
                tracing::warn!(
                    path = %path.display(),
                    error = %cleanup,
                    "Failed to remove a scratch directory that could not be prepared"
                );
            }
            return Err(create_error(source));
        }
    };
    Ok(DeploymentScratchDir {
        path: path.clone(),
        keep,
        held: Mutex::new(Some(Held {
            root,
            root_identity: root_dir.identity(),
            name,
            path,
            identity,
            lock,
        })),
    })
}

/// Create the root if needed, private to the user Temps runs as, and return
/// its absolute path (the data directory may be configured relative, and
/// Compose runs with the checkout as its working directory).
fn prepare_root(root: &Path) -> Result<PathBuf, ScratchError> {
    let prepare_error = |source| ScratchError::PrepareRoot {
        path: root.display().to_string(),
        source,
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .map_err(|source| match source.kind() {
            std::io::ErrorKind::AlreadyExists => ScratchError::RootNotADirectory {
                path: root.display().to_string(),
            },
            _ => prepare_error(source),
        })?;
    let metadata = std::fs::symlink_metadata(root).map_err(prepare_error)?;
    if !metadata.is_dir() {
        return Err(ScratchError::RootNotADirectory {
            path: root.display().to_string(),
        });
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))
            .map_err(prepare_error)?;
    }
    root.canonicalize().map_err(prepare_error)
}

fn lock_new_dir(path: &Path, deployment_id: i32) -> std::io::Result<File> {
    let mut lock = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path.join(LOCK_FILE_NAME))?;
    if let Err(error) = lock.try_lock() {
        if matches!(error, TryLockError::WouldBlock) {
            return Err(std::io::Error::other(
                "another process holds the lock of a directory that was only just created",
            ));
        }
        // A filesystem without `flock` (some network mounts). The sweep
        // cannot tell either whether the directory is in use.
        tracing::warn!(
            path = %path.display(),
            error = %error,
            "Could not lock a deployment scratch directory, so it cannot be told whether it is \
             in use"
        );
    }
    let info = serde_json::to_vec(&LockInfo {
        deployment_id,
        pid: std::process::id(),
    })?;
    lock.write_all(&info)?;
    Ok(lock)
}

/// A scratch directory and the lock that marks it as in use.
#[derive(Debug)]
struct Held {
    root: PathBuf,
    root_identity: Identity,
    name: OsString,
    path: PathBuf,
    identity: Identity,
    lock: File,
}

/// A scratch directory in use. Removed by [`Self::remove`], or when dropped.
#[derive(Debug)]
pub struct DeploymentScratchDir {
    path: PathBuf,
    /// `TEMPS_DEPLOYMENT_KEEP_TEMP_FILES` when the directory was created.
    keep: bool,
    /// Taken by whichever of `remove` and `drop` comes first.
    held: Mutex<Option<Held>>,
}

impl DeploymentScratchDir {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether `TEMPS_DEPLOYMENT_KEEP_TEMP_FILES` keeps this directory.
    pub fn is_kept(&self) -> bool {
        self.keep
    }

    fn take(&self) -> Option<Held> {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Remove the directory. Does nothing the second time, or when it is kept.
    pub async fn remove(&self) -> Result<(), ScratchError> {
        if self.keep {
            return Ok(());
        }
        let Some(held) = self.take() else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || held.remove())
            .await
            .map_err(|error| ScratchError::TaskFailed {
                operation: "removing",
                path: self.path.display().to_string(),
                reason: error.to_string(),
            })?
    }
}

impl Drop for DeploymentScratchDir {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        let Some(held) = self.take() else {
            return;
        };
        let remove = move || {
            let path = held.path.clone();
            match held.remove() {
                Ok(()) => tracing::warn!(
                    path = %path.display(),
                    "Removed a deployment scratch directory its workflow did not clean up"
                ),
                Err(error) => tracing::error!(
                    path = %path.display(),
                    error = %error,
                    "Failed to remove a deployment scratch directory its workflow did not clean up"
                ),
            }
        };
        // Removing a large checkout takes a while; never on an async worker.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(remove);
            }
            Err(_) => remove(),
        }
    }
}

impl Held {
    /// Remove the directory this process created, and nothing in its place.
    fn remove(self) -> Result<(), ScratchError> {
        let removed = self.remove_created();
        // The lock must outlive the directory: it tells that it is in use.
        drop(self.lock);
        removed
    }

    fn remove_created(&self) -> Result<(), ScratchError> {
        let failed = |source| ScratchError::Remove {
            path: self.path.display().to_string(),
            source,
        };
        let replaced = || ScratchError::Replaced {
            path: self.path.display().to_string(),
        };
        let root = match Dir::open_path(&self.root) {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(failed(error)),
        };
        if root.identity() != self.root_identity {
            return Err(replaced());
        }
        let entry = match root.stat(&self.name) {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(failed(error)),
        };
        if entry.identity != self.identity {
            return Err(replaced());
        }
        let mut created = root.open_entry(&self.name, &entry).map_err(failed)?;
        // The lock file goes last: without it, a directory that could only be
        // removed in part would no longer be recognised as a scratch one.
        let lock = OsStr::new(LOCK_FILE_NAME);
        created
            .remove_contents(&Removal {
                best_effort: true,
                keep: Some(lock),
                ..Default::default()
            })
            .map_err(failed)?;
        match created.remove_file(lock) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(failed(error))
            }
            _ => {}
        }
        root.remove_dir(&self.name).map_err(failed)
    }
}

/// The scratch directory a job owns, if it has created one.
#[derive(Debug, Default)]
pub(crate) struct ScratchSlot(Mutex<Option<DeploymentScratchDir>>);

impl ScratchSlot {
    pub(crate) fn set(&self, dir: DeploymentScratchDir) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(dir);
    }

    pub(crate) async fn remove(&self) -> Result<(), ScratchError> {
        let dir = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        match dir {
            Some(dir) => dir.remove().await,
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
