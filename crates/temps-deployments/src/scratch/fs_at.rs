// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Directories as opened objects. Everything below one is reached through its
//! descriptor, one name at a time and never through a link, so that replacing
//! a directory on the way by a link or another directory leads nowhere else.

use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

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

/// What is known of an entry without following it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Entry {
    pub identity: Identity,
    pub owner: u32,
    is_directory: bool,
    mode: u32,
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
            owner: found.stx_uid,
            is_directory: is_directory(u32::from(found.stx_mode)),
            mode: u32::from(found.stx_mode) & 0o7777,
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
            owner: found.st_uid,
            is_directory: is_directory(found.st_mode as u32),
            mode: found.st_mode as u32 & 0o7777,
        })
    }
}

fn is_directory(mode: u32) -> bool {
    FileType::from_raw_mode(mode as rustix::fs::RawMode) == FileType::Directory
}

/// For kernels that do not tell mounts apart.
#[cfg(target_os = "linux")]
pub(super) fn nothing_mounted_below(path: &Path, mountinfo: &Path) -> io::Result<()> {
    // As the kernel writes it there.
    let mut escaped = Vec::new();
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b' ' | b'\t' | b'\n' | b'\\' => escaped.extend(format!("\\{byte:03o}").bytes()),
            _ => escaped.push(*byte),
        }
    }
    let mounts = std::fs::read(mountinfo)?;
    // `<id> <parent> <major:minor> <root> <mount point> <options>...`
    let below = mounts
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.split(|byte| *byte == b' ').nth(4))
        .find(|mount_point| {
            let rest = mount_point.strip_prefix(escaped.as_slice());
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
        });
    match below {
        Some(mount_point) => Err(io::Error::other(format!(
            "'{}' is mounted in it",
            mount_point.escape_ascii()
        ))),
        None => Ok(()),
    }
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
        let fd = self.stream.fd()?;
        Self::opened(rustix::fs::openat(fd, name, Self::FLAGS, Mode::empty())?)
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
        Entry::read(self.stream.fd()?, name)
    }

    pub fn create_dir(&self, name: &OsStr, mode: Mode) -> io::Result<()> {
        Ok(rustix::fs::mkdirat(self.stream.fd()?, name, mode)?)
    }

    pub fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        self.unlink(name, AtFlags::REMOVEDIR)
    }

    fn unlink(&self, name: &OsStr, flags: AtFlags) -> io::Result<()> {
        Ok(rustix::fs::unlinkat(self.stream.fd()?, name, flags)?)
    }

    /// Remove what is in this directory, but not the directory. What cannot be
    /// removed does not keep the rest.
    pub fn remove_contents(&mut self) -> io::Result<()> {
        if self.entry.mode & 0o700 != 0o700 {
            // Only ever adds owner bits; what cannot be changed is reported
            // by the removal that follows.
            let mode = Mode::from_raw_mode((self.entry.mode | 0o700) as rustix::fs::RawMode);
            let _ = rustix::fs::fchmod(self.stream.fd()?, mode);
        }
        let mut result = Ok(());
        self.stream.rewind();
        while let Some(entry) = self.stream.read() {
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            match self.remove_entry(name) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                removed => result = result.and(removed),
            }
        }
        result
    }

    fn remove_entry(&self, name: &OsStr) -> io::Result<()> {
        let entry = self.stat(name)?;
        if !entry.identity.shares_mount_with(&self.entry.identity) {
            return Err(io::Error::other(format!(
                "'{}' is on another filesystem or mount",
                name.display()
            )));
        }
        if !entry.is_directory {
            return self.unlink(name, AtFlags::empty());
        }
        self.open_entry(name, &entry)?.remove_contents()?;
        self.remove_dir(name)
    }
}
