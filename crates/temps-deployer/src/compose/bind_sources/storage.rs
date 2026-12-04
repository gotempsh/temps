// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The storage of writable volumes, and the only rule by which Temps changes it.
//!
//! A volume is Temps' to replace only while it is, as a whole, exactly what
//! Temps last put there. It then follows the repository: the whole volume is
//! replaced by renames, after the previous stack has stopped. Anything else in
//! it, missing from it, changed, unreadable or not understood makes the whole
//! volume the application's, and Temps leaves all of it as it is.
//!
//! Replacing one takes two renames, with the old content aside in between:
//!
//! | # | Step | If Temps dies after it |
//! |---|---|---|
//! | 1 | new content complete in `.temps-swap/<name>.new-*` | it is removed |
//! | 2 | record says what is there, and what comes next | it is removed |
//! | 3 | `<name>` renamed to `.temps-swap/<name>.old` | `.old` is renamed back |
//! | 4 | `.new-*` renamed to `<name>` | the rest is completed |
//! | 5 | record says what is there | nothing is left to do |
//! | 6 | in the next deployment, `.old` read again and renamed to `<name>.trash-*` | it is removed |
//!
//! The old content waits for the next deployment so that nothing that had it
//! open, or was started while it was moved, loses a write: content that is not
//! what Temps put there by then is kept for good. When the deployment fails
//! before it started anything it comes back ([`Volumes::undo`]). What is
//! removed is only ever what no container could reach (`.new-*`), or
//! what was read and found to be Temps' own immediately before being given the
//! name that marks it (`.trash-*`). [`Volumes::recover`] does what the last
//! column says, before anything else looks at the storage.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::super::ComposeError;
use super::capture::{copy_checkout_content, CaptureBudget};
use super::fingerprint::{self, Fingerprint, Limit, Sync};
use super::previous::quoted;
use super::storage_error;

/// Holds what is being swapped. Next to the volumes, so that a rename stays on
/// one filesystem, and outside all of them.
const SWAP_DIR: &str = ".temps-swap";

/// What Temps put into one volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    placed: Fingerprint,
    /// What a replacement that has begun puts there. Only means something
    /// while the previous content is aside.
    next: Option<Fingerprint>,
    /// What the last replacement moved aside.
    replaced: Option<Fingerprint>,
}

impl Record {
    fn of(placed: Fingerprint) -> Self {
        Self {
            placed,
            next: None,
            replaced: None,
        }
    }
}

/// A moment at which Temps may die.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Staged,
    Recorded,
    MovedAside,
    MovedIn,
    RecordedNew,
    Discarding,
}

/// Where tests make an update stop as if the process had died: nothing after
/// it runs, not even cleaning up.
fn crash_point(_binds: &Path, _step: Step) -> Result<(), ComposeError> {
    #[cfg(test)]
    super::crash::reached(_binds, _step)?;
    Ok(())
}

/// One project's volumes.
#[derive(Debug, Clone)]
pub(super) struct Volumes {
    binds: PathBuf,
    /// Kept outside `binds`, so no container can see or change them.
    records: PathBuf,
}

/// How a volume that is not replaced is described.
struct Untouched(String);

impl Volumes {
    pub fn new(binds: PathBuf, records: PathBuf) -> Self {
        Self { binds, records }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.binds.join(name)
    }

    /// Whether the volume exists, whatever it is.
    pub fn exists(&self, name: &str) -> Result<bool, ComposeError> {
        exists(&self.path(name)).map_err(|error| storage_error(&self.path(name), error))
    }

    /// Whether the volume is missing, or a directory with nothing in it.
    pub fn is_empty(&self, name: &str) -> Result<bool, ComposeError> {
        let path = self.path(name);
        let empty = || -> io::Result<bool> {
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() => {
                    Ok(fs::read_dir(&path)?.next().transpose()?.is_none())
                }
                Ok(_) => Ok(false),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
                Err(error) => Err(error),
            }
        };
        empty().map_err(|error| storage_error(&path, error))
    }

    /// Held while anything below is read or changed.
    pub fn lock(&self) -> Result<Flock<fs::File>, ComposeError> {
        let path = self.records.join(".lock");
        let open = || -> io::Result<fs::File> {
            fs::create_dir_all(&self.records)?;
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
        };
        let file = open().map_err(|error| storage_error(&path, error))?;
        Flock::lock(file, FlockArg::LockExclusive)
            .map_err(|(_, error)| storage_error(&path, format!("cannot lock it: {error}")))
    }

    /// Finish or undo replacements that were interrupted, and remove what the
    /// last ones moved aside. Returns what to tell
    /// the operator.
    pub fn recover(&self) -> Result<Vec<String>, ComposeError> {
        let swap = self.binds.join(SWAP_DIR);
        let mut names = Vec::new();
        match fs::read_dir(&swap) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|error| storage_error(&swap, error))?;
                    if let Ok(name) = entry.file_name().into_string() {
                        names.push(name);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(storage_error(&swap, error)),
        }
        names.sort();
        let mut warnings = Vec::new();
        for file in &names {
            if let Some(name) = file.strip_suffix(".old") {
                warnings.extend(self.recover_old(name)?);
            } else if file.contains(".new-") || file.contains(".trash-") {
                discard(&swap.join(file));
            }
        }
        Ok(warnings)
    }

    /// A volume was moved aside, by a replacement that may not be complete.
    fn recover_old(&self, name: &str) -> Result<Option<String>, ComposeError> {
        let (path, old) = (self.path(name), self.swap(name, "old"));
        let record = self.read_record(name);
        if let Ok(Some(Record {
            next: None,
            replaced: Some(replaced),
            ..
        })) = &record
        {
            return self.discard_old(name, replaced);
        }
        if !self.exists(name)? {
            // The new content never came: what was there comes back.
            rename(&old, &path)?;
            return Ok(None);
        }
        match record {
            Ok(Some(Record {
                placed,
                next: Some(next),
                ..
            })) if same(&path, &next) => {
                self.write_record(
                    name,
                    &Record {
                        replaced: Some(placed.clone()),
                        ..Record::of(next)
                    },
                )?;
                return self.discard_old(name, &placed);
            }
            Ok(_) => {}
            Err(error) => warn!(volume = %name, %error, "The record of a volume is not readable"),
        }
        self.keep_old(name).map(Some)
    }

    /// Put `staged` into a volume, or, without it, only make sure the volume
    /// exists. `in_use` says why the volume cannot be touched now. Returns
    /// what to tell the operator.
    pub fn apply(
        &self,
        name: &str,
        written: &str,
        staged: Option<&Path>,
        in_use: Option<&str>,
    ) -> Result<Option<String>, ComposeError> {
        let path = self.path(name);
        match (staged, self.exists(name)?) {
            (None, true) => Ok(None),
            (None, false) => {
                fs::create_dir_all(&path).map_err(|error| {
                    storage_error(
                        &path,
                        format!("cannot create the storage of volume '{written}': {error}"),
                    )
                })?;
                Ok(None)
            }
            (Some(staged), false) => self.place(name, staged).map(|()| None),
            (Some(staged), true) => self.replace(name, written, staged, in_use),
        }
    }

    /// Give a volume that does not exist its first content.
    fn place(&self, name: &str, staged: &Path) -> Result<(), ComposeError> {
        let path = self.path(name);
        let new = self.stage(name, staged)?;
        let placed = fingerprint::read(&new, Limit::NONE, Sync::Yes)
            .map_err(|error| storage_error(&new, error))?;
        crash_point(&self.binds, Step::Staged)?;
        // First: a record without storage means nothing, storage without a
        // record would never follow the repository again.
        self.write_record(name, &Record::of(placed))?;
        crash_point(&self.binds, Step::Recorded)?;
        if self.exists(name)? {
            return Err(storage_error(&path, "it appeared while it was created"));
        }
        rename(&new, &path)?;
        crash_point(&self.binds, Step::MovedIn)
    }

    /// Replace a volume that is still what Temps put there.
    fn replace(
        &self,
        name: &str,
        written: &str,
        staged: &Path,
        in_use: Option<&str>,
    ) -> Result<Option<String>, ComposeError> {
        let untouched = |reason: &str| {
            Ok(Some(format!(
                "volume '{written}' was left as it is, and the repository's version of it was \
                 not used: {reason}. Its files are in {}",
                self.path(name).display()
            )))
        };
        let record = match self.read_record(name) {
            Ok(Some(record)) => record,
            Ok(None) => return untouched("Temps has no record of putting anything there"),
            Err(error) => {
                return untouched(&format!(
                    "Temps cannot tell what it put there, because its record of it is not \
                     readable ({error})"
                ))
            }
        };
        let offered = match fingerprint::read(staged, Limit::NONE, Sync::No) {
            Ok(offered) => offered,
            Err(error) => return untouched(&format!("the new version cannot be read ({error})")),
        };
        let path = self.path(name);
        if offered.content == record.placed.content {
            // Nothing new to offer, whatever the application made of it.
            return Ok(None);
        }
        let found = fingerprint::read(&path, Limit::like(&record.placed), Sync::No);
        if !matches!(&found, Ok(found) if found.tree == record.placed.tree) {
            let reason = found
                .err()
                .map_or_else(String::new, |error| format!(" ({error})"));
            return untouched(&format!(
                "it is no longer exactly what Temps put there{reason}, so it may hold data of the \
                 application"
            ));
        }
        if let Some(reason) = in_use {
            return untouched(reason);
        }
        match self.swap_in(name, staged, &record.placed)? {
            Ok(()) => Ok(None),
            Err(Untouched(reason)) => untouched(&reason),
        }
    }

    /// The steps in the module's table. The inner error is a volume left as it
    /// was; the outer one is a replacement that could neither be completed nor
    /// undone, which [`Self::recover`] does the next time.
    fn swap_in(
        &self,
        name: &str,
        staged: &Path,
        current: &Fingerprint,
    ) -> Result<Result<(), Untouched>, ComposeError> {
        let (path, old) = (self.path(name), self.swap(name, "old"));
        let prepared = self.stage(name, staged).and_then(|new| {
            let next = fingerprint::read(&new, Limit::NONE, Sync::Yes)
                .map_err(|error| storage_error(&new, error))?;
            Ok((new, next))
        });
        let (new, next) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return Ok(Err(Untouched(error.to_string()))),
        };
        let placed = Record::of(current.clone());
        let undone = |reason: String| {
            discard(&new);
            if let Err(error) = self.write_record(name, &placed) {
                warn!(volume = %name, %error, "Could not restore the record of a volume");
            }
            Ok(Err(Untouched(reason)))
        };
        crash_point(&self.binds, Step::Staged)?;
        let begun = Record {
            next: Some(next.clone()),
            ..placed.clone()
        };
        if let Err(error) = self.write_record(name, &begun) {
            return undone(error.to_string());
        }
        crash_point(&self.binds, Step::Recorded)?;
        if let Err(error) = rename(&path, &old) {
            return undone(error.to_string());
        }
        crash_point(&self.binds, Step::MovedAside)?;
        // Where nothing can be put into it by name any more.
        if !same(&old, current) {
            rename(&old, &path)?;
            return undone("it changed while it was about to be replaced".to_string());
        }
        if let Err(error) = rename(&new, &path) {
            rename(&old, &path)?;
            return undone(error.to_string());
        }
        crash_point(&self.binds, Step::MovedIn)?;
        let completed = Record {
            replaced: Some(current.clone()),
            ..Record::of(next)
        };
        if let Err(error) = self.write_record(name, &completed) {
            // With the previous content still aside, the next deployment
            // recognises what is there and completes this.
            warn!(volume = %name, %error, "Could not complete the record of a volume");
            return Ok(Ok(()));
        }
        crash_point(&self.binds, Step::RecordedNew)?;
        Ok(Ok(()))
    }

    /// Take back what [`Self::apply`] did to a volume that nothing has used
    /// since. `was_new` says that it did not exist before. Nothing is removed
    /// but what is exactly as Temps put it there.
    pub fn undo(&self, name: &str, was_new: bool) -> Result<(), ComposeError> {
        let (path, old) = (self.path(name), self.swap(name, "old"));
        if exists(&old).map_err(|error| storage_error(&old, error))? {
            let (current, next) = match self.read_record(name) {
                Ok(Some(Record {
                    placed,
                    next: Some(next),
                    ..
                })) => (Some(placed), Some(next)),
                Ok(Some(Record {
                    placed,
                    replaced: Some(replaced),
                    ..
                })) => (Some(replaced), Some(placed)),
                Ok(_) | Err(_) => (None, None),
            };
            if self.exists(name)? {
                if let (Some(current), Some(_)) = (&current, &next) {
                    // So that recovery, if this is interrupted, brings the old
                    // content back as well.
                    self.write_record(
                        name,
                        &Record {
                            next: next.clone(),
                            ..Record::of(current.clone())
                        },
                    )?;
                }
                self.put_away(name, next.as_ref())?;
            }
            rename(&old, &path)?;
            if let Some(current) = current {
                if let Err(error) = self.write_record(name, &Record::of(current)) {
                    warn!(volume = %name, %error, "Could not restore the record of a volume");
                }
            }
            return Ok(());
        }
        if !was_new {
            return Ok(());
        }
        // An empty directory needs nothing more.
        if self.exists(name)? && fs::remove_dir(&path).is_err() {
            let placed = self.read_record(name).ok().flatten();
            self.put_away(name, placed.as_ref().map(|record| &record.placed))?;
        }
        let record = self.record_path(name);
        match fs::remove_file(&record) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(storage_error(&record, error))
            }
            _ => Ok(()),
        }
    }

    /// Move what is in a volume's place out of the way: for good, or, when it
    /// is exactly `placed`, to be removed.
    fn put_away(&self, name: &str, placed: Option<&Fingerprint>) -> Result<(), ComposeError> {
        let path = self.path(name);
        let state = match placed {
            Some(placed) if same(&path, placed) => "trash",
            _ => "kept",
        };
        let away = self.swap(name, &format!("{state}-{}", uuid::Uuid::new_v4().simple()));
        rename(&path, &away)?;
        if state == "trash" {
            discard(&away);
        } else {
            warn!(volume = %name, path = %away.display(), "Kept what was in the place of a volume");
        }
        Ok(())
    }

    /// How to put a volume back by hand, when it is still aside.
    pub fn put_back_command(&self, name: &str) -> Option<String> {
        let (path, old) = (self.path(name), self.swap(name, "old"));
        let aside = matches!((exists(&path), exists(&old)), (Ok(false), Ok(true)));
        aside.then(|| format!("mv -- {} {}", quoted(&old), quoted(&path)))
    }

    /// Remove the content a volume had before it was replaced, if it still is
    /// what Temps once put there.
    fn discard_old(
        &self,
        name: &str,
        placed: &Fingerprint,
    ) -> Result<Option<String>, ComposeError> {
        let old = self.swap(name, "old");
        if !same(&old, placed) {
            return self.keep_old(name).map(Some);
        }
        let trash = self.swap(name, &format!("trash-{}", uuid::Uuid::new_v4().simple()));
        rename(&old, &trash)?;
        crash_point(&self.binds, Step::Discarding)?;
        discard(&trash);
        Ok(None)
    }

    /// Keep what was moved aside for good, under a name nothing else uses.
    fn keep_old(&self, name: &str) -> Result<String, ComposeError> {
        let kept = self.swap(name, &format!("kept-{}", uuid::Uuid::new_v4().simple()));
        rename(&self.swap(name, "old"), &kept)?;
        Ok(format!(
            "the files volume '{name}' held before it was replaced are no longer what Temps put \
             there, and were kept in {}",
            kept.display()
        ))
    }

    /// Bring complete new content next to the volumes.
    fn stage(&self, name: &str, staged: &Path) -> Result<PathBuf, ComposeError> {
        let swap = self.binds.join(SWAP_DIR);
        fs::create_dir_all(&swap).map_err(|error| storage_error(&swap, error))?;
        let new = self.swap(name, &format!("new-{}", uuid::Uuid::new_v4().simple()));
        match fs::rename(staged, &new) {
            Ok(()) => Ok(new),
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                // Bounded when it was staged.
                let mut budget = CaptureBudget::new(u64::MAX, u64::MAX);
                // Not its own root: what a root leaves out was left out already.
                let root = staged.parent().unwrap_or(staged);
                let copied =
                    copy_checkout_content(root, staged, &new, "staged content", &mut budget);
                if copied.is_err() {
                    discard(&new);
                }
                copied.map(|()| new)
            }
            Err(error) => Err(storage_error(&new, error)),
        }
    }

    fn swap(&self, name: &str, state: &str) -> PathBuf {
        self.binds.join(SWAP_DIR).join(format!("{name}.{state}"))
    }

    fn record_path(&self, name: &str) -> PathBuf {
        self.records.join(format!("{name}.json"))
    }

    fn read_record(&self, name: &str) -> Result<Option<Record>, ComposeError> {
        let path = self.record_path(name);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(storage_error(&path, error)),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| storage_error(&path, error))
    }

    fn write_record(&self, name: &str, record: &Record) -> Result<(), ComposeError> {
        use std::io::Write;
        let path = self.record_path(name);
        let temporary = self.records.join(format!("{name}.json.new"));
        let write = || -> io::Result<()> {
            fs::create_dir_all(&self.records)?;
            let mut file = fs::File::create(&temporary)?;
            file.write_all(&serde_json::to_vec(record)?)?;
            file.sync_all()?;
            fs::rename(&temporary, &path)?;
            fs::File::open(&self.records)?.sync_all()
        };
        write().map_err(|error| storage_error(&path, error))
    }
}

/// Whether what is at `path` is exactly `expected`. What cannot be read is not.
fn same(path: &Path, expected: &Fingerprint) -> bool {
    fingerprint::read(path, Limit::like(expected), Sync::No)
        .is_ok_and(|found| found.tree == expected.tree)
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Rename within `binds`, durably. An error means nothing was renamed.
fn rename(from: &Path, to: &Path) -> Result<(), ComposeError> {
    fs::rename(from, to).map_err(|error| {
        storage_error(
            to,
            format!("cannot rename {} to it: {error}", from.display()),
        )
    })?;
    for dir in [from.parent(), to.parent()].into_iter().flatten() {
        if let Err(error) = fs::File::open(dir).and_then(|dir| dir.sync_all()) {
            warn!(path = %dir.display(), %error, "Could not make a rename durable");
        }
    }
    Ok(())
}

/// Remove something of Temps' own. What cannot be removed now only costs
/// space, and is tried again.
fn discard(path: &Path) {
    let removed = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            warn!(path = %path.display(), %error, "Could not remove replaced volume content");
        }
        _ => {}
    }
}
