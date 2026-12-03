// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Persistent storage of writable volumes, and the rule for putting
//! repository content into it.
//!
//! Temps records the content it last wrote for each file. On the next
//! deployment a file that still has exactly that content belongs to the
//! repository and follows it; anything else belongs to the application. The
//! outcome for one repository file is:
//!
//! | In storage | Result |
//! |---|---|
//! | absent, never written by Temps | written |
//! | absent, written by Temps before | left absent (the application deleted it) |
//! | same as what Temps last wrote | replaced when the repository changed it |
//! | anything else | kept; a warning when the repository changed it |
//!
//! Files that left the repository stay. Nothing here deletes application data.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::super::ComposeError;
use super::capture::CaptureBudget;
use super::nofollow::{Dir, Entry, Kind};
use super::previous::PreviousSource;
use super::{storage_error, Disposition, Seed};

/// Files whose names a warning lists before summarizing the rest.
const MAX_LISTED_FILES: usize = 5;

/// What Temps wrote into one storage directory.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(super) struct Record {
    /// Whether every service of the deployment last started mounted it
    /// read-only, so nothing writes to it any more.
    #[serde(default)]
    read_only: bool,
    /// The source as written in the Compose file, for operators reading this.
    #[serde(default)]
    source: String,
    /// Directories created, by path relative to the storage directory.
    #[serde(default)]
    directories: BTreeSet<String>,
    /// Files and links written. A source that is itself a file is keyed `""`.
    #[serde(default)]
    files: BTreeMap<String, Written>,
    /// The repository's version of files that are the application's, as last
    /// reported, so only a later change to it is reported again.
    #[serde(default)]
    seen: BTreeMap<String, Written>,
}

impl Record {
    /// Whether `content` at `path` is what Temps put there.
    fn wrote(&self, path: &str, content: &str) -> bool {
        self.files
            .get(path)
            .is_some_and(|written| written.content == content)
    }
}

/// A file or link Temps wrote under a temporary name and was about to move
/// into place. The record is only saved once everything is written; until then
/// these say what was, should the process die. The inode is what tells a file
/// that was moved into place from one the application wrote there, whatever
/// their content.
#[derive(Debug, Serialize, Deserialize)]
struct Intent {
    path: String,
    inode: u64,
    written: Written,
}

/// The intents of one storage directory, one JSON object per line.
struct Intents {
    path: PathBuf,
    file: fs::File,
}

impl Intents {
    /// Start over with `unresolved`, in one step: a process that dies here
    /// leaves either what was there or this.
    fn start(records: &Path, name: &str, unresolved: &[Intent]) -> io::Result<Self> {
        let path = intents_path(records, name);
        let mut file = tempfile::NamedTempFile::new_in(records)?;
        for intent in unresolved {
            file.write_all(&intent.line()?)?;
        }
        file.as_file().sync_all()?;
        let file = file.persist(&path).map_err(|error| error.error)?;
        Ok(Self { path, file })
    }

    fn add(&mut self, path: &str, inode: u64, written: &Written) -> io::Result<()> {
        let intent = Intent {
            path: path.to_string(),
            inode,
            written: written.clone(),
        };
        self.file.write_all(&intent.line()?)
    }

    /// Drop what the saved record says as well.
    fn finish(self) -> io::Result<()> {
        fs::remove_file(&self.path)
    }
}

fn intents_path(records: &Path, name: &str) -> PathBuf {
    records.join(format!("{name}.writing.jsonl"))
}

/// What an interrupted process was about to put in place. A line it did not
/// finish says nothing.
fn read_intents(records: &Path, name: &str) -> io::Result<Vec<Intent>> {
    let file = match fs::File::open(intents_path(records, name)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut intents = Vec::new();
    for line in io::BufReader::new(file).split(b'\n') {
        if let Ok(intent) = serde_json::from_slice(&line?) {
            intents.push(intent);
        }
    }
    Ok(intents)
}

impl Intent {
    fn line(&self) -> io::Result<Vec<u8>> {
        let mut line = serde_json::to_vec(self).map_err(io::Error::other)?;
        line.push(b'\n');
        Ok(line)
    }

    /// Whether the file was moved into place and still is there.
    fn is_installed(&self, parent: &Dir, storage: &OsStr) -> io::Result<bool> {
        let found = || -> io::Result<Option<Entry>> {
            if self.path.is_empty() {
                return parent.entry(storage);
            }
            let mut dir = parent.open_dir(storage)?;
            let mut names = self.path.split('/').peekable();
            while let Some(name) = names.next() {
                if names.peek().is_none() {
                    return dir.entry(OsStr::new(name));
                }
                dir = dir.open_dir(OsStr::new(name))?;
            }
            Ok(None)
        };
        match found() {
            Ok(entry) => Ok(entry.is_some_and(|entry| entry.inode == self.inode)),
            // Something else, or nothing, is there now.
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(nix::libc::ENOENT | nix::libc::ENOTDIR | nix::libc::ELOOP)
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Written {
    /// `file:<sha-256>` or `link:<target>`.
    pub content: String,
    mode: u32,
}

fn record_path(records: &Path, name: &str) -> PathBuf {
    records.join(format!("{name}.json"))
}

fn read_record(records: &Path, name: &str) -> Result<Option<Record>, ComposeError> {
    let path = record_path(records, name);
    match fs::read(&path) {
        Ok(encoded) => serde_json::from_slice(&encoded)
            .map(Some)
            .map_err(|error| storage_error(&path, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(storage_error(&path, error)),
    }
}

/// Whether Temps ever put repository content into this storage.
pub(super) fn has_record(records: &Path, name: &str) -> Result<bool, ComposeError> {
    Ok(read_record(records, name)?.is_some())
}

/// Note that any storage of the project may be written to from now on.
pub(super) fn assume_writable(records: &Path) -> Result<(), ComposeError> {
    let entries = match fs::read_dir(records) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(storage_error(records, error)),
    };
    let _lock = lock(records)?;
    for entry in entries {
        let entry = entry.map_err(|error| storage_error(records, error))?;
        let file_name = entry.file_name();
        let Some(name) = file_name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|name| !name.ends_with(".previous"))
        else {
            continue;
        };
        if let Some(mut record) = read_record(records, name)? {
            if record.read_only {
                record.read_only = false;
                write_record(records, name, &record)?;
            }
        }
    }
    Ok(())
}

fn write_record(records: &Path, name: &str, record: &Record) -> Result<(), ComposeError> {
    write_json(records, &record_path(records, name), record)
}

fn write_json(records: &Path, path: &Path, value: &impl Serialize) -> Result<(), ComposeError> {
    let write = || -> io::Result<()> {
        fs::create_dir_all(records)?;
        let encoded = serde_json::to_vec(value).map_err(io::Error::other)?;
        let mut file = tempfile::NamedTempFile::new_in(records)?;
        file.write_all(&encoded)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    };
    write().map_err(|error| storage_error(path, error))
}

/// Where a volume's previous files are, until they have been copied. The
/// containers that mounted them are gone once the previous stack has stopped,
/// so without this an interrupted deployment's retry could not find them.
fn pending_path(records: &Path, name: &str) -> PathBuf {
    records.join(format!("{name}.previous.json"))
}

pub(super) fn read_pending(
    records: &Path,
    name: &str,
) -> Result<Option<PreviousSource>, ComposeError> {
    let path = pending_path(records, name);
    match fs::read(&path) {
        Ok(encoded) => serde_json::from_slice(&encoded)
            .map(Some)
            .map_err(|error| storage_error(&path, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(storage_error(&path, error)),
    }
}

pub(super) fn write_pending(
    records: &Path,
    name: &str,
    previous: &PreviousSource,
) -> Result<(), ComposeError> {
    write_json(records, &pending_path(records, name), previous)
}

pub(super) fn clear_pending(records: &Path, name: &str) -> Result<(), ComposeError> {
    let path = pending_path(records, name);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(storage_error(&path, error)),
    }
}

/// Hold a project's storage until the returned file is dropped. Applying seeds
/// cannot be cancelled, so a deployment that was cancelled meanwhile may still
/// be copying when the next one gets here.
pub(super) fn lock(records: &Path) -> Result<Flock<fs::File>, ComposeError> {
    let path = records.join(".lock");
    let open = || -> io::Result<fs::File> {
        fs::create_dir_all(records)?;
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

/// Whether nothing is stored yet.
pub(super) fn is_unused(binds: &Path, name: &str) -> Result<bool, ComposeError> {
    let path = binds.join(name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => Ok(metadata.is_dir() && is_empty_dir(&path)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(storage_error(&path, error)),
    }
}

/// Decide where one source lives. `in_checkout` is whether this deployment's
/// repository has it and `read_only` whether every service mounts it so.
pub(super) fn disposition(
    binds: &Path,
    records: &Path,
    name: &str,
    in_checkout: bool,
    read_only: bool,
    is_file_reference: bool,
    label: &str,
) -> Result<(Disposition, Option<String>), ComposeError> {
    if !in_checkout {
        // Storage assigned earlier is kept whatever happened to the
        // repository path, as is the storage of a path that never had one.
        return Ok((Disposition::Persistent, None));
    }
    // Compose reads a config or secret from the repository at every deploy;
    // it never was storage.
    if is_file_reference && read_only {
        return Ok((Disposition::Generation, None));
    }
    let storage = binds.join(name);
    match fs::symlink_metadata(&storage) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let disposition = if read_only {
                Disposition::Generation
            } else {
                Disposition::Seeded
            };
            return Ok((disposition, None));
        }
        Err(error) => return Err(storage_error(&storage, error)),
    }
    let Some(record) = read_record(records, name)? else {
        // Assigned while the path was not in the repository: what is in it
        // came from the application.
        if is_unused(binds, name)? {
            return Ok((Disposition::Seeded, None));
        }
        return Ok((
            Disposition::Persistent,
            Some(format!(
                "{label} keeps the data it stored before the repository contained that path, so \
                 the repository's content for it is not used. To use it, mount it from another \
                 path, or move the data out of {}",
                storage.display()
            )),
        ));
    };
    if !read_only {
        return Ok((Disposition::Seeded, None));
    }
    // A per-deployment copy is exact, unless the storage holds something the
    // repository does not. As long as the running stack can still write to the
    // storage, that cannot be known.
    let holds_data = holds_application_data(&storage, &record)?;
    if record.read_only && !holds_data {
        return Ok((Disposition::Generation, None));
    }
    Ok((
        Disposition::Seeded,
        holds_data.then(|| {
            format!(
                "{label} is now mounted read-only, but an earlier deployment changed its files, \
                 so they stay mounted. To mount exactly the repository's content, move the data \
                 out of {}",
                storage.display()
            )
        }),
    ))
}

fn is_empty_dir(path: &Path) -> Result<bool, ComposeError> {
    let mut entries = fs::read_dir(path).map_err(|error| storage_error(path, error))?;
    Ok(entries.next().is_none())
}

/// Whether the storage holds anything Temps did not write. What cannot be
/// read counts as application data.
fn holds_application_data(storage: &Path, record: &Record) -> Result<bool, ComposeError> {
    let (Some(parent), Some(name)) = (storage.parent(), storage.file_name()) else {
        return Ok(true);
    };
    let parent = Dir::open(parent).map_err(|error| storage_error(storage, error))?;
    let Ok(Some(entry)) = parent.entry(name) else {
        return Ok(true);
    };
    if entry.kind != Kind::Directory {
        return Ok(!unchanged(&parent, name, "", &entry, record));
    }
    let Ok(dir) = parent.open_dir(name) else {
        return Ok(true);
    };
    let mut found = 0;
    let holds = dir_holds_application_data(&dir, "", record, &mut found);
    // A file Temps wrote that is not there was deleted by the application.
    Ok(holds || found != record.files.len() + record.directories.len())
}

/// Also counts what Temps wrote.
fn dir_holds_application_data(
    dir: &Dir,
    relative: &str,
    record: &Record,
    found: &mut usize,
) -> bool {
    let Ok(names) = dir.names() else {
        return true;
    };
    names.iter().any(|name| {
        let Some(path) = join(relative, name) else {
            return true;
        };
        match dir.entry(name) {
            Ok(Some(entry)) if entry.kind == Kind::Directory => {
                *found += usize::from(record.directories.contains(&path));
                !record.directories.contains(&path)
                    || match dir.open_dir(name) {
                        Ok(child) => dir_holds_application_data(&child, &path, record, found),
                        Err(_) => true,
                    }
            }
            Ok(Some(entry)) => {
                *found += usize::from(record.files.contains_key(&path));
                !unchanged(dir, name, &path, &entry, record)
            }
            Ok(None) => false,
            Err(_) => true,
        }
    })
}

/// Whether an entry still is exactly what Temps last wrote.
fn unchanged(dir: &Dir, name: &OsStr, relative: &str, entry: &Entry, record: &Record) -> bool {
    stored_content(dir, name, entry).is_ok_and(|content| record.wrote(relative, &content))
}

fn join(relative: &str, name: &OsStr) -> Option<String> {
    let name = name.to_str()?;
    Some(if relative.is_empty() {
        name.to_string()
    } else {
        format!("{relative}/{name}")
    })
}

fn hash(mut reader: impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(format!("file:{digest}"))
}

fn link_content(target: &OsStr) -> String {
    format!("link:{}", String::from_utf8_lossy(target.as_bytes()))
}

pub(super) fn stored_content(dir: &Dir, name: &OsStr, entry: &Entry) -> io::Result<String> {
    match entry.kind {
        Kind::File => hash(dir.open_file(name)?),
        Kind::Link => Ok(link_content(&dir.read_link(name)?)),
        Kind::Directory | Kind::Other => Err(io::Error::other("neither a file nor a link")),
    }
}

pub(super) fn staged_content(path: &Path, metadata: &fs::Metadata) -> io::Result<Written> {
    let mode = metadata.permissions().mode() & 0o777;
    let content = if metadata.file_type().is_symlink() {
        link_content(fs::read_link(path)?.as_os_str())
    } else {
        hash(fs::File::open(path)?)?
    };
    Ok(Written { content, mode })
}

/// What the repository has for one source, by path relative to it.
fn staged_files(
    staged: &Path,
    metadata: &fs::Metadata,
    relative: &str,
    files: &mut BTreeMap<String, Written>,
) -> io::Result<()> {
    if !metadata.is_dir() {
        files.insert(relative.to_string(), staged_content(staged, metadata)?);
        return Ok(());
    }
    for entry in fs::read_dir(staged)? {
        let entry = entry?;
        let Some(path) = join(relative, &entry.file_name()) else {
            return Err(io::Error::other("a file name is not valid UTF-8"));
        };
        staged_files(&entry.path(), &entry.metadata()?, &path, files)?;
    }
    Ok(())
}

/// Put one source's repository content into its storage, after the files an
/// earlier version left elsewhere. Returns warnings for the deployment log.
pub(super) fn apply_seed(
    binds: &Path,
    records: &Path,
    staged_root: &Path,
    seed: &Seed,
    budget: &mut CaptureBudget,
) -> Result<Vec<String>, ComposeError> {
    let storage = binds.join(&seed.storage);
    let failed = |error: io::Error| {
        storage_error(
            &storage,
            format!(
                "failed to store the content of volume '{}': {error}",
                seed.written
            ),
        )
    };
    fs::create_dir_all(binds).map_err(|error| storage_error(binds, error))?;
    let parent = Dir::open(binds).map_err(|error| storage_error(binds, error))?;
    let name = OsString::from(&seed.storage);
    let staged = staged_root.join(&seed.storage);
    let staged_metadata = match fs::symlink_metadata(&staged) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // The repository no longer has the path: only what the previous
            // stack stored there is put in place, and no record claims it.
            if is_unused(binds, &seed.storage)? {
                adopt(&parent, &name, &staged, seed, binds, budget).map_err(failed)?;
            }
            if let Some(mut record) = read_record(records, &seed.storage)? {
                if record.read_only != seed.read_only {
                    record.read_only = seed.read_only;
                    write_record(records, &seed.storage, &record)?;
                }
            }
            fs::create_dir_all(&storage)
                .or_else(|error| match fs::symlink_metadata(&storage) {
                    Ok(_) => Ok(()),
                    Err(_) => Err(error),
                })
                .map_err(failed)?;
            clear_pending(records, &seed.storage)?;
            return Ok(Vec::new());
        }
        Err(error) => return Err(storage_error(&staged, error)),
    };
    let mut files = BTreeMap::new();
    staged_files(&staged, &staged_metadata, "", &mut files)
        .map_err(|error| storage_error(&staged, error))?;

    if seed.previous.is_some() && is_unused(binds, &seed.storage)? {
        // What is adopted is the application's until the rule below finds
        // otherwise.
        write_record(records, &seed.storage, &Record::default())?;
        adopt(&parent, &name, &staged, seed, binds, budget).map_err(failed)?;
    }
    let existing = parent
        .entry(&name)
        .map_err(|error| storage_error(&storage, error))?;
    // Storage that is gone was removed by the operator (or never existed), so
    // an old record says nothing about the new one.
    let mut record = match existing {
        Some(_) => read_record(records, &seed.storage)?.unwrap_or_default(),
        None => Record::default(),
    };
    record.source = seed.written.clone();
    record.read_only = seed.read_only;
    let mut unresolved = Vec::new();
    for intent in read_intents(records, &seed.storage).map_err(failed)? {
        match intent.is_installed(&parent, &name) {
            Ok(true) => {
                record.files.insert(intent.path, intent.written);
            }
            Ok(false) => {}
            // The application closed the directory to Temps, or the disk
            // failed: for a later deployment to find out.
            Err(_) => unresolved.push(intent),
        }
    }
    write_record(records, &seed.storage, &record)?;
    let intents = Intents::start(records, &seed.storage, &unresolved).map_err(failed)?;

    let mut merge = Merge {
        record,
        intents,
        files,
        kept: Vec::new(),
        denied: Vec::new(),
    };
    let result = if staged_metadata.is_dir() {
        merge.source_dir(&parent, &name, existing, &staged, &staged_metadata)
    } else {
        merge.source_file(&parent, &name, existing, &staged)
    };
    let warnings = merge.warnings(seed, &storage);
    write_record(records, &seed.storage, &merge.record)?;
    if unresolved.is_empty() {
        merge.intents.finish().map_err(failed)?;
    }
    result.map_err(failed)?;
    clear_pending(records, &seed.storage)?;
    Ok(warnings)
}

/// Create the storage with the previous stack's files in it. They are copied
/// under another name first, so storage that exists is complete.
fn adopt(
    parent: &Dir,
    name: &OsStr,
    staged: &Path,
    seed: &Seed,
    binds: &Path,
    budget: &mut CaptureBudget,
) -> io::Result<()> {
    let Some(previous) = &seed.previous else {
        return Ok(());
    };
    if !previous.is_dir() {
        // Only an empty directory is in the way; see `is_unused`.
        if parent.entry(name)?.is_some() {
            parent.remove_empty_dir(name)?;
        }
        return previous.copy_file_into(parent, name, staged, budget);
    }
    let mut partial = name.to_os_string();
    partial.push(".incomplete");
    // An interrupted copy. Nothing ever mounts it, and the original is where
    // it was.
    match fs::remove_dir_all(binds.join(&partial)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        Ok(()) | Err(_) => {}
    }
    let dir = parent.create_dir(&partial, 0o755)?;
    previous.copy_dir_into(&dir, staged, seed.is_root(), budget)?;
    // Replaces an empty directory, and nothing else.
    parent.rename(&partial, name)
}

/// The first few of `paths`; `""` is the source itself.
fn list(paths: &[String], source: &str) -> String {
    let mut listed: Vec<&str> = paths
        .iter()
        .take(MAX_LISTED_FILES)
        .map(|path| if path.is_empty() { source } else { path })
        .collect();
    let rest = format!("and {} more", paths.len().saturating_sub(MAX_LISTED_FILES));
    if paths.len() > MAX_LISTED_FILES {
        listed.push(&rest);
    }
    listed.join(", ")
}

struct Merge {
    record: Record,
    /// Where what is about to be put in place is noted first.
    intents: Intents,
    /// The repository's files, by path relative to the source.
    files: BTreeMap<String, Written>,
    /// Files the repository changed but the application owns.
    kept: Vec<String>,
    /// Files and directories the application closed to Temps.
    denied: Vec<String>,
}

impl Merge {
    fn warnings(&self, seed: &Seed, storage: &Path) -> Vec<String> {
        let mut warnings = Vec::new();
        if !self.kept.is_empty() {
            warnings.push(format!(
                "volume '{}' keeps what the application did to {} (changed or deleted it): the \
                 repository changed it too, and Temps never overwrites what an application wrote. \
                 Mount repository-owned files read-only (':ro') from a path of their own, or back \
                 up {} and move the files out of it to get the repository's",
                seed.written,
                list(&self.kept, &seed.written),
                storage.display()
            ));
        }
        if !self.denied.is_empty() {
            warnings.push(format!(
                "volume '{}' was not updated from the repository at {}: the application changed \
                 the permissions there and Temps may not write to it. Mount repository-owned \
                 files read-only (':ro') from a path of their own",
                seed.written,
                list(&self.denied, &seed.written),
            ));
        }
        warnings
    }

    /// Note a path Temps may not touch, and carry on with the rest.
    fn tolerate_denied(&mut self, path: &str, result: io::Result<()>) -> io::Result<()> {
        match result {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                self.denied.push(path.to_string());
                Ok(())
            }
            result => result,
        }
    }

    fn source_file(
        &mut self,
        parent: &Dir,
        name: &OsStr,
        existing: Option<Entry>,
        staged: &Path,
    ) -> io::Result<()> {
        if existing.is_some_and(|entry| entry.kind == Kind::Directory) {
            // A directory holds this name because the path was not in the
            // repository before (or was a directory then). Only an empty one
            // can make way for the file.
            let dir = parent.open_dir(name)?;
            if !dir.names()?.is_empty() {
                self.kept.push(String::new());
                return Ok(());
            }
            parent.remove_empty_dir(name)?;
        }
        let result = self.leaf(parent, name, "", staged);
        self.tolerate_denied("", result)
    }

    fn source_dir(
        &mut self,
        parent: &Dir,
        name: &OsStr,
        existing: Option<Entry>,
        staged: &Path,
        staged_metadata: &fs::Metadata,
    ) -> io::Result<()> {
        let mode = staged_metadata.permissions().mode() & 0o777;
        let dir = match existing {
            Some(entry) if entry.kind == Kind::Directory => match parent.open_dir(name) {
                Ok(dir) => dir,
                Err(error) => return self.tolerate_denied("", Err(error)),
            },
            Some(_) => {
                self.kept.push(String::new());
                return Ok(());
            }
            None => parent.create_dir(name, mode)?,
        };
        let result = self.dir(&dir, "", staged);
        self.tolerate_denied("", result)
    }

    fn dir(&mut self, dir: &Dir, relative: &str, staged: &Path) -> io::Result<()> {
        let mut names: Vec<OsString> = fs::read_dir(staged)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        for name in names {
            let Some(path) = join(relative, &name) else {
                return Err(io::Error::other("a file name is not valid UTF-8"));
            };
            let staged = staged.join(&name);
            let metadata = fs::symlink_metadata(&staged)?;
            if !metadata.is_dir() {
                let result = self.leaf(dir, &name, &path, &staged);
                self.tolerate_denied(&path, result)?;
                continue;
            }
            let child = match dir.entry(&name)? {
                None if self.record.directories.contains(&path) => continue,
                None => dir.create_dir(&name, metadata.permissions().mode() & 0o777),
                Some(entry) if entry.kind == Kind::Directory => dir.open_dir(&name),
                Some(_) => {
                    self.kept.push(path);
                    continue;
                }
            };
            let result = match child {
                Ok(child) => {
                    self.record.directories.insert(path.clone());
                    self.dir(&child, &path, &staged)
                }
                Err(error) => Err(error),
            };
            self.tolerate_denied(&path, result)?;
        }
        Ok(())
    }

    /// Apply the rule in the module documentation to one file or link.
    fn leaf(&mut self, dir: &Dir, name: &OsStr, relative: &str, staged: &Path) -> io::Result<()> {
        let Some(new) = self.files.get(relative).cloned() else {
            return Err(io::Error::other(
                "the staged copy changed while it was read",
            ));
        };
        let recorded = self.record.files.get(relative).cloned();
        // The repository's version when it last had something to say here.
        let baseline = recorded
            .clone()
            .or_else(|| self.record.seen.get(relative).cloned());
        if baseline.as_ref() == Some(&new) {
            return Ok(());
        }
        let Some(entry) = dir.entry(name)? else {
            match baseline {
                // The application deleted it.
                Some(baseline) => {
                    if baseline.content != new.content {
                        self.kept.push(relative.to_string());
                    }
                }
                // A journal without its database is the application's to sort
                // out; a database from the repository would not match it.
                None if dir.has_journal(name)? => self.kept.push(relative.to_string()),
                None => {
                    self.write(dir, name, relative, staged, &new, None)?;
                    self.record.files.insert(relative.to_string(), new);
                }
            }
            return Ok(());
        };
        // A file Temps may not read is the application's, and is reported by
        // the caller.
        let current = match stored_content(dir, name, &entry) {
            Ok(current) => Some(current),
            Err(_) if matches!(entry.kind, Kind::Directory | Kind::Other) => None,
            Err(error) => return Err(error),
        };
        // Content alone does not make a file Temps' own: the application may
        // have written the same.
        let ours = current.as_deref().is_some_and(|current| {
            recorded
                .as_ref()
                .is_some_and(|recorded| recorded.content == current)
        });
        if current.as_deref() == Some(new.content.as_str()) {
            if !ours {
                self.record.seen.insert(relative.to_string(), new);
                return Ok(());
            }
            // A mode the repository changed follows it while the application
            // has not changed it either.
            let mode_follows = recorded
                .as_ref()
                .is_some_and(|recorded| recorded.mode == entry.mode && recorded.mode != new.mode);
            if mode_follows && entry.kind == Kind::File {
                dir.open_file(name)?
                    .set_permissions(fs::Permissions::from_mode(new.mode))?;
            }
            self.record.files.insert(relative.to_string(), new);
            return Ok(());
        }
        if ours && !dir.has_journal(name)? {
            self.write(dir, name, relative, staged, &new, Some(&entry))?;
            self.record.files.insert(relative.to_string(), new);
            return Ok(());
        }
        if baseline.is_none_or(|baseline| baseline.content != new.content) {
            self.kept.push(relative.to_string());
        }
        if recorded.is_none() {
            self.record.seen.insert(relative.to_string(), new);
        }
        Ok(())
    }

    fn write(
        &mut self,
        dir: &Dir,
        name: &OsStr,
        relative: &str,
        staged: &Path,
        written: &Written,
        replaced: Option<&Entry>,
    ) -> io::Result<()> {
        write_leaf(dir, name, staged, written, replaced, &mut |inode| {
            self.intents.add(relative, inode, written)
        })
    }
}

/// Write a file or link under a temporary name and move it into place, so a
/// container never sees half of it. `before_move` gets its inode first. A
/// replaced file keeps its owner.
pub(super) fn write_leaf(
    dir: &Dir,
    name: &OsStr,
    staged: &Path,
    written: &Written,
    replaced: Option<&Entry>,
    before_move: &mut dyn FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    let temporary = OsString::from(format!(".temps-seed-{}", uuid::Uuid::new_v4().simple()));
    let mut write = || -> io::Result<()> {
        if written.content.starts_with("link:") {
            dir.create_link(fs::read_link(staged)?.as_os_str(), &temporary)?;
        } else {
            let mut source = fs::OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW)
                .open(staged)?;
            let mut file = dir.create_file(&temporary)?;
            io::copy(&mut source, &mut file)?;
            if let Some(replaced) = replaced {
                let _ = std::os::unix::fs::fchown(&file, Some(replaced.uid), Some(replaced.gid));
            }
            file.set_permissions(fs::Permissions::from_mode(written.mode))?;
            file.sync_all()?;
        }
        let Some(entry) = dir.entry(&temporary)? else {
            return Err(io::Error::other("it was removed while it was written"));
        };
        before_move(entry.inode)?;
        dir.rename(&temporary, name)
    };
    let result = write();
    if result.is_err() {
        let _ = dir.remove(&temporary);
    }
    result
}
