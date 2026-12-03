// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What `/proc` says about who uses a directory. It sees what asking one
//! Docker daemon cannot: containers of another engine, context or user, plain
//! processes, and mounts below the directory.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Longer than any line the kernel writes to `mountinfo` or `maps`.
const MAX_LINE: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Mount {
    pub id: u64,
    pub device: String,
    /// The directory of the filesystem that is mounted.
    pub root: PathBuf,
    pub mount_point: PathBuf,
}

/// `<id> <parent> <major:minor> <root> <mount point> <options>...`
fn parse_mount(line: &[u8]) -> Option<Mount> {
    let mut fields = line.split(|byte| *byte == b' ');
    let id = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    fields.next();
    let device = std::str::from_utf8(fields.next()?).ok()?.to_string();
    let root = unescape(fields.next()?);
    let mount_point = unescape(fields.next()?);
    Some(Mount {
        id,
        device,
        root,
        mount_point,
    })
}

/// The kernel writes blanks and backslashes as `\` and three octal digits.
fn unescape(field: &[u8]) -> PathBuf {
    let mut bytes = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((first, after)) = rest.split_first() {
        let octal = after
            .get(..3)
            .filter(|_| *first == b'\\')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match octal {
            Some(byte) => {
                bytes.push(byte);
                rest = &after[3..];
            }
            None => {
                bytes.push(*first);
                rest = after;
            }
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

pub(super) fn read_mounts(path: &Path, mut each: impl FnMut(Mount)) -> std::io::Result<()> {
    read_lines(path, |line| {
        if let Some(mount) = parse_mount(line) {
            each(mount);
        }
    })
}

fn read_lines(path: &Path, mut each: impl FnMut(&[u8])) -> std::io::Result<()> {
    use std::io::Read;
    let mut reader = BufReader::new(std::fs::File::open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut bounded = reader.by_ref().take(MAX_LINE);
        if bounded.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        each(&line);
    }
}

/// `<addresses> <permissions> <offset> <device> <inode>      <path>`
fn mapped_file(line: &[u8]) -> Option<PathBuf> {
    let start = line.iter().position(|byte| *byte == b'/')?;
    Some(unescape(&line[start..]))
}

/// The directories to look for, keyed by how they are found.
#[derive(Default)]
struct Located {
    paths: HashSet<PathBuf>,
    /// By the name alone, as a process in another namespace or with another
    /// root sees the rest of the path otherwise.
    names: HashMap<OsString, PathBuf>,
    /// Device, then path within that filesystem.
    by_device: HashMap<String, HashMap<PathBuf, PathBuf>>,
}

/// Who uses any of a set of directories.
#[derive(Debug, Default)]
pub(super) struct HostUse {
    /// Directory and what uses it.
    used: HashMap<PathBuf, String>,
    /// Directories whose use cannot be told.
    unknown: HashMap<PathBuf, String>,
}

impl HostUse {
    /// Look at every process.
    pub(super) fn scan(proc_root: &Path, directories: &[PathBuf]) -> Self {
        let mut found = Self::default();
        if directories.is_empty() {
            return found;
        }
        let mut own = Vec::new();
        if let Err(error) = read_mounts(&proc_root.join("self/mountinfo"), |mount| own.push(mount))
        {
            found.all_unknown(directories, &format!("cannot read the mounts: {error}"));
            return found;
        }

        // Where each directory is on its filesystem, which is how a mount in
        // another namespace names it.
        let mut located = Located::default();
        for directory in directories {
            if let Some(below) = own
                .iter()
                .find(|mount| mount.mount_point.starts_with(directory))
            {
                found.used.insert(
                    directory.clone(),
                    format!("'{}' is a mount point", below.mount_point.display()),
                );
                continue;
            }
            // The last of equals hides the earlier ones.
            let Some(mount) = own
                .iter()
                .filter(|mount| directory.starts_with(&mount.mount_point))
                .max_by_key(|mount| mount.mount_point.components().count())
            else {
                found
                    .unknown
                    .insert(directory.clone(), "its mount is not listed".to_string());
                continue;
            };
            if let Ok(relative) = directory.strip_prefix(&mount.mount_point) {
                located.paths.insert(directory.clone());
                let name = directory.file_name().unwrap_or_default();
                located.names.insert(name.to_os_string(), directory.clone());
                located
                    .by_device
                    .entry(mount.device.clone())
                    .or_default()
                    .insert(mount.root.join(relative), directory.clone());
            }
            if mount.root != Path::new("/") && mount.mount_point != Path::new("/") {
                // A bind mount: a container runtime outside this mount
                // namespace (Temps in a container, systemd's PrivateTmp)
                // knows the directory under another path.
                found.unknown.insert(
                    directory.clone(),
                    format!(
                        "'{}' is a bind mount, so containers may know the directory under another \
                         path",
                        mount.mount_point.display()
                    ),
                );
            }
        }
        found.scan_processes(proc_root, &located);
        found
    }

    fn scan_processes(&mut self, proc_root: &Path, located: &Located) {
        if located.paths.is_empty() {
            return;
        }
        let mut blind: Option<String> = None;
        // Hidden from this user (`hidepid`) when it is not there.
        if !proc_root.join("1").exists() {
            blind = Some("/proc does not show the processes of other users".to_string());
        }
        let processes = match std::fs::read_dir(proc_root) {
            Ok(processes) => processes,
            Err(error) => {
                self.blind_to(located, &format!("cannot read /proc: {error}"));
                return;
            }
        };
        // A process lists no mounts outside its root directory, so only one
        // whose root is that of its namespace speaks for the others in it.
        let mut namespaces = HashSet::new();
        let mut partly: HashMap<u64, String> = HashMap::new();
        for process in processes {
            let process = match process {
                Ok(process) => process,
                Err(error) => {
                    blind.get_or_insert_with(|| format!("cannot read /proc: {error}"));
                    continue;
                }
            };
            let name = process.file_name();
            if !name.as_bytes().iter().all(u8::is_ascii_digit) {
                continue;
            }
            let process = process.path();
            let pid = name.to_string_lossy();
            for link in ["cwd", "root"] {
                if let Err(error) = self.note_link(&process.join(link), &pid, located) {
                    blind.get_or_insert_with(|| cannot_read(&pid, link, &error));
                }
            }
            match std::fs::read_dir(process.join("fd")) {
                Ok(entries) => {
                    for entry in entries {
                        let noted =
                            entry.and_then(|entry| self.note_link(&entry.path(), &pid, located));
                        if let Err(error) = noted.or_else(unless_gone) {
                            blind.get_or_insert_with(|| cannot_read(&pid, "fd", &error));
                        }
                    }
                }
                Err(error) if is_gone(&error) => {}
                Err(error) => {
                    blind.get_or_insert_with(|| cannot_read(&pid, "fd", &error));
                }
            }
            // A file stays mapped after it was closed.
            let mapped = read_lines(&process.join("maps"), |line| {
                if let Some(file) = mapped_file(line) {
                    self.note_file(&file, &pid, located);
                }
            });
            if let Err(error) = mapped.or_else(unless_gone) {
                blind.get_or_insert_with(|| cannot_read(&pid, "maps", &error));
            }
            let namespace = match namespace_of(&process) {
                Ok(namespace) => Some(namespace),
                Err(error) if is_gone(&error) => None,
                Err(error) => {
                    blind.get_or_insert_with(|| cannot_read(&pid, "root", &error));
                    None
                }
            };
            if namespace.is_some_and(|(inode, _)| namespaces.contains(&inode)) {
                continue;
            }
            let read = read_mounts(&process.join("mountinfo"), |mount| {
                let Some(directory) = located
                    .by_device
                    .get(&mount.device)
                    .and_then(|paths| mount.root.ancestors().find_map(|path| paths.get(path)))
                else {
                    return;
                };
                self.used.entry(directory.clone()).or_insert_with(|| {
                    format!(
                        "process {pid} has it mounted at '{}'",
                        mount.mount_point.display()
                    )
                });
            });
            match read {
                // Only what was read speaks for the other processes in it.
                Ok(()) => match namespace {
                    Some((inode, true)) => {
                        namespaces.insert(inode);
                    }
                    Some((inode, false)) => {
                        partly.entry(inode).or_insert_with(|| pid.to_string());
                    }
                    None => {}
                },
                Err(error) if is_gone(&error) => {}
                Err(error) => {
                    blind.get_or_insert_with(|| cannot_read(&pid, "mountinfo", &error));
                }
            }
        }
        partly.retain(|inode, _| !namespaces.contains(inode));
        if let Some(pid) = partly.values().next() {
            blind.get_or_insert_with(|| {
                format!("process {pid} is in a chroot, so it does not show every mount it may use")
            });
        }
        if let Some(why) = blind {
            self.blind_to(located, &why);
        }
    }

    /// Any of the directories may be in use by what could not be read.
    fn blind_to(&mut self, located: &Located, why: &str) {
        for directory in &located.paths {
            self.unknown
                .entry(directory.clone())
                .or_insert_with(|| why.to_string());
        }
    }

    fn note_link(&mut self, link: &Path, pid: &str, located: &Located) -> std::io::Result<()> {
        let target = match std::fs::read_link(link) {
            Ok(target) => target,
            Err(error) if is_gone(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        self.note_file(&target, pid, located);
        Ok(())
    }

    fn note_file(&mut self, file: &Path, pid: &str, located: &Located) {
        let mut names = file.components().map(|component| component.as_os_str());
        if let Some(directory) = names.find_map(|name| located.names.get(name)) {
            self.used
                .entry(directory.clone())
                .or_insert_with(|| format!("process {pid} uses '{}'", file.display()));
        }
    }

    fn all_unknown(&mut self, directories: &[PathBuf], why: &str) {
        self.unknown = directories
            .iter()
            .map(|directory| (directory.clone(), why.to_string()))
            .collect();
    }

    pub(super) fn used_by(&self, directory: &Path) -> Option<&str> {
        self.used.get(directory).map(String::as_str)
    }

    pub(super) fn unknown_for(&self, directory: &Path) -> Option<&str> {
        self.unknown.get(directory).map(String::as_str)
    }
}

/// The mount namespace of a process, and whether its root is the process's.
/// Above the root of a namespace there is nothing but itself.
fn namespace_of(process: &Path) -> std::io::Result<(u64, bool)> {
    let namespace = std::fs::metadata(process.join("ns/mnt"))?;
    let root = std::fs::metadata(process.join("root"))?;
    let above = std::fs::metadata(process.join("root/.."))?;
    let is_top = (root.dev(), root.ino()) == (above.dev(), above.ino());
    Ok((namespace.ino(), is_top))
}

/// The process ended, which makes it a user of nothing. One that nobody waited
/// for yet has no mounts (`EINVAL`).
fn is_gone(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
        || [libc::ESRCH, libc::EINVAL]
            .into_iter()
            .any(|code| error.raw_os_error() == Some(code))
}

fn unless_gone(error: std::io::Error) -> std::io::Result<()> {
    if is_gone(&error) {
        Ok(())
    } else {
        Err(error)
    }
}

fn cannot_read(pid: &str, what: &str, error: &std::io::Error) -> String {
    format!(
        "cannot tell what process {pid} uses (its {what}: {error}); only root can read the \
         processes of other users"
    )
}

#[cfg(test)]
mod tests;
