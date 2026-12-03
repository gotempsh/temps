// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the sweep tells the operator: when the cleanup of old directories
//! begins, and what is kept and why. Both are files in the scratch root,
//! where they outlive the process.

use super::SweepError;
use serde::Serialize;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// When a version that removes old directories first ran here.
pub(super) const SINCE_FILE: &str = "legacy-cleanup-since";

/// What an operator reads to see what was kept.
pub(super) const REPORT_FILE: &str = "kept-directories.json";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(super) struct KeptDirectory {
    pub path: PathBuf,
    /// Absent when it could not be measured.
    pub bytes: Option<u64>,
    pub reason: String,
}

#[derive(Serialize)]
struct KeptReport<'a> {
    updated_at: chrono::DateTime<chrono::Utc>,
    note: &'static str,
    directories: &'a [KeptDirectory],
}

/// No host runs this version before it was written: 2026-01-01.
const EARLIEST_CLOCK: u64 = 1_767_225_600;

/// When this installation first saw old directories, recorded now if it is
/// the first time.
pub(super) fn cleanup_since(root: &Path, now: SystemTime) -> Result<SystemTime, SweepError> {
    let path = root.join(SINCE_FILE);
    let failed = |source| SweepError::State {
        path: path.display().to_string(),
        source,
    };
    super::super::prepare_root(root)?;
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path);
    match opened {
        Ok(file) => {
            let mut text = String::new();
            file.take(32).read_to_string(&mut text).map_err(failed)?;
            let recorded = text.trim().parse().ok().and_then(|seconds| {
                SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
            });
            // Unreadable, or not from a clock that was right: start again,
            // later rather than sooner.
            let floor = SystemTime::UNIX_EPOCH + Duration::from_secs(EARLIEST_CLOCK);
            if let Some(recorded) =
                recorded.filter(|recorded| *recorded >= floor && *recorded <= now)
            {
                return Ok(recorded);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    // A clock that was not set yet would end the grace once it is.
    let seconds = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|since| since.as_secs())
        .filter(|seconds| *seconds >= EARLIEST_CLOCK)
        .ok_or_else(|| failed(std::io::Error::other("the clock of this host is not set")))?;
    replace(&path, seconds.to_string().as_bytes()).map_err(failed)?;
    Ok(now)
}

/// Write what is kept. Nothing, only where something was written before.
pub(super) fn write_report(root: &Path, kept: &[KeptDirectory]) -> Result<(), SweepError> {
    let path = root.join(REPORT_FILE);
    let failed = |source| SweepError::State {
        path: path.display().to_string(),
        source,
    };
    if kept.is_empty() && std::fs::symlink_metadata(&path).is_err() {
        return Ok(());
    }
    super::super::prepare_root(root)?;
    let report = KeptReport {
        updated_at: chrono::Utc::now(),
        note: "What Temps kept when it last looked (updated_at). Some are in use or still needed: \
               do not remove those. What to do for each reason is under 'Directories Temps \
               keeps' in the troubleshooting reference.",
        directories: kept,
    };
    let bytes = serde_json::to_vec_pretty(&report).map_err(|error| failed(error.into()))?;
    replace(&path, &bytes).map_err(failed)
}

/// Replace a file in one step, so that it is never read half-written.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| std::io::Error::other("it has no parent directory"))?;
    // Created with mode 0600.
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(bytes)?;
    file.persist(path)?;
    Ok(())
}
