// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Advisory locks a process holds in the agent data directory for as long
//! as it runs (F-node-7, F-node-9).
//!
//! - The node agent holds [`AGENT_LOCK_FILE`] while it serves, so `temps
//!   agent leave` can tell a running agent from a stopped one by what the
//!   process holds, whatever its binary is called or how it was started.
//! - `temps join` holds [`JOIN_LOCK_FILE`] from choosing its token until the
//!   config is saved, so two joins for one data directory never replace or
//!   clear each other's staged token while a registration is unresolved.
//!
//! The lock is the operating system's (`flock`): it goes with the process,
//! so a crash never leaves a stale one behind. The file keeps the holder's
//! PID, for messages only. It is opened without following a link, and
//! written only once it is a regular file this user owns, so a link planted
//! at its path never makes a root process truncate another file. Nothing
//! removes it: a lock file unlinked while held would let a second process
//! lock a new file at the same path.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::path::Path;

/// The node agent's lock, in its data directory.
pub const AGENT_LOCK_FILE: &str = "agent.lock";
/// `temps join`'s lock, in the agent data directory.
pub const JOIN_LOCK_FILE: &str = "join.lock";

/// Take the lock at `path` and keep it while the returned file is open.
/// `Ok(None)` when another process holds it.
pub fn hold(path: &Path) -> std::io::Result<Option<File>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    no_follow(&mut options);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("could not open lock {}: {error}", path.display()),
        )
    })?;
    check_owned_regular_file(&file, path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    file.set_len(0)?;
    file.write_all(std::process::id().to_string().as_bytes())?;
    file.flush()?;
    Ok(Some(file))
}

/// Refuse to follow a link at the lock's path, and never wait on what is
/// there: a FIFO planted at it would block `open` until a writer came.
fn no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    let _ = options;
}

/// The opened lock must be a regular file owned by this process's user
/// before anything is written to it.
fn check_owned_regular_file(file: &File, path: &Path) -> std::io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::other(format!(
            "lock {} is not a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if metadata.uid() != euid {
            return Err(std::io::Error::other(format!(
                "lock {} is owned by uid {}, not by this user (uid {euid})",
                path.display(),
                metadata.uid()
            )));
        }
    }
    Ok(())
}

/// What [`probe`] found at a lock's path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockState {
    /// A running process holds it; its PID when it recorded one.
    Held { pid: Option<u32> },
    /// The file is there and nothing holds it.
    Free,
    /// No process ever took it here.
    Missing,
    /// It could not be checked, for the reason given.
    Unknown(String),
}

/// Whether a process holds the lock at `path`, without keeping it.
pub fn probe(path: &Path) -> LockState {
    let mut options = OpenOptions::new();
    options.read(true);
    no_follow(&mut options);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return LockState::Missing,
        Err(error) => {
            return LockState::Unknown(format!("could not open {}: {error}", path.display()))
        }
    };
    // Only a regular file is a lock: never lock or read anything else.
    match file.metadata() {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return LockState::Unknown(format!("{} is not a regular file", path.display())),
        Err(error) => {
            return LockState::Unknown(format!("could not check {}: {error}", path.display()))
        }
    }
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            LockState::Free
        }
        Err(TryLockError::WouldBlock) => {
            let mut recorded = String::new();
            let _ = file.read_to_string(&mut recorded);
            LockState::Held {
                pid: recorded.trim().parse().ok(),
            }
        }
        Err(TryLockError::Error(error)) => {
            LockState::Unknown(format!("could not check {}: {error}", path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_lock_is_seen_until_its_holder_lets_go() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(AGENT_LOCK_FILE);
        assert_eq!(probe(&path), LockState::Missing);

        let held = hold(&path).expect("hold").expect("not held yet");
        assert_eq!(
            probe(&path),
            LockState::Held {
                pid: Some(std::process::id())
            }
        );
        // A second holder is told someone has it.
        assert!(hold(&path).expect("hold").is_none());

        drop(held);
        // A process another test spawns meanwhile shares the lock's open
        // file until it execs: wait for that brief hold to end.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while probe(&path) != LockState::Free && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(probe(&path), LockState::Free);
        assert!(hold(&path).expect("hold").is_some());
    }

    /// A link planted at the lock's path is never followed: the file it
    /// points to keeps its content, and the lock is refused.
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_lock_path_is_refused_and_its_target_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep me").expect("victim");
        let path = dir.path().join(AGENT_LOCK_FILE);
        std::os::unix::fs::symlink(&victim, &path).expect("symlink");

        assert!(hold(&path).is_err());
        assert!(matches!(probe(&path), LockState::Unknown(_)));
        assert_eq!(std::fs::read_to_string(&victim).expect("read"), "keep me");

        // Not a regular file: refused too, and never waited on.
        let fifo_dir = dir.path().join(JOIN_LOCK_FILE);
        std::fs::create_dir(&fifo_dir).expect("dir");
        assert!(hold(&fifo_dir).is_err());
        assert!(matches!(probe(&fifo_dir), LockState::Unknown(_)));
    }

    /// A FIFO at the lock's path is reported, never opened and waited on
    /// until a writer comes.
    #[cfg(unix)]
    #[test]
    fn a_fifo_at_the_lock_path_does_not_block() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(AGENT_LOCK_FILE);
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo");
        assert!(made.success());

        let (sent, received) = std::sync::mpsc::channel();
        let probed = path.clone();
        std::thread::spawn(move || {
            let _ = sent.send((probe(&probed), hold(&probed).is_err()));
        });
        let (state, refused) = received
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("probe and hold returned instead of waiting on the FIFO");
        assert!(
            matches!(state, LockState::Unknown(ref reason) if reason.contains("not a regular file")),
            "{state:?}"
        );
        assert!(refused);
    }
}
