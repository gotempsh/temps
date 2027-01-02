// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The node-side mounter.
//!
//! A drive is mounted **once per node**, by this process, with the pinned
//! `rclone` binary `temps drives setup` installs. Every workload on the node
//! that attaches the drive gets a bind of that one mount, so:
//!
//! - the S3 credential stays in this process and in the mounter's
//!   environment, never in a workload;
//! - workloads on one node share one kernel view of the files;
//! - workloads on different nodes meet in the bucket: a file written and
//!   closed on one node is uploaded within [`WRITE_BACK`] and listed by the
//!   others within [`DIR_CACHE`].
//!
//! Layout under `<data dir>/drives/`:
//!
//! ```text
//! bin/rclone, bin/VERSION     the pinned mounter
//! mounts/<id>/                where drive <id> is mounted (empty, 0555, when it is not)
//! cache/<id>/                 the mounter's write-back cache; survives restarts
//! run/<id>.fp|.log|.rc        what is mounted, the mounter's log and control socket
//! stray/                      files found under an unmounted mount point, moved aside
//! ```
//!
//! Nothing here reads the database: the control plane sends the drives a
//! node should have ([`DriveHost::sync`]), and the node converges.
//!
//! Footprint: one mounter process per mounted drive (tens of MiB resident,
//! more during large transfers) and a disk cache bounded per drive by
//! [`CACHE_MAX_SIZE`]. A drive is unmounted as soon as no workload on the
//! node attaches it.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::{stream, StreamExt};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::error::DriveError;
use crate::spec::{DriveHostCapability, DriveMountStatus, DriveSource, DriveSpec, DriveSyncReport};

/// How long a closed file waits before its upload starts.
pub const WRITE_BACK: &str = "2s";
/// How long a node trusts its listing of a directory before asking again.
pub const DIR_CACHE: &str = "5s";
/// Ceiling of the per-drive disk cache on a node.
pub const CACHE_MAX_SIZE: &str = "2G";
/// The command that prepares a node, named in every "not available" reason.
pub const SETUP_COMMAND: &str = "temps drives setup";

const MOUNT_TIMEOUT: Duration = Duration::from_secs(30);
const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an unmount waits for queued uploads before giving up on them.
/// The cache is kept while it holds any, so they finish on the next mount.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(60);
/// The same wait before a mount is replaced: the next mounter takes over the
/// cache, so nothing is lost by not waiting longer.
const REPLACE_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a mounter told to stop may take before it is killed.
const MOUNTER_EXIT_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
/// How many drives are mounted or unmounted at once. Each starts processes,
/// and the smallest node has 2 GB.
const SYNC_CONCURRENCY: usize = 4;
/// How long one sync keeps starting work. What it has started finishes
/// within about two minutes more, so the whole answers before the control
/// plane stops waiting (five minutes); the rest is left to the next sync.
const SYNC_BUDGET: Duration = Duration::from_secs(120);
const LOG_TAIL_BYTES: u64 = 2048;
/// Bumped when the mounter's flags change, so running mounts are replaced.
const FLAGS_REVISION: &str = "1";

/// Who the files of a drive appear to belong to inside workloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveOwner {
    pub uid: u32,
    pub gid: u32,
}

/// Mounts and unmounts drives on this node.
pub struct DriveHost {
    /// `<data dir>/drives`. `None` when this process has no data directory.
    root: Option<PathBuf>,
    owner: DriveOwner,
    /// Written by a sync: two at once would race for one mount point. Read
    /// while a container that binds drives is launched ([`Self::hold`]).
    ops: tokio::sync::RwLock<()>,
    /// When each drive last failed to mount here, so that drives which keep
    /// failing are tried after the others.
    failures: std::sync::Mutex<HashMap<i64, std::time::Instant>>,
}

impl DriveHost {
    pub fn new(data_dir: &Path, owner: DriveOwner) -> Self {
        Self {
            root: Some(resolved_root(data_dir)),
            owner,
            ops: tokio::sync::RwLock::new(()),
            failures: std::sync::Mutex::default(),
        }
    }

    /// A host that mounts nothing, for processes without a data directory.
    pub fn disabled() -> Self {
        Self {
            root: None,
            owner: DriveOwner { uid: 0, gid: 0 },
            ops: tokio::sync::RwLock::new(()),
            failures: std::sync::Mutex::default(),
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Where drive `drive_id` is (or would be) mounted on this node.
    pub fn mount_point(&self, drive_id: i64) -> Option<PathBuf> {
        self.root
            .as_ref()
            .map(|root| root.join("mounts").join(drive_id.to_string()))
    }

    fn mounter(root: &Path) -> PathBuf {
        root.join("bin").join("rclone")
    }

    /// Whether this node can mount drives, and what is missing when not.
    pub fn capability(&self) -> DriveHostCapability {
        let Some(root) = &self.root else {
            return DriveHostCapability::unavailable(
                "this process has no data directory to mount drives under",
                None,
            );
        };
        if !cfg!(target_os = "linux") {
            return DriveHostCapability::unavailable(
                "drives need a Linux host (they are FUSE mounts bound into containers)",
                None,
            );
        }
        let mounter = Self::mounter(root);
        if !mounter.is_file() {
            return DriveHostCapability::unavailable(
                format!(
                    "the drive mounter is not installed at {}",
                    mounter.display()
                ),
                Some(SETUP_COMMAND),
            );
        }
        if !Path::new("/dev/fuse").exists() {
            return DriveHostCapability::unavailable(
                "/dev/fuse does not exist; load the fuse kernel module (modprobe fuse)",
                None,
            );
        }
        if find_in_path("fusermount3").is_none() {
            return DriveHostCapability::unavailable(
                "fusermount3 is not installed; install the fuse3 package",
                None,
            );
        }
        if !writable(root) {
            return DriveHostCapability::unavailable(
                format!(
                    "{} is not writable by the user this process runs as, so no drive can be mounted in it",
                    root.display()
                ),
                shell_safe(&root.to_string_lossy())
                    .then(|| format!("sudo {SETUP_COMMAND} --data-dir {}", root.parent().unwrap_or(root).display()))
                    .as_deref(),
            );
        }
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        if let Some((mount_point, false)) = containing_mount(&mountinfo, root) {
            return DriveHostCapability::unavailable(
                format!(
                    "{mount_point}, which holds {}, is not a shared mount, so a drive mounted there cannot appear in containers",
                    root.display()
                ),
                shell_safe(&mount_point)
                    .then(|| format!("sudo mount --make-rshared {mount_point}"))
                    .as_deref(),
            );
        }
        if !is_root() && !fuse_allows_other(Path::new("/etc/fuse.conf")) {
            return DriveHostCapability::unavailable(
                "/etc/fuse.conf does not set user_allow_other, so a mount made by this user is invisible to containers",
                Some("echo user_allow_other | sudo tee -a /etc/fuse.conf"),
            );
        }
        let mounts = root.join("mounts");
        if apparmor_confines_mounts(&mounts) {
            return DriveHostCapability::unavailable(
                format!(
                    "this host's AppArmor profile for fusermount3 does not allow mounts under {}, so every drive would be refused with \"Permission denied\"",
                    mounts.display()
                ),
                apparmor_command(&mounts).as_deref(),
            );
        }
        DriveHostCapability {
            available: true,
            reason: None,
            setup_command: None,
            mounter_version: std::fs::read_to_string(root.join("bin").join("VERSION"))
                .ok()
                .map(|v| v.trim().to_string()),
        }
    }

    /// Whether drive `drive_id` is mounted and answering.
    pub async fn is_mounted(&self, drive_id: i64) -> bool {
        match self.mount_point(drive_id) {
            Some(path) => mount_state(&path).await == MountState::Healthy,
            None => false,
        }
    }

    /// Make this node hold exactly `desired`: mount what is missing, dead or
    /// changed, and unmount what is no longer wanted. Reports one status per
    /// desired drive, and the unwanted ones it could not let go of; a drive
    /// that fails does not stop the others.
    pub async fn sync(&self, desired: &[DriveSpec]) -> DriveSyncReport {
        self.sync_within(desired, SYNC_BUDGET).await
    }

    async fn sync_within(&self, desired: &[DriveSpec], budget: Duration) -> DriveSyncReport {
        let _guard = self.ops.write().await;
        let deadline = tokio::time::Instant::now() + budget;
        let out_of_time = || tokio::time::Instant::now() >= deadline;
        let mut drives: Vec<DriveMountStatus> = stream::iter(self.in_mount_order(desired))
            .map(|spec| async move {
                let error = if out_of_time() {
                    Some(
                        "this node is still busy with its other drives; it is tried again within a minute"
                            .to_string(),
                    )
                } else {
                    let result = self.ensure_locked(&spec).await;
                    self.note_attempt(spec.drive_id, result.is_ok());
                    result.err().map(|error| {
                        warn!(drive_id = spec.drive_id, drive = %spec.name, %error, "drive not mounted");
                        error.into_reason()
                    })
                };
                DriveMountStatus {
                    drive_id: spec.drive_id,
                    name: spec.name,
                    mounted: error.is_none(),
                    error,
                }
            })
            .buffer_unordered(SYNC_CONCURRENCY)
            .collect()
            .await;
        drives.sort_by_key(|status| status.drive_id);
        let unwanted: Vec<i64> = self
            .present_drive_ids()
            .await
            .into_iter()
            .filter(|id| !desired.iter().any(|spec| spec.drive_id == *id))
            .collect();
        let mut unreleased: Vec<i64> = stream::iter(unwanted)
            .map(|drive_id| async move {
                if out_of_time() {
                    return Some(drive_id);
                }
                let error = self.release_locked(drive_id).await.err()?;
                warn!(drive_id, %error, "drive not unmounted");
                Some(drive_id)
            })
            .buffer_unordered(SYNC_CONCURRENCY)
            .filter_map(std::future::ready)
            .collect()
            .await;
        unreleased.sort_unstable();
        DriveSyncReport { drives, unreleased }
    }

    /// Keeps every mount as it is until the guard is dropped: no sync
    /// replaces or removes one between a check and the launch that binds it.
    pub async fn hold(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.ops.read().await
    }

    /// Drives that never failed here first, then the ones whose failure is
    /// longest ago: a sync that runs out of time must not skip the same
    /// healthy drive every time.
    fn in_mount_order(&self, desired: &[DriveSpec]) -> Vec<DriveSpec> {
        let mut order = desired.to_vec();
        if let Ok(mut failures) = self.failures.lock() {
            failures.retain(|id, _| desired.iter().any(|spec| spec.drive_id == *id));
            order.sort_by_key(|spec| failures.get(&spec.drive_id).copied());
        }
        order
    }

    fn note_attempt(&self, drive_id: i64, mounted: bool) {
        if let Ok(mut failures) = self.failures.lock() {
            if mounted {
                failures.remove(&drive_id);
            } else {
                failures.insert(drive_id, std::time::Instant::now());
            }
        }
    }

    /// Drive ids this node has a mount or a record for.
    async fn present_drive_ids(&self) -> Vec<i64> {
        let Some(root) = &self.root else {
            return Vec::new();
        };
        let mut ids = std::collections::BTreeSet::new();
        if let Ok(mut entries) = tokio::fs::read_dir(root.join("run")).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if let Some(id) = name.strip_suffix(".fp").and_then(|n| n.parse().ok()) {
                    ids.insert(id);
                }
            }
        }
        if let Ok(mut entries) = tokio::fs::read_dir(root.join("mounts")).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let Ok(id) = entry.file_name().to_string_lossy().parse::<i64>() else {
                    continue;
                };
                if mount_state(&entry.path()).await != MountState::Absent {
                    ids.insert(id);
                }
            }
        }
        ids.into_iter().collect()
    }

    async fn ensure_locked(&self, spec: &DriveSpec) -> Result<PathBuf, DriveError> {
        let capability = self.capability();
        let (Some(root), true) = (&self.root, capability.available) else {
            return Err(DriveError::HostUnavailable {
                node: "this node".to_string(),
                reason: unavailable_reason(&capability),
            });
        };
        let id = spec.drive_id;
        let mount_point = root.join("mounts").join(id.to_string());
        let fingerprint_path = root.join("run").join(format!("{id}.fp"));
        let fingerprint = fingerprint(&spec.source);

        match mount_state(&mount_point).await {
            MountState::Healthy => {
                let recorded = tokio::fs::read_to_string(&fingerprint_path).await.ok();
                if recorded.as_deref() == Some(fingerprint.as_str()) {
                    return Ok(mount_point);
                }
                info!(drive_id = id, "drive source changed; remounting");
                let control = root.join("run").join(format!("{id}.rc"));
                drain(&Self::mounter(root), &control, REPLACE_DRAIN_TIMEOUT).await;
                unmount(id, &mount_point).await?;
            }
            MountState::Dead => {
                warn!(drive_id = id, "drive mounter is gone; remounting");
                unmount(id, &mount_point).await?;
            }
            MountState::Unresponsive => {
                // Replacing it would cut off the sandboxes that use it, and
                // its files may still be on their way to the bucket.
                return Err(DriveError::MountFailed {
                    drive_id: id,
                    name: spec.name.clone(),
                    reason: format!(
                        "its mount does not answer within {}s; it is left in place and checked again",
                        HEALTH_TIMEOUT.as_secs()
                    ),
                });
            }
            MountState::Absent => {}
        }
        let cache = root.join("cache").join(id.to_string());
        // A container keeps its own copy of a mount, which keeps the mounter
        // behind it running after the unmount above. Two mounters on one
        // cache corrupt it, and the old one holds the old credential.
        stop_mounters(id, &mount_point, &cache).await?;

        let io = |operation: &'static str, path: &Path| {
            let path = path.display().to_string();
            move |source| DriveError::Io {
                drive_id: id,
                operation,
                path,
                source,
            }
        };
        for dir in ["mounts", "cache", "run"] {
            let dir = root.join(dir);
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(io("create directory", &dir))?;
        }
        set_mode(root, 0o700).map_err(io("restrict directory", root))?;
        tokio::fs::create_dir_all(&cache)
            .await
            .map_err(io("create cache directory", &cache))?;
        tokio::fs::create_dir_all(&mount_point)
            .await
            .map_err(io("create mount point", &mount_point))?;
        move_strays_aside(id, &mount_point, root).await?;
        let beneath = open_for_mounting(&mount_point, is_root())
            .map_err(io("prepare mount point", &mount_point))?;

        let log = root.join("run").join(format!("{id}.log"));
        let control = root.join("run").join(format!("{id}.rc"));
        let _ = tokio::fs::remove_file(&control).await;
        // The mounter appends: an earlier attempt's lines would be read as
        // this one's failure.
        let _ = tokio::fs::remove_file(&log).await;
        let mut command = Command::new(Self::mounter(root));
        command
            .args(mount_args(
                &spec.source,
                &mount_point,
                &cache,
                &log,
                &control,
                self.owner,
            ))
            .env_clear()
            .envs(mounter_env(&spec.source, root))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // Its own process group: a signal sent to this process's group
            // (a terminal's Ctrl-C) must not take the mounts down with it.
            .process_group(0);
        let started = command.spawn();
        let mut child = match started {
            Ok(child) => child,
            Err(error) => {
                restrict_beneath(&beneath, id);
                return Err(DriveError::MountFailed {
                    drive_id: id,
                    name: spec.name.clone(),
                    reason: format!("start {}: {error}", Self::mounter(root).display()),
                });
            }
        };

        let mounted = match await_mount(&mut child, &mount_point, &log).await {
            Ok(true) if bucket_is_missing(&Self::mounter(root), &spec.source, root).await => {
                Err(format!("bucket '{}' does not exist", spec.source.bucket))
            }
            mounted => mounted,
        };
        restrict_beneath(&beneath, id);
        drop(beneath);
        if let Err(reason) = mounted {
            // Nothing of a failed attempt stays: its mount would look like
            // the drive, and its mounter would hold the cache.
            let _ = child.start_kill();
            let _ = child.wait().await;
            if let Err(error) = unmount(id, &mount_point).await {
                warn!(drive_id = id, %error, "a failed drive mount could not be removed");
            }
            return Err(DriveError::MountFailed {
                drive_id: id,
                name: spec.name.clone(),
                reason,
            });
        }
        // Reap the mounter when it ends; the next sync sees the dead mount.
        tokio::spawn(async move {
            match child.wait().await {
                Ok(status) => debug!(drive_id = id, %status, "drive mounter exited"),
                Err(error) => warn!(drive_id = id, %error, "drive mounter could not be reaped"),
            }
        });

        write_private(&fingerprint_path, fingerprint.as_bytes())
            .await
            .map_err(io("record mount", &fingerprint_path))?;
        info!(drive_id = id, drive = %spec.name, path = %mount_point.display(), "drive mounted");
        Ok(mount_point)
    }

    async fn release_locked(&self, drive_id: i64) -> Result<(), DriveError> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        let mount_point = root.join("mounts").join(drive_id.to_string());
        let control = root.join("run").join(format!("{drive_id}.rc"));
        if mount_state(&mount_point).await == MountState::Healthy
            && !drain(&Self::mounter(root), &control, DRAIN_TIMEOUT).await
        {
            warn!(
                drive_id,
                "uploads still queued after {}s; unmounting without them",
                DRAIN_TIMEOUT.as_secs()
            );
        }
        unmount(drive_id, &mount_point).await?;
        let cache = root.join("cache").join(drive_id.to_string());
        stop_mounters(drive_id, &mount_point, &cache).await?;
        for record in ["fp", "log", "log.1"] {
            let _ =
                tokio::fs::remove_file(root.join("run").join(format!("{drive_id}.{record}"))).await;
        }
        let _ = tokio::fs::remove_file(&control).await;
        // Asked of the cache itself, now that no mounter writes to it. How
        // the mount ended says nothing: one whose mounter died, or that was
        // already gone, can have left files that never reached the bucket.
        let scanned = cache.clone();
        let unsent = match tokio::task::spawn_blocking(move || unsent_files(&scanned)).await {
            Ok(unsent) => unsent,
            Err(error) => Err(std::io::Error::other(error)),
        };
        match unsent {
            Ok(0) => {
                let _ = tokio::fs::remove_dir_all(&cache).await;
            }
            Ok(files) => warn!(
                drive_id,
                files,
                cache = %cache.display(),
                "files written to the drive never reached the bucket; they are kept here and uploaded when the drive is next mounted on this node"
            ),
            Err(error) => warn!(
                drive_id,
                cache = %cache.display(),
                %error,
                "the drive's cache could not be checked for files that never reached the bucket; it is kept"
            ),
        }
        let _ = tokio::fs::remove_dir(&mount_point).await;
        info!(drive_id, "drive unmounted");
        Ok(())
    }
}

/// `<data dir>/drives` as the kernel names it. Mounts are found by comparing
/// paths with the kernel's mount table, which holds no symbolic link and no
/// relative path.
fn resolved_root(data_dir: &Path) -> PathBuf {
    let absolute = std::path::absolute(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let root = absolute.join("drives");
    root.canonicalize()
        .or_else(|_| absolute.canonicalize().map(|dir| dir.join("drives")))
        .unwrap_or(root)
}

/// Whether this process may create entries in `dir`.
fn writable(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the call.
    unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// AppArmor's own files for the profile some distributions ship for
/// `fusermount3`. That profile lets the helper mount only under home
/// directories, `/mnt`, `/media` and `/tmp`; a data directory elsewhere
/// (`/var/lib/temps`) is refused until the host adds a rule for it.
const APPARMOR_ENABLED: &str = "/sys/module/apparmor/parameters/enabled";
const APPARMOR_LOADED: &str = "/sys/kernel/security/apparmor/profiles";
const APPARMOR_PROFILE: &str = "/etc/apparmor.d/fusermount3";
const APPARMOR_DISABLED: &str = "/etc/apparmor.d/disable/fusermount3";
const APPARMOR_LOCAL: &str = "/etc/apparmor.d/local/fusermount3";

/// Whether AppArmor would refuse a FUSE mount under `mounts` on this host.
fn apparmor_confines_mounts(mounts: &Path) -> bool {
    let enabled = std::fs::read_to_string(APPARMOR_ENABLED).is_ok_and(|v| v.trim() == "Y");
    if !enabled {
        return false;
    }
    // The loaded profiles are readable by root only; another user goes by
    // the profile's file.
    let confined = match std::fs::read_to_string(APPARMOR_LOADED) {
        Ok(loaded) => apparmor_enforces_fusermount(&loaded),
        Err(_) => Path::new(APPARMOR_PROFILE).is_file() && !Path::new(APPARMOR_DISABLED).exists(),
    };
    confined
        && !apparmor_allows(
            mounts,
            &std::fs::read_to_string(APPARMOR_LOCAL).unwrap_or_default(),
        )
}

fn apparmor_enforces_fusermount(loaded: &str) -> bool {
    loaded
        .lines()
        .any(|line| line.trim() == "fusermount3 (enforce)")
}

/// Whether the profile, with the host's additions in `local`, lets
/// `fusermount3` mount directly under `mounts`.
fn apparmor_allows(mounts: &Path, local: &str) -> bool {
    let path = mounts.to_string_lossy();
    let path = path.trim_end_matches('/');
    let within = |root: &str| {
        path.strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    let in_a_home = path
        .strip_prefix("/home/")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'));
    if in_a_home || ["/root", "/mnt", "/media", "/tmp"].into_iter().any(within) {
        return true;
    }
    local.lines().any(|line| {
        let line = line.trim();
        !line.starts_with('#') && line.starts_with("mount") && line.contains(path)
    })
}

/// The commands that add the rule for `mounts`, or `None` for a path that
/// cannot be written into a rule and a shell line as it is.
fn apparmor_command(mounts: &Path) -> Option<String> {
    let path = mounts.to_string_lossy();
    let path = path.trim_end_matches('/');
    shell_safe(path).then(|| {
        format!(
            "printf '%s\\n' 'mount fstype={{fuse,fuse.*}} options=(nosuid,nodev) options in (ro,rw,noatime,dirsync,nodiratime,noexec,sync) -> {path}/**/,' 'umount {path}/**/,' | sudo tee -a {APPARMOR_LOCAL} && sudo apparmor_parser -r {APPARMOR_PROFILE}"
        )
    })
}

/// Whether `path` can be pasted into a shell command unquoted.
fn shell_safe(path: &str) -> bool {
    path.starts_with('/')
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
}

/// What to add to a failed mount's reason when its log shows the helper was
/// refused: the usual cause is the AppArmor profile, which the capability
/// check cannot see from inside a container.
fn mount_refusal_hint(log: &str, mount_point: &Path) -> String {
    if !log.contains("fusermount3: mount failed: Permission denied") {
        return String::new();
    }
    format!(
        ". The host refused the mount at {}: an AppArmor profile for fusermount3 that does not list this directory does that; `{SETUP_COMMAND} --check` on the host shows the rule to add",
        mount_point.display()
    )
}

fn unavailable_reason(capability: &DriveHostCapability) -> String {
    let reason = capability.reason.clone().unwrap_or_default();
    match &capability.setup_command {
        Some(command) => format!("{reason}; run `{command}` on it"),
        None => reason,
    }
}

/// The drive's folder, as the mounter names it.
fn remote_of(source: &DriveSource) -> String {
    if source.prefix.is_empty() {
        format!("drive:{}", source.bucket)
    } else {
        // The trailing slash says it is a directory: without it the mounter
        // first asks for an object of this name, and takes a refusal (a wrong
        // key) for a file.
        format!("drive:{}/{}/", source.bucket, source.prefix)
    }
}

/// The mounter's command line. Never holds the credential: that travels in
/// the environment ([`mounter_env`]).
/// What a drive's mount is listed as, on the node and in workloads.
pub(crate) fn device_name(drive_id: &str) -> String {
    format!("temps-drive-{drive_id}")
}

fn mount_args(
    source: &DriveSource,
    mount_point: &Path,
    cache: &Path,
    log: &Path,
    control: &Path,
    owner: DriveOwner,
) -> Vec<OsString> {
    let remote = remote_of(source);
    let mut args: Vec<OsString> = vec!["mount".into(), remote.into(), mount_point.into()];
    let flag = |args: &mut Vec<OsString>, name: &str, value: &dyn AsRef<std::ffi::OsStr>| {
        args.push(name.into());
        args.push(value.as_ref().into());
    };
    // Whole files are cached on disk, so random writes, appends and renames
    // behave like a local disk; uploads happen after close.
    flag(&mut args, "--vfs-cache-mode", &"full");
    flag(&mut args, "--cache-dir", &cache);
    flag(&mut args, "--vfs-cache-max-size", &CACHE_MAX_SIZE);
    flag(&mut args, "--vfs-cache-max-age", &"1h");
    flag(&mut args, "--vfs-write-back", &WRITE_BACK);
    flag(&mut args, "--dir-cache-time", &DIR_CACHE);
    flag(&mut args, "--attr-timeout", &"1s");
    // Small buffers: a node may hold several drives next to its workloads.
    flag(&mut args, "--buffer-size", &"4M");
    flag(&mut args, "--transfers", &"4");
    flag(&mut args, "--checkers", &"4");
    flag(&mut args, "--uid", &owner.uid.to_string());
    flag(&mut args, "--gid", &owner.gid.to_string());
    flag(&mut args, "--umask", &"000");
    // What a workload reads as the mount's device: the bucket and prefix
    // are the operator's, not the tenant's, to know.
    let device = mount_point
        .file_name()
        .map(|id| device_name(&id.to_string_lossy()))
        .unwrap_or_else(|| "temps-drive".to_string());
    flag(&mut args, "--devname", &device);
    flag(&mut args, "--log-file", &log);
    flag(&mut args, "--log-level", &"INFO");
    flag(&mut args, "--log-file-max-size", &"5M");
    flag(&mut args, "--log-file-max-backups", &"1");
    flag(
        &mut args,
        "--rc-addr",
        &format!("unix://{}", control.display()),
    );
    for switch in [
        // Containers run as other users than this process.
        "--allow-other",
        // Symbolic links, stored as small `.rclonelink` objects.
        "--links",
        // Empty directories persist, as zero-byte `dir/` objects.
        "--s3-directory-markers",
        // The credential may be scoped to the prefix: never probe the bucket.
        "--s3-no-check-bucket",
        // Listing must not cost one HEAD request per object.
        "--use-server-modtime",
        "--vfs-fast-fingerprint",
        "--rc",
        "--rc-no-auth",
    ] {
        args.push(switch.into());
    }
    args
}

/// The mounter's whole environment: its S3 remote, and nothing of ours.
///
/// The credential goes in the AWS variables, not among the remote's settings:
/// the mounter names its cache directory after a digest of those, so a
/// rotated key would start an empty cache and leave files that were still to
/// be uploaded behind in the old one.
fn mounter_env(source: &DriveSource, root: &Path) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "PATH".to_string(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        ),
        ("HOME".to_string(), root.display().to_string()),
        ("RCLONE_CONFIG".to_string(), "/dev/null".to_string()),
        ("RCLONE_CONFIG_DRIVE_TYPE".to_string(), "s3".to_string()),
        (
            "RCLONE_CONFIG_DRIVE_PROVIDER".to_string(),
            if source.endpoint.is_some() {
                "Other"
            } else {
                "AWS"
            }
            .to_string(),
        ),
        (
            "RCLONE_CONFIG_DRIVE_REGION".to_string(),
            source.region.clone(),
        ),
        (
            "RCLONE_CONFIG_DRIVE_ENV_AUTH".to_string(),
            "true".to_string(),
        ),
        (
            "AWS_ACCESS_KEY_ID".to_string(),
            source.access_key_id.clone(),
        ),
        (
            "AWS_SECRET_ACCESS_KEY".to_string(),
            source.secret_access_key.clone(),
        ),
        (
            "RCLONE_CONFIG_DRIVE_FORCE_PATH_STYLE".to_string(),
            source.force_path_style.to_string(),
        ),
    ];
    if let Some(endpoint) = &source.endpoint {
        env.push(("RCLONE_CONFIG_DRIVE_ENDPOINT".to_string(), endpoint.clone()));
    }
    if let Some(token) = &source.session_token {
        env.push(("AWS_SESSION_TOKEN".to_string(), token.clone()));
    }
    env
}

/// Identifies what a mount was made from, so a changed source or credential
/// replaces it. A digest, since it is written next to the mount.
fn fingerprint(source: &DriveSource) -> String {
    let mut hasher = Sha256::new();
    hasher.update(FLAGS_REVISION.as_bytes());
    for part in [
        source.endpoint.as_deref().unwrap_or(""),
        &source.region,
        &source.bucket,
        &source.prefix,
        if source.force_path_style { "p" } else { "v" },
        &source.access_key_id,
        &source.secret_access_key,
        source.session_token.as_deref().unwrap_or(""),
    ] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MountState {
    /// Nothing is mounted there.
    Absent,
    /// Mounted and answering.
    Healthy,
    /// Mounted, but its mounter is gone ("transport endpoint is not connected").
    Dead,
    /// Mounted, with a mounter that does not answer, or answers with another
    /// error. It may recover, and may hold files not uploaded yet.
    Unresponsive,
}

async fn mount_state(path: &Path) -> MountState {
    let mountinfo = tokio::fs::read_to_string("/proc/self/mountinfo")
        .await
        .unwrap_or_default();
    if mount_fs_type(&mountinfo, path).is_none() {
        return MountState::Absent;
    }
    // The root's own attributes: the mounter answers them itself. Listing it
    // would ask the bucket, and a slow or failing bucket is no reason to
    // replace a mount that sandboxes are using.
    match tokio::time::timeout(HEALTH_TIMEOUT, tokio::fs::metadata(path)).await {
        Ok(answer) => answered(answer.map(|_| ())),
        Err(_) => MountState::Unresponsive,
    }
}

/// What a mount's answer to a question about its root says about it.
fn answered(answer: std::io::Result<()>) -> MountState {
    match answer {
        Ok(()) => MountState::Healthy,
        Err(error) if error.raw_os_error() == Some(libc::ENOTCONN) => MountState::Dead,
        Err(_) => MountState::Unresponsive,
    }
}

/// Waits until a mounter just started has mounted the drive and can list it,
/// and says whether the drive is empty. `Err` is why it did not. A new mount must reach the bucket once: a wrong
/// credential would otherwise show a sandbox a drive that fails every read.
async fn await_mount(
    child: &mut tokio::process::Child,
    mount_point: &Path,
    log: &Path,
) -> Result<bool, String> {
    let deadline = tokio::time::Instant::now() + MOUNT_TIMEOUT;
    loop {
        if mount_state(mount_point).await == MountState::Healthy {
            break;
        }
        if let Ok(Some(status)) = child.try_wait() {
            let said = log_tail(log).await;
            let hint = mount_refusal_hint(&said, mount_point);
            return Err(format!("the mounter exited ({status}): {said}{hint}"));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "not mounted after {}s: {}",
                MOUNT_TIMEOUT.as_secs(),
                log_tail(log).await
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let listed = mount_point.to_path_buf();
    let listing = tokio::task::spawn_blocking(move || is_empty(std::fs::read_dir(listed)?));
    let listing = async {
        match listing.await {
            Ok(listing) => listing,
            Err(error) => Err(std::io::Error::other(error)),
        }
    };
    match tokio::time::timeout_at(deadline, listing).await {
        Ok(Ok(empty)) => Ok(empty),
        Ok(Err(error)) => Err(format!(
            "its bucket could not be listed ({error}): {}",
            log_tail(log).await
        )),
        Err(_) => Err(format!(
            "its bucket could not be listed within {}s: {}",
            MOUNT_TIMEOUT.as_secs(),
            log_tail(log).await
        )),
    }
}

/// Whether a directory is empty, or why it cannot be listed. Opening it
/// proves nothing: a mounter reports a bucket it cannot list on the first
/// entry that is read.
fn is_empty<T>(mut entries: impl Iterator<Item = std::io::Result<T>>) -> std::io::Result<bool> {
    Ok(entries.next().transpose()?.is_none())
}

/// What the mounter exits with when asked to list a folder that is not there.
/// In a bucket that exists, a folder without objects is listed as empty, so
/// this means the bucket.
const EXIT_DIRECTORY_NOT_FOUND: i32 = 3;

/// Whether the drive's bucket does not exist. A mount shows such a bucket as
/// an empty drive and accepts files that can never be uploaded. Anything but
/// a clear answer is "no": the mount itself has just been listed.
async fn bucket_is_missing(mounter: &Path, source: &DriveSource, root: &Path) -> bool {
    let status = Command::new(mounter)
        .args(["lsf", "--max-depth", "1"])
        .arg(remote_of(source))
        .env_clear()
        .envs(mounter_env(source, root))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    match tokio::time::timeout(HEALTH_TIMEOUT, status).await {
        Ok(Ok(status)) => status.code() == Some(EXIT_DIRECTORY_NOT_FOUND),
        _ => false,
    }
}

/// The mode of a mount point nothing is mounted on. Nothing may be written
/// there: it would stay on this node and vanish behind the mount.
const BENEATH_MODE: u32 = 0o555;

/// Opens the directory a drive is about to be mounted on. `fusermount3` lets
/// a user other than root mount only on a directory they can write to, so for
/// them it is writable until [`restrict_beneath`], which needs this handle:
/// once mounted, the path names the drive and no longer the directory.
fn open_for_mounting(mount_point: &Path, root: bool) -> std::io::Result<std::fs::File> {
    let directory = std::fs::File::open(mount_point)?;
    set_mode_of(&directory, if root { BENEATH_MODE } else { 0o755 })?;
    Ok(directory)
}

fn restrict_beneath(directory: &std::fs::File, drive_id: i64) {
    if let Err(error) = set_mode_of(directory, BENEATH_MODE) {
        warn!(drive_id, %error, "the directory under a drive's mount could not be made read-only");
    }
}

/// The process ids of every mounter running on `cache`, from the process
/// table at `proc`. A mounter started by an earlier run of this process
/// counts: the cache directory on its command line is what identifies it.
fn mounters_of(proc: &Path, cache: &Path) -> Vec<libc::pid_t> {
    use std::os::unix::ffi::OsStrExt;
    let Ok(entries) = std::fs::read_dir(proc) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_string_lossy().parse().ok()?;
            let line = std::fs::read(entry.path().join("cmdline")).ok()?;
            let args: Vec<&[u8]> = line.split(|byte| *byte == 0).collect();
            let mounts = args.get(1) == Some(&b"mount".as_slice());
            let here = args
                .windows(2)
                .any(|pair| pair[0] == b"--cache-dir" && pair[1] == cache.as_os_str().as_bytes());
            (mounts && here).then_some(pid)
        })
        .collect()
}

/// Ends every mounter running on `cache`, so that the next one, or the
/// removal of the cache, has it alone. Files not uploaded yet stay in it.
async fn stop_mounters(drive_id: i64, mount_point: &Path, cache: &Path) -> Result<(), DriveError> {
    let proc = Path::new("/proc");
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let running = mounters_of(proc, cache);
        if running.is_empty() {
            return Ok(());
        }
        for pid in running {
            // SAFETY: kill has no memory preconditions. The process was just
            // identified by its command line; one that is gone gives ESRCH.
            unsafe { libc::kill(pid, signal) };
        }
        let deadline = tokio::time::Instant::now() + MOUNTER_EXIT_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            if mounters_of(proc, cache).is_empty() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    Err(DriveError::UnmountFailed {
        drive_id,
        path: mount_point.display().to_string(),
        reason: format!(
            "its mounter (process {}) does not stop, and a second one on the same cache would corrupt it",
            mounters_of(proc, cache)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    })
}

/// What the mounter records about one cached file, as far as it matters here.
#[derive(serde::Deserialize)]
struct CachedFile {
    /// Changed since it was last uploaded.
    #[serde(rename = "Dirty", default)]
    dirty: bool,
}

/// How many files in a mounter's cache never reached the bucket. A record
/// that cannot be understood counts as one: it is not proof of an upload.
fn unsent_files(cache: &Path) -> std::io::Result<u64> {
    let mut unsent = 0;
    let mut pending = vec![cache.join("vfsMeta")];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
                continue;
            }
            let record = std::io::BufReader::new(std::fs::File::open(entry.path())?);
            let sent = serde_json::from_reader::<_, CachedFile>(record).is_ok_and(|f| !f.dirty);
            unsent += u64::from(!sent);
        }
    }
    Ok(unsent)
}

/// The filesystem type mounted exactly at `path`, from `/proc/self/mountinfo`
/// text. The last matching line wins: it is the mount on top.
fn mount_fs_type(mountinfo: &str, path: &Path) -> Option<String> {
    let wanted = path.to_string_lossy();
    let mut found = None;
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let Some(mount_point) = left.split(' ').nth(4) else {
            continue;
        };
        if unescape_mountinfo(mount_point) == wanted {
            found = right.split(' ').next().map(str::to_string);
        }
    }
    found
}

/// The mount that holds `path` (the longest mount point that is a prefix
/// of it) and whether it propagates to others (`shared:` in its optional
/// fields). A bind with `rslave` needs that.
fn containing_mount(mountinfo: &str, path: &Path) -> Option<(String, bool)> {
    let mut best: Option<(String, bool)> = None;
    for line in mountinfo.lines() {
        let Some((left, _)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<&str> = left.split(' ').collect();
        let Some(mount_point) = fields.get(4).map(|f| unescape_mountinfo(f)) else {
            continue;
        };
        if !path.starts_with(&mount_point) {
            continue;
        }
        let shared = fields.iter().skip(6).any(|f| f.starts_with("shared:"));
        // Later lines are mounted on top of earlier ones at the same point.
        if best
            .as_ref()
            .is_none_or(|(held, _)| held.len() <= mount_point.len())
        {
            best = Some((mount_point, shared));
        }
    }
    best
}

/// `mountinfo` writes space, tab, newline and backslash as `\ooo`.
pub(crate) fn unescape_mountinfo(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let digits = &field[i + 1..i + 4];
            if let Ok(value) = u8::from_str_radix(digits, 8) {
                out.push(value);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn unmount(drive_id: i64, mount_point: &Path) -> Result<(), DriveError> {
    if mount_state(mount_point).await == MountState::Absent {
        return Ok(());
    }
    let run = |lazy: bool| {
        let mut command = Command::new("fusermount3");
        command
            .arg(if lazy { "-uz" } else { "-u" })
            .arg(mount_point);
        command
            .env_clear()
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        command
    };
    let mut last = String::new();
    for lazy in [false, true] {
        match tokio::time::timeout(UNMOUNT_TIMEOUT, run(lazy).output()).await {
            Ok(Ok(output)) if output.status.success() => {
                last.clear();
                break;
            }
            Ok(Ok(output)) => {
                last = String::from_utf8_lossy(&output.stderr).trim().to_string();
            }
            Ok(Err(error)) => last = format!("run fusermount3: {error}"),
            Err(_) => {
                last = format!(
                    "fusermount3 did not finish in {}s",
                    UNMOUNT_TIMEOUT.as_secs()
                )
            }
        }
    }
    let deadline = tokio::time::Instant::now() + UNMOUNT_TIMEOUT;
    while mount_state(mount_point).await != MountState::Absent {
        if tokio::time::Instant::now() >= deadline {
            return Err(DriveError::UnmountFailed {
                drive_id,
                path: mount_point.display().to_string(),
                reason: if last.is_empty() {
                    "it is still mounted".to_string()
                } else {
                    last
                },
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Wait until the mounter has nothing left to upload. `false` when it still
/// has after `patience`, or cannot be asked.
async fn drain(mounter: &Path, control: &Path, patience: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + patience;
    loop {
        let output = Command::new(mounter)
            .arg("rc")
            .arg("--unix-socket")
            .arg(control)
            .arg("vfs/stats")
            .env_clear()
            .env("RCLONE_CONFIG", "/dev/null")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(HEALTH_TIMEOUT, output).await {
            Ok(Ok(output)) if output.status.success() => {
                if pending_uploads(&output.stdout) == Some(0) {
                    return true;
                }
            }
            _ => return false,
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[derive(serde::Deserialize)]
struct VfsStats {
    #[serde(rename = "diskCache")]
    disk_cache: Option<DiskCacheStats>,
}

#[derive(serde::Deserialize)]
struct DiskCacheStats {
    #[serde(rename = "uploadsInProgress", default)]
    uploads_in_progress: u64,
    #[serde(rename = "uploadsQueued", default)]
    uploads_queued: u64,
}

/// Files the mounter has yet to upload, from its `vfs/stats` answer.
fn pending_uploads(stats: &[u8]) -> Option<u64> {
    let stats: VfsStats = serde_json::from_slice(stats).ok()?;
    let cache = stats.disk_cache?;
    Some(cache.uploads_in_progress + cache.uploads_queued)
}

/// Files written under a mount point while nothing was mounted there stay on
/// this node and would hide behind the mount. Move them where an operator
/// can find them.
async fn move_strays_aside(
    drive_id: i64,
    mount_point: &Path,
    root: &Path,
) -> Result<(), DriveError> {
    let io = |operation: &'static str, path: &Path| {
        let path = path.display().to_string();
        move |source| DriveError::Io {
            drive_id,
            operation,
            path,
            source,
        }
    };
    let mut entries = tokio::fs::read_dir(mount_point)
        .await
        .map_err(io("read mount point", mount_point))?;
    let first = entries
        .next_entry()
        .await
        .map_err(io("read mount point", mount_point))?;
    if first.is_none() {
        return Ok(());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let aside = root.join("stray").join(format!("{drive_id}-{stamp}"));
    tokio::fs::create_dir_all(root.join("stray"))
        .await
        .map_err(io("create stray directory", &aside))?;
    set_mode(mount_point, 0o755).map_err(io("unlock mount point", mount_point))?;
    tokio::fs::rename(mount_point, &aside)
        .await
        .map_err(io("move stray files", &aside))?;
    tokio::fs::create_dir_all(mount_point)
        .await
        .map_err(io("recreate mount point", mount_point))?;
    warn!(
        drive_id,
        moved_to = %aside.display(),
        "files were written under the drive's mount point while it was not mounted; they were never uploaded and have been moved aside"
    );
    Ok(())
}

/// What a mounter log says went wrong: its lines without the routine ones,
/// or all of them when only routine ones were written.
fn failure_lines(log: &str) -> String {
    let lines: Vec<&str> = log
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let routine = |line: &&str| line.contains(" INFO  : ") || line.contains(" DEBUG : ");
    let telling: Vec<&str> = lines.iter().copied().filter(|l| !routine(l)).collect();
    if telling.is_empty() { lines } else { telling }.join(" | ")
}

/// Reported when a mount failed and its log is empty, which is what a storage
/// endpoint that never answers looks like: the mounter is still retrying.
const SILENT_MOUNTER: &str = "the mounter reported no error, which usually means the storage \
     endpoint did not answer; check that this machine can reach it";

async fn log_tail(log: &Path) -> String {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let Ok(mut file) = tokio::fs::File::open(log).await else {
        return SILENT_MOUNTER.to_string();
    };
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let _ = file
        .seek(std::io::SeekFrom::Start(len.saturating_sub(LOG_TAIL_BYTES)))
        .await;
    let mut tail = String::new();
    let mut bytes = Vec::new();
    if file
        .take(LOG_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .await
        .is_ok()
    {
        tail = failure_lines(&String::from_utf8_lossy(&bytes));
    }
    if tail.is_empty() {
        SILENT_MOUNTER.to_string()
    } else {
        tail
    }
}

async fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    tokio::fs::write(path, contents).await?;
    set_mode(path, 0o600)
}

fn set_mode_of(file: &std::fs::File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Whether `/etc/fuse.conf` lets a non-root mount be seen by other users.
fn fuse_allows_other(conf: &Path) -> bool {
    std::fs::read_to_string(conf)
        .map(|text| fuse_conf_allows_other(&text))
        .unwrap_or(false)
}

fn fuse_conf_allows_other(text: &str) -> bool {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .any(|line| line == "user_allow_other")
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    [
        "/usr/local/sbin",
        "/usr/local/bin",
        "/usr/sbin",
        "/usr/bin",
        "/sbin",
        "/bin",
    ]
    .iter()
    .map(|dir| Path::new(dir).join(program))
    .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> DriveSource {
        DriveSource {
            endpoint: Some("http://s3.internal.test:9000".into()),
            region: "us-east-1".into(),
            bucket: "bucket".into(),
            prefix: "drives/drv_1".into(),
            force_path_style: true,
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "s3cr3t-value".into(),
            session_token: None,
        }
    }

    fn args_of(source: &DriveSource) -> Vec<String> {
        mount_args(
            source,
            Path::new("/data/drives/mounts/7"),
            Path::new("/data/drives/cache/7"),
            Path::new("/data/drives/run/7.log"),
            Path::new("/data/drives/run/7.rc"),
            DriveOwner {
                uid: 1000,
                gid: 1000,
            },
        )
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
    }

    #[test]
    fn the_credential_travels_in_the_environment_never_on_the_command_line() {
        let args = args_of(&source());
        assert!(
            !args
                .iter()
                .any(|a| a.contains("AKIDEXAMPLE") || a.contains("s3cr3t-value")),
            "{args:?}"
        );
        let env = mounter_env(&source(), Path::new("/data/drives"));
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("AWS_ACCESS_KEY_ID"), Some("AKIDEXAMPLE"));
        assert_eq!(get("AWS_SECRET_ACCESS_KEY"), Some("s3cr3t-value"));
        assert_eq!(
            get("RCLONE_CONFIG_DRIVE_ENDPOINT"),
            Some("http://s3.internal.test:9000")
        );
        assert_eq!(get("RCLONE_CONFIG_DRIVE_PROVIDER"), Some("Other"));
        assert_eq!(get("AWS_SESSION_TOKEN"), None);
        // Nothing of this process leaks into the mounter.
        assert!(env.iter().all(|(k, _)| k == "PATH"
            || k == "HOME"
            || k.starts_with("AWS_")
            || k.starts_with("RCLONE_")));
    }

    #[test]
    fn a_rotated_credential_keeps_the_cache_and_its_unsent_files() {
        // The mounter names its cache after the remote's settings.
        let settings = |source: &DriveSource| -> Vec<(String, String)> {
            mounter_env(source, Path::new("/data/drives"))
                .into_iter()
                .filter(|(key, _)| key.starts_with("RCLONE_"))
                .collect()
        };
        let mut rotated = source();
        rotated.access_key_id = "AKIDROTATED".into();
        rotated.secret_access_key = "another".into();
        rotated.session_token = Some("token".into());
        assert_eq!(settings(&source()), settings(&rotated));
        // It is still a change, so the mounter is replaced.
        assert_ne!(fingerprint(&source()), fingerprint(&rotated));
    }

    #[test]
    fn aws_and_temporary_credentials_are_expressed() {
        let mut aws = source();
        aws.endpoint = None;
        aws.session_token = Some("tok".into());
        let env = mounter_env(&aws, Path::new("/d"));
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("RCLONE_CONFIG_DRIVE_PROVIDER"), Some("AWS"));
        assert_eq!(get("RCLONE_CONFIG_DRIVE_ENDPOINT"), None);
        assert_eq!(get("AWS_SESSION_TOKEN"), Some("tok"));
    }

    #[test]
    fn the_mount_is_the_prefix_with_a_full_cache_visible_to_containers() {
        let args = args_of(&source());
        assert_eq!(
            &args[..3],
            [
                "mount",
                "drive:bucket/drives/drv_1/",
                "/data/drives/mounts/7"
            ]
        );
        let value = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|i| args.get(i + 1))
                .map(String::as_str)
        };
        assert_eq!(value("--vfs-cache-mode"), Some("full"));
        assert_eq!(value("--cache-dir"), Some("/data/drives/cache/7"));
        assert_eq!(value("--vfs-cache-max-size"), Some(CACHE_MAX_SIZE));
        assert_eq!(value("--uid"), Some("1000"));
        assert_eq!(value("--rc-addr"), Some("unix:///data/drives/run/7.rc"));
        // A workload's mount table shows the drive, not where it is stored.
        assert_eq!(value("--devname"), Some("temps-drive-7"));
        for switch in [
            "--allow-other",
            "--links",
            "--s3-directory-markers",
            "--s3-no-check-bucket",
        ] {
            assert!(
                args.iter().any(|a| a == switch),
                "{switch} missing: {args:?}"
            );
        }
    }

    #[test]
    fn a_drive_at_the_bucket_root_has_no_trailing_slash() {
        let mut root = source();
        root.prefix = String::new();
        assert_eq!(args_of(&root)[1], "drive:bucket");
    }

    #[test]
    fn the_fingerprint_follows_the_source_and_hides_it() {
        let base = fingerprint(&source());
        assert_eq!(base, fingerprint(&source()));
        assert!(!base.contains("s3cr3t"), "{base}");
        let mut rotated = source();
        rotated.secret_access_key = "another".into();
        assert_ne!(base, fingerprint(&rotated));
        let mut moved = source();
        moved.prefix = "drives/drv_2".into();
        assert_ne!(base, fingerprint(&moved));
        // Field boundaries are part of it: "ab"+"c" is not "a"+"bc".
        let mut a = source();
        a.bucket = "ab".into();
        a.prefix = "c".into();
        let mut b = source();
        b.bucket = "a".into();
        b.prefix = "bc".into();
        assert_ne!(fingerprint(&a), fingerprint(&b));
    }

    const MOUNTINFO: &str = "\
25 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sdb2 rw
612 25 0:71 / /data/drives/mounts/7 rw,nosuid,nodev,relatime shared:340 - fuse.rclone drive:bucket/drives/drv_1 rw,user_id=1000,group_id=1000,allow_other
613 25 0:72 / /data/with\\040space/mounts/9 rw - fuse.rclone remote rw
";

    #[test]
    fn a_mount_is_found_by_its_exact_mount_point() {
        assert_eq!(
            mount_fs_type(MOUNTINFO, Path::new("/data/drives/mounts/7")).as_deref(),
            Some("fuse.rclone")
        );
        assert_eq!(
            mount_fs_type(MOUNTINFO, Path::new("/data/drives/mounts")),
            None
        );
        assert_eq!(
            mount_fs_type(MOUNTINFO, Path::new("/data/drives/mounts/70")),
            None
        );
        assert_eq!(
            mount_fs_type(MOUNTINFO, Path::new("/data/with space/mounts/9")).as_deref(),
            Some("fuse.rclone")
        );
    }

    #[test]
    fn the_mount_holding_a_path_says_whether_it_propagates() {
        let info = "\
25 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sdb2 rw
40 25 8:3 / /data rw,relatime - ext4 /dev/sdc1 rw
41 25 8:4 / /database rw,relatime shared:9 - ext4 /dev/sdd1 rw
";
        assert_eq!(
            containing_mount(info, Path::new("/data/drives")),
            Some(("/data".to_string(), false))
        );
        assert_eq!(
            containing_mount(info, Path::new("/var/lib/temps/drives")),
            Some(("/".to_string(), true))
        );
        // A path prefix is not a parent directory: /database does not hold /data.
        assert_eq!(
            containing_mount(info, Path::new("/database/x")),
            Some(("/database".to_string(), true))
        );
        assert_eq!(containing_mount("", Path::new("/data")), None);
    }

    #[test]
    fn pending_uploads_are_read_from_the_mounters_stats() {
        let busy =
            br#"{"diskCache":{"bytesUsed":10,"uploadsInProgress":1,"uploadsQueued":2},"inUse":1}"#;
        assert_eq!(pending_uploads(busy), Some(3));
        let idle = br#"{"diskCache":{"uploadsInProgress":0,"uploadsQueued":0}}"#;
        assert_eq!(pending_uploads(idle), Some(0));
        assert_eq!(pending_uploads(b"{}"), None);
        assert_eq!(pending_uploads(b"not json"), None);
    }

    #[test]
    fn apparmor_allows_the_profiles_own_directories_and_nothing_else() {
        for allowed in [
            "/home/temps/.temps/drives/mounts",
            "/root/.temps/drives/mounts",
            "/mnt/temps/drives/mounts",
            "/mnt",
            "/media/disk/drives/mounts",
            "/tmp/x/drives/mounts",
        ] {
            assert!(apparmor_allows(Path::new(allowed), ""), "{allowed}");
        }
        for refused in [
            "/var/lib/temps/drives/mounts",
            "/opt/temps/drives/mounts",
            "/home",
            "/mntx/drives/mounts",
            "/srv/home/temps/drives/mounts",
        ] {
            assert!(!apparmor_allows(Path::new(refused), ""), "{refused}");
        }
    }

    #[test]
    fn apparmor_allows_a_directory_the_host_added_a_rule_for() {
        let mounts = Path::new("/var/lib/temps/drives/mounts");
        let rule = "  mount fstype={fuse,fuse.*} options=(nosuid,nodev) -> /var/lib/temps/drives/mounts/**/,\n  umount /var/lib/temps/drives/mounts/**/,\n";
        assert!(apparmor_allows(mounts, rule));
        // A commented rule, a rule for another directory, and an umount
        // rule alone do not allow the mount.
        assert!(!apparmor_allows(mounts, &format!("#{rule}")));
        assert!(!apparmor_allows(
            mounts,
            "mount fstype=fuse -> /srv/other/**/,\n"
        ));
        assert!(!apparmor_allows(
            mounts,
            "umount /var/lib/temps/drives/mounts/**/,\n"
        ));
    }

    #[test]
    fn apparmor_confinement_is_read_from_the_loaded_profiles() {
        assert!(apparmor_enforces_fusermount(
            "docker-default (enforce)\nfusermount3 (enforce)\n"
        ));
        assert!(!apparmor_enforces_fusermount("fusermount3 (complain)\n"));
        assert!(!apparmor_enforces_fusermount("docker-default (enforce)\n"));
    }

    #[test]
    fn the_apparmor_fix_is_a_rule_for_the_mounts_directory() {
        let command = apparmor_command(Path::new("/var/lib/temps/drives/mounts")).unwrap();
        assert!(command.contains("-> /var/lib/temps/drives/mounts/**/,"));
        assert!(command.contains("'umount /var/lib/temps/drives/mounts/**/,'"));
        assert!(command.contains("tee -a /etc/apparmor.d/local/fusermount3"));
        assert!(command.ends_with("apparmor_parser -r /etc/apparmor.d/fusermount3"));
        // The rule it adds is one the check then accepts.
        let rule = command.split('\'').nth(3).unwrap();
        assert!(apparmor_allows(
            Path::new("/var/lib/temps/drives/mounts"),
            rule
        ));
        // A path that would need quoting gets no command to paste.
        assert_eq!(
            apparmor_command(Path::new("/var/lib/my temps/mounts")),
            None
        );
        assert_eq!(apparmor_command(Path::new("/var/lib/x'; rm -rf /")), None);
    }

    #[test]
    fn a_refused_mount_names_apparmor_and_other_failures_do_not() {
        let hint = mount_refusal_hint(
            "NOTICE: mount helper error: fusermount3: mount failed: Permission denied",
            Path::new("/var/lib/temps/drives/mounts/1"),
        );
        assert!(hint.contains("AppArmor"));
        assert!(hint.contains("/var/lib/temps/drives/mounts/1"));
        assert_eq!(
            mount_refusal_hint(
                "Failed to create file system: bucket not found",
                Path::new("/x")
            ),
            ""
        );
    }

    #[test]
    fn a_failure_is_reported_without_the_mounters_routine_lines() {
        let log = "2027/01/01 10:00:00 INFO  : vfs cache: cleaned\n\
                   2027/01/01 10:00:00 NOTICE: mount helper error: fusermount3: mount failed: Permission denied\n\
                   2027/01/01 10:00:00 CRITICAL: Fatal error: failed to mount FUSE fs\n";
        assert_eq!(
            failure_lines(log),
            "2027/01/01 10:00:00 NOTICE: mount helper error: fusermount3: mount failed: Permission denied | \
             2027/01/01 10:00:00 CRITICAL: Fatal error: failed to mount FUSE fs"
        );
        // Routine lines are all there is to say when nothing else was written.
        assert_eq!(
            failure_lines("2027/01/01 10:00:00 INFO  : vfs cache: cleaned\n"),
            "2027/01/01 10:00:00 INFO  : vfs cache: cleaned"
        );
        assert_eq!(failure_lines("\n"), "");
    }

    #[test]
    fn fuse_conf_must_set_user_allow_other_uncommented() {
        assert!(fuse_conf_allows_other("# comment\nuser_allow_other\n"));
        assert!(fuse_conf_allows_other(
            "mount_max = 1000\n  user_allow_other  # for containers\n"
        ));
        assert!(!fuse_conf_allows_other("#user_allow_other\n"));
        assert!(!fuse_conf_allows_other(""));
    }

    #[tokio::test]
    async fn a_host_without_a_data_directory_refuses_with_the_reason() {
        let host = DriveHost::disabled();
        assert!(!host.capability().available);
        assert!(host.mount_point(1).is_none());
        let report = host
            .sync(&[DriveSpec {
                drive_id: 1,
                name: "d".into(),
                source: source(),
            }])
            .await;
        assert_eq!(report.drives.len(), 1);
        assert!(!report.drives[0].mounted);
        let error = report.drives[0].error.as_deref().unwrap_or_default();
        assert!(error.contains("no data directory"), "{error}");
        assert!(report.unreleased.is_empty());
    }

    fn specs(ids: &[i64]) -> Vec<DriveSpec> {
        ids.iter()
            .map(|id| DriveSpec {
                drive_id: *id,
                name: format!("d{id}"),
                source: source(),
            })
            .collect()
    }

    /// The control plane stops waiting at some point: every drive has to be
    /// answered for before that, started or not.
    #[tokio::test]
    async fn a_sync_out_of_time_still_answers_for_every_drive() {
        let dir = tempfile::tempdir().unwrap();
        let host = DriveHost::new(dir.path(), DriveOwner { uid: 1, gid: 1 });
        let run = host.root().unwrap().join("run");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("9.fp"), "x").unwrap();

        let late = host.sync_within(&specs(&[2, 1]), Duration::ZERO).await;
        assert_eq!(
            late.drives.iter().map(|d| d.drive_id).collect::<Vec<_>>(),
            [1, 2]
        );
        for status in &late.drives {
            let error = status.error.as_deref().unwrap_or_default();
            assert!(!status.mounted && error.contains("still busy"), "{error}");
        }
        // Not let go of, and said so: it is asked again.
        assert_eq!(late.unreleased, [9]);
        assert!(run.join("9.fp").exists());

        let report = host.sync(&specs(&[1, 2])).await;
        assert!(report.unreleased.is_empty());
        assert!(!run.join("9.fp").exists());
    }

    #[test]
    fn drives_that_keep_failing_are_tried_after_the_others() {
        let host = DriveHost::disabled();
        let desired = specs(&[1, 2, 3, 4]);
        let order = || {
            host.in_mount_order(&desired)
                .iter()
                .map(|spec| spec.drive_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(order(), [1, 2, 3, 4]);
        for id in [3, 1] {
            host.note_attempt(id, false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(order(), [2, 4, 3, 1]);
        host.note_attempt(3, true);
        assert_eq!(order(), [2, 3, 4, 1]);
        // A drive that is no longer wanted is not remembered.
        host.in_mount_order(&specs(&[2]));
        assert_eq!(order(), [1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn no_mount_changes_while_a_container_is_being_launched() {
        let dir = tempfile::tempdir().unwrap();
        let host = DriveHost::new(dir.path(), DriveOwner { uid: 1, gid: 1 });
        let record = host.root().unwrap().join("run/9.fp");
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, "x").unwrap();

        let launching = host.hold().await;
        // Launches do not wait for each other, and a sync waits for them.
        drop(host.hold().await);
        let waiting = tokio::time::timeout(Duration::from_millis(50), host.sync(&[])).await;
        assert!(waiting.is_err());
        assert!(record.exists());

        drop(launching);
        host.sync(&[]).await;
        assert!(!record.exists());
    }

    #[tokio::test]
    async fn a_node_without_the_mounter_names_the_setup_command() {
        let dir = tempfile::tempdir().unwrap();
        let host = DriveHost::new(
            dir.path(),
            DriveOwner {
                uid: 1000,
                gid: 1000,
            },
        );
        let capability = host.capability();
        assert!(!capability.available);
        if cfg!(target_os = "linux") {
            assert_eq!(capability.setup_command.as_deref(), Some(SETUP_COMMAND));
            assert!(capability.reason.unwrap().contains("not installed"));
        }
    }

    #[tokio::test]
    async fn files_under_an_unmounted_mount_point_are_moved_aside_not_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("drives");
        let mount_point = root.join("mounts").join("3");
        std::fs::create_dir_all(&mount_point).unwrap();
        std::fs::write(mount_point.join("lost.txt"), b"x").unwrap();
        move_strays_aside(3, &mount_point, &root).await.unwrap();
        assert!(mount_point.is_dir());
        assert_eq!(std::fs::read_dir(&mount_point).unwrap().count(), 0);
        let aside: Vec<_> = std::fs::read_dir(root.join("stray")).unwrap().collect();
        assert_eq!(aside.len(), 1);
        let kept = aside[0].as_ref().unwrap().path().join("lost.txt");
        assert_eq!(std::fs::read(kept).unwrap(), b"x");
        // An empty mount point is left alone.
        move_strays_aside(3, &mount_point, &root).await.unwrap();
        assert_eq!(std::fs::read_dir(root.join("stray")).unwrap().count(), 1);
    }

    #[test]
    fn only_a_mount_whose_mounter_is_gone_is_dead() {
        let failed = |code| answered(Err(std::io::Error::from_raw_os_error(code)));
        assert_eq!(answered(Ok(())), MountState::Healthy);
        assert_eq!(failed(libc::ENOTCONN), MountState::Dead);
        // A bucket that fails or a mounter that is busy is not a dead mount:
        // replacing it would cut off the sandboxes that use it.
        for code in [libc::EIO, libc::EACCES, libc::ETIMEDOUT] {
            assert_eq!(failed(code), MountState::Unresponsive, "errno {code}");
        }
    }

    fn record(cache: &Path, file: &str, contents: &str) {
        let path = cache.join("vfsMeta/drive/bucket/drives/drv_1").join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn files_that_never_reached_the_bucket_are_found_in_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("7");
        // No cache at all, then one whose files are all uploaded.
        assert_eq!(unsent_files(&cache).unwrap(), 0);
        record(&cache, "sent.txt", r#"{"Size":3,"Rs":[],"Dirty":false}"#);
        assert_eq!(unsent_files(&cache).unwrap(), 0);

        record(&cache, "a/b/unsent.txt", r#"{"Size":3,"Dirty":true}"#);
        assert_eq!(unsent_files(&cache).unwrap(), 1);
        // A record cut short by a crash proves no upload.
        record(&cache, "torn.txt", r#"{"Size":3,"Dir"#);
        assert_eq!(unsent_files(&cache).unwrap(), 2);
    }

    #[tokio::test]
    async fn releasing_a_mount_that_is_gone_keeps_files_that_were_never_uploaded() {
        let dir = tempfile::tempdir().unwrap();
        let host = DriveHost::new(dir.path(), DriveOwner { uid: 1, gid: 1 });
        let root = host.root().unwrap().to_path_buf();
        std::fs::create_dir_all(root.join("run")).unwrap();
        for id in [7, 8] {
            std::fs::write(root.join("run").join(format!("{id}.fp")), "x").unwrap();
            let dirty = id == 7;
            record(
                &root.join("cache").join(id.to_string()),
                "file.txt",
                &format!(r#"{{"Dirty":{dirty}}}"#),
            );
        }

        assert_eq!(host.sync(&[]).await, DriveSyncReport::default());

        // Neither drive is mounted any more: one left a file behind.
        assert!(root.join("cache/7/vfsMeta").exists());
        assert!(!root.join("cache/8").exists());
        assert!(!root.join("run/7.fp").exists());
    }

    #[test]
    fn mounters_are_found_by_the_cache_they_run_on() {
        let proc = tempfile::tempdir().unwrap();
        let process = |pid: &str, args: &[&str]| {
            let dir = proc.path().join(pid);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("cmdline"), args.join("\0") + "\0").unwrap();
        };
        let cache = Path::new("/data/drives/cache/7");
        process(
            "10",
            &[
                "/d/rclone",
                "mount",
                "r:",
                "/m",
                "--cache-dir",
                "/data/drives/cache/7",
            ],
        );
        process(
            "11",
            &[
                "/d/rclone",
                "mount",
                "r:",
                "/m",
                "--cache-dir",
                "/data/drives/cache/70",
            ],
        );
        process(
            "12",
            &["/d/rclone", "rc", "--cache-dir", "/data/drives/cache/7"],
        );
        process("13", &["ls", "/data/drives/cache/7"]);
        process(
            "self",
            &["/d/rclone", "mount", "--cache-dir", "/data/drives/cache/7"],
        );
        assert_eq!(mounters_of(proc.path(), cache), vec![10]);
        assert!(mounters_of(Path::new("/nonexistent"), cache).is_empty());
    }

    #[tokio::test]
    async fn a_mounter_left_on_a_cache_is_stopped_before_it_is_used_again() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        // A stand-in with a mounter's command line that only waits.
        let script = dir.path().join("mount");
        std::fs::write(&script, "while :; do sleep 0.1; done").unwrap();
        let mut mounter = Command::new("sh")
            .current_dir(dir.path())
            .arg("mount")
            .arg("--cache-dir")
            .arg(&cache)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let reaped = tokio::spawn(async move { mounter.wait().await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while mounters_of(Path::new("/proc"), &cache).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        stop_mounters(7, Path::new("/m"), &cache).await.unwrap();

        assert!(mounters_of(Path::new("/proc"), &cache).is_empty());
        assert!(!reaped.await.unwrap().unwrap().success());
    }

    #[test]
    fn the_root_is_named_as_the_kernel_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("disk");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("data");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // Before and after the directory exists.
        assert_eq!(resolved_root(&link), real.join("drives"));
        std::fs::create_dir(real.join("drives")).unwrap();
        assert_eq!(resolved_root(&link), real.join("drives"));
        assert!(resolved_root(Path::new("relative")).is_absolute());
    }

    #[test]
    fn a_listing_that_fails_on_its_first_entry_is_a_failure() {
        let refused = || Err::<(), _>(std::io::Error::from_raw_os_error(libc::EIO));
        let error = is_empty([refused()].into_iter()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert!(is_empty(std::iter::empty::<std::io::Result<()>>()).unwrap());
        assert!(!is_empty([Ok(()), refused()].into_iter()).unwrap());
    }

    #[tokio::test]
    async fn only_the_mounters_not_found_answer_says_the_bucket_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let answers = |code: i32| {
            let program = dir.path().join(format!("mounter-{code}"));
            std::fs::write(&program, format!("#!/bin/sh\nexit {code}\n")).unwrap();
            set_mode(&program, 0o700).unwrap();
            program
        };
        for (code, missing) in [(0, false), (1, false), (3, true)] {
            let mounter = answers(code);
            // A test running beside this one can hold the file it just wrote
            // open for writing for a moment, and it cannot run until then.
            let mut ran = false;
            for _ in 0..50 {
                if std::process::Command::new(&mounter).status().is_ok() {
                    ran = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(ran, "the stand-in never ran");
            assert_eq!(
                bucket_is_missing(&mounter, &source(), dir.path()).await,
                missing,
                "exit {code}"
            );
        }
        // No answer at all is not "missing".
        assert!(!bucket_is_missing(&dir.path().join("none"), &source(), dir.path()).await);
    }

    #[test]
    fn a_mount_point_is_writable_only_while_a_non_root_server_mounts_on_it() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let mount_point = dir.path().join("7");
        std::fs::create_dir(&mount_point).unwrap();

        drop(open_for_mounting(&mount_point, true).unwrap());
        assert_eq!(mode(&mount_point), 0o555);

        let beneath = open_for_mounting(&mount_point, false).unwrap();
        assert_eq!(mode(&mount_point), 0o755);
        // What a mount does to the path: it now names something else, whose
        // mode is not this server's to change.
        let covered = dir.path().join("covered");
        std::fs::rename(&mount_point, &covered).unwrap();
        std::fs::create_dir(&mount_point).unwrap();
        set_mode(&mount_point, 0o700).unwrap();
        restrict_beneath(&beneath, 7);
        assert_eq!(mode(&covered), 0o555);
        assert_eq!(mode(&mount_point), 0o700);

        // And again when the drive is mounted the next time.
        drop(open_for_mounting(&covered, false).unwrap());
        assert_eq!(mode(&covered), 0o755);
    }

    #[test]
    fn a_directory_of_another_user_is_not_writable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(writable(dir.path()));
        assert!(!writable(&dir.path().join("missing")));
        // Root writes anywhere.
        if !is_root() {
            set_mode(dir.path(), 0o500).unwrap();
            assert!(!writable(dir.path()));
            set_mode(dir.path(), 0o700).unwrap();
        }
    }
}
