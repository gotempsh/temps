// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Remove scratch directories nobody uses any more: the ones a killed or
//! restarted process left behind, and those that versions before this layout
//! left in `/tmp` (RAM on hosts with systemd's `tmp.mount`).
//!
//! Deleted data cannot be brought back, and a Compose service with a relative
//! volume keeps its data in the checkout its stack was started from. So a
//! directory is removed on evidence that it holds nothing else than what
//! Temps put there, not for lack of evidence that something uses it. In doubt
//! it is kept, and an operator is told once, with its size and the reason.
//!
//! All of this must hold for any directory:
//!
//! - it is a real directory (never a link) with exactly the name Temps gives
//!   one, owned by the user Temps runs as, in a root other users cannot
//!   rename entries of;
//! - no container of the local Docker daemon, running or stopped, mounts
//!   anything inside it, and no process has it mounted, open or as its
//!   working directory; nothing is mounted below it. This, the records
//!   and the tree are read again right before the removal;
//! - every entry in it can be read and is on its filesystem.
//!
//! A directory of this layout must also have a lock nobody holds. Unless its
//! deployment is known not to have run Compose, it must also pass the checks
//! of its contents below.
//!
//! One from an older version, which has no lock, must also pass all of these:
//!
//! - the operator had [`LEGACY_GRACE`] since this version first ran here;
//! - this installation's records tie it to one deployment that has ended
//!   ([`records`]). If that ran Compose, its environment must serve another;
//! - no file in it changed after the deployment got its source (Compose) or
//!   ended (anything else), save those Temps writes for Compose;
//! - it holds no database file, socket, device, hard link, file of another
//!   user or unknown entry ([`inspect`]);
//! - nothing in it changed for [`UNLOCKED_MIN_AGE`], nor since this process
//!   saw it at least [`MIN_OBSERVATION`] ago by a clock that cannot be set.
//!
//! Directories are not moved aside first. A rename within `/tmp` frees no
//! memory and breaks the path a stopped container would mount again, and a
//! copy to disk can fill it. Links are never followed: the standard library
//! removes trees relative to open directories.

mod host_use;
mod inspect;
mod notice;
mod records;

pub use records::{DatabaseRecords, DeploymentRecord, DeploymentRecords, JobEvidence};

use super::{
    keep_deployment_temp_files, lock_existing, remove_tree, DeploymentScratchRoot, DirName,
    LockState,
};
use async_trait::async_trait;
use host_use::HostUse;
use inspect::{inspect, Contents, Expectation, Fingerprint};
use notice::KeptDirectory;
use records::{Accounted, Unaccounted};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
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

/// How long an operator has, after the first start of a version that removes
/// them, to look at directories from older versions.
const LEGACY_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// How long this process must have seen a directory without a lock unchanged.
/// Wall clocks jump (no battery, first NTP answer); this one does not.
const MIN_OBSERVATION: Duration = Duration::from_secs(30 * 60);

/// A directory kept for what it holds is not read again until then.
const RECHECK_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// How long asking Docker and `/proc` who uses a directory may take after its
/// contents were read for the last time. Both answer within milliseconds.
const MAX_SINCE_READ: Duration = Duration::from_secs(2);

/// Between two removals, so that a large backlog does not starve the disk.
const REMOVE_PAUSE: Duration = Duration::from_millis(250);

/// Bounds the memory of a sweep. Hosts have tens of these directories.
const MAX_CANDIDATES: usize = 20_000;

const CONTAINER_LIST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub enum SweepError {
    #[error("Failed to list container mounts before removing abandoned deployment scratch directories: {0}")]
    ListContainers(#[from] bollard::errors::Error),

    #[error("Listing container mounts before removing abandoned deployment scratch directories took longer than {seconds}s")]
    ListContainersTimedOut { seconds: u64 },

    #[error("Failed to read deployment records before removing abandoned deployment scratch directories: {0}")]
    Records(#[from] sea_orm::DbErr),

    #[error("Failed to prepare deployment scratch space for its sweep: {0}")]
    Scratch(#[from] super::ScratchError),

    #[error("Failed to keep the state of the deployment scratch sweep in '{path}': {source}")]
    State {
        path: String,
        source: std::io::Error,
    },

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
    /// What the name says about the directory; `None` when the name is not
    /// one Temps gives.
    fn parse(self, name: &str) -> Option<Option<DirName>> {
        match self {
            Self::Scratch | Self::LegacyCheckouts => DirName::parse(name).map(Some),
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
    /// A process uses it.
    Used(String),
    /// Too recent to be sure nothing uses it.
    Recent,
    /// Its deployment still runs, or still serves.
    Waiting(String),
    /// From an older version, and the operator still has time to look.
    Grace,
    /// Not a directory of this user's, or it holds files of another user or
    /// reaches into another filesystem.
    NotOurs(String),
    /// It may hold data that is nowhere else.
    MayHoldData(String),
    /// Whether it is in use, or what it holds, cannot be established.
    Unproven(String),
    /// Removing it failed; it is retried at the next sweep.
    RemoveFailed(String),
}

impl KeptReason {
    /// Whether it stays until an operator does something, rather than until
    /// time passes or something ends.
    fn needs_operator(&self) -> bool {
        match self {
            Self::NotOurs(_) | Self::MayHoldData(_) | Self::Unproven(_) | Self::RemoveFailed(_) => {
                true
            }
            Self::InUse
            | Self::Mounted
            | Self::Used(_)
            | Self::Recent
            | Self::Waiting(_)
            | Self::Grace => false,
        }
    }
}

impl std::fmt::Display for KeptReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse => f.write_str("a deployment uses it"),
            Self::Mounted => f.write_str("a container, running or stopped, mounts it"),
            Self::Used(why) => write!(f, "in use: {why}"),
            Self::Recent => f.write_str("changed recently"),
            Self::Waiting(why) => write!(f, "still needed: {why}"),
            Self::Grace => f.write_str("waiting before it is removed"),
            Self::NotOurs(why) => write!(f, "not only Temps' own: {why}"),
            Self::MayHoldData(why) => write!(f, "may hold data: {why}"),
            Self::Unproven(why) => write!(f, "not proven disposable: {why}"),
            Self::RemoveFailed(why) => write!(f, "could not be removed: {why}"),
        }
    }
}

#[derive(Debug, Default)]
pub struct SweepReport {
    pub removed: Vec<RemovedScratch>,
    pub kept: Vec<(PathBuf, KeptReason)>,
}

/// What this process remembers of a directory between sweeps.
#[derive(Debug)]
struct Seen {
    fingerprint: Option<Fingerprint>,
    /// Since when the fingerprint has been the same.
    since: Instant,
    /// Kept for what it holds: not read again before this.
    kept_until: Option<(Instant, KeptReason)>,
    legacy: bool,
    /// The reason an operator was last told.
    told: Option<String>,
}

/// Minimum ages, replaced in tests.
#[derive(Debug, Clone, Copy)]
struct Ages {
    locked: Duration,
    unlocked: Duration,
    grace: Duration,
    observation: Duration,
    recheck: Duration,
    since_read: Duration,
}

/// Removes abandoned scratch directories. See the [module docs](self).
pub struct ScratchSweeper {
    roots: Vec<SweepRoot>,
    mounts: Arc<dyn ContainerMounts>,
    records: Arc<dyn DeploymentRecords>,
    ages: Ages,
    /// Who must own a directory.
    directory_owner: u32,
    /// Who must own everything in a directory without a lock.
    file_owner: u32,
    proc_root: PathBuf,
    /// Runs between reading a tree for the last time and asking who uses it.
    #[cfg(test)]
    after_reading: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Only directories that still exist, so as many as candidates.
    seen: HashMap<PathBuf, Seen>,
}

impl ScratchSweeper {
    pub fn new(
        root: &DeploymentScratchRoot,
        mounts: Arc<dyn ContainerMounts>,
        records: Arc<dyn DeploymentRecords>,
    ) -> Self {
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
            records,
            ages: Ages {
                locked: LOCKED_MIN_AGE,
                unlocked: UNLOCKED_MIN_AGE,
                grace: LEGACY_GRACE,
                observation: MIN_OBSERVATION,
                recheck: RECHECK_KEPT,
                since_read: MAX_SINCE_READ,
            },
            directory_owner: effective_uid(),
            file_owner: effective_uid(),
            proc_root: PathBuf::from("/proc"),
            #[cfg(test)]
            after_reading: None,
            seen: HashMap::new(),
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
                    Ok(report) => {
                        if let Err(error) = self.report(&report).await {
                            tracing::warn!(
                                error = %error,
                                "Failed to record which deployment scratch directories are kept"
                            );
                        }
                    }
                    Err(error) => tracing::warn!(
                        error = %error,
                        "Skipped the sweep of abandoned deployment scratch directories"
                    ),
                }
            }
        })
    }

    fn scratch_root(&self) -> PathBuf {
        self.roots
            .first()
            .map(|root| root.path.clone())
            .unwrap_or_default()
    }

    /// Remove what is provably abandoned.
    pub async fn sweep(&mut self) -> Result<SweepReport, SweepError> {
        if keep_deployment_temp_files() {
            return Ok(SweepReport::default());
        }
        let roots = self.roots.clone();
        let candidates = tokio::task::spawn_blocking(move || candidates(&roots)).await?;
        let found: HashSet<&PathBuf> = candidates.iter().map(|found| &found.path).collect();
        self.seen.retain(|path, _| found.contains(path));
        if candidates.is_empty() {
            return Ok(SweepReport::default());
        }

        let grace = if candidates.iter().any(Candidate::is_legacy) {
            let root = self.scratch_root();
            let since = tokio::task::spawn_blocking(move || {
                notice::cleanup_since(&root, SystemTime::now())
            })
            .await??;
            !is_older_than(since, self.ages.grace)
        } else {
            false
        };
        let mut records = self.records_of(&candidates).await?;
        let paths = candidates
            .iter()
            .map(|candidate| candidate.path.clone())
            .collect::<Vec<_>>();
        let proc_root = self.proc_root.clone();
        let host_use =
            Arc::new(tokio::task::spawn_blocking(move || HostUse::scan(&proc_root, &paths)).await?);
        let mounts = self.mounts.inventory().await?;

        // One directory at a time: this must not compete with deployments for
        // disk or blocking threads.
        let mut report = SweepReport::default();
        for candidate in candidates {
            if let Some((until, reason)) = self
                .seen
                .get(&candidate.path)
                .and_then(|seen| seen.kept_until.as_ref())
            {
                if Instant::now() < *until {
                    report.kept.push((candidate.path, reason.clone()));
                    continue;
                }
            }
            let policy = Policy {
                mounts: mounts.clone(),
                host_use: host_use.clone(),
                record: records.remove(&candidate.path),
                ages: self.ages,
                grace,
                directory_owner: self.directory_owner,
                file_owner: self.file_owner,
                seen: self
                    .seen
                    .get(&candidate.path)
                    .and_then(|seen| Some((seen.fingerprint?, seen.since.elapsed()))),
            };
            let (candidate, policy, verdict) = tokio::task::spawn_blocking(move || {
                let verdict = policy.judge(&candidate);
                (candidate, policy, verdict)
            })
            .await?;
            let fingerprint = verdict.fingerprint;
            let (candidate, result) = match verdict.result {
                Ok(cleared) => self.remove(candidate, policy, cleared).await?,
                Err(reason) => (candidate, Err(reason)),
            };
            match result {
                Ok(()) => {
                    let bytes = fingerprint.map_or(0, |print| print.bytes);
                    tracing::info!(
                        path = %candidate.path.display(),
                        bytes,
                        "Removed an abandoned deployment scratch directory"
                    );
                    self.seen.remove(&candidate.path);
                    report.removed.push(RemovedScratch {
                        path: candidate.path,
                        bytes,
                    });
                    tokio::time::sleep(REMOVE_PAUSE).await;
                }
                Err(reason) => {
                    self.remember(&candidate, fingerprint, &reason);
                    report.kept.push((candidate.path, reason));
                }
            }
        }
        Ok(report)
    }

    /// Remove a directory that was judged abandoned, if it still is: reading
    /// it, and removing those before it, may have taken minutes in which a
    /// container could start or a deployment become the current one.
    async fn remove(
        &self,
        candidate: Candidate,
        mut policy: Policy,
        cleared: Cleared,
    ) -> Result<(Candidate, Result<(), KeptReason>), SweepError> {
        policy.record = self
            .records_of(std::slice::from_ref(&candidate))
            .await?
            .remove(&candidate.path);
        // The tree takes longest, so it is read before asking who uses it.
        let (candidate, mut policy, cleared, unchanged) = tokio::task::spawn_blocking(move || {
            let unchanged = policy.contents_unchanged(&candidate, &cleared);
            (candidate, policy, cleared, unchanged)
        })
        .await?;
        if let Err(reason) = unchanged {
            return Ok((candidate, Err(reason)));
        }
        let read_at = Instant::now();
        #[cfg(test)]
        if let Some(after_reading) = &self.after_reading {
            after_reading();
        }
        policy.mounts = self.mounts.inventory().await?;
        let proc_root = self.proc_root.clone();
        Ok(tokio::task::spawn_blocking(move || {
            policy.host_use = Arc::new(HostUse::scan(
                &proc_root,
                std::slice::from_ref(&candidate.path),
            ));
            let result = policy.remove_if_unchanged(&candidate, cleared, read_at);
            (candidate, result)
        })
        .await?)
    }

    async fn records_of(
        &self,
        candidates: &[Candidate],
    ) -> Result<HashMap<PathBuf, DeploymentRecord>, SweepError> {
        let mut sources = Vec::new();
        for candidate in candidates {
            if candidate.kind == RootKind::LegacySources {
                sources.push(candidate.path.clone());
                // As it was recorded, if the temp directory is a link.
                sources.push(candidate.unresolved.clone());
            }
        }
        let uploaded = if sources.is_empty() {
            HashMap::new()
        } else {
            self.records.by_uploaded_source(&sources).await?
        };
        let ids: HashMap<&Path, i32> = candidates
            .iter()
            .filter_map(|candidate| {
                let id = candidate.deployment_id.or_else(|| {
                    uploaded
                        .get(&candidate.path)
                        .or_else(|| uploaded.get(&candidate.unresolved))
                        .copied()
                })?;
                Some((candidate.path.as_path(), id))
            })
            .collect();
        let wanted: Vec<i32> = ids.values().copied().collect();
        let records: HashMap<i32, DeploymentRecord> = self
            .records
            .by_id(&wanted)
            .await?
            .into_iter()
            .map(|record| (record.deployment_id, record))
            .collect();
        Ok(ids
            .into_iter()
            .filter_map(|(path, id)| Some((path.to_path_buf(), records.get(&id)?.clone())))
            .collect())
    }

    fn remember(
        &mut self,
        candidate: &Candidate,
        fingerprint: Option<Fingerprint>,
        reason: &KeptReason,
    ) {
        let seen = self
            .seen
            .entry(candidate.path.clone())
            .or_insert_with(|| Seen {
                legacy: candidate.is_legacy(),
                fingerprint: None,
                since: Instant::now(),
                kept_until: None,
                told: None,
            });
        if seen.fingerprint != fingerprint {
            seen.fingerprint = fingerprint;
            seen.since = Instant::now();
        }
        let settled = matches!(
            reason,
            KeptReason::NotOurs(_) | KeptReason::MayHoldData(_) | KeptReason::Unproven(_)
        );
        seen.kept_until = settled.then(|| (Instant::now() + self.ages.recheck, reason.clone()));
    }

    /// Log each kept directory once, and keep the list an operator reads.
    async fn report(&mut self, report: &SweepReport) -> Result<(), SweepError> {
        if keep_deployment_temp_files() {
            return Ok(());
        }
        if !report.removed.is_empty() {
            let bytes: u64 = report.removed.iter().map(|removed| removed.bytes).sum();
            tracing::info!(
                directories = report.removed.len(),
                bytes,
                kept = report.kept.len(),
                "Removed abandoned deployment scratch directories"
            );
        }
        let mut kept = Vec::new();
        for (path, reason) in &report.kept {
            let Some(seen) = self.seen.get_mut(path) else {
                continue;
            };
            let bytes = seen.fingerprint.map(|print| print.bytes);
            let text = reason.to_string();
            let telling = reason.needs_operator() || *reason == KeptReason::Grace;
            if !telling {
                tracing::debug!(
                    path = %path.display(),
                    reason = %text,
                    "Left a deployment scratch directory alone"
                );
            } else if seen.told.as_ref() != Some(&text) {
                seen.told = Some(text.clone());
                if *reason == KeptReason::Grace {
                    tracing::warn!(
                        path = %path.display(),
                        bytes,
                        grace_hours = self.ages.grace.as_secs() / 3600,
                        "This directory from an older version of Temps will be checked again once \
                         the grace period after the upgrade is over, and removed if it still \
                         holds nothing else; copy anything you need out of it before"
                    );
                } else {
                    tracing::warn!(
                        path = %path.display(),
                        bytes,
                        reason = %text,
                        "Keeping an abandoned deployment scratch directory; check it for data, \
                         then remove it by hand (see kept-directories.json in the deployment \
                         scratch directory)"
                    );
                }
            }
            // A current directory that is in use, or will be looked at again
            // within the hour, is nothing to tell.
            if !seen.legacy && !reason.needs_operator() {
                continue;
            }
            kept.push(KeptDirectory {
                path: path.clone(),
                bytes,
                reason: text,
            });
        }
        let root = self.scratch_root();
        tokio::task::spawn_blocking(move || notice::write_report(&root, &kept)).await?
    }
}

#[derive(Debug)]
struct Candidate {
    path: PathBuf,
    /// As spelled by the root, which may be a link.
    unresolved: PathBuf,
    kind: RootKind,
    deployment_id: Option<i32>,
    created_at_unix: Option<u64>,
    device: u64,
}

impl Candidate {
    fn is_legacy(&self) -> bool {
        match self.kind {
            RootKind::Scratch => false,
            RootKind::LegacyCheckouts | RootKind::LegacySources => true,
        }
    }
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
            let Some(parsed) = name.to_str().and_then(|name| root.kind.parse(name)) else {
                continue;
            };
            if found.len() >= MAX_CANDIDATES {
                return found;
            }
            found.push(Candidate {
                path: entry.path(),
                unresolved: root.path.join(&name),
                kind: root.kind,
                deployment_id: parsed.map(|parsed| parsed.deployment_id),
                created_at_unix: parsed.map(|parsed| parsed.created_at_unix),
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

/// What was decided about a directory, and what was found in it if it was
/// read.
struct Verdict {
    result: Result<Cleared, KeptReason>,
    fingerprint: Option<Fingerprint>,
}

/// A directory that may be removed, and what that rests on.
struct Cleared {
    /// Held until the directory is gone.
    lock: LockState,
    accounted: Option<Accounted>,
    contents: Fingerprint,
}

impl Cleared {
    fn released(&self) -> bool {
        matches!(self.lock, LockState::Acquired(_))
    }
}

struct Policy {
    mounts: MountInventory,
    host_use: Arc<HostUse>,
    record: Option<DeploymentRecord>,
    ages: Ages,
    grace: bool,
    directory_owner: u32,
    file_owner: u32,
    /// What an earlier sweep found, and how long ago it first did.
    seen: Option<(Fingerprint, Duration)>,
}

impl Policy {
    fn judge(&self, candidate: &Candidate) -> Verdict {
        let mut fingerprint = None;
        let result = self.check(candidate, &mut fingerprint);
        // Its size is what makes a kept directory worth looking at.
        if let (Err(reason), None) = (&result, &fingerprint) {
            if reason.needs_operator() || *reason == KeptReason::Grace {
                fingerprint = inspect(
                    &candidate.path,
                    &Expectation {
                        device: candidate.device,
                        owner: self.file_owner,
                        deadline: None,
                        generated: &[],
                        top_level: None,
                    },
                )
                .ok()
                .map(|contents| contents.fingerprint);
            }
        }
        Verdict {
            result,
            fingerprint,
        }
    }

    /// Last look at what can have changed since [`Self::judge`], then removal.
    fn remove_if_unchanged(
        &self,
        candidate: &Candidate,
        cleared: Cleared,
        read_at: Instant,
    ) -> Result<(), KeptReason> {
        let released = cleared.released();
        self.not_in_use(&candidate.path)?;
        self.use_can_be_told(&candidate.path, released)?;
        let created_at = candidate.created_at_unix.map(unix_time);
        // The contents were checked against the earlier records.
        if self.account_for(candidate, created_at, released)? != cleared.accounted {
            return Err(KeptReason::Recent);
        }
        // Someone may have written to it and be gone since.
        if read_at.elapsed() > self.ages.since_read {
            return Err(KeptReason::Recent);
        }
        remove_tree(&candidate.path).map_err(|error| KeptReason::RemoveFailed(error.to_string()))
    }

    /// Whoever wrote to it since [`Self::judge`] may have ended already.
    fn contents_unchanged(
        &self,
        candidate: &Candidate,
        cleared: &Cleared,
    ) -> Result<(), KeptReason> {
        let contents = self.read(candidate, cleared.accounted.as_ref())?;
        if contents.fingerprint != cleared.contents {
            return Err(KeptReason::Recent);
        }
        // The records may ask for this proof only now.
        if !cleared.released() || self.needs_content_proof() {
            holds_nothing_else(&contents)?;
        }
        Ok(())
    }

    fn read(
        &self,
        candidate: &Candidate,
        accounted: Option<&Accounted>,
    ) -> Result<Contents, KeptReason> {
        inspect(
            &candidate.path,
            &Expectation {
                device: candidate.device,
                owner: self.file_owner,
                deadline: accounted.map(|accounted| accounted.until),
                generated: accounted.map_or(&[][..], |accounted| accounted.generated.as_slice()),
                top_level: (candidate.kind == RootKind::LegacyCheckouts)
                    .then_some(&["repository", "source.tar.gz"][..]),
            },
        )
    }

    fn not_in_use(&self, path: &Path) -> Result<(), KeptReason> {
        if self.is_mounted(path) {
            return Err(KeptReason::Mounted);
        }
        match self.host_use.used_by(path) {
            Some(why) => Err(KeptReason::Used(why.to_string())),
            None => Ok(()),
        }
    }

    /// A released lock tells that the directory is not in use; without one,
    /// Docker and `/proc` must be able to.
    fn use_can_be_told(&self, path: &Path, released: bool) -> Result<(), KeptReason> {
        if released {
            return Ok(());
        }
        if matches!(self.mounts, MountInventory::NoDaemon) {
            return Err(KeptReason::Unproven(
                "this process has no Docker daemon to ask whether a container mounts it"
                    .to_string(),
            ));
        }
        match self.host_use.unknown_for(path) {
            Some(why) => Err(KeptReason::Unproven(why.to_string())),
            None => Ok(()),
        }
    }

    fn check(
        &self,
        candidate: &Candidate,
        fingerprint: &mut Option<Fingerprint>,
    ) -> Result<Cleared, KeptReason> {
        let path = &candidate.path;
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| KeptReason::Unproven(error.to_string()))?;
        if !metadata.is_dir() {
            return Err(KeptReason::NotOurs("it is not a directory".to_string()));
        }
        if metadata.uid() != self.directory_owner || metadata.dev() != candidate.device {
            return Err(KeptReason::NotOurs(
                "it belongs to another user or is another filesystem".to_string(),
            ));
        }
        self.not_in_use(path)?;
        let lock = if candidate.is_legacy() {
            LockState::Missing
        } else {
            lock_existing(path)
        };
        let released = match &lock {
            LockState::Acquired(_) => true,
            LockState::Held => return Err(KeptReason::InUse),
            LockState::Unknown(error) => return Err(KeptReason::Unproven(error.to_string())),
            LockState::Missing if candidate.is_legacy() => false,
            // Whatever made it, this version did not finish doing so.
            LockState::Missing => {
                return Err(KeptReason::Unproven("it has no lock file".to_string()))
            }
        };
        let min_age = if released {
            self.ages.locked
        } else {
            self.ages.unlocked
        };
        let created_at = candidate.created_at_unix.map(unix_time);
        if created_at.is_some_and(|created| !is_older_than(created, min_age)) {
            return Err(KeptReason::Recent);
        }
        self.use_can_be_told(path, released)?;
        let accounted = self.account_for(candidate, created_at, released)?;
        let contents = self
            .read(candidate, accounted.as_ref())
            .map_err(|reason| match reason {
                // Abandoned for sure, only not removable.
                KeptReason::Unproven(error) if released => KeptReason::RemoveFailed(error),
                other => other,
            })?;
        *fingerprint = Some(contents.fingerprint);
        if !released && !is_older_than(contents.fingerprint.last_change, min_age) {
            return Err(KeptReason::Recent);
        }
        if !released || self.needs_content_proof() {
            holds_nothing_else(&contents)?;
        }
        if !released {
            // Evidence first, so that what stays is reported right away.
            if self.grace {
                return Err(KeptReason::Grace);
            }
            let unchanged = self.seen.is_some_and(|(seen, since)| {
                seen == contents.fingerprint && since >= self.ages.observation
            });
            if !unchanged {
                return Err(KeptReason::Recent);
            }
        }
        Ok(Cleared {
            lock,
            accounted,
            contents: contents.fingerprint,
        })
    }

    /// What may be in the directory by the records of its deployment. Nothing
    /// for a directory with a released lock whose contents need no proof.
    fn account_for(
        &self,
        candidate: &Candidate,
        created_at: Option<SystemTime>,
        released: bool,
    ) -> Result<Option<Accounted>, KeptReason> {
        let Some(record) = &self.record else {
            // The project was deleted. The lock says whose it was, so only
            // its contents can speak for it.
            return if released {
                Ok(None)
            } else {
                Err(KeptReason::Unproven(
                    "no deployment of this installation is known to have used it".to_string(),
                ))
            };
        };
        if released && !record.may_have_mounted() {
            return Ok(None);
        }
        record
            .account_for(&candidate.path, created_at)
            .map(Some)
            .map_err(|why| match why {
                Unaccounted::Yet(why) => KeptReason::Waiting(why),
                Unaccounted::Ever(why) => KeptReason::Unproven(why),
            })
    }

    fn needs_content_proof(&self) -> bool {
        self.record
            .as_ref()
            .is_none_or(DeploymentRecord::may_have_mounted)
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

/// Whether the contents are nothing but what Temps put there.
fn holds_nothing_else(contents: &Contents) -> Result<(), KeptReason> {
    if let Some(path) = &contents.other_owner {
        return Err(KeptReason::NotOurs(format!(
            "'{}' belongs to another user",
            path.display()
        )));
    }
    for (found, what) in [
        (&contents.data, "looks like a database's"),
        (
            &contents.changed,
            "was written after Temps was done with it",
        ),
        (&contents.unusual, "is a socket, device, pipe or hard link"),
        (&contents.unexpected, "is not something Temps creates"),
    ] {
        if let Some(path) = found {
            return Err(KeptReason::MayHoldData(format!(
                "'{}' {what}",
                path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
