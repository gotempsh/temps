// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Copying what a stack mounts out of its checkout.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::super::ComposeError;
use super::storage_error;

/// Most bytes one deployment copies out of its checkout, and most files. The
/// same bounds a worker applies to the whole checkout it receives.
const MAX_CHECKOUT_BYTES: u64 = crate::compose_protocol::MAX_COMPOSE_STACK_BYTES;
const MAX_CHECKOUT_ENTRIES: u64 = crate::compose_protocol::MAX_COMPOSE_STACK_ENTRIES as u64;

/// Most bytes and files copied from volumes an earlier version kept in a
/// checkout. Happens once per volume, the first time it gets its own storage.
const MAX_PREVIOUS_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const MAX_PREVIOUS_ENTRIES: u64 = 1_000_000;

/// Left free on the filesystem after a copy.
const FREE_SPACE_MARGIN: u64 = 64 * 1024 * 1024;

/// A running total that refuses to grow past its limit.
pub(super) struct CaptureBudget {
    bytes: u64,
    entries: u64,
    max_bytes: u64,
    max_entries: u64,
}

impl CaptureBudget {
    pub fn for_checkout() -> Self {
        Self::new(MAX_CHECKOUT_BYTES, MAX_CHECKOUT_ENTRIES)
    }

    pub fn for_previous_stack() -> Self {
        Self::new(MAX_PREVIOUS_BYTES, MAX_PREVIOUS_ENTRIES)
    }

    /// For the copy itself. The running stack may still have written a little
    /// after it was measured for the last time.
    pub fn for_previous_copy() -> Self {
        Self::new(
            MAX_PREVIOUS_BYTES + MAX_PREVIOUS_BYTES / 10,
            MAX_PREVIOUS_ENTRIES + MAX_PREVIOUS_ENTRIES / 10,
        )
    }

    pub fn new(max_bytes: u64, max_entries: u64) -> Self {
        Self {
            bytes: 0,
            entries: 0,
            max_bytes,
            max_entries,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn add(&mut self, bytes: u64) -> io::Result<()> {
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries += 1;
        if self.bytes > self.max_bytes {
            return Err(io::Error::other(format!(
                "more than {} MiB",
                self.max_bytes / (1024 * 1024)
            )));
        }
        if self.entries > self.max_entries {
            return Err(io::Error::other(format!(
                "more than {} files",
                self.max_entries
            )));
        }
        Ok(())
    }
}

/// Files Temps itself puts in a checkout. They are not repository content, and
/// some hold the project's variables.
fn is_temps_file(name: &str) -> bool {
    name.starts_with(".temps-compose-")
        || name == ".env.temps"
        || super::super::files::RESERVED_GENERATED_COMPOSE_FILES.contains(&name)
}

/// Whether an entry directly in the checkout's root stays out of every copy:
/// Temps' own files and the repository's `.git`, which may hold credentials.
pub(super) fn excluded_at_root(name: &str) -> bool {
    name == ".git" || is_temps_file(name)
}

/// Add up what [`copy_checkout_content`] would copy, refusing what it would.
/// Returns the bytes.
pub(super) fn measure_checkout_content(
    checkout: &Path,
    from: &Path,
    label: &str,
    budget: &mut CaptureBudget,
) -> Result<u64, ComposeError> {
    let before = budget.bytes();
    measure_entry(checkout, from, budget).map_err(|error| capture_error(from, label, error))?;
    Ok(budget.bytes() - before)
}

fn capture_error(from: &Path, label: &str, error: io::Error) -> ComposeError {
    storage_error(
        from,
        format!(
            "cannot copy {label} out of the deployment checkout: {error}. Temps copies what a \
             stack mounts from its repository because the checkout is deleted after the \
             deployment. Mount a smaller path, or use a named volume for data"
        ),
    )
}

fn measure_entry(checkout: &Path, from: &Path, budget: &mut CaptureBudget) -> io::Result<()> {
    let metadata = fs::symlink_metadata(from)?;
    let kind = metadata.file_type();
    if kind.is_symlink() {
        return budget.add(0);
    }
    if kind.is_file() {
        return budget.add(metadata.len());
    }
    if !kind.is_dir() {
        return Err(unsupported_kind(checkout, from));
    }
    budget.add(0)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let utf8 = utf8_name(&entry, &name)?;
        if !(from == checkout && excluded_at_root(utf8)) {
            measure_entry(checkout, &entry.path(), budget)?;
        }
    }
    Ok(())
}

fn unsupported_kind(checkout: &Path, from: &Path) -> io::Error {
    io::Error::other(format!(
        "'{}' is neither a file, a directory nor a symbolic link",
        from.strip_prefix(checkout).unwrap_or(from).display()
    ))
}

fn utf8_name<'a>(entry: &fs::DirEntry, name: &'a OsStr) -> io::Result<&'a str> {
    name.to_str().ok_or_else(|| {
        io::Error::other(format!(
            "the name of '{}' is not valid UTF-8",
            entry.path().display()
        ))
    })
}

/// Copy one file or directory of the checkout, keeping permission bits.
///
/// Links inside a directory are copied as links, never followed: what they
/// point to is resolved inside the container, as it always was. Anything that
/// is not a file, directory or link refuses the deployment.
pub(super) fn copy_checkout_content(
    checkout: &Path,
    from: &Path,
    to: &Path,
    label: &str,
    budget: &mut CaptureBudget,
) -> Result<(), ComposeError> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|error| storage_error(parent, error))?;
    }
    copy_entry(checkout, from, to, budget).map_err(|error| capture_error(from, label, error))
}

fn copy_entry(
    checkout: &Path,
    from: &Path,
    to: &Path,
    budget: &mut CaptureBudget,
) -> io::Result<()> {
    let metadata = fs::symlink_metadata(from)?;
    let kind = metadata.file_type();
    if kind.is_symlink() {
        budget.add(0)?;
        return std::os::unix::fs::symlink(fs::read_link(from)?, to);
    }
    if kind.is_file() {
        budget.add(metadata.len())?;
        fs::copy(from, to)?;
        return set_mode(to, metadata.permissions().mode());
    }
    if !kind.is_dir() {
        return Err(unsupported_kind(checkout, from));
    }
    budget.add(0)?;
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let utf8 = utf8_name(&entry, &name)?;
        if from == checkout && excluded_at_root(utf8) {
            continue;
        }
        copy_entry(checkout, &entry.path(), &to.join(&name), budget)?;
    }
    // Last, so a directory the repository made read-only can be filled first;
    // its owner keeps write access so Temps can remove the copy later.
    set_mode(to, metadata.permissions().mode() | 0o700)
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))
}

/// Refuse to start a copy the filesystem cannot hold.
pub(super) fn require_free_space(path: &Path, bytes: u64) -> Result<(), ComposeError> {
    if bytes == 0 {
        return Ok(());
    }
    let mut existing = path;
    while !existing.exists() {
        match existing.parent() {
            Some(parent) => existing = parent,
            None => return Ok(()),
        }
    }
    let stats = nix::sys::statvfs::statvfs(existing)
        .map_err(|error| storage_error(existing, format!("cannot read free space: {error}")))?;
    #[allow(
        clippy::unnecessary_cast,
        reason = "statvfs field widths differ between platforms"
    )]
    let available = (stats.blocks_available() as u64).saturating_mul(stats.fragment_size() as u64);
    check_free_space(path, bytes, available)
}

pub(super) fn check_free_space(
    path: &Path,
    bytes: u64,
    available: u64,
) -> Result<(), ComposeError> {
    let needed = bytes.saturating_add(FREE_SPACE_MARGIN);
    if available < needed {
        return Err(storage_error(
            path,
            format!(
                "the volumes of this stack need {} MiB of disk space and {} MiB are free",
                needed.div_ceil(1024 * 1024),
                available / (1024 * 1024)
            ),
        ));
    }
    Ok(())
}
