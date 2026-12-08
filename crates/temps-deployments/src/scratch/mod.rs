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

use fs_at::{Dir, Identity, Removal, REMOVE_PASSES, REMOVE_PASS_DELAY};
use rustix::fs::Mode;
use serde::Serialize;
use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, TryLockError};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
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

    #[error("Cannot use '{path}' for deployment scratch space: it belongs to user {owner}, and Temps creates files as user {user}; change its owner or remove it")]
    RootOfAnotherUser { path: String, owner: u32, user: u32 },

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
    let keep = std::env::var_os("TEMPS_DEPLOYMENT_KEEP_TEMP_FILES").is_some();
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
    let prepared = root_dir.open(&name).map_err(create_error).and_then(|dir| {
        check_owner(&root, &root_dir, &dir)?;
        let lock = lock_new_dir(&dir, &path, deployment_id).map_err(create_error)?;
        Ok((dir.identity(), lock))
    });
    let (identity, lock) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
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
            return Err(error);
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
            deployment_id,
            lock,
        })),
    })
}

/// Whoever owns the root can replace what is in it. Compared with a directory
/// just created there, as a network filesystem can give what root creates to
/// another user.
fn check_owner(path: &Path, root: &Dir, created: &Dir) -> Result<(), ScratchError> {
    let (owner, user) = (root.entry().owner, created.entry().owner);
    if owner != user {
        return Err(ScratchError::RootOfAnotherUser {
            path: path.display().to_string(),
            owner,
            user,
        });
    }
    Ok(())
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

fn lock_new_dir(dir: &Dir, path: &Path, deployment_id: i32) -> std::io::Result<File> {
    let mut lock = dir.create_file(OsStr::new(LOCK_FILE_NAME))?;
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
    deployment_id: i32,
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
        let removal = PendingRemoval(Some(held));
        tokio::task::spawn_blocking(move || removal.run())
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
        let removal = PendingRemoval(Some(held));
        // Removing a large checkout takes a while; never on an async worker.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || drop(removal));
        }
    }
}

/// A directory about to be removed. A runtime that shuts down drops what it
/// has not started yet, and then it is removed by that.
struct PendingRemoval(Option<Held>);

impl PendingRemoval {
    fn run(mut self) -> Result<(), ScratchError> {
        self.0.take().map_or(Ok(()), Held::remove)
    }
}

impl Drop for PendingRemoval {
    fn drop(&mut self) {
        let Some(held) = self.0.take() else {
            return;
        };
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
    }
}

impl Held {
    /// Remove the directory this process created, and nothing in its place.
    fn remove(mut self) -> Result<(), ScratchError> {
        let removed = self.remove_created();
        // The lock must outlive the directory: it tells that it is in use.
        drop(self.lock);
        removed
    }

    fn remove_created(&mut self) -> Result<(), ScratchError> {
        let path = self.path.display().to_string();
        let failed = |source| ScratchError::Remove {
            path: path.clone(),
            source,
        };
        let replaced = || ScratchError::Replaced { path: path.clone() };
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
        #[cfg(target_os = "linux")]
        if created.identity().mount.is_none() {
            // What the removal tells mounts apart by is not known here.
            let mounts = Path::new("/proc/thread-self/mountinfo");
            sweep::nothing_mounted_below(&self.path, mounts).map_err(failed)?;
        }
        let mut pass = 1;
        loop {
            match self.remove_opened(&root, &mut created) {
                // Something still writes to it.
                Err(error)
                    if pass < REMOVE_PASSES
                        && error.kind() == std::io::ErrorKind::DirectoryNotEmpty =>
                {
                    pass += 1;
                    std::thread::sleep(REMOVE_PASS_DELAY);
                }
                result => return result.map_err(failed),
            }
        }
    }

    /// The lock file goes last, and comes back locked if the directory stays:
    /// without it, that would be recognised neither as a scratch one nor as
    /// one that is in use.
    fn remove_opened(&mut self, root: &Dir, created: &mut Dir) -> std::io::Result<()> {
        created.remove_contents(&Removal {
            best_effort: true,
            keep: Some(OsStr::new(LOCK_FILE_NAME)),
            ..Default::default()
        })?;
        self.remove_empty(root, created)
    }

    fn remove_empty(&mut self, root: &Dir, created: &Dir) -> std::io::Result<()> {
        match created.remove_file(OsStr::new(LOCK_FILE_NAME)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        root.remove_dir(&self.name).inspect_err(|_| {
            // It fails if the directory is gone, or cannot be written either.
            if let Ok(lock) = lock_new_dir(created, &self.path, self.deployment_id) {
                self.lock = lock;
            }
        })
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

/// For a test that cannot run without root: say so, so that it can return
/// early where tests run without root, which is where developers run them.
/// CI runs these tests as root as well, with `TEMPS_TEST_REQUIRE_ROOT` set,
/// and there one that did not get root fails instead of passing untested.
///
/// The variable is read only here, in test code: it tells a test run what it
/// may expect, and configures nothing that Temps does.
#[cfg(test)]
fn cannot_run_without_root(missing: &str) {
    #[allow(
        clippy::disallowed_methods,
        reason = "test-only: set by the CI step that runs these tests as root"
    )]
    let required = std::env::var_os("TEMPS_TEST_REQUIRE_ROOT").is_some();
    assert!(
        !required,
        "{missing}, although TEMPS_TEST_REQUIRE_ROOT says this run has root"
    );
    println!("{missing}; skipping");
}

#[cfg(test)]
mod tests;
