// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Directories as opened objects. Everything below one is reached through its
//! descriptor, one name at a time and never through a link, so that replacing
//! a directory on the way by a link or another directory leads nowhere else.

use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// How often a directory is gone through while something still writes to it.
pub(super) const REMOVE_PASSES: u32 = 3;
pub(super) const REMOVE_PASS_DELAY: Duration = Duration::from_millis(200);

/// Which object of which filesystem, and through which mount it is seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Identity {
    pub device: u64,
    pub inode: u64,
    /// Tells a bind mount of the same filesystem apart. Absent where the
    /// kernel does not say (Linux before 5.8, macOS).
    pub mount: Option<u64>,
}

impl Identity {
    /// Whether nothing is mounted between the two.
    pub fn shares_mount_with(&self, other: &Self) -> bool {
        self.device == other.device && self.mount == other.mount
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Directory,
    File,
    Link,
    Other,
}

/// What is known of an entry without following it.
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "read by the sweep, which is for Linux only")
)]
#[derive(Debug, Clone, Copy)]
pub(super) struct Entry {
    pub identity: Identity,
    pub kind: Kind,
    pub owner: u32,
    pub mode: u32,
    pub links: u64,
    pub bytes: u64,
    /// The inode change time, which cannot be set.
    pub changed: SystemTime,
    pub modified: SystemTime,
}

impl Entry {
    #[cfg(target_os = "linux")]
    fn read(directory: BorrowedFd<'_>, name: &OsStr) -> io::Result<Self> {
        use rustix::fs::{makedev, statx, StatxFlags};
        let wanted = StatxFlags::BASIC_STATS | StatxFlags::MNT_ID;
        let found = match statx(directory, name, Self::FLAGS, wanted) {
            Ok(found) => found,
            // An old kernel, or a container runtime that does not know it.
            Err(rustix::io::Errno::NOSYS | rustix::io::Errno::PERM) => {
                return Self::read_without_mount(directory, name)
            }
            Err(error) => return Err(error.into()),
        };
        let mask = StatxFlags::from_bits_retain(found.stx_mask);
        Ok(Self {
            identity: Identity {
                device: makedev(found.stx_dev_major, found.stx_dev_minor),
                inode: found.stx_ino,
                mount: mask
                    .contains(StatxFlags::MNT_ID)
                    .then_some(found.stx_mnt_id),
            },
            kind: kind(u32::from(found.stx_mode)),
            owner: found.stx_uid,
            mode: u32::from(found.stx_mode) & 0o7777,
            links: u64::from(found.stx_nlink),
            bytes: found.stx_blocks.saturating_mul(512),
            changed: timestamp(found.stx_ctime.tv_sec, u64::from(found.stx_ctime.tv_nsec))?,
            modified: timestamp(found.stx_mtime.tv_sec, u64::from(found.stx_mtime.tv_nsec))?,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn read(directory: BorrowedFd<'_>, name: &OsStr) -> io::Result<Self> {
        Self::read_without_mount(directory, name)
    }

    /// An empty name is the directory itself.
    #[cfg(target_os = "linux")]
    const FLAGS: AtFlags = AtFlags::SYMLINK_NOFOLLOW.union(AtFlags::EMPTY_PATH);
    #[cfg(not(target_os = "linux"))]
    const FLAGS: AtFlags = AtFlags::SYMLINK_NOFOLLOW;

    #[allow(
        clippy::unnecessary_cast,
        reason = "the types of these fields depend on the platform"
    )]
    fn read_without_mount(directory: BorrowedFd<'_>, name: &OsStr) -> io::Result<Self> {
        let found = if name.is_empty() {
            rustix::fs::fstat(directory)?
        } else {
            rustix::fs::statat(directory, name, Self::FLAGS)?
        };
        Ok(Self {
            identity: Identity {
                device: found.st_dev as u64,
                inode: found.st_ino as u64,
                mount: None,
            },
            kind: kind(found.st_mode as u32),
            owner: found.st_uid,
            mode: found.st_mode as u32 & 0o7777,
            links: found.st_nlink as u64,
            bytes: (found.st_blocks as u64).saturating_mul(512),
            changed: timestamp(found.st_ctime as i64, found.st_ctime_nsec as u64)?,
            modified: timestamp(found.st_mtime as i64, found.st_mtime_nsec as u64)?,
        })
    }
}

fn kind(mode: u32) -> Kind {
    match FileType::from_raw_mode(mode as rustix::fs::RawMode) {
        FileType::Directory => Kind::Directory,
        FileType::RegularFile => Kind::File,
        FileType::Symlink => Kind::Link,
        _ => Kind::Other,
    }
}

/// The fraction counts forward, before 1970 too.
fn timestamp(seconds: i64, nanoseconds: u64) -> io::Result<SystemTime> {
    let whole = Duration::from_secs(seconds.unsigned_abs());
    let second = if seconds < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(whole)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(whole)
    };
    second
        .and_then(|second| second.checked_add(Duration::from_nanos(nanoseconds)))
        .ok_or_else(|| {
            io::Error::other(format!(
                "cannot represent the time {seconds}.{nanoseconds:09}"
            ))
        })
}

/// An open directory.
#[derive(Debug)]
pub(super) struct Dir {
    /// Holds the only descriptor, so that a walk needs one per level.
    stream: rustix::fs::Dir,
    entry: Entry,
}

impl Dir {
    /// Open `path`. Only its last component must not be a link; callers check
    /// which directory they got, or know where the path comes from.
    pub fn open_path(path: &Path) -> io::Result<Self> {
        Self::opened(rustix::fs::open(path, Self::FLAGS, Mode::empty())?)
    }

    const FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    fn opened(fd: OwnedFd) -> io::Result<Self> {
        let entry = Entry::read(fd.as_fd(), OsStr::new(""))?;
        let stream = rustix::fs::Dir::new(fd)?;
        Ok(Self { stream, entry })
    }

    /// Open a directory in this one.
    pub fn open(&self, name: &OsStr) -> io::Result<Self> {
        let name = component(name)?;
        Self::opened(rustix::fs::openat(
            self.stream.fd()?,
            name,
            Self::FLAGS,
            Mode::empty(),
        )?)
    }

    /// Open a directory in this one, if it still is the one `entry` is about.
    pub fn open_entry(&self, name: &OsStr, entry: &Entry) -> io::Result<Self> {
        let opened = self.open(name)?;
        if opened.identity() != entry.identity {
            return Err(io::Error::other("it was replaced while it was opened"));
        }
        Ok(opened)
    }

    pub fn entry(&self) -> &Entry {
        &self.entry
    }

    pub fn identity(&self) -> Identity {
        self.entry.identity
    }

    pub fn stat(&self, name: &OsStr) -> io::Result<Entry> {
        component(name)?;
        Entry::read(self.stream.fd()?, name)
    }

    /// The next name in this directory.
    pub fn next_name(&mut self) -> Option<io::Result<OsString>> {
        loop {
            let entry = match self.stream.read()? {
                Ok(entry) => entry,
                Err(error) => return Some(Err(error.into())),
            };
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                return Some(Ok(OsString::from_vec(name.to_vec())));
            }
        }
    }

    pub fn create_dir(&self, name: &OsStr, mode: Mode) -> io::Result<()> {
        Ok(rustix::fs::mkdirat(
            self.stream.fd()?,
            component(name)?,
            mode,
        )?)
    }

    /// Create a file in this directory that only its owner can read.
    pub fn create_file(&self, name: &OsStr) -> io::Result<std::fs::File> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let name = component(name)?;
        let mode = Mode::RUSR | Mode::WUSR;
        Ok(rustix::fs::openat(self.stream.fd()?, name, flags, mode)?.into())
    }

    /// Rename an entry of this directory, but never over another one.
    #[cfg(target_os = "linux")]
    pub fn rename_to_new(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let (from, to) = (component(from)?, component(to)?);
        let fd = self.stream.fd()?;
        Ok(rustix::fs::renameat_with(
            fd,
            from,
            fd,
            to,
            rustix::fs::RenameFlags::NOREPLACE,
        )?)
    }

    pub fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        let name = component(name)?;
        Ok(rustix::fs::unlinkat(
            self.stream.fd()?,
            name,
            AtFlags::REMOVEDIR,
        )?)
    }

    pub fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        let name = component(name)?;
        Ok(rustix::fs::unlinkat(
            self.stream.fd()?,
            name,
            AtFlags::empty(),
        )?)
    }

    /// Remove what is in this directory, but not the directory.
    pub fn remove_contents(&mut self, removal: &Removal<'_>) -> io::Result<()> {
        let mut pass = 1;
        loop {
            match self.remove_entries(removal, removal.keep) {
                Err(error)
                    if pass < REMOVE_PASSES && error.kind() == io::ErrorKind::DirectoryNotEmpty =>
                {
                    pass += 1;
                    std::thread::sleep(REMOVE_PASS_DELAY);
                }
                result => return result,
            }
        }
    }

    fn remove_entries(&mut self, removal: &Removal<'_>, keep: Option<&OsStr>) -> io::Result<()> {
        if removal.best_effort && self.entry.mode & 0o700 != 0o700 {
            // Only ever adds owner bits; what cannot be changed is reported
            // by the removal that follows.
            let mode = Mode::from_raw_mode((self.entry.mode | 0o700) as rustix::fs::RawMode);
            let _ = rustix::fs::fchmod(self.stream.fd()?, mode);
        }
        let mut failed = None;
        self.stream.rewind();
        while let Some(name) = self.next_name() {
            let name = name?;
            if keep == Some(name.as_os_str()) {
                continue;
            }
            match self.remove_entry(&name, removal) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) if removal.best_effort => {
                    failed.get_or_insert(error);
                }
                result => result?,
            }
        }
        failed.map_or(Ok(()), Err)
    }

    fn remove_entry(&self, name: &OsStr, removal: &Removal<'_>) -> io::Result<()> {
        let entry = self.stat(name)?;
        if !entry.identity.shares_mount_with(&self.entry.identity) {
            return Err(io::Error::other(format!(
                "'{}' is on another filesystem or mount",
                name.display()
            )));
        }
        if removal.owner.is_some_and(|owner| entry.owner != owner) {
            return Err(io::Error::other(format!(
                "'{}' belongs to another user",
                name.display()
            )));
        }
        if removal
            .unchanged_since
            .is_some_and(|since| entry.changed > since)
        {
            return Err(io::Error::other(format!(
                "'{}' changed after it was checked",
                name.display()
            )));
        }
        if entry.kind != Kind::Directory {
            return self.remove_file(name);
        }
        self.open_entry(name, &entry)?
            .remove_entries(removal, None)?;
        self.remove_dir(name)
    }
}

/// How the contents of a directory are removed.
#[derive(Debug, Default)]
pub(super) struct Removal<'a> {
    /// Who must own everything.
    pub owner: Option<u32>,
    /// Nothing may have changed later than this.
    pub unchanged_since: Option<SystemTime>,
    /// Make read-only directories writable, and remove the rest when
    /// something cannot be removed. Otherwise the first failure ends it.
    pub best_effort: bool,
    /// An entry of the directory itself to leave.
    pub keep: Option<&'a OsStr>,
}

/// `name`, if it is one component that names an entry of a directory.
pub(super) fn component(name: &OsStr) -> io::Result<CString> {
    let bytes = name.as_bytes();
    if matches!(bytes, b"" | b"." | b"..") || bytes.contains(&b'/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not the name of a directory entry"),
        ));
    }
    Ok(CString::new(bytes)?)
}
