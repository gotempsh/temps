// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an abandoned directory holds, read without following links and
//! without opening or executing anything in it.

use super::KeptReason;
use std::fs::ReadDir;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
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
    pub last_change: SystemTime,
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
    /// A file or link, not one of `generated`, that changed after `deadline`.
    pub changed: Option<PathBuf>,
    /// Something at the top that no version of Temps puts there.
    pub unexpected: Option<PathBuf>,
}

/// What to compare a tree with.
pub(super) struct Expectation<'a> {
    pub device: u64,
    pub owner: u32,
    /// Nothing may have changed later than this. Without it nothing counts
    /// as changed.
    pub deadline: Option<SystemTime>,
    /// Files Temps itself writes after the deadline.
    pub generated: &'a [PathBuf],
    /// Names allowed at the top; `None` allows any.
    pub top_level: Option<&'a [&'a str]>,
}

/// Walk the tree at `root`. Anything unreadable, or on another filesystem (a
/// mount that removal would descend into), is an error.
pub(super) fn inspect(root: &Path, expected: &Expectation<'_>) -> Result<Contents, KeptReason> {
    inspect_bounded(root, expected, MAX_ENTRIES)
}

pub(super) fn inspect_bounded(
    root: &Path,
    expected: &Expectation<'_>,
    max_entries: u64,
) -> Result<Contents, KeptReason> {
    let mut contents = Contents {
        fingerprint: Fingerprint {
            entries: 0,
            bytes: 0,
            last_change: SystemTime::UNIX_EPOCH,
        },
        other_owner: None,
        unusual: None,
        data: None,
        changed: None,
        unexpected: None,
    };
    let mut open: Vec<Open> = Vec::new();
    visit(root, expected, &mut contents)?;
    open.push(Open {
        path: root.to_path_buf(),
        entries: read_dir(root)?,
        late: false,
    });
    while let Some(Open {
        path: directory,
        entries,
        late,
    }) = open.last_mut()
    {
        let in_late = *late;
        let Some(entry) = entries.next() else {
            open.pop();
            continue;
        };
        let entry = entry.map_err(|error| unreadable(directory, &error))?;
        let path = entry.path();
        if open.len() == 1 {
            let expected_name = expected.top_level.is_none_or(|names| {
                names
                    .iter()
                    .any(|name| entry.file_name().as_bytes() == name.as_bytes())
            });
            if !expected_name {
                contents.unexpected.get_or_insert_with(|| path.clone());
            }
        }
        let visited = visit(&path, expected, &mut contents)?;
        if in_late && !visited.is_dir {
            contents.changed.get_or_insert_with(|| path.clone());
        }
        if contents.fingerprint.entries > max_entries {
            return Err(KeptReason::Unproven(format!(
                "it holds more than {max_entries} entries, too many to check"
            )));
        }
        if contents.fingerprint.entries.is_multiple_of(PAUSE_EVERY) {
            std::thread::sleep(PAUSE);
        }
        if visited.is_dir {
            if open.len() >= MAX_DEPTH {
                return Err(KeptReason::Unproven(format!(
                    "it is nested more than {MAX_DEPTH} directories deep"
                )));
            }
            let entries = read_dir(&path)?;
            // Adding a generated file changed the directory it is in.
            let generated_into = expected
                .generated
                .iter()
                .any(|file| file.parent() == Some(path.as_path()));
            open.push(Open {
                late: in_late || (visited.late && !generated_into),
                path,
                entries,
            });
        }
    }
    Ok(contents)
}

struct Open {
    path: PathBuf,
    entries: ReadDir,
    /// It, or a directory it is in, changed after the deadline. Files moved in
    /// with a directory keep their own times, so nothing in it is accounted
    /// for. An empty one holds nothing.
    late: bool,
}

struct Visited {
    is_dir: bool,
    late: bool,
}

/// Record one entry.
fn visit(
    path: &Path,
    expected: &Expectation<'_>,
    contents: &mut Contents,
) -> Result<Visited, KeptReason> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| unreadable(path, &error))?;
    if metadata.dev() != expected.device {
        return Err(KeptReason::NotOurs(format!(
            "'{}' is on another filesystem",
            path.display()
        )));
    }
    let kind = metadata.file_type();
    // The inode change time cannot be set by unpacking an archive, `touch`
    // or a restore; the modification time can be ahead of it.
    let changed = timestamp(metadata.ctime(), metadata.ctime_nsec());
    let modified = timestamp(metadata.mtime(), metadata.mtime_nsec());
    let fingerprint = &mut contents.fingerprint;
    fingerprint.entries += 1;
    fingerprint.bytes = fingerprint
        .bytes
        .saturating_add(metadata.blocks().saturating_mul(512));
    fingerprint.last_change = fingerprint.last_change.max(changed).max(modified);

    if metadata.uid() != expected.owner {
        contents.other_owner.get_or_insert_with(|| path.into());
    }
    let late = expected.deadline.is_some_and(|deadline| changed > deadline);
    if kind.is_dir() {
        if is_data_directory(path) {
            contents.data.get_or_insert_with(|| path.into());
        }
        return Ok(Visited { is_dir: true, late });
    }
    let usual = kind.is_symlink() || (kind.is_file() && metadata.nlink() == 1);
    if !usual {
        contents.unusual.get_or_insert_with(|| path.into());
    }
    if is_data_file(path) {
        contents.data.get_or_insert_with(|| path.into());
    }
    if late && !expected.generated.iter().any(|allowed| allowed == path) {
        contents.changed.get_or_insert_with(|| path.into());
    }
    Ok(Visited {
        is_dir: false,
        late,
    })
}

fn read_dir(path: &Path) -> Result<ReadDir, KeptReason> {
    std::fs::read_dir(path).map_err(|error| unreadable(path, &error))
}

fn unreadable(path: &Path, error: &std::io::Error) -> KeptReason {
    KeptReason::Unproven(format!("cannot read '{}': {error}", path.display()))
}

fn timestamp(seconds: i64, nanoseconds: i64) -> SystemTime {
    let since_epoch = Duration::new(
        u64::try_from(seconds).unwrap_or(0),
        u32::try_from(nanoseconds).unwrap_or(0),
    );
    SystemTime::UNIX_EPOCH
        .checked_add(since_epoch)
        .unwrap_or_else(SystemTime::now)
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
