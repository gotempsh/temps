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
//! PID, for messages only.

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
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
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
    let mut file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return LockState::Missing,
        Err(error) => {
            return LockState::Unknown(format!("could not open {}: {error}", path.display()))
        }
    };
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
        assert_eq!(probe(&path), LockState::Free);
        assert!(hold(&path).expect("hold").is_some());
    }
}
