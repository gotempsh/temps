// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Remove scratch directories nobody uses any more: the ones a killed or
//! restarted process left behind, and those that versions before this layout
//! left in `/tmp` (RAM on hosts with systemd's `tmp.mount`).
//!
//! Other Temps processes and installs may share these directories, and a
//! Compose stack may still bind-mount a checkout its deployment ran from, so a
//! directory is removed only when all of this holds:
//!
//! - it is a real directory (never a link) with exactly the name Temps gives
//!   one, owned by the user Temps runs as, in a root other users cannot
//!   rename entries of, and does not reach into another filesystem;
//! - no container, running or stopped, mounts anything inside it;
//! - either its lock exists and nobody holds it, or (directories from older
//!   versions have no lock) nothing in it has changed for
//!   [`UNLOCKED_MIN_AGE`] and everything in it is owned by the user Temps runs
//!   as: those versions kept the data of Compose services there, and what a
//!   service wrote may be the only copy.
//!
//! Whatever cannot be established counts against removal.

use super::{
    keep_deployment_temp_files, lock_existing, remove_tree, DeploymentScratchRoot, DirName,
    LockState,
};
use async_trait::async_trait;
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use temps_core::DockerHandle;
use thiserror::Error;

/// Where checkouts were created before they moved to the data directory.
const LEGACY_CHECKOUT_ROOT: &str = "/tmp/temps-deployments";

/// Prefix of the directories uploaded source was extracted to, directly in
/// the OS temp directory: `uploaded-source-<project slug>-<uuid>`.
const LEGACY_SOURCE_PREFIX: &str = "uploaded-source-";

/// The first sweep runs at startup; later ones pick up what was too recent
/// then (a process killed minutes ago) and what could not be removed.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// A directory younger than this may not have taken its lock yet.
const LOCKED_MIN_AGE: Duration = Duration::from_secs(10 * 60);

/// How long a directory without a lock must have been left untouched.
const UNLOCKED_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

const CONTAINER_LIST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub enum SweepError {
    #[error("Failed to list container mounts before removing abandoned deployment scratch directories: {0}")]
    ListContainers(#[from] bollard::errors::Error),

    #[error("Listing container mounts before removing abandoned deployment scratch directories took longer than {seconds}s")]
    ListContainersTimedOut { seconds: u64 },

    #[error("The sweep of abandoned deployment scratch directories did not finish: {0}")]
    TaskFailed(#[from] tokio::task::JoinError),
}

/// Host paths containers mount, as far as this process can tell.
#[derive(Debug, Clone)]
pub enum MountInventory {
    Known(Vec<PathBuf>),
    /// This process has no Docker daemon to ask. It runs no Compose stacks
    /// either, so it did not start a container on a scratch directory.
    NoDaemon,
}

#[async_trait]
pub trait ContainerMounts: Send + Sync {
    async fn inventory(&self) -> Result<MountInventory, SweepError>;
}

/// The mounts of every container of the local daemon, stopped ones included:
/// a stopped container mounts the same path again when it starts.
pub struct DockerContainerMounts {
    docker: Arc<DockerHandle>,
}

impl DockerContainerMounts {
    pub fn new(docker: Arc<DockerHandle>) -> Self {
        Self { docker }
    }
}

#[async_trait]
impl ContainerMounts for DockerContainerMounts {
    async fn inventory(&self) -> Result<MountInventory, SweepError> {
        let Some(docker) = self.docker.get() else {
            return Ok(MountInventory::NoDaemon);
        };
        let options = bollard::query_parameters::ListContainersOptionsBuilder::new()
            .all(true)
            .build();
        let containers = tokio::time::timeout(
            CONTAINER_LIST_TIMEOUT,
            docker.list_containers(Some(options)),
        )
        .await
        .map_err(|_| SweepError::ListContainersTimedOut {
            seconds: CONTAINER_LIST_TIMEOUT.as_secs(),
        })??;
        Ok(MountInventory::Known(
            containers
                .into_iter()
                .flat_map(|container| container.mounts.unwrap_or_default())
                .filter_map(|mount| mount.source)
                .filter(|source| !source.is_empty())
                .map(PathBuf::from)
                .collect(),
        ))
    }
}

/// Which names in a root are Temps' own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootKind {
    Scratch,
    LegacyCheckouts,
    LegacySources,
}

impl RootKind {
    /// When the directory was created, if its name says so; `None` when the
    /// name is not one Temps gives.
    fn parse(self, name: &str) -> Option<Option<u64>> {
        match self {
            Self::Scratch | Self::LegacyCheckouts => {
                DirName::parse(name).map(|parsed| Some(parsed.created_at_unix))
            }
            Self::LegacySources => {
                let rest = name.strip_prefix(LEGACY_SOURCE_PREFIX)?;
                let split = rest.len().checked_sub(36)?;
                let slug = rest.get(..split)?.strip_suffix('-')?;
                let id = rest.get(split..)?;
                let parsed = uuid::Uuid::try_parse(id).ok()?;
                (!slug.is_empty() && parsed.hyphenated().to_string() == id).then_some(None)
            }
        }
    }
}

#[derive(Debug, Clone)]
struct SweepRoot {
    path: PathBuf,
    kind: RootKind,
}

/// A directory the sweep removed and the disk space it occupied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedScratch {
    pub path: PathBuf,
    pub bytes: u64,
}

/// Why a directory that carries one of Temps' names was left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeptReason {
    /// Its lock is held by a live process.
    InUse,
    /// A container mounts something inside it.
    Mounted,
    /// Too recent to be sure nothing uses it.
    Recent,
    /// Not a directory of this user's, or it holds files of another user or
    /// reaches into another filesystem.
    NotOurs,
    /// Whether it is in use cannot be established.
    Unproven(String),
    /// Removing it failed; it is retried at the next sweep.
    RemoveFailed(String),
}

#[derive(Debug, Default)]
pub struct SweepReport {
    pub removed: Vec<RemovedScratch>,
    pub kept: Vec<(PathBuf, KeptReason)>,
}

/// Removes abandoned scratch directories. See the [module docs](self).
pub struct ScratchSweeper {
    roots: Vec<SweepRoot>,
    mounts: Arc<dyn ContainerMounts>,
    locked_min_age: Duration,
    unlocked_min_age: Duration,
    /// Who must own everything in a directory without a lock.
    file_owner: u32,
    /// Directories already reported as not removable.
    reported: HashSet<PathBuf>,
}

impl ScratchSweeper {
    pub fn new(root: &DeploymentScratchRoot, mounts: Arc<dyn ContainerMounts>) -> Self {
        Self {
            roots: vec![
                SweepRoot {
                    path: root.path().to_path_buf(),
                    kind: RootKind::Scratch,
                },
                SweepRoot {
                    path: PathBuf::from(LEGACY_CHECKOUT_ROOT),
                    kind: RootKind::LegacyCheckouts,
                },
                SweepRoot {
                    path: std::env::temp_dir(),
                    kind: RootKind::LegacySources,
                },
            ],
            mounts,
            locked_min_age: LOCKED_MIN_AGE,
            unlocked_min_age: UNLOCKED_MIN_AGE,
            file_owner: effective_uid(),
            reported: HashSet::new(),
        }
    }

    /// Sweep now and then every [`SWEEP_INTERVAL`], in the background.
    pub fn spawn(mut self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(SWEEP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                match self.sweep().await {
                    Ok(report) => self.report(&report),
                    Err(error) => tracing::warn!(
                        error = %error,
                        "Skipped the sweep of abandoned deployment scratch directories"
                    ),
                }
            }
        })
    }

    /// Remove what is provably abandoned.
    pub async fn sweep(&self) -> Result<SweepReport, SweepError> {
        if keep_deployment_temp_files() {
            return Ok(SweepReport::default());
        }
        let roots = self.roots.clone();
        let candidates = tokio::task::spawn_blocking(move || candidates(&roots)).await?;
        if candidates.is_empty() {
            return Ok(SweepReport::default());
        }
        let mounts = self.mounts.inventory().await?;
        let policy = Policy {
            mounts,
            locked_min_age: self.locked_min_age,
            unlocked_min_age: self.unlocked_min_age,
            file_owner: self.file_owner,
        };
        // One blocking task, one directory at a time: this must not compete
        // with deployments for disk or blocking threads.
        Ok(tokio::task::spawn_blocking(move || {
            let mut report = SweepReport::default();
            for candidate in candidates {
                match policy.remove_if_abandoned(&candidate) {
                    Ok(bytes) => {
                        tracing::info!(
                            path = %candidate.path.display(),
                            bytes,
                            "Removed an abandoned deployment scratch directory"
                        );
                        report.removed.push(RemovedScratch {
                            path: candidate.path,
                            bytes,
                        });
                    }
                    Err(reason) => report.kept.push((candidate.path, reason)),
                }
            }
            report
        })
        .await?)
    }

    fn report(&mut self, report: &SweepReport) {
        if !report.removed.is_empty() {
            let bytes: u64 = report.removed.iter().map(|removed| removed.bytes).sum();
            tracing::info!(
                directories = report.removed.len(),
                bytes,
                kept = report.kept.len(),
                "Removed abandoned deployment scratch directories"
            );
        }
        for (path, reason) in &report.kept {
            match reason {
                KeptReason::RemoveFailed(error) => {
                    if self.reported.insert(path.clone()) {
                        tracing::warn!(
                            path = %path.display(),
                            error = %error,
                            "Could not remove an abandoned deployment scratch directory; remove it \
                             by hand (a container may have left files owned by another user in it)"
                        );
                    }
                }
                KeptReason::InUse
                | KeptReason::Mounted
                | KeptReason::Recent
                | KeptReason::NotOurs
                | KeptReason::Unproven(_) => tracing::debug!(
                    path = %path.display(),
                    reason = ?reason,
                    "Left a deployment scratch directory alone"
                ),
            }
        }
        let still_failing = report.kept.iter().map(|(path, _)| path);
        self.reported = still_failing
            .filter(|path| self.reported.contains(*path))
            .cloned()
            .collect();
    }
}

#[derive(Debug)]
struct Candidate {
    path: PathBuf,
    kind: RootKind,
    created_at_unix: Option<u64>,
    device: u64,
}

/// Directories with one of Temps' names, in roots that are safe to delete in.
fn candidates(roots: &[SweepRoot]) -> Vec<Candidate> {
    let mut found = Vec::new();
    for root in roots {
        // A link is resolved for the OS temp directory only (`/tmp` itself is
        // one on macOS); the others are Temps' own and never links.
        let metadata = match root.kind {
            RootKind::LegacySources => std::fs::metadata(&root.path),
            RootKind::Scratch | RootKind::LegacyCheckouts => std::fs::symlink_metadata(&root.path),
        };
        let Ok(metadata) = metadata else { continue };
        if !metadata.is_dir() {
            continue;
        }
        if !entries_are_stable(&metadata) {
            tracing::debug!(
                path = %root.path.display(),
                "Not sweeping a directory in which other users can rename entries"
            );
            continue;
        }
        let Ok(path) = root.path.canonicalize() else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(created_at_unix) = name.to_str().and_then(|name| root.kind.parse(name)) else {
                continue;
            };
            found.push(Candidate {
                path: entry.path(),
                kind: root.kind,
                created_at_unix,
                device: metadata.dev(),
            });
        }
    }
    found
}

/// Whether only this user (or root) can replace this user's entries of a
/// directory, so that what was checked is what gets removed.
fn entries_are_stable(metadata: &std::fs::Metadata) -> bool {
    let owner = metadata.uid();
    let trusted_owner = owner == effective_uid() || owner == 0;
    let sticky = metadata.mode() & 0o1000 != 0;
    trusted_owner && (sticky || metadata.mode() & 0o022 == 0)
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

struct Policy {
    mounts: MountInventory,
    locked_min_age: Duration,
    unlocked_min_age: Duration,
    file_owner: u32,
}

impl Policy {
    /// Remove the candidate and return the bytes it occupied, or say why not.
    fn remove_if_abandoned(&self, candidate: &Candidate) -> Result<u64, KeptReason> {
        let path = &candidate.path;
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| KeptReason::Unproven(error.to_string()))?;
        if !metadata.is_dir()
            || metadata.uid() != effective_uid()
            || metadata.dev() != candidate.device
        {
            return Err(KeptReason::NotOurs);
        }
        if self.is_mounted(path) {
            return Err(KeptReason::Mounted);
        }
        // Held until the directory is gone.
        let lock = match candidate.kind {
            RootKind::Scratch => lock_existing(path),
            RootKind::LegacyCheckouts | RootKind::LegacySources => LockState::Missing,
        };
        let min_age = match &lock {
            LockState::Acquired(_) => self.locked_min_age,
            LockState::Held => return Err(KeptReason::InUse),
            LockState::Unknown(error) => return Err(KeptReason::Unproven(error.to_string())),
            LockState::Missing => self.unlocked_min_age,
        };
        if candidate
            .created_at_unix
            .is_some_and(|created| !is_older_than(unix_time(created), min_age))
        {
            return Err(KeptReason::Recent);
        }
        let usage = usage(path, candidate.device, self.file_owner).map_err(|reason| {
            match (reason, &lock) {
                // Abandoned for sure, so an operator has to hear about it.
                (KeptReason::Unproven(error), LockState::Acquired(_)) => {
                    KeptReason::RemoveFailed(error)
                }
                (reason, _) => reason,
            }
        })?;
        if matches!(lock, LockState::Missing) {
            if matches!(self.mounts, MountInventory::NoDaemon) {
                return Err(KeptReason::Unproven(
                    "this process has no Docker daemon to ask whether a container mounts it"
                        .to_string(),
                ));
            }
            if usage.has_other_owners {
                return Err(KeptReason::NotOurs);
            }
            if !is_older_than(usage.last_change, min_age) {
                return Err(KeptReason::Recent);
            }
        }
        remove_tree(path).map_err(|error| KeptReason::RemoveFailed(error.to_string()))?;
        Ok(usage.bytes)
    }

    fn is_mounted(&self, path: &Path) -> bool {
        match &self.mounts {
            MountInventory::NoDaemon => false,
            // A mount source may be spelled through a link (`/tmp` on macOS)
            // and may no longer exist, so compare it both ways.
            MountInventory::Known(sources) => sources.iter().any(|source| {
                source.starts_with(path) || canonicalize_existing_prefix(source).starts_with(path)
            }),
        }
    }
}

/// `path` with its longest existing prefix resolved.
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let (Ok(resolved), Ok(rest)) = (ancestor.canonicalize(), path.strip_prefix(ancestor)) {
            return resolved.join(rest);
        }
    }
    path.to_path_buf()
}

fn unix_time(seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(seconds))
        .unwrap_or_else(SystemTime::now)
}

/// A time in the future is never old.
fn is_older_than(time: SystemTime, age: Duration) -> bool {
    SystemTime::now()
        .duration_since(time)
        .is_ok_and(|elapsed| elapsed >= age)
}

struct Usage {
    bytes: u64,
    last_change: SystemTime,
    has_other_owners: bool,
}

/// Space the tree occupies, when anything in it last changed and whether
/// anything in it is not owned by `uid`, without following links. Anything unreadable, or on another filesystem (a mount
/// the removal would descend into), keeps the directory.
fn usage(root: &Path, device: u64, uid: u32) -> Result<Usage, KeptReason> {
    let unreadable = |path: &Path, error: std::io::Error| {
        KeptReason::Unproven(format!("cannot read '{}': {error}", path.display()))
    };
    let mut bytes = 0_u64;
    let mut last_change = SystemTime::UNIX_EPOCH;
    let mut has_other_owners = false;
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| unreadable(&path, e))?;
        if metadata.dev() != device {
            return Err(KeptReason::NotOurs);
        }
        has_other_owners |= metadata.uid() != uid;
        bytes = bytes.saturating_add(metadata.blocks().saturating_mul(512));
        // The inode change time: unpacking an archive sets old mtimes.
        for seconds in [metadata.ctime(), metadata.mtime()] {
            last_change = last_change.max(unix_time(u64::try_from(seconds).unwrap_or(0)));
        }
        if metadata.is_dir() {
            for entry in std::fs::read_dir(&path).map_err(|e| unreadable(&path, e))? {
                pending.push(entry.map_err(|e| unreadable(&path, e))?.path());
            }
        }
    }
    Ok(Usage {
        bytes,
        last_change,
        has_other_owners,
    })
}

#[cfg(test)]
mod tests;
