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
//!
//! The name is staged with its token: a join may register under a name the
//! control plane suggested (another node held the hostname), and if that
//! answer is lost the next join without `--name` must ask for that name
//! again, not the hostname ([`latest_staged_name`]). Each name and control
//! plane has its own entry, so staging one never overwrites another's token.
//!
//! A control plane is told apart by the registration URL the request goes to
//! ([`registration_url`]), so `https://cp.example/` and
//! `https://cp.example/api` are the same one. `temps join` holds
//! [`super::process_lock::JOIN_LOCK_FILE`] from staging to saving, so no
//! other join for the data directory rewrites the file meanwhile; each write
//! still goes through its own private temporary file.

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

/// Where `temps join` registers for `control_plane_url`: the key the staged
/// entries are matched on.
pub fn registration_url(control_plane_url: &str) -> String {
    super::api_url::management_api_url(control_plane_url, "/internal/nodes/register")
}

fn same_url(a: &str, b: &str) -> bool {
    registration_url(a) == registration_url(b)
}

/// The staged entries in `dir`, oldest first; none when the file is missing
/// or unreadable.
fn staged_entries(dir: &Path) -> Vec<StagedToken> {
    let Ok(bytes) = std::fs::read(dir.join(STAGED_TOKEN_FILE)) else {
        return Vec::new();
    };
    serde_json::from_slice::<Vec<StagedToken>>(&bytes)
        .or_else(|_| serde_json::from_slice::<StagedToken>(&bytes).map(|one| vec![one]))
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| !entry.token.is_empty() && !entry.node_name.is_empty())
        .collect()
}

/// The token staged in `dir` by an earlier join of `node_name` to
/// `control_plane_url`, if one is there.
pub fn staged_token(dir: &Path, node_name: &str, control_plane_url: &str) -> Option<String> {
    staged_entries(dir)
        .into_iter()
        .find(|entry| {
            entry.node_name == node_name && same_url(&entry.control_plane_url, control_plane_url)
        })
        .map(|entry| entry.token)
}

/// The name most recently staged for `control_plane_url`: what the last
/// join asked that control plane for, whose answer may have been lost.
pub fn latest_staged_name(dir: &Path, control_plane_url: &str) -> Option<String> {
    staged_entries(dir)
        .into_iter()
        .rev()
        .find(|entry| same_url(&entry.control_plane_url, control_plane_url))
        .map(|entry| entry.node_name)
}

/// Stage `token` as the one `node_name` registers with at
/// `control_plane_url`, as the most recent entry, owner-only, replacing the
/// file atomically. Only that name's entry for that control plane is
/// replaced; the others stay.
pub fn stage_token(
    dir: &Path,
    node_name: &str,
    control_plane_url: &str,
    token: &str,
) -> std::io::Result<()> {
    let mut entries: Vec<StagedToken> = staged_entries(dir)
        .into_iter()
        .filter(|entry| {
            !(entry.node_name == node_name && same_url(&entry.control_plane_url, control_plane_url))
        })
        .collect();
    entries.push(StagedToken {
        node_name: node_name.to_string(),
        control_plane_url: control_plane_url.to_string(),
        token: token.to_string(),
    });
    write_entries(dir, &entries)
}

fn write_entries(dir: &Path, entries: &[StagedToken]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_vec(entries).map_err(std::io::Error::other)?;
    let path = dir.join(STAGED_TOKEN_FILE);
    // This write's own file: `create_new` never opens another writer's.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let partial = dir.join(format!(
        ".{STAGED_TOKEN_FILE}.{}.{nanos}.partial",
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&partial)?;
    let written = file
        .write_all(&json)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&partial, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written
}

/// Remove the entries staged for `control_plane_url` once `agent.json`
/// holds this machine's registration there; the file goes when nothing is
/// left. `Ok(false)` when there was none.
pub fn clear_staged_token(dir: &Path, control_plane_url: &str) -> std::io::Result<bool> {
    let entries = staged_entries(dir);
    let had = entries
        .iter()
        .any(|entry| same_url(&entry.control_plane_url, control_plane_url));
    let kept: Vec<StagedToken> = entries
        .into_iter()
        .filter(|entry| !same_url(&entry.control_plane_url, control_plane_url))
        .collect();
    if !kept.is_empty() {
        write_entries(dir, &kept)?;
        return Ok(had);
    }
    match std::fs::remove_file(dir.join(STAGED_TOKEN_FILE)) {
        Ok(()) | Err(_) if !had => Ok(false),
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

        assert!(clear_staged_token(dir.path(), "https://cp.example/").expect("cleared"));
        assert!(!clear_staged_token(dir.path(), "https://cp.example").expect("nothing left"));
        assert!(!dir.path().join(STAGED_TOKEN_FILE).exists());
        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://cp.example"),
            None
        );
    }

    /// The control plane accepted a name it suggested (`web-1-2`) but the
    /// answer was lost: the next join recovers that name with its token, and
    /// staging the hostname's attempt first never overwrote it.
    #[test]
    fn a_renamed_join_whose_answer_was_lost_is_retried_under_that_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cp = "https://cp.example";
        stage_token(dir.path(), "web-1", cp, "token-a").expect("staged");
        stage_token(dir.path(), "web-1-2", cp, "token-b").expect("staged");
        // A later attempt under the hostname keeps the renamed entry.
        stage_token(dir.path(), "web-1", cp, "token-c").expect("staged");
        assert_eq!(
            staged_token(dir.path(), "web-1-2", cp).as_deref(),
            Some("token-b")
        );
        assert_eq!(
            staged_token(dir.path(), "web-1", cp).as_deref(),
            Some("token-c")
        );

        stage_token(dir.path(), "web-1-2", cp, "token-b").expect("staged");
        assert_eq!(
            latest_staged_name(dir.path(), cp).as_deref(),
            Some("web-1-2")
        );
        assert_eq!(
            latest_staged_name(dir.path(), "https://other.example"),
            None
        );
    }

    /// Clearing after a saved join drops that control plane's entries only.
    #[test]
    fn clearing_keeps_another_control_planes_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        stage_token(dir.path(), "web-1", "https://cp.example", "token-a").expect("staged");
        stage_token(dir.path(), "web-1", "https://other.example", "token-b").expect("staged");

        assert!(clear_staged_token(dir.path(), "https://cp.example").expect("cleared"));

        assert_eq!(
            staged_token(dir.path(), "web-1", "https://cp.example"),
            None
        );
        assert_eq!(
            staged_token(dir.path(), "web-1", "https://other.example").as_deref(),
            Some("token-b")
        );
    }

    /// The two spellings of one control plane register at the same URL, so
    /// they find the same staged token; another control plane does not.
    #[test]
    fn a_control_plane_is_matched_by_its_registration_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        stage_token(dir.path(), "web-1", "https://cp.example/", "token-a").expect("staged");

        assert_eq!(
            staged_token(dir.path(), "web-1", "https://cp.example/api").as_deref(),
            Some("token-a")
        );
        assert_eq!(
            latest_staged_name(dir.path(), "https://cp.example/api/").as_deref(),
            Some("web-1")
        );
        assert_eq!(
            staged_token(dir.path(), "web-1", "https://cp.example/temps"),
            None
        );
        assert!(clear_staged_token(dir.path(), "https://cp.example/api").expect("cleared"));
        assert!(!dir.path().join(STAGED_TOKEN_FILE).exists());
    }

    /// Each write goes through a temporary file of its own, removed by the
    /// rename: nothing is left beside the staged file.
    #[test]
    fn each_write_uses_its_own_temporary_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        stage_token(dir.path(), "web-1", "https://cp.example", "token-a").expect("staged");
        stage_token(dir.path(), "web-2", "https://cp.example", "token-b").expect("staged");

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![STAGED_TOKEN_FILE.to_string()]);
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
