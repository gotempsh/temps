// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the sweep tells the operator: what is kept and why, in a file in the
//! scratch root, where it outlives the process.

use super::SweepError;
use serde::Serialize;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// What an operator reads to see what was kept.
pub(super) const REPORT_FILE: &str = "kept-directories.json";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(super) struct KeptDirectory {
    #[serde(serialize_with = "readable")]
    pub path: PathBuf,
    /// Absent when it could not be measured.
    pub bytes: Option<u64>,
    pub reason: String,
}

/// As it is, or with what is not UTF-8 escaped, which JSON cannot hold.
fn readable<S: serde::Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    match path.to_str() {
        Some(text) => serializer.serialize_str(text),
        None => serializer.collect_str(&path.as_os_str().as_bytes().escape_ascii()),
    }
}

#[derive(Serialize)]
struct KeptReport<'a> {
    updated_at: chrono::DateTime<chrono::Utc>,
    note: &'static str,
    directories: &'a [KeptDirectory],
}

/// Write what is kept. Nothing, only where something was written before.
pub(super) fn write_report(root: &Path, kept: &[KeptDirectory]) -> Result<(), SweepError> {
    let path = root.join(REPORT_FILE);
    let failed = |source| SweepError::State {
        path: path.display().to_string(),
        source,
    };
    if kept.is_empty() {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(failed(error)),
        }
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
