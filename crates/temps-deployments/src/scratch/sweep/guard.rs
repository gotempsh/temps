// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The one place the sweep removes anything, and it removes nothing but a
//! directory that an older version created in `/tmp`.
//!
//! [`Guard::delete`] takes one of two roots, whose paths are constants here,
//! and the name of a directory in it. No setting, environment variable,
//! record or data directory has a part in where it deletes. What it opens is
//! checked, not what it is called: from `/` down, one name at a time, no link
//! is followed, nothing may be mounted below `/tmp`, and `/tmp`, the root and
//! everything in the directory must belong to root. Any doubt is a refusal.

use super::super::fs_at::{Dir, Identity, Kind, Removal};
use super::host_use::read_mounts;
use super::inspect::{inspect, Expectation, Fingerprint};
use super::KeptReason;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// The directories that older versions created directories in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum LegacyRoot {
    /// Checkouts: `deployment-<id>-<unix seconds>`, later with a nonce.
    Checkouts,
    /// Uploaded source: `uploaded-source-<project slug>-<uuid>`.
    Sources,
}

/// What the name of a checkout says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DirName {
    pub deployment_id: i32,
    pub created_at_unix: u64,
}

impl LegacyRoot {
    pub const ALL: [Self; 2] = [Self::Checkouts, Self::Sources];

    /// Below `/`. The first is always `tmp`.
    const fn components(self) -> &'static [&'static str] {
        match self {
            Self::Checkouts => &["tmp", "temps-deployments"],
            Self::Sources => &["tmp"],
        }
    }

    /// What a directory's name says; `None` when no version gave it that name.
    pub fn parse(self, name: &str) -> Option<Option<DirName>> {
        match self {
            Self::Checkouts => DirName::parse(name).map(Some),
            Self::Sources => is_source_name(name).then_some(None),
        }
    }
}

fn is_source_name(name: &str) -> bool {
    let parts = name.strip_prefix("uploaded-source-").and_then(|rest| {
        let split = rest.len().checked_sub(36)?;
        Some((rest.get(..split)?.strip_suffix('-')?, rest.get(split..)?))
    });
    let Some((slug, id)) = parts else {
        return false;
    };
    let is_slug = !slug.is_empty()
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    is_slug && uuid::Uuid::try_parse(id).is_ok_and(|parsed| parsed.hyphenated().to_string() == id)
}

impl DirName {
    /// Only the exact spelling Temps writes: no sign, no leading zeros.
    pub fn parse(name: &str) -> Option<Self> {
        fn number<T: std::str::FromStr + std::fmt::Display>(part: &str) -> Option<T> {
            let value: T = part.parse().ok()?;
            (value.to_string() == part).then_some(value)
        }
        let mut parts = name.strip_prefix("deployment-")?.split('-');
        let deployment_id = number(parts.next()?)?;
        let created_at_unix = number(parts.next()?)?;
        if let Some(nonce) = parts.next() {
            let is_nonce = nonce.len() == 12
                && nonce
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
            if !is_nonce || parts.next().is_some() {
                return None;
            }
        }
        Some(Self {
            deployment_id,
            created_at_unix,
        })
    }
}

/// Why a directory was not removed.
#[derive(Debug, Error)]
pub(super) enum Refusal {
    #[error("no version of Temps names a directory {name:?}")]
    Name { name: String },

    #[error("Temps does not run as root, so it removes nothing in /tmp")]
    NotRoot,

    #[error("'{path}' {why}")]
    Unsafe { path: PathBuf, why: &'static str },

    #[error("cannot check '{path}': {source}")]
    Unchecked {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("'{path}' is no longer what was checked")]
    Changed { path: PathBuf },

    #[error("'{path}': {reason}")]
    Kept { path: PathBuf, reason: KeptReason },

    #[error("removing '{path}' stopped: {source}")]
    Incomplete {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl From<Refusal> for KeptReason {
    fn from(refusal: Refusal) -> Self {
        let text = refusal.to_string();
        match refusal {
            Refusal::Name { .. } | Refusal::Unsafe { .. } => Self::NotOurs(text),
            Refusal::NotRoot | Refusal::Unchecked { .. } => Self::Unproven(text),
            Refusal::Changed { .. } => Self::Recent,
            Refusal::Kept { reason, .. } => reason,
            Refusal::Incomplete { .. } => Self::RemoveFailed(text),
        }
    }
}

/// What a directory was when it was found disposable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Proof {
    pub identity: Identity,
    pub fingerprint: Fingerprint,
}

#[derive(Debug, Clone)]
pub(super) struct Guard {
    /// `/`, but for tests.
    top: PathBuf,
    /// Root, but for tests.
    owner: u32,
    privileged: bool,
}

impl Guard {
    pub fn for_host() -> Self {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let user = unsafe { libc::geteuid() };
        Self {
            top: PathBuf::from("/"),
            owner: 0,
            privileged: user == 0,
        }
    }

    /// Below `top` in place of `/`, so that tests stay out of `/tmp`.
    #[cfg(test)]
    pub fn below(top: &Path, owner: u32, privileged: bool) -> Self {
        Self {
            top: top.to_path_buf(),
            owner,
            privileged,
        }
    }

    pub fn owner(&self) -> u32 {
        self.owner
    }

    pub fn path(&self, root: LegacyRoot) -> PathBuf {
        let mut path = self.top.clone();
        path.extend(root.components());
        path
    }

    /// The directories in `root` that have a name Temps gave.
    pub fn names(&self, root: LegacyRoot, limit: usize) -> Result<Vec<String>, Refusal> {
        let path = self.path(root);
        let mut directory = match self.open_root(root, false) {
            Err(Refusal::Unchecked { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(Vec::new())
            }
            opened => opened?,
        };
        let mut names = Vec::new();
        while let Some(name) = directory.next_name() {
            let name = name.map_err(|source| Refusal::Unchecked {
                path: path.clone(),
                source,
            })?;
            if names.len() >= limit {
                break;
            }
            names.extend(
                name.into_string()
                    .ok()
                    .filter(|name| root.parse(name).is_some()),
            );
        }
        Ok(names)
    }

    /// Open a directory that may be removed once its contents were checked.
    pub fn open(&self, root: LegacyRoot, name: &str) -> Result<Dir, Refusal> {
        Ok(self.open_in(root, name, true)?.1)
    }

    /// Open a directory to tell how large it is, wherever `/tmp` leads.
    pub fn open_to_measure(&self, root: LegacyRoot, name: &str) -> Result<Dir, Refusal> {
        Ok(self.open_in(root, name, false)?.1)
    }

    /// Remove the directory called `name` in `root`, if it is what `proof` is
    /// about. Everything in it is checked before anything is removed, and
    /// `last_look` is asked in between, when nothing of it is open here.
    pub fn delete(
        &self,
        root: LegacyRoot,
        name: &str,
        proof: &Proof,
        last_look: impl FnOnce() -> Result<(), KeptReason>,
    ) -> Result<(), Refusal> {
        let path = self.path(root).join(name);
        let changed = || Refusal::Changed { path: path.clone() };
        let kept = |reason| Refusal::Kept {
            path: path.clone(),
            reason,
        };
        let opened = self.open(root, name)?;
        if opened.identity() != proof.identity {
            return Err(changed());
        }
        let contents = inspect(opened, &path, &Expectation::owned_by(self.owner)).map_err(kept)?;
        if contents.fingerprint != proof.fingerprint {
            return Err(changed());
        }
        if let Some(path) = contents.other_owner {
            return Err(Refusal::Unsafe {
                path,
                why: "belongs to another user",
            });
        }
        last_look().map_err(kept)?;

        let (parent, mut opened) = self.open_in(root, name, true)?;
        if opened.identity() != proof.identity {
            return Err(changed());
        }
        let incomplete = |source| Refusal::Incomplete {
            path: path.clone(),
            source,
        };
        opened
            .remove_contents(&Removal {
                owner: Some(self.owner),
                best_effort: false,
                keep: None,
            })
            .map_err(incomplete)?;
        let name = OsStr::new(name);
        if parent.stat(name).map_err(incomplete)?.identity != proof.identity {
            return Err(changed());
        }
        parent.remove_dir(name).map_err(incomplete)
    }

    /// The root, and the directory called `name` in it.
    fn open_in(
        &self,
        root: LegacyRoot,
        name: &str,
        to_remove: bool,
    ) -> Result<(Dir, Dir), Refusal> {
        // The names Temps gave hold no separator, but that is not left to them.
        let is_component = super::super::fs_at::component(OsStr::new(name)).is_ok();
        if !is_component || root.parse(name).is_none() {
            return Err(Refusal::Name {
                name: name.to_string(),
            });
        }
        let parent = self.open_root(root, to_remove)?;
        let path = self.path(root).join(name);
        let unchecked = |source| Refusal::Unchecked {
            path: path.clone(),
            source,
        };
        let entry = parent.stat(OsStr::new(name)).map_err(unchecked)?;
        let why = if entry.kind != Kind::Directory {
            Some("is not a directory")
        } else if to_remove && !entry.identity.shares_mount_with(&parent.identity()) {
            Some("is another filesystem or mount")
        } else if to_remove && entry.owner != self.owner {
            Some("belongs to another user")
        } else {
            None
        };
        if let Some(why) = why {
            return Err(Refusal::Unsafe { path, why });
        }
        let opened = parent
            .open_entry(OsStr::new(name), &entry)
            .map_err(unchecked)?;
        Ok((parent, opened))
    }

    /// Open `root` from `/` down. `to_remove` from it, it must also be where
    /// and whose it should be.
    fn open_root(&self, root: LegacyRoot, to_remove: bool) -> Result<Dir, Refusal> {
        if to_remove && !self.privileged {
            return Err(Refusal::NotRoot);
        }
        let mut path = self.top.clone();
        let mut directory = Dir::open_path(&path).map_err(|source| Refusal::Unchecked {
            path: path.clone(),
            source,
        })?;
        for (depth, name) in root.components().iter().enumerate() {
            path.push(name);
            let next = directory
                .open(OsStr::new(name))
                .map_err(|source| Refusal::Unchecked {
                    path: path.clone(),
                    source,
                })?;
            if to_remove {
                let mounted = match depth {
                    0 => check_tmp(&directory, &next)?,
                    _ if next.identity().shares_mount_with(&directory.identity()) => None,
                    _ => Some("is another filesystem or mount"),
                };
                if let Some(why) = mounted.or_else(|| self.check_owner(&next)) {
                    return Err(Refusal::Unsafe { path, why });
                }
            }
            directory = next;
        }
        Ok(directory)
    }

    /// Only root may be able to replace what is in the directory.
    fn check_owner(&self, directory: &Dir) -> Option<&'static str> {
        let entry = directory.entry();
        if entry.owner != self.owner {
            return Some("belongs to another user");
        }
        let sticky = entry.mode & 0o1000 != 0;
        let shared = entry.mode & 0o022 != 0;
        (shared && !sticky).then_some("lets other users rename what is in it")
    }
}

/// `/tmp` is a directory of the root filesystem or a filesystem of its own,
/// not a directory of another one or one that is mounted elsewhere too.
fn check_tmp(top: &Dir, tmp: &Dir) -> Result<Option<&'static str>, Refusal> {
    let Some(id) = tmp.identity().mount else {
        return Ok(Some("is on a mount this kernel does not tell apart"));
    };
    if tmp.identity().shares_mount_with(&top.identity()) {
        return Ok(None);
    }
    let mut mounts = Vec::new();
    let mountinfo = Path::new("/proc/thread-self/mountinfo");
    read_mounts(mountinfo, |mount| mounts.push(mount)).map_err(|source| Refusal::Unchecked {
        path: mountinfo.to_path_buf(),
        source,
    })?;
    let Some(own) = mounts.iter().find(|mount| mount.id == id) else {
        return Ok(Some("is on a mount that is not listed"));
    };
    let elsewhere = mounts
        .iter()
        .any(|mount| mount.id != id && mount.device == own.device);
    let is_own = own.root == Path::new("/") && !elsewhere;
    Ok((!is_own).then_some("is a bind mount"))
}

#[cfg(test)]
mod tests;
