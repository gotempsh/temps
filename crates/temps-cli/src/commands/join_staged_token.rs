// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The agent token a `temps join` registers with, kept on disk until the
//! join has saved it in `agent.json` (F-node-9).
//!
//! A registration under an existing node's name is accepted only from the
//! holder of that node's current agent token. The control plane stores the
//! new token when it accepts the registration, before the answer reaches
//! this machine: if that answer is lost, `agent.json` still holds the old
//! token, which no longer matches. So the new token is written here before
//! the request goes out, and a retry for the same node and control plane
//! registers with it again instead of minting another: whichever of the two
//! the control plane holds, the retry presents it (the old one as the prior
//! token, the staged one as the token itself).

use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The file in the agent data directory, removed by `temps agent leave`.
pub const STAGED_TOKEN_FILE: &str = "agent-token.staged.json";

#[derive(Debug, Serialize, Deserialize)]
struct StagedToken {
    node_name: String,
    control_plane_url: String,
    token: String,
}

fn same_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// The token staged in `dir` by an earlier join of `node_name` to
/// `control_plane_url`, if one is there.
pub fn staged_token(dir: &Path, node_name: &str, control_plane_url: &str) -> Option<String> {
    let bytes = std::fs::read(dir.join(STAGED_TOKEN_FILE)).ok()?;
    let staged: StagedToken = serde_json::from_slice(&bytes).ok()?;
    (staged.node_name == node_name
        && same_url(&staged.control_plane_url, control_plane_url)
        && !staged.token.is_empty())
    .then_some(staged.token)
}

/// Write `token` as the one `node_name` registers with at
/// `control_plane_url`, owner-only, replacing the file atomically.
pub fn stage_token(
    dir: &Path,
    node_name: &str,
    control_plane_url: &str,
    token: &str,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_vec(&StagedToken {
        node_name: node_name.to_string(),
        control_plane_url: control_plane_url.to_string(),
        token: token.to_string(),
    })
    .map_err(std::io::Error::other)?;
    let path = dir.join(STAGED_TOKEN_FILE);
    let partial = dir.join(format!("{STAGED_TOKEN_FILE}.partial"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&partial)?;
    file.write_all(&json)?;
    file.sync_all()?;
    std::fs::rename(&partial, &path)
}

/// Remove the staged token once `agent.json` holds it. `Ok(false)` when
/// there was none.
pub fn clear_staged_token(dir: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(dir.join(STAGED_TOKEN_FILE)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A retry after a lost answer registers with the token it sent before,
    /// for the same node and control plane only.
    #[test]
    fn a_retry_reuses_the_token_it_sent_for_the_same_node_and_control_plane() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://cp.example"),
            None
        );

        stage_token(dir.path(), "worker-1", "https://cp.example/", "token-b").expect("staged");

        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://cp.example").as_deref(),
            Some("token-b")
        );
        assert_eq!(
            staged_token(dir.path(), "worker-2", "https://cp.example"),
            None
        );
        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://other.example"),
            None
        );
    }

    #[test]
    fn the_staged_token_is_owner_only_and_cleared_once_saved() {
        let dir = tempfile::tempdir().expect("tempdir");
        stage_token(dir.path(), "worker-1", "https://cp.example", "token-b").expect("staged");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(STAGED_TOKEN_FILE))
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert!(clear_staged_token(dir.path()).expect("cleared"));
        assert!(!clear_staged_token(dir.path()).expect("nothing left"));
        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://cp.example"),
            None
        );
    }

    #[test]
    fn an_unreadable_staged_file_is_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(STAGED_TOKEN_FILE), "not json").expect("write");
        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://cp.example"),
            None
        );
    }
}
