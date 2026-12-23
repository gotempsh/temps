// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an abandoned directory holds, read without following links and
//! without opening or executing anything in it.

use super::super::fs_at::{Dir, Entry, Identity, Kind};
use super::KeptReason;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Entries read before a directory is called too large to verify. A checkout
/// with its dependencies has a few hundred thousand.
const MAX_ENTRIES: u64 = 2_000_000;

/// One open directory per level is all the walk keeps in memory.
const MAX_DEPTH: usize = 256;

/// The walk pauses this often, so that it does not hold the disk on a small
/// host while a deployment builds.
const PAUSE_EVERY: u64 = 8_192;
const PAUSE: Duration = Duration::from_millis(10);

/// What identifies a tree between two sweeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Fingerprint {
    pub entries: u64,
    pub bytes: u64,
    /// The last change of anything in it.
    pub last_change: SystemTime,
    /// The last change of the directory itself, which renaming it is one of.
    pub own_change: SystemTime,
}

impl Fingerprint {
    pub fn latest(&self) -> SystemTime {
        self.last_change.max(self.own_change)
    }
}

#[derive(Debug)]
pub(super) struct Contents {
    pub fingerprint: Fingerprint,
    /// Something is not owned by the expected user.
    pub other_owner: Option<PathBuf>,
    /// A socket, device or pipe, or a file with a second name elsewhere.
    pub unusual: Option<PathBuf>,
    /// A file that databases and similar stores create.
    pub data: Option<PathBuf>,
    /// A file or link that changed after `deadline`.
    pub changed: Option<PathBuf>,
    /// Something at the top that no version of Temps puts there.
    pub unexpected: Option<PathBuf>,
}

/// What to compare a tree with.
pub(super) struct Expectation<'a> {
    pub owner: u32,
    /// Nothing may have changed later than this. Without it nothing counts
    /// as changed.
    pub deadline: Option<SystemTime>,
    /// Names allowed at the top; `None` allows any.
    pub top_level: Option<&'a [&'a str]>,
}

impl Expectation<'_> {
    pub fn owned_by(owner: u32) -> Self {
        Self {
            owner,
            deadline: None,
            top_level: None,
        }
    }
}

/// Walk the tree of `root`, which is at `path`. Anything unreadable, or on
/// another filesystem or mount, is an error.
pub(super) fn inspect(
    root: Dir,
    path: &Path,
    expected: &Expectation<'_>,
) -> Result<Contents, KeptReason> {
    inspect_bounded(root, path, expected, MAX_ENTRIES)
}

pub(super) fn inspect_bounded(
    root: Dir,
    path: &Path,
    expected: &Expectation<'_>,
    max_entries: u64,
) -> Result<Contents, KeptReason> {
    let mut contents = Contents {
        fingerprint: Fingerprint {
            entries: 0,
            bytes: 0,
            last_change: SystemTime::UNIX_EPOCH,
            own_change: root.entry().changed,
        },
        other_owner: None,
        unusual: None,
        data: None,
        changed: None,
        unexpected: None,
    };
    let mount = root.identity();
    let top = root.entry();
    let late = visit(path, top, &mount, expected, &mut contents)?;
    contents.fingerprint.last_change = top.modified;
    let mut open = vec![Open {
        path: path.to_path_buf(),
        directory: root,
        late,
    }];
    while let Some(Open {
        path: directory_path,
        directory,
        late,
    }) = open.last_mut()
    {
        let in_late = *late;
        let Some(name) = directory.next_name() else {
            open.pop();
            continue;
        };
        let name = name.map_err(|error| unreadable(directory_path, &error))?;
        let path = directory_path.join(&name);
        let entry = directory
            .stat(&name)
            .map_err(|error| unreadable(&path, &error))?;
        let is_late = visit(&path, &entry, &mount, expected, &mut contents)?;
        let is_directory = entry.kind == Kind::Directory;
        if in_late && !is_directory {
            contents.changed.get_or_insert_with(|| path.clone());
        }
        let child = if is_directory {
            let opened = directory.open_entry(&name, &entry);
            Some(opened.map_err(|error| unreadable(&path, &error))?)
        } else {
            None
        };
        if open.len() == 1 {
            let expected_name = expected.top_level.is_none_or(|names| {
                names
                    .iter()
                    .any(|known| name.as_bytes() == known.as_bytes())
            });
            if !expected_name {
                contents.unexpected.get_or_insert_with(|| path.clone());
            }
        }
        if contents.fingerprint.entries > max_entries {
            return Err(KeptReason::Unproven(format!(
                "it holds more than {max_entries} entries, too many to check"
            )));
        }
        if contents.fingerprint.entries.is_multiple_of(PAUSE_EVERY) {
            std::thread::sleep(PAUSE);
        }
        if let Some(directory) = child {
            if open.len() >= MAX_DEPTH {
                return Err(KeptReason::Unproven(format!(
                    "it is nested more than {MAX_DEPTH} directories deep"
                )));
            }
            open.push(Open {
                late: in_late || is_late,
                path,
                directory,
            });
        }
    }
    Ok(contents)
}

struct Open {
    path: PathBuf,
    directory: Dir,
    /// It, or a directory it is in, changed after the deadline. Files moved in
    /// with a directory keep their own times, so nothing in it is accounted
    /// for. An empty one holds nothing.
    late: bool,
}

/// Record one entry, and tell whether it changed after the deadline.
fn visit(
    path: &Path,
    entry: &Entry,
    mount: &Identity,
    expected: &Expectation<'_>,
    contents: &mut Contents,
) -> Result<bool, KeptReason> {
    if !entry.identity.shares_mount_with(mount) {
        return Err(KeptReason::NotOurs(format!(
            "'{}' is on another filesystem or mount",
            path.display()
        )));
    }
    // The inode change time cannot be set by unpacking an archive, `touch`
    // or a restore; the modification time can be ahead of it.
    let fingerprint = &mut contents.fingerprint;
    fingerprint.entries += 1;
    fingerprint.bytes = fingerprint.bytes.saturating_add(entry.bytes);
    fingerprint.last_change = fingerprint
        .last_change
        .max(entry.changed)
        .max(entry.modified);

    if entry.owner != expected.owner {
        contents.other_owner.get_or_insert_with(|| path.into());
    }
    let late = expected
        .deadline
        .is_some_and(|deadline| entry.changed > deadline);
    if entry.kind == Kind::Directory {
        if is_data_directory(path) {
            contents.data.get_or_insert_with(|| path.into());
        }
        return Ok(late);
    }
    let usual = match entry.kind {
        Kind::Link => true,
        Kind::File => entry.links == 1,
        Kind::Directory | Kind::Other => false,
    };
    if !usual {
        contents.unusual.get_or_insert_with(|| path.into());
    }
    if is_data_file(path) {
        contents.data.get_or_insert_with(|| path.into());
    }
    if late {
        contents.changed.get_or_insert_with(|| path.into());
    }
    Ok(late)
}

fn unreadable(path: &Path, error: &std::io::Error) -> KeptReason {
    KeptReason::Unproven(format!("cannot read '{}': {error}", path.display()))
}

/// Names that databases, queues and similar stores give their own files. A
/// repository may carry one as a fixture; it is kept all the same.
fn is_data_file(path: &Path) -> bool {
    const NAMES: &[&str] = &[
        // PostgreSQL
        "PG_VERSION",
        "postmaster.pid",
        "postmaster.opts",
        "pg_control",
        // MySQL, MariaDB
        "ibdata1",
        "ib_buffer_pool",
        "mysql.ibd",
        "aria_log_control",
        // MongoDB
        "mongod.lock",
        "WiredTiger",
        "WiredTiger.wt",
        "storage.bson",
        // Redis, Valkey
        "dump.rdb",
        "appendonly.aof",
        // LMDB, LevelDB, RocksDB, etcd, BoltDB
        "data.mdb",
        "lock.mdb",
        "MANIFEST-000001",
    ];
    const EXTENSIONS: &[&str] = &[
        "sqlite",
        "sqlite3",
        "sqlite-wal",
        "sqlite-shm",
        "sqlite3-wal",
        "sqlite3-shm",
        "db",
        "db3",
        "db-wal",
        "db-shm",
        "db-journal",
        "ibd",
        "frm",
        "myd",
        "myi",
        "wt",
        "rdb",
        "aof",
        "mdb",
        "ldb",
        "sst",
        "bolt",
        "wal",
        "dump",
        "dmp",
    ];
    let name = path.file_name().unwrap_or_default().as_bytes();
    if NAMES.iter().any(|known| name == known.as_bytes()) {
        return true;
    }
    if name.starts_with(b"ib_logfile") || name.starts_with(b"binlog.") {
        return true;
    }
    // `app.db`, and copies of it such as `app.db.bak` or `app.db.1`, but not
    // source code such as `schema.db.ts`.
    let mut parts = name.rsplit(|byte| *byte == b'.');
    let Some(mut extension) = parts.next() else {
        return false;
    };
    let is_copy = ["bak", "old", "backup", "gz", "zst"]
        .iter()
        .any(|suffix| extension.eq_ignore_ascii_case(suffix.as_bytes()))
        || (!extension.is_empty() && extension.iter().all(u8::is_ascii_digit));
    if is_copy {
        match parts.next() {
            Some(inner) => extension = inner,
            None => return false,
        }
    }
    parts.next().is_some()
        && EXTENSIONS
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known.as_bytes()))
}

fn is_data_directory(path: &Path) -> bool {
    const NAMES: &[&str] = &[
        "pg_wal",
        "pg_xact",
        "pgdata",
        "#innodb_redo",
        "performance_schema",
        "appendonlydir",
    ];
    let name = path.file_name().unwrap_or_default().as_bytes();
    NAMES
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known.as_bytes()))
}

#[cfg(test)]
mod tests;
