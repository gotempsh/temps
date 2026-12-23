// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reading directories without ever following a symbolic link.
//!
//! Everything under a writable volume was written by a container, which may
//! have left a link to any host path in place of a directory or file Temps is
//! about to open. Each component is therefore opened relative to its parent's
//! descriptor with `O_NOFOLLOW`, never by path.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use nix::dir::Dir as NixDir;
use nix::fcntl::{openat, readlinkat, AtFlags, OFlag};
use nix::sys::stat::{fstatat, FileStat, Mode, SFlag};

/// An open directory.
pub(super) struct Dir(OwnedFd);

/// What a name in a directory is, without following it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Directory,
    File,
    Link,
    /// A socket, pipe or device.
    Other,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Entry {
    pub kind: Kind,
    pub size: u64,
    /// Every permission bit.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// The filesystem it is on.
    pub device: u64,
    /// How many names it has.
    pub links: u64,
}

impl From<FileStat> for Entry {
    // The widths of these fields differ between Linux and macOS.
    #[allow(
        clippy::unnecessary_cast,
        reason = "stat field widths differ between platforms"
    )]
    fn from(stat: FileStat) -> Self {
        let kind = match SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT {
            SFlag::S_IFDIR => Kind::Directory,
            SFlag::S_IFREG => Kind::File,
            SFlag::S_IFLNK => Kind::Link,
            _ => Kind::Other,
        };
        Self {
            kind,
            size: u64::try_from(stat.st_size).unwrap_or(0),
            mode: stat.st_mode as u32 & 0o7777,
            uid: stat.st_uid,
            gid: stat.st_gid,
            device: stat.st_dev as u64,
            links: stat.st_nlink as u64,
        }
    }
}

impl Dir {
    /// Open a directory Temps owns by path. Only the last component is
    /// refused when it is a link: the ones above it are not writable by
    /// containers.
    pub fn open(path: &Path) -> io::Result<Self> {
        let fd = nix::fcntl::open(
            path,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self(fd))
    }

    pub fn open_dir(&self, name: &OsStr) -> io::Result<Self> {
        let fd = openat(
            &self.0,
            name,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self(fd))
    }

    /// Open a regular file for reading. A pipe left in its place neither
    /// blocks nor is read.
    pub fn open_file(&self, name: &OsStr) -> io::Result<File> {
        let fd = openat(
            &self.0,
            name,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(file)
    }

    pub fn entry(&self, name: &OsStr) -> io::Result<Option<Entry>> {
        match fstatat(&self.0, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(Entry::from(stat))),
            Err(nix::errno::Errno::ENOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn read_link(&self, name: &OsStr) -> io::Result<OsString> {
        Ok(readlinkat(&self.0, name)?)
    }

    /// Names in this directory, sorted, or an error when there are more than
    /// `limit`: an application may have left millions.
    pub fn names(&self, limit: u64) -> io::Result<Vec<OsString>> {
        let mut names = Vec::new();
        for name in self.iter()?.iter() {
            let name = name?;
            let name = name.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if names.len() as u64 >= limit {
                return Err(io::Error::other(format!("more than {limit} entries")));
            }
            names.push(OsStr::from_bytes(name).to_os_string());
        }
        names.sort();
        Ok(names)
    }

    /// Whether this directory has nothing in it.
    pub fn is_empty(&self) -> io::Result<bool> {
        for name in self.iter()?.iter() {
            let name = name?;
            if !matches!(name.file_name().to_bytes(), b"." | b"..") {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn iter(&self) -> io::Result<NixDir> {
        Ok(NixDir::openat(
            &self.0,
            ".",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?)
    }
}
