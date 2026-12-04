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
use std::time::{Instant, SystemTime};
use thiserror::Error;

/// What a directory is called while it is removed: this, then its name. No
/// version of Temps creates a directory by such a name.
const SET_ASIDE: &str = "temps-removing-";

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

    #[error("checking '{path}' took too long to rely on what was found")]
    TooSlow { path: PathBuf },

    #[error("'{path}': {reason}")]
    Kept { path: PathBuf, reason: KeptReason },

    #[error("'{path}' could not get its name back ({source}) after: {why}")]
    SetAside {
        path: PathBuf,
        why: String,
        source: std::io::Error,
    },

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
            Refusal::TooSlow { .. } => Self::Waiting(text),
            Refusal::Kept { reason, .. } => reason,
            Refusal::SetAside { .. } | Refusal::Incomplete { .. } => Self::RemoveFailed(text),
        }
    }
}

/// What a directory was when it was found disposable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Proof {
    pub identity: Identity,
    pub fingerprint: Fingerprint,
}

/// A directory that was renamed to remove it.
struct SetAside<'a> {
    root: LegacyRoot,
    parent: &'a Dir,
    /// What it is called now.
    name: &'a str,
    /// What it was called, and is again if this fails.
    path: &'a Path,
    renamed_at: SystemTime,
}

#[derive(Debug, Clone)]
pub(super) struct Guard {
    /// `/`, but for tests.
    top: PathBuf,
    /// Root, but for tests.
    owner: u32,
    privileged: bool,
    /// Whether to take the mount IDs this kernel gives, so that tests can see
    /// what happens on one that gives none (Linux before 5.8).
    #[cfg(test)]
    mount_ids: bool,
}

impl Guard {
    pub fn for_host() -> Self {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let user = unsafe { libc::geteuid() };
        Self {
            top: PathBuf::from("/"),
            owner: 0,
            privileged: user == 0,
            #[cfg(test)]
            mount_ids: true,
        }
    }

    /// Below `top` in place of `/`, so that tests stay out of `/tmp`.
    #[cfg(test)]
    pub fn below(top: &Path, owner: u32, privileged: bool) -> Self {
        Self {
            top: top.to_path_buf(),
            owner,
            privileged,
            mount_ids: true,
        }
    }

    /// As on a kernel that does not tell mounts apart.
    #[cfg(test)]
    pub fn without_mount_ids(mut self) -> Self {
        self.mount_ids = false;
        self
    }

    /// The mount `directory` is seen through, if this kernel tells.
    fn mount_of(&self, directory: &Dir) -> Option<u64> {
        #[cfg(test)]
        if !self.mount_ids {
            return None;
        }
        directory.identity().mount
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
        self.list(root, limit, |name| root.parse(name).is_some())
    }

    fn list(
        &self,
        root: LegacyRoot,
        limit: usize,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<Vec<String>, Refusal> {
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
            let name = name.map_err(|source| unchecked(&path, source))?;
            if names.len() >= limit {
                break;
            }
            names.extend(name.into_string().ok().filter(|name| wanted(name)));
        }
        Ok(names)
    }

    /// Open a directory that may be removed once its contents were checked.
    pub fn open(&self, root: LegacyRoot, name: &str) -> Result<Dir, Refusal> {
        self.open_in(root, name, true)
    }

    /// Open a directory to tell how large it is, wherever `/tmp` leads.
    pub fn open_to_measure(&self, root: LegacyRoot, name: &str) -> Result<Dir, Refusal> {
        self.open_in(root, name, false)
    }

    /// Give back its name to what a process that was killed had set aside to
    /// remove it. Having been renamed makes it look changed, so it is kept.
    pub fn recover(&self, root: LegacyRoot, limit: usize) -> Vec<(PathBuf, Refusal)> {
        let path = self.path(root);
        let original = |name: &str| {
            let name = name.strip_prefix(SET_ASIDE)?;
            root.parse(name).map(|_| name.to_string())
        };
        // What cannot be listed is reported by those who list what may go.
        let names = self.list(root, limit, |name| original(name).is_some());
        names
            .unwrap_or_default()
            .into_iter()
            .filter_map(|aside| {
                let path = path.join(&aside);
                let name = original(&aside)?;
                let recovered = self.open_root(root, true).and_then(|parent| {
                    self.open_entry(&parent, &aside, &path, true)?;
                    parent
                        .rename_to_new(OsStr::new(&aside), OsStr::new(&name))
                        .map_err(|source| Refusal::SetAside {
                            path: path.clone(),
                            why: "an earlier removal of it was interrupted".to_string(),
                            source,
                        })
                });
                Some((path, recovered.err()?))
            })
            .collect()
    }

    /// Remove the directory called `name` in `root`, if it is what `proof` is
    /// about.
    ///
    /// It is renamed first, so that nobody comes to use it by its name any
    /// more. Then `last_look` tells whether anybody does, and until when that
    /// may be relied on. Then everything in it is checked again. If there is
    /// any doubt it gets its name back.
    pub fn delete(
        &self,
        root: LegacyRoot,
        name: &str,
        proof: &Proof,
        last_look: impl FnOnce(&Path) -> Result<Instant, KeptReason>,
    ) -> Result<(), Refusal> {
        self.delete_after(root, name, proof, last_look, || {})
    }

    /// `meanwhile` is what tests do between the checks and the removal.
    fn delete_after(
        &self,
        root: LegacyRoot,
        name: &str,
        proof: &Proof,
        last_look: impl FnOnce(&Path) -> Result<Instant, KeptReason>,
        meanwhile: impl FnOnce(),
    ) -> Result<(), Refusal> {
        check_name(root, name)?;
        let path = self.path(root).join(name);
        let parent = self.open_root(root, true)?;
        let opened = self.open_entry(&parent, name, &path, true)?;
        self.check_proof(opened, &path, proof, proof.fingerprint.own_change)?;

        let aside = format!("{SET_ASIDE}{name}");
        let (from, to) = (OsStr::new(name), OsStr::new(&aside));
        parent
            .rename_to_new(from, to)
            .map_err(|source| unchecked(&path, source))?;
        let stranded = |why: &Refusal, source| Refusal::SetAside {
            path: self.path(root).join(&aside),
            why: why.to_string(),
            source,
        };
        let moved = parent
            .stat(to)
            .map_err(|source| stranded(&Refusal::Changed { path: path.clone() }, source))?;
        let set_aside = SetAside {
            root,
            parent: &parent,
            name: &aside,
            path: &path,
            renamed_at: moved.changed,
        };
        let Err(refusal) = self.remove_aside(&set_aside, proof, last_look, meanwhile) else {
            return Ok(());
        };
        let restored = parent.stat(to).and_then(|entry| {
            if entry.identity != moved.identity {
                return Err(std::io::Error::other("it was replaced"));
            }
            parent.rename_to_new(to, from)
        });
        Err(match restored {
            Ok(()) => refusal,
            Err(source) => stranded(&refusal, source),
        })
    }

    fn remove_aside(
        &self,
        aside: &SetAside<'_>,
        proof: &Proof,
        last_look: impl FnOnce(&Path) -> Result<Instant, KeptReason>,
        meanwhile: impl FnOnce(),
    ) -> Result<(), Refusal> {
        let SetAside {
            root,
            parent,
            name,
            path,
            renamed_at,
        } = *aside;
        let changed = || Refusal::Changed {
            path: path.to_path_buf(),
        };
        let deadline = last_look(&self.path(root).join(name)).map_err(|reason| Refusal::Kept {
            path: path.to_path_buf(),
            reason,
        })?;
        let opened = self.open_entry(parent, name, path, true)?;
        self.check_proof(opened, path, proof, renamed_at)?;
        meanwhile();

        // `/tmp` still leads where it did.
        if self.open_root(root, true)?.identity() != parent.identity() {
            return Err(changed());
        }
        let mut opened = self.open_entry(parent, name, path, true)?;
        if opened.identity() != proof.identity || opened.entry().changed != renamed_at {
            return Err(changed());
        }
        if Instant::now() > deadline {
            return Err(Refusal::TooSlow {
                path: path.to_path_buf(),
            });
        }
        let incomplete = |source| Refusal::Incomplete {
            path: path.to_path_buf(),
            source,
        };
        opened
            .remove_contents(&Removal {
                owner: Some(self.owner),
                unchanged_since: Some(proof.fingerprint.last_change),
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

    /// Whether `opened`, which last changed itself at `own_change`, is what
    /// was proven, with all it holds.
    fn check_proof(
        &self,
        opened: Dir,
        path: &Path,
        proof: &Proof,
        own_change: SystemTime,
    ) -> Result<(), Refusal> {
        let identity = opened.identity();
        let expected = Expectation::owned_by(self.owner);
        let contents = inspect(opened, path, &expected).map_err(|reason| Refusal::Kept {
            path: path.to_path_buf(),
            reason,
        })?;
        if let Some(path) = contents.other_owner {
            return Err(Refusal::Unsafe {
                path,
                why: "belongs to another user",
            });
        }
        let fingerprint = Fingerprint {
            own_change,
            ..proof.fingerprint
        };
        if identity != proof.identity || contents.fingerprint != fingerprint {
            return Err(Refusal::Changed {
                path: path.to_path_buf(),
            });
        }
        Ok(())
    }

    fn open_in(&self, root: LegacyRoot, name: &str, to_remove: bool) -> Result<Dir, Refusal> {
        check_name(root, name)?;
        let parent = self.open_root(root, to_remove)?;
        self.open_entry(&parent, name, &self.path(root).join(name), to_remove)
    }

    fn open_entry(
        &self,
        parent: &Dir,
        name: &str,
        path: &Path,
        to_remove: bool,
    ) -> Result<Dir, Refusal> {
        let name = OsStr::new(name);
        let entry = parent
            .stat(name)
            .map_err(|source| unchecked(path, source))?;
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
            return Err(Refusal::Unsafe {
                path: path.to_path_buf(),
                why,
            });
        }
        parent
            .open_entry(name, &entry)
            .map_err(|source| unchecked(path, source))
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
                    0 => check_tmp(&directory, &next, self.mount_of(&next))?,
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

/// The names Temps gave hold no separator, but that is not left to them.
fn check_name(root: LegacyRoot, name: &str) -> Result<(), Refusal> {
    let is_component = super::super::fs_at::component(OsStr::new(name)).is_ok();
    if !is_component || root.parse(name).is_none() {
        return Err(Refusal::Name {
            name: name.to_string(),
        });
    }
    Ok(())
}

fn unchecked(path: &Path, source: std::io::Error) -> Refusal {
    Refusal::Unchecked {
        path: path.to_path_buf(),
        source,
    }
}

/// `/tmp` is a directory of the root filesystem or a filesystem of its own,
/// not a directory of another one or one that is mounted elsewhere too.
fn check_tmp(top: &Dir, tmp: &Dir, mount: Option<u64>) -> Result<Option<&'static str>, Refusal> {
    let Some(id) = mount else {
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

/// Whether this kernel tells mounts apart. One that does not (Linux before
/// 5.8) never gets past `/tmp`, so a test of what the guard or the sweep does
/// beyond that has nothing to run there.
#[cfg(test)]
pub(super) fn kernel_tells_mounts_apart() -> bool {
    let tells = Dir::open_path(Path::new("/")).is_ok_and(|dir| dir.identity().mount.is_some());
    if !tells {
        println!(
            "this kernel does not tell mounts apart, so nothing is removed from /tmp; skipping"
        );
    }
    tells
}

#[cfg(test)]
mod tests;
