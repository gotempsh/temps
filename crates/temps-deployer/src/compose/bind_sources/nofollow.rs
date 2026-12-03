// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Directory access that never follows a symbolic link.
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
use nix::fcntl::{openat, readlinkat, renameat, AtFlags, OFlag};
use nix::sys::stat::{fstatat, mkdirat, FileStat, Mode, SFlag};
use nix::unistd::{symlinkat, unlinkat, UnlinkatFlags};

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
    /// Permission bits, without set-id and sticky bits.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Seconds since the epoch.
    pub modified: i64,
    /// When the content or any attribute last changed. Unlike `modified`,
    /// nothing in a container can set it.
    pub changed: i64,
    /// Identifies the file however it is named.
    pub inode: u64,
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
            mode: stat.st_mode as u32 & 0o777,
            uid: stat.st_uid,
            gid: stat.st_gid,
            modified: stat.st_mtime as i64,
            changed: stat.st_ctime as i64,
            inode: stat.st_ino as u64,
        }
    }
}

fn mode(bits: u32) -> Mode {
    Mode::from_bits_truncate(bits as nix::libc::mode_t)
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

    /// Create a file that must not exist yet.
    pub fn create_file(&self, name: &OsStr) -> io::Result<File> {
        let fd = openat(
            &self.0,
            name,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            mode(0o600),
        )?;
        Ok(File::from(fd))
    }

    pub fn entry(&self, name: &OsStr) -> io::Result<Option<Entry>> {
        match fstatat(&self.0, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(Entry::from(stat))),
            Err(nix::errno::Errno::ENOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Create a directory and open it.
    pub fn create_dir(&self, name: &OsStr, bits: u32) -> io::Result<Self> {
        mkdirat(&self.0, name, mode(0o700))?;
        let dir = self.open_dir(name)?;
        dir.set_mode(bits)?;
        Ok(dir)
    }

    pub fn set_mode(&self, bits: u32) -> io::Result<()> {
        nix::sys::stat::fchmod(&self.0, mode(bits))?;
        Ok(())
    }

    /// Change the owner, where the process may.
    pub fn set_owner(&self, uid: u32, gid: u32) {
        let _ = std::os::unix::fs::fchown(&self.0, Some(uid), Some(gid));
    }

    pub fn read_link(&self, name: &OsStr) -> io::Result<OsString> {
        Ok(readlinkat(&self.0, name)?)
    }

    pub fn create_link(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        symlinkat(target, &self.0, name)?;
        Ok(())
    }

    /// Rename within this directory, replacing `to`.
    pub fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        renameat(&self.0, from, &self.0, to)?;
        Ok(())
    }

    /// Remove a file or link Temps created here.
    pub fn remove(&self, name: &OsStr) -> io::Result<()> {
        unlinkat(&self.0, name, UnlinkatFlags::NoRemoveDir)?;
        Ok(())
    }

    /// Remove a directory that has nothing in it.
    pub fn remove_empty_dir(&self, name: &OsStr) -> io::Result<()> {
        unlinkat(&self.0, name, UnlinkatFlags::RemoveDir)?;
        Ok(())
    }

    /// Whether a database may hold changes to this file in a journal next to
    /// it. One without the other is corrupt or out of date.
    pub fn has_journal(&self, name: &OsStr) -> io::Result<bool> {
        for suffix in ["-wal", "-journal"] {
            let mut journal = name.to_os_string();
            journal.push(suffix);
            let entry = match self.entry(&journal) {
                Ok(entry) => entry,
                // No file can have that name.
                Err(error) if error.kind() == io::ErrorKind::InvalidFilename => None,
                Err(error) => return Err(error),
            };
            if entry.is_some_and(|entry| entry.size > 0 || entry.kind != Kind::File) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Names in this directory, sorted.
    pub fn names(&self) -> io::Result<Vec<OsString>> {
        let mut dir = NixDir::openat(
            &self.0,
            ".",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let mut names = Vec::new();
        for entry in dir.iter() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(name).to_os_string());
            }
        }
        names.sort();
        Ok(names)
    }
}
