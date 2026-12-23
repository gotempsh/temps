// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a volume holds, as one value that changes when anything in it does.
//!
//! Only content counts, never a time: an application may write within the
//! second a file was created in, or set its times to whatever it likes.

use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::nofollow::{Dir, Entry, Kind};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Fingerprint {
    /// Every path, kind, permission bit, file content and link target.
    pub content: String,
    /// The same and every owner, which an application may have changed.
    pub tree: String,
    pub entries: u64,
    pub bytes: u64,
}

/// What a tree may hold at most. Reading stops at the first entry beyond it,
/// so a large volume an application filled costs nothing to tell apart.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limit {
    pub entries: u64,
    pub bytes: u64,
}

impl Limit {
    pub const NONE: Self = Self {
        entries: u64::MAX,
        bytes: u64::MAX,
    };

    /// A tree that can still be the same as `expected`.
    pub fn like(expected: &Fingerprint) -> Self {
        Self {
            entries: expected.entries,
            bytes: expected.bytes,
        }
    }
}

/// Whether what is read must also be durable: it is about to be relied on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sync {
    No,
    Yes,
}

struct Reader {
    content: Sha256,
    tree: Sha256,
    entries: u64,
    bytes: u64,
    limit: Limit,
    sync: Sync,
    device: Option<u64>,
}

/// Read the file or directory at `path`, following no link from its name on.
/// Anything that is not a file, directory or link is an error, and so is
/// whatever cannot be read.
pub(super) fn read(path: &Path, limit: Limit, sync: Sync) -> io::Result<Fingerprint> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other("it has no parent directory"));
    };
    let mut reader = Reader {
        content: Sha256::new(),
        tree: Sha256::new(),
        entries: 0,
        bytes: 0,
        limit,
        sync,
        device: None,
    };
    reader.entry(&Dir::open(parent)?, name, &PathBuf::new())?;
    Ok(Fingerprint {
        content: hex(reader.content),
        tree: hex(reader.tree),
        entries: reader.entries,
        bytes: reader.bytes,
    })
}

fn hex(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Reader {
    /// `relative` is the path inside the volume, empty for its root.
    fn entry(&mut self, dir: &Dir, name: &OsStr, relative: &Path) -> io::Result<()> {
        self.read_entry(dir, name, relative).map_err(|error| {
            // Named once, by the innermost entry.
            if error.get_ref().is_some_and(|inner| inner.is::<At>()) {
                return error;
            }
            let path = relative.to_string_lossy().into_owned();
            io::Error::new(error.kind(), At(path, error))
        })
    }

    fn read_entry(&mut self, dir: &Dir, name: &OsStr, relative: &Path) -> io::Result<()> {
        let entry = dir
            .entry(name)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        self.count(1, 0)?;
        // Something mounted inside the volume is not Temps' to move.
        if *self.device.get_or_insert(entry.device) != entry.device {
            return Err(io::Error::other("it is on another filesystem"));
        }
        match entry.kind {
            Kind::Directory => {
                self.header(b'd', relative, &entry);
                let child = dir.open_dir(name)?;
                let left = self.limit.entries.saturating_sub(self.entries);
                for name in child.names(left)? {
                    self.entry(&child, &name, &relative.join(&name))?;
                }
                Ok(())
            }
            Kind::File if entry.links != 1 => {
                // Temps never makes one, and replacing it would part them.
                Err(io::Error::other("it is a hard link"))
            }
            Kind::File => {
                self.header(b'f', relative, &entry);
                self.file(dir, name, &entry)
            }
            Kind::Link => {
                self.header(b'l', relative, &entry);
                let target = dir.read_link(name)?;
                self.bytes(target.as_bytes());
                Ok(())
            }
            Kind::Other => Err(io::Error::other(
                "it is neither a file, a directory nor a symbolic link",
            )),
        }
    }

    fn file(&mut self, dir: &Dir, name: &OsStr, entry: &Entry) -> io::Result<()> {
        // Before reading a byte of it.
        self.count(0, entry.size)?;
        let mut file = dir.open_file(name)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut length = 0_u64;
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            length += read as u64;
            if length > entry.size {
                break;
            }
        }
        if length != entry.size {
            return Err(io::Error::other("it changed while it was read"));
        }
        if self.sync == Sync::Yes {
            file.sync_all()?;
        }
        let digest = hasher.finalize();
        self.bytes(&length.to_le_bytes());
        self.bytes(&digest);
        Ok(())
    }

    fn count(&mut self, entries: u64, bytes: u64) -> io::Result<()> {
        self.entries = self.entries.saturating_add(entries);
        self.bytes = self.bytes.saturating_add(bytes);
        if self.entries > self.limit.entries || self.bytes > self.limit.bytes {
            return Err(io::Error::other("it is more than Temps put there"));
        }
        Ok(())
    }

    fn header(&mut self, kind: u8, relative: &Path, entry: &Entry) {
        let path = relative.as_os_str().as_bytes();
        self.bytes(&[kind]);
        self.bytes(&(path.len() as u64).to_le_bytes());
        self.bytes(path);
        self.bytes(&entry.mode.to_le_bytes());
        self.tree.update(entry.uid.to_le_bytes());
        self.tree.update(entry.gid.to_le_bytes());
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.content.update(bytes);
        self.tree.update(bytes);
    }
}

/// An error, and the path inside the volume it is about.
#[derive(Debug)]
struct At(String, io::Error);

impl std::fmt::Display for At {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            return self.1.fmt(f);
        }
        write!(f, "'{}': {}", self.0, self.1)
    }
}

impl std::error::Error for At {}
