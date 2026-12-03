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
//! directory is removed when the job cleans up or is dropped. What a killed
//! process leaves behind is removed by the [`sweep`].

pub mod sweep;

use serde::Serialize;
use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use thiserror::Error;

/// Directory under the data directory that holds every scratch directory.
pub use temps_deployer::SCRATCH_DIR_NAME;

/// Held locked (`flock`) for as long as a scratch directory is in use, so any
/// process that can see the directory can tell an abandoned one from a live
/// one. The kernel releases it when the owner dies, however it dies.
pub(crate) const LOCK_FILE_NAME: &str = ".temps-scratch.lock";

const REMOVE_ATTEMPTS: u32 = 3;
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(200);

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

    #[error("Refusing to remove '{path}': it is not a deployment scratch directory of '{root}'")]
    OutsideRoot { path: String, root: String },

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
/// the sweep of abandoned directories, so leaving it set fills the disk. The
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
    let path = root.join(format!(
        "deployment-{deployment_id}-{created_at}-{}",
        &nonce[..12]
    ));
    let create_error = |source| ScratchError::Create {
        deployment_id,
        path: path.display().to_string(),
        source,
    };
    DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(create_error)?;
    let lock = match lock_new_dir(&path, deployment_id) {
        Ok(lock) => lock,
        Err(source) => {
            let error = create_error(source);
            if let Err(cleanup) = std::fs::remove_dir_all(&path) {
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
        held: Mutex::new(Some(Held { root, path, lock })),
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
        // cannot take the lock either, so it leaves the directory alone.
        tracing::warn!(
            path = %path.display(),
            error = %error,
            "Could not lock a deployment scratch directory; if this process is killed, the \
             directory has to be removed by hand"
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
    path: PathBuf,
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
    fn remove(self) -> Result<(), ScratchError> {
        let removed = remove_scratch_dir(&self.root, &self.path);
        // The lock must outlive the directory: with it released, the sweep
        // may start on the same one.
        drop(self.lock);
        removed
    }
}

/// Remove `path`, which must be a scratch directory directly under `root`.
///
/// Checked here rather than trusted at each call site, so a caller that
/// builds the wrong path (a bad join, a variable mix-up) cannot turn into a
/// silent `rm -rf` of something that is not a scratch directory.
pub(crate) fn remove_scratch_dir(root: &Path, path: &Path) -> Result<(), ScratchError> {
    let is_scratch_dir = path.parent() == Some(root)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| DirName::parse(name).is_some());
    if !is_scratch_dir {
        return Err(ScratchError::OutsideRoot {
            path: path.display().to_string(),
            root: root.display().to_string(),
        });
    }
    remove_tree(path).map_err(|source| ScratchError::Remove {
        path: path.display().to_string(),
        source,
    })
}

/// Remove a directory tree, making read-only directories writable and
/// retrying while something is still writing to it.
pub(crate) fn remove_tree(path: &Path) -> std::io::Result<()> {
    let mut attempt = 1;
    loop {
        let error = match remove_once(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => error,
        };
        if attempt >= REMOVE_ATTEMPTS {
            return Err(error);
        }
        attempt += 1;
        match error.kind() {
            std::io::ErrorKind::PermissionDenied => make_directories_writable(path),
            std::io::ErrorKind::DirectoryNotEmpty => std::thread::sleep(REMOVE_RETRY_DELAY),
            _ => return Err(error),
        }
    }
}

/// Remove everything that can be removed and report the first failure. The
/// lock file goes last: without it, a directory that could only be removed
/// in part would no longer be recognised as an abandoned one.
fn remove_once(path: &Path) -> std::io::Result<()> {
    if !std::fs::symlink_metadata(path)?.is_dir() {
        return Err(std::io::ErrorKind::NotADirectory.into());
    }
    let mut failed = None;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_name() == LOCK_FILE_NAME {
            continue;
        }
        let result = match entry.file_type() {
            Ok(kind) if kind.is_dir() => std::fs::remove_dir_all(entry.path()),
            Ok(_) => std::fs::remove_file(entry.path()),
            Err(error) => Err(error),
        };
        match result {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                failed.get_or_insert(error);
            }
            _ => {}
        }
    }
    if let Some(error) = failed {
        return Err(error);
    }
    match std::fs::remove_file(path.join(LOCK_FILE_NAME)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::remove_dir(path)
}

/// Give the owner full access to every directory of the tree that can be
/// opened. Only ever adds owner bits, on descriptors opened without following
/// a link; what cannot be changed is reported by the removal that follows.
fn make_directories_writable(path: &Path) {
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&directory);
        let Ok(opened) = opened else { continue };
        if let Ok(metadata) = opened.metadata() {
            let mode = metadata.permissions().mode() & 0o7777;
            if mode & 0o700 != 0o700 {
                let _ = opened.set_permissions(std::fs::Permissions::from_mode(mode | 0o700));
            }
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        pending.extend(
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path()),
        );
    }
}

/// A scratch directory's parsed name: `deployment-<id>-<unix seconds>-<nonce>`.
/// Versions that kept checkouts in `/tmp` first left out the nonce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DirName {
    pub deployment_id: i32,
    pub created_at_unix: u64,
}

impl DirName {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        fn number<T: std::str::FromStr + std::fmt::Display>(part: &str) -> Option<T> {
            let value: T = part.parse().ok()?;
            // Only the exact spelling the creator wrote: no sign, no zeros.
            (value.to_string() == part).then_some(value)
        }
        let mut parts = name.strip_prefix("deployment-")?.split('-');
        let deployment_id = number(parts.next()?)?;
        let created_at_unix = number(parts.next()?)?;
        if let Some(nonce) = parts.next() {
            let is_nonce = nonce.len() == 12
                && nonce
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
            if !is_nonce || parts.next().is_some() {
                return None;
            }
        }
        Some(Self {
            deployment_id,
            created_at_unix,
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

/// Whether the lock of the scratch directory at `path` is held.
#[derive(Debug)]
pub(crate) enum LockState {
    /// Nobody holds it; now this process does, until the file is dropped.
    Acquired(#[allow(dead_code, reason = "held for its lock, never read")] File),
    Held,
    /// The directory carries no lock file.
    Missing,
    /// Whether it is held cannot be told.
    Unknown(std::io::Error),
}

pub(crate) fn lock_existing(path: &Path) -> LockState {
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.join(LOCK_FILE_NAME));
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return LockState::Missing,
        Err(error) => return LockState::Unknown(error),
    };
    match file.metadata() {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return LockState::Unknown(std::io::Error::other("the lock is not a regular file"))
        }
        Err(error) => return LockState::Unknown(error),
    }
    match file.try_lock() {
        Ok(()) => LockState::Acquired(file),
        Err(TryLockError::WouldBlock) => LockState::Held,
        Err(TryLockError::Error(error)) => LockState::Unknown(error),
    }
}

#[cfg(test)]
mod tests;
