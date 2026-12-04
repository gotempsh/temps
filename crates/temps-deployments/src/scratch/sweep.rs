// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Remove the directories that versions before this layout left in `/tmp`
//! (RAM on hosts with systemd's `tmp.mount`), and report what is left behind
//! in the scratch root of this one. Nothing outside `/tmp` is ever removed:
//! see [`guard`], which holds the only removal.
//!
//! Deleted data cannot be brought back, and a Compose service with a relative
//! volume keeps its data in the checkout its stack was started from. So a
//! directory is removed on evidence that it holds nothing else than what
//! Temps put there, not for lack of evidence that something uses it. In doubt
//! it is kept, and an operator is told once, with its size and the reason.
//!
//! All of this must hold:
//!
//! - this process is root, and it, `/tmp`, the root and everything in it are
//!   what the [`guard`] requires;
//! - this installation's records tie it to one deployment that has ended, and
//!   that neither ran nor may have run Compose ([`records`]);
//! - no file in it changed after that deployment ended, and it holds no
//!   database file, socket, device, hard link or unknown entry ([`inspect`]);
//! - nothing in it changed for [`UNLOCKED_MIN_AGE`], nor since this process
//!   saw it at least [`LEGACY_GRACE`] ago by a clock that cannot be set, which
//!   is also the time an operator has to look at it;
//! - no container of the local Docker daemon, running or stopped, mounts it,
//!   anything in it or a directory it is in (but `/`), and no process has it
//!   mounted, open, mapped or as its working directory, or has anything
//!   mounted in it.
//!
//! Right before the removal it is renamed, so that nobody comes to use it any
//! more. Then the records, Docker and `/proc` are asked again and the tree is
//! read again. In doubt it gets its name back; having been renamed makes it
//! look changed, so it is kept from then on.

mod guard;
mod host_use;
mod inspect;
mod notice;
mod records;

pub(super) use host_use::nothing_mounted_below;
pub use records::{DatabaseRecords, DeploymentRecord, DeploymentRecords, JobEvidence};

use super::fs_at::Dir;
use super::{keep_deployment_temp_files, DeploymentScratchRoot, LOCK_FILE_NAME};
use async_trait::async_trait;
use guard::{DirName, Guard, LegacyRoot, Proof};
use host_use::HostUse;
use inspect::{inspect, Contents, Expectation};
use notice::KeptDirectory;
use records::Unaccounted;
use std::collections::{HashMap, HashSet};
use std::fs::{OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use temps_core::DockerHandle;
use thiserror::Error;

/// The first sweep runs at startup; later ones pick up what was too recent
/// then and what could not be removed.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// A scratch directory younger than this may not have taken its lock yet.
const LOCKED_MIN_AGE: Duration = Duration::from_secs(10 * 60);

/// How long a directory without a lock must have been left untouched.
const UNLOCKED_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// How long this process must have seen a directory without a lock unchanged,
/// and an operator has to look at it. A restart begins it again. Wall clocks
/// jump (no battery, first NTP answer); the one this is measured by does not.
const LEGACY_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// A directory kept for what it holds is not read again until then.
const RECHECK_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// How long asking the records, Docker and `/proc` about a directory, and then
/// reading it once more, may take before the answers are too old.
const MAX_LAST_LOOK: Duration = Duration::from_secs(10);

/// Between two removals, so that a large backlog does not starve the disk.
const REMOVE_PAUSE: Duration = Duration::from_millis(250);

/// Bounds the memory of a sweep. Hosts have tens of these directories.
const MAX_CANDIDATES: usize = 20_000;

/// A query can wait for a lock without end.
const RECORDS_TIMEOUT: Duration = Duration::from_secs(30);

const CONTAINER_LIST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub enum SweepError {
    #[error("Failed to list container mounts before removing abandoned deployment scratch directories: {0}")]
    ListContainers(#[from] bollard::errors::Error),

    #[error("Listing container mounts before removing abandoned deployment scratch directories took longer than {seconds}s")]
    ListContainersTimedOut { seconds: u64 },

    #[error("Failed to read deployment records before removing abandoned deployment scratch directories: {0}")]
    Records(#[from] sea_orm::DbErr),

    #[error("Reading deployment records before removing abandoned deployment scratch directories took longer than {seconds}s")]
    RecordsTimedOut { seconds: u64 },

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
    /// This process has no Docker daemon to ask.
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

/// Where a directory is, and so what is done with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// The scratch root of this version: only reported.
    Scratch,
    /// Where older versions created it: removed if that is safe.
    Legacy(LegacyRoot),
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
    /// In the scratch root of this version, where nothing is removed but by
    /// the job that created it.
    LeftBehind,
    /// A container mounts it, something in it or a directory it is in.
    Mounted,
    /// A process uses it.
    Used(String),
    /// Too recent to be sure nothing uses it.
    Recent,
    /// Not decided yet.
    Waiting(String),
    /// Nothing speaks against removing it, but the operator still has time to
    /// look.
    Grace,
    /// Not a directory of this user's, or it holds files of another user or
    /// reaches into another filesystem.
    NotOurs(String),
    /// It may hold data that is nowhere else.
    MayHoldData(String),
    /// Whether it is in use, or what it holds, cannot be established.
    Unproven(String),
    /// Removing it failed; it is looked at again by the next sweep.
    RemoveFailed(String),
}

impl KeptReason {
    /// Whether it stays until an operator does something, rather than until
    /// time passes or something ends.
    fn needs_operator(&self) -> bool {
        match self {
            Self::LeftBehind
            | Self::NotOurs(_)
            | Self::MayHoldData(_)
            | Self::Unproven(_)
            | Self::RemoveFailed(_) => true,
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
            Self::LeftBehind => f.write_str(
                "left behind by a Temps process that was killed; Temps removes nothing here by \
                 itself",
            ),
            Self::Mounted => f.write_str(
                "a container, running or stopped, mounts it, something in it or a directory it is in",
            ),
            Self::Used(why) => write!(f, "in use: {why}"),
            Self::Recent => f.write_str("changed recently"),
            Self::Waiting(why) => write!(f, "not decided yet: {why}"),
            Self::Grace => f.write_str("waiting until it is checked again"),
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
    proof: Option<Proof>,
    /// Since when that has been the same.
    since: Instant,
    /// Kept for what it holds: not read again before this.
    kept_until: Option<(Instant, KeptReason)>,
    legacy: bool,
    bytes: Option<u64>,
    /// The reason an operator was last told, and what it was told about.
    told: Option<(String, Option<Proof>)>,
}

impl Seen {
    /// Tell an operator why it is kept, unless they were told already. The
    /// time to look at what will be removed begins when they are told about
    /// it, and again whenever what will be removed changes.
    fn tell(&mut self, path: &Path, reason: &KeptReason, grace: Duration) {
        let text = reason.to_string();
        let grace_period = *reason == KeptReason::Grace;
        let tell = (text.clone(), self.proof.filter(|_| grace_period));
        if self.told.as_ref() == Some(&tell) {
            return;
        }
        self.told = Some(tell);
        if grace_period {
            self.since = Instant::now();
            tracing::warn!(
                path = %path.display(),
                bytes = self.bytes,
                grace_hours = grace.as_secs() / 3600,
                "This directory from an older version of Temps will be checked again once \
                 Temps has run for the grace period, and removed if it is unchanged and \
                 still holds nothing else; copy anything you need out of it before"
            );
        } else {
            tracing::warn!(
                path = %path.display(),
                bytes = self.bytes,
                reason = %text,
                "Keeping an abandoned deployment directory. Do not remove it while it is in \
                 use or its data is needed; what to do for this reason is under \
                 'Directories Temps keeps' in the troubleshooting reference"
            );
        }
    }
}

/// Minimum ages, replaced in tests.
#[derive(Debug, Clone, Copy)]
struct Ages {
    locked: Duration,
    unlocked: Duration,
    grace: Duration,
    recheck: Duration,
    last_look: Duration,
    records: Duration,
}

/// Removes or reports abandoned scratch directories. See the
/// [module docs](self).
pub struct ScratchSweeper {
    scratch_root: PathBuf,
    guard: Guard,
    mounts: Arc<dyn ContainerMounts>,
    records: Arc<dyn DeploymentRecords>,
    ages: Ages,
    proc_root: PathBuf,
    /// How many directories of a place to look at.
    limit: usize,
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
            scratch_root: root.path().to_path_buf(),
            guard: Guard::for_host(),
            mounts,
            records,
            ages: Ages {
                locked: LOCKED_MIN_AGE,
                unlocked: UNLOCKED_MIN_AGE,
                grace: LEGACY_GRACE,
                recheck: RECHECK_KEPT,
                last_look: MAX_LAST_LOOK,
                records: RECORDS_TIMEOUT,
            },
            limit: MAX_CANDIDATES,
            proc_root: PathBuf::from("/proc"),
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

    /// Remove what is provably abandoned in `/tmp`.
    pub async fn sweep(&mut self) -> Result<SweepReport, SweepError> {
        if keep_deployment_temp_files() {
            return Ok(SweepReport::default());
        }
        let guard = self.guard.clone();
        let root = self.scratch_root.clone();
        let limit = self.limit;
        let (candidates, refused) =
            tokio::task::spawn_blocking(move || candidates(&guard, &root, limit)).await?;
        let found: HashSet<&PathBuf> = candidates
            .iter()
            .map(|found| &found.path)
            .chain(refused.iter().map(|(path, _)| path))
            .collect();
        self.seen.retain(|path, _| found.contains(path));

        let mut report = SweepReport::default();
        for (path, reason) in refused {
            self.remember(&path, true, Found::default(), &reason);
            report.kept.push((path, reason));
        }
        let facts = match candidates.iter().any(|found| found.place.is_legacy()) {
            true => Some(self.facts_about(&candidates).await),
            false => None,
        };
        // One directory at a time: this must not compete with deployments for
        // disk or blocking threads.
        for candidate in candidates {
            let seen = self.seen.get(&candidate.path);
            if let Some((until, reason)) = seen.and_then(|seen| seen.kept_until.as_ref()) {
                if Instant::now() < *until {
                    report.kept.push((candidate.path, reason.clone()));
                    continue;
                }
            }
            // Only what an operator was told will be removed counts.
            let proven = seen.and_then(|seen| {
                let proof = seen.proof?;
                let told = (KeptReason::Grace.to_string(), Some(proof));
                (seen.told.as_ref() == Some(&told)).then(|| (proof, seen.since.elapsed()))
            });
            let (found, result) = match (candidate.place, &facts) {
                // Nothing is known of any, which speaks neither for nor
                // against what was seen of this one.
                (Place::Legacy(_), Some(Err(error))) => {
                    let found = Found {
                        proof: proven.map(|(proof, _)| proof),
                        bytes: seen.and_then(|seen| seen.bytes),
                    };
                    (found, Err(KeptReason::Waiting(error.to_string())))
                }
                (Place::Legacy(root), Some(Ok(facts))) => {
                    let policy = self.policy(facts, &candidate, proven);
                    self.sweep_legacy(root, &candidate, policy).await?
                }
                _ => {
                    let path = candidate.path.clone();
                    let ages = self.ages;
                    let created_at = candidate.created_at();
                    let (found, reason) = tokio::task::spawn_blocking(move || {
                        judge_left_behind(&path, created_at, &ages)
                    })
                    .await?;
                    (found, Err(reason))
                }
            };
            match result {
                Ok(()) => {
                    let bytes = found.bytes.unwrap_or_default();
                    tracing::info!(
                        path = %candidate.path.display(),
                        bytes,
                        "Removed an old deployment directory"
                    );
                    self.seen.remove(&candidate.path);
                    report.removed.push(RemovedScratch {
                        path: candidate.path,
                        bytes,
                    });
                    tokio::time::sleep(REMOVE_PAUSE).await;
                }
                Err(reason) => {
                    let legacy = candidate.place.is_legacy();
                    self.remember(&candidate.path, legacy, found, &reason);
                    report.kept.push((candidate.path, reason));
                }
            }
        }
        Ok(report)
    }

    /// What there is to know before any old directory is looked into.
    async fn facts_about(&self, candidates: &[Candidate]) -> Result<Facts, SweepError> {
        let legacy: Vec<&Candidate> = candidates
            .iter()
            .filter(|candidate| candidate.place.is_legacy())
            .collect();
        let records = records_of(self.records.as_ref(), &legacy, self.ages.records).await?;
        let paths: Vec<PathBuf> = legacy.iter().map(|found| found.path.clone()).collect();
        let proc_root = self.proc_root.clone();
        let host_use =
            tokio::task::spawn_blocking(move || HostUse::scan(&proc_root, &paths)).await?;
        Ok(Facts {
            records,
            host_use: Arc::new(host_use),
            mounts: self.mounts.inventory().await?,
        })
    }

    fn policy(
        &self,
        facts: &Facts,
        candidate: &Candidate,
        seen: Option<(Proof, Duration)>,
    ) -> Policy {
        Policy {
            guard: self.guard.clone(),
            path: candidate.path.clone(),
            name: candidate.name.clone(),
            created_at: candidate.created_at(),
            mounts: facts.mounts.clone(),
            host_use: facts.host_use.clone(),
            record: facts.records.get(&candidate.path).cloned(),
            ages: self.ages,
            seen,
        }
    }

    /// Look at an old directory, and remove it if nothing speaks against it.
    async fn sweep_legacy(
        &self,
        root: LegacyRoot,
        candidate: &Candidate,
        mut policy: Policy,
    ) -> Result<(Found, Result<(), KeptReason>), SweepError> {
        let records = self.records.clone();
        let mounts = self.mounts.clone();
        let proc_root = self.proc_root.clone();
        let candidate = candidate.clone();
        let runtime = tokio::runtime::Handle::current();
        Ok(tokio::task::spawn_blocking(move || {
            let (found, judged) = policy.judge(root);
            let (proof, accounted) = match judged {
                Ok(cleared) => cleared,
                Err(reason) => return (found, Err(reason)),
            };
            let guard = policy.guard.clone();
            // Reading it, and removing those before it, may have taken minutes
            // in which a container could start or the records change. Whatever
            // wrote to it left a change that the guard sees.
            let mut last_look = |paths: &[PathBuf]| {
                let asked_at = Instant::now();
                let asked = runtime.block_on(async {
                    let within = policy.ages.records;
                    let record = records_of(records.as_ref(), &[&candidate], within).await?;
                    Ok((record, mounts.inventory().await?))
                });
                let (mut record, mounts) =
                    asked.map_err(|error: SweepError| KeptReason::Waiting(error.to_string()))?;
                policy.record = record.remove(&policy.path);
                policy.mounts = mounts;
                policy.host_use = Arc::new(HostUse::scan(&proc_root, paths));
                for path in paths {
                    policy.not_in_use(path)?;
                }
                // The contents were checked against the earlier records.
                if policy.account_for()? != accounted {
                    return Err(KeptReason::Recent);
                }
                Ok(asked_at + policy.ages.last_look)
            };
            // Once before it is renamed, so that this is for nothing as seldom
            // as it can be.
            let path = candidate.path.clone();
            let removed = last_look(std::slice::from_ref(&path)).and_then(|_| {
                let last_look = |aside: &Path| last_look(&[path.clone(), aside.to_path_buf()]);
                Ok(guard.delete(root, &candidate.name, &proof, last_look)?)
            });
            (found, removed)
        })
        .await?)
    }

    fn remember(&mut self, path: &Path, legacy: bool, found: Found, reason: &KeptReason) {
        let seen = self.seen.entry(path.to_path_buf()).or_insert_with(|| Seen {
            legacy,
            proof: None,
            since: Instant::now(),
            kept_until: None,
            bytes: None,
            told: None,
        });
        if seen.proof != found.proof {
            seen.proof = found.proof;
            seen.since = Instant::now();
        }
        seen.bytes = found.bytes;
        let settled = reason.needs_operator() && !matches!(reason, KeptReason::RemoveFailed(_));
        seen.kept_until = settled.then(|| (Instant::now() + self.ages.recheck, reason.clone()));
        // Here rather than in the report after the sweep: the time an operator
        // has to look begins when they are told, however long the rest of the
        // sweep takes, or if it never gets to the report.
        if *reason == KeptReason::Grace {
            seen.tell(path, reason, self.ages.grace);
        }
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
                "Removed old deployment directories"
            );
        }
        let mut kept = Vec::new();
        for (path, reason) in &report.kept {
            let Some(seen) = self.seen.get_mut(path) else {
                continue;
            };
            let bytes = seen.bytes;
            let text = reason.to_string();
            if reason.needs_operator() || *reason == KeptReason::Grace {
                seen.tell(path, reason, self.ages.grace);
            } else {
                tracing::debug!(
                    path = %path.display(),
                    reason = %text,
                    "Left a deployment directory alone"
                );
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
        let root = self.scratch_root.clone();
        tokio::task::spawn_blocking(move || notice::write_report(&root, &kept)).await?
    }
}

/// What was found out about an old directory, to be asked for once per sweep.
struct Facts {
    records: HashMap<PathBuf, DeploymentRecord>,
    host_use: Arc<HostUse>,
    mounts: MountInventory,
}

/// What was found in a directory, if it was read.
#[derive(Debug, Default)]
struct Found {
    proof: Option<Proof>,
    bytes: Option<u64>,
}

async fn records_of(
    records: &dyn DeploymentRecords,
    candidates: &[&Candidate],
    within: Duration,
) -> Result<HashMap<PathBuf, DeploymentRecord>, SweepError> {
    tokio::time::timeout(within, find_records(records, candidates))
        .await
        .map_err(|_| SweepError::RecordsTimedOut {
            seconds: within.as_secs(),
        })?
}

async fn find_records(
    records: &dyn DeploymentRecords,
    candidates: &[&Candidate],
) -> Result<HashMap<PathBuf, DeploymentRecord>, SweepError> {
    let sources: Vec<PathBuf> = candidates
        .iter()
        .filter(|candidate| candidate.parsed.is_none())
        .map(|candidate| candidate.path.clone())
        .collect();
    let uploaded = if sources.is_empty() {
        HashMap::new()
    } else {
        records.by_uploaded_source(&sources).await?
    };
    let ids: HashMap<&Path, i32> = candidates
        .iter()
        .filter_map(|candidate| {
            let id = match candidate.parsed {
                Some(parsed) => parsed.deployment_id,
                None => *uploaded.get(&candidate.path)?,
            };
            Some((candidate.path.as_path(), id))
        })
        .collect();
    let wanted: Vec<i32> = ids.values().copied().collect();
    let found: HashMap<i32, DeploymentRecord> = records
        .by_id(&wanted)
        .await?
        .into_iter()
        .map(|record| (record.deployment_id, record))
        .collect();
    Ok(ids
        .into_iter()
        .filter_map(|(path, id)| Some((path.to_path_buf(), found.get(&id)?.clone())))
        .collect())
}

#[derive(Debug, Clone)]
struct Candidate {
    /// For records, `/proc` and people; nothing is removed by it.
    path: PathBuf,
    place: Place,
    name: String,
    parsed: Option<DirName>,
}

impl Candidate {
    fn created_at(&self) -> Option<SystemTime> {
        self.parsed.map(|parsed| unix_time(parsed.created_at_unix))
    }
}

impl Place {
    fn is_legacy(self) -> bool {
        match self {
            Self::Scratch => false,
            Self::Legacy(_) => true,
        }
    }
}

/// Directories with one of Temps' names, and the roots of older versions that
/// could not be looked into.
fn candidates(
    guard: &Guard,
    scratch_root: &Path,
    limit: usize,
) -> (Vec<Candidate>, Vec<(PathBuf, KeptReason)>) {
    let too_many = |directory: &Path| {
        let why = format!(
            "it holds at least {limit} directories of deployments, so some of them are not listed \
             until others are gone"
        );
        (directory.to_path_buf(), KeptReason::Unproven(why))
    };
    let mut found = Vec::new();
    let mut refused = Vec::new();
    for root in LegacyRoot::ALL {
        let directory = guard.path(root);
        refused.extend(
            guard
                .recover(root, limit)
                .into_iter()
                .map(|(path, refusal)| (path, refusal.into())),
        );
        match guard.names(root, limit) {
            Ok(names) => {
                if names.len() >= limit {
                    refused.push(too_many(&directory));
                }
                found.extend(names.into_iter().filter_map(|name| {
                    Some(Candidate {
                        path: directory.join(&name),
                        place: Place::Legacy(root),
                        parsed: root.parse(&name)?,
                        name,
                    })
                }));
            }
            Err(refusal) => refused.push((directory, refusal.into())),
        }
    }
    match left_behind(scratch_root, limit) {
        Ok(candidates) => {
            if candidates.len() >= limit {
                refused.push(too_many(scratch_root));
            }
            found.extend(candidates);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => refused.push((
            scratch_root.to_path_buf(),
            KeptReason::Unproven(format!("cannot list what is in it: {error}")),
        )),
    }
    (found, refused)
}

/// Nothing is removed here, so `scratch_root` may be spelled through a link.
fn left_behind(scratch_root: &Path, limit: usize) -> std::io::Result<Vec<Candidate>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(scratch_root)? {
        let entry = entry?;
        if found.len() >= limit {
            break;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(parsed) = DirName::parse(&name) else {
            continue;
        };
        found.push(Candidate {
            path: entry.path(),
            place: Place::Scratch,
            parsed: Some(parsed),
            name,
        });
    }
    Ok(found)
}

/// Whether a directory of this version is in use; if it is not, how large.
fn judge_left_behind(
    path: &Path,
    created_at: Option<SystemTime>,
    ages: &Ages,
) -> (Found, KeptReason) {
    let nothing = |reason| (Found::default(), reason);
    // Before its lock is tried, which the process creating it is about to.
    if created_at.is_some_and(|created| !is_older_than(created, ages.locked)) {
        return nothing(KeptReason::Recent);
    }
    match is_locked(path) {
        Ok(true) => return nothing(KeptReason::InUse),
        Ok(false) => {}
        Err(error) => {
            return nothing(KeptReason::Unproven(format!(
                "cannot tell whether it is in use: {error}"
            )))
        }
    }
    let found = Found {
        proof: None,
        bytes: Dir::open_path(path).ok().and_then(|dir| measure(dir, path)),
    };
    (found, KeptReason::LeftBehind)
}

/// How large a directory is, whoever its files belong to.
fn measure(directory: Dir, path: &Path) -> Option<u64> {
    inspect(directory, path, &Expectation::owned_by(0))
        .ok()
        .map(|contents| contents.fingerprint.bytes)
}

/// Whether a live process holds the lock of the scratch directory at `path`.
fn is_locked(path: &Path) -> std::io::Result<bool> {
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.join(LOCK_FILE_NAME));
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// What an old directory is judged by.
struct Policy {
    guard: Guard,
    path: PathBuf,
    name: String,
    created_at: Option<SystemTime>,
    mounts: MountInventory,
    host_use: Arc<HostUse>,
    record: Option<DeploymentRecord>,
    ages: Ages,
    /// What an earlier sweep found, and how long ago it first did.
    seen: Option<(Proof, Duration)>,
}

impl Policy {
    /// What may be removed, and until when its deployment accounts for it.
    fn judge(&self, root: LegacyRoot) -> (Found, Result<(Proof, SystemTime), KeptReason>) {
        let mut found = Found::default();
        let result = self.check(root, &mut found);
        // Its size is what makes a kept directory worth looking at.
        if found.bytes.is_none() && result.as_ref().is_err_and(KeptReason::needs_operator) {
            found.bytes = self
                .guard
                .open_to_measure(root, &self.name)
                .ok()
                .and_then(|directory| measure(directory, &self.path));
        }
        (found, result)
    }

    fn check(
        &self,
        root: LegacyRoot,
        found: &mut Found,
    ) -> Result<(Proof, SystemTime), KeptReason> {
        let directory = self.guard.open(root, &self.name)?;
        let identity = directory.identity();
        self.not_in_use(&self.path)?;
        if self
            .created_at
            .is_some_and(|created| !is_older_than(created, self.ages.unlocked))
        {
            return Err(KeptReason::Recent);
        }
        let accounted = self.account_for()?;
        let contents = inspect(
            directory,
            &self.path,
            &Expectation {
                owner: self.guard.owner(),
                deadline: Some(accounted),
                top_level: match root {
                    LegacyRoot::Checkouts => Some(&["repository", "source.tar.gz"]),
                    LegacyRoot::Sources => None,
                },
            },
        )?;
        let proof = Proof {
            identity,
            fingerprint: contents.fingerprint,
        };
        found.bytes = Some(contents.fingerprint.bytes);
        if !is_older_than(contents.fingerprint.latest(), self.ages.unlocked) {
            return Err(KeptReason::Recent);
        }
        holds_nothing_else(&contents)?;
        // Evidence first, so that what stays is reported right away, and the
        // time to look begins only when there is something to look at.
        found.proof = Some(proof);
        let unchanged = self
            .seen
            .is_some_and(|(seen, since)| seen == proof && since >= self.ages.grace);
        if !unchanged {
            return Err(KeptReason::Grace);
        }
        Ok((proof, accounted))
    }

    /// Whether nothing uses what is at `path`, and whether that can be told.
    fn not_in_use(&self, path: &Path) -> Result<(), KeptReason> {
        let MountInventory::Known(sources) = &self.mounts else {
            return Err(KeptReason::Unproven(
                "this process has no Docker daemon to ask whether a container mounts it"
                    .to_string(),
            ));
        };
        // A mount source may be spelled through a link and may no longer
        // exist, so compare it both ways. Containers that watch the host mount
        // all of it, which says nothing about this directory.
        let concerns = |source: &Path| {
            source.starts_with(path) || (path.starts_with(source) && source != Path::new("/"))
        };
        if sources
            .iter()
            .any(|source| concerns(source) || concerns(&canonicalize_existing_prefix(source)))
        {
            return Err(KeptReason::Mounted);
        }
        if let Some(why) = self.host_use.used_by(path) {
            return Err(KeptReason::Used(why.to_string()));
        }
        match self.host_use.unknown_for(path) {
            Some(why) => Err(KeptReason::Unproven(why.to_string())),
            None => Ok(()),
        }
    }

    fn account_for(&self) -> Result<SystemTime, KeptReason> {
        let Some(record) = &self.record else {
            return Err(KeptReason::Unproven(
                "no deployment of this installation is known to have used it".to_string(),
            ));
        };
        record
            .account_for(&self.path, self.created_at)
            .map_err(|why| match why {
                Unaccounted::Yet(why) => KeptReason::Waiting(why),
                Unaccounted::Ever(why) => KeptReason::Unproven(why),
            })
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
