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
//!
//! An entry is also bound to the identity preflight verified for that
//! control plane (its cluster CA, or else its mesh key): a staged token is
//! reused only for the same identity, so another control plane answering at
//! the same URL never receives it, and a token staged without an identity
//! (a legacy entry, or a control plane that could not be identified) is
//! never sent at all. An attempt the control plane refused
//! (a 4xx answer) keeps its token, in case an earlier attempt under that
//! name did commit: it is no longer resumed as the default name, but still
//! proves a rejoin. Only a proof the control plane rejected (`409 WireGuard
//! Key In Use`: that token never committed) drops it from the proof.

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
    /// The control plane's verified identity when staged; `None` when it
    /// could not be told.
    #[serde(default)]
    plane: Option<String>,
    /// The control plane refused this attempt: not the next default name.
    #[serde(default)]
    refused: bool,
    /// The control plane rejected a rejoin proof made with this token: it
    /// never committed, so it no longer proves a rejoin.
    #[serde(default)]
    unproven: bool,
}

impl StagedToken {
    fn is_for(&self, control_plane_url: &str, plane: Option<&str>) -> bool {
        same_url(&self.control_plane_url, control_plane_url) && self.plane.as_deref() == plane
    }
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
/// `control_plane_url` with identity `plane`, if one is there. Never one
/// without an identity: a token goes only to the control plane it was
/// staged for, and one staged for none is discarded, not sent.
pub fn staged_token(
    dir: &Path,
    node_name: &str,
    control_plane_url: &str,
    plane: Option<&str>,
) -> Option<String> {
    plane?;
    staged_entries(dir)
        .into_iter()
        .find(|entry| entry.node_name == node_name && entry.is_for(control_plane_url, plane))
        .map(|entry| entry.token)
}

/// [`staged_token`] unless the control plane rejected a proof made with it
/// ([`mark_unproven`]): the token it may hold now, so an outbound join
/// proves it is that node with it (ADR 060's rejoin proof). A refused
/// registration keeps it: an earlier attempt may have committed it.
pub fn resumable_staged_token(
    dir: &Path,
    node_name: &str,
    control_plane_url: &str,
    plane: Option<&str>,
) -> Option<String> {
    plane?;
    staged_entries(dir)
        .into_iter()
        .find(|entry| {
            !entry.unproven
                && entry.node_name == node_name
                && entry.is_for(control_plane_url, plane)
        })
        .map(|entry| entry.token)
}

/// The name most recently staged for `control_plane_url` with identity
/// `plane`: what the last join asked that control plane for, whose answer
/// may have been lost. Never a refused attempt, nor a name no node may have.
pub fn latest_staged_name(
    dir: &Path,
    control_plane_url: &str,
    plane: Option<&str>,
) -> Option<String> {
    staged_entries(dir)
        .into_iter()
        .rev()
        .filter(|entry| !entry.refused)
        .filter(|entry| {
            temps_deployments::services::node_service::is_valid_node_name(&entry.node_name)
        })
        .find(|entry| entry.is_for(control_plane_url, plane))
        .map(|entry| entry.node_name)
}

/// Stage `token` as the one `node_name` registers with at
/// `control_plane_url`, as the most recent entry, owner-only, replacing the
/// file atomically. Only that name's entry for that control plane is
/// (and plane) is replaced; the others stay, another plane's included.
pub fn stage_token(
    dir: &Path,
    node_name: &str,
    control_plane_url: &str,
    plane: Option<&str>,
    token: &str,
) -> std::io::Result<()> {
    let mut entries: Vec<StagedToken> = staged_entries(dir)
        .into_iter()
        .filter(|entry| !(entry.node_name == node_name && entry.is_for(control_plane_url, plane)))
        .collect();
    entries.push(StagedToken {
        node_name: node_name.to_string(),
        control_plane_url: control_plane_url.to_string(),
        token: token.to_string(),
        plane: plane.map(str::to_string),
        refused: false,
        unproven: false,
    });
    write_entries(dir, &entries)
}

/// Mark the attempt staged for `node_name` at `control_plane_url` and
/// `plane` as refused by the control plane: its token stays, but it is no
/// longer the default name of the next join ([`latest_staged_name`]).
pub fn mark_refused(
    dir: &Path,
    node_name: &str,
    control_plane_url: &str,
    plane: Option<&str>,
) -> std::io::Result<()> {
    mark(dir, node_name, control_plane_url, plane, false)
}

/// [`mark_refused`], and the control plane rejected a rejoin proof made
/// with its token: that token never committed, so the next join proves
/// with the saved one ([`resumable_staged_token`]).
pub fn mark_unproven(
    dir: &Path,
    node_name: &str,
    control_plane_url: &str,
    plane: Option<&str>,
) -> std::io::Result<()> {
    mark(dir, node_name, control_plane_url, plane, true)
}

fn mark(
    dir: &Path,
    node_name: &str,
    control_plane_url: &str,
    plane: Option<&str>,
    unproven: bool,
) -> std::io::Result<()> {
    let mut entries = staged_entries(dir);
    let mut changed = false;
    for entry in &mut entries {
        if entry.node_name == node_name && entry.is_for(control_plane_url, plane) {
            changed |= !entry.refused || (unproven && !entry.unproven);
            entry.refused = true;
            entry.unproven |= unproven;
        }
    }
    if changed {
        write_entries(dir, &entries)?;
    }
    Ok(())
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

/// Remove the entry staged for `node_name` at `control_plane_url` and
/// `plane` once `agent.json` holds that registration; another name's or
/// another plane's unresolved attempt stays. The file goes when nothing is
/// left. `Ok(false)` when there was none.
pub fn clear_staged_token(
    dir: &Path,
    node_name: &str,
    control_plane_url: &str,
    plane: Option<&str>,
) -> std::io::Result<bool> {
    let saved = |entry: &StagedToken| {
        entry.node_name == node_name && entry.is_for(control_plane_url, plane)
    };
    let entries = staged_entries(dir);
    let had = entries.iter().any(saved);
    let kept: Vec<StagedToken> = entries.into_iter().filter(|entry| !saved(entry)).collect();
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

    /// The control plane identity the tests stage under.
    const PLANE: &str = "ca:aaaa";

    /// A retry after a lost answer registers with the token it sent before,
    /// for the same node and control plane only.
    #[test]
    fn a_retry_reuses_the_token_it_sent_for_the_same_node_and_control_plane() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://cp.example", Some(PLANE)),
            None
        );

        stage_token(
            dir.path(),
            "worker-1",
            "https://cp.example/",
            Some(PLANE),
            "token-b",
        )
        .expect("staged");

        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://cp.example", Some(PLANE)).as_deref(),
            Some("token-b")
        );
        assert_eq!(
            staged_token(dir.path(), "worker-2", "https://cp.example", Some(PLANE)),
            None
        );
        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://other.example", Some(PLANE)),
            None
        );
    }

    #[test]
    fn the_staged_token_is_owner_only_and_cleared_once_saved() {
        let dir = tempfile::tempdir().expect("tempdir");
        stage_token(
            dir.path(),
            "worker-1",
            "https://cp.example",
            None,
            "token-b",
        )
        .expect("staged");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(STAGED_TOKEN_FILE))
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert!(
            clear_staged_token(dir.path(), "worker-1", "https://cp.example/", None)
                .expect("cleared")
        );
        assert!(
            !clear_staged_token(dir.path(), "worker-1", "https://cp.example", None)
                .expect("nothing left")
        );
        assert!(!dir.path().join(STAGED_TOKEN_FILE).exists());
        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://cp.example", None),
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
        stage_token(dir.path(), "web-1", cp, Some(PLANE), "token-a").expect("staged");
        stage_token(dir.path(), "web-1-2", cp, Some(PLANE), "token-b").expect("staged");
        // A later attempt under the hostname keeps the renamed entry.
        stage_token(dir.path(), "web-1", cp, Some(PLANE), "token-c").expect("staged");
        assert_eq!(
            staged_token(dir.path(), "web-1-2", cp, Some(PLANE)).as_deref(),
            Some("token-b")
        );
        assert_eq!(
            staged_token(dir.path(), "web-1", cp, Some(PLANE)).as_deref(),
            Some("token-c")
        );

        stage_token(dir.path(), "web-1-2", cp, Some(PLANE), "token-b").expect("staged");
        assert_eq!(
            latest_staged_name(dir.path(), cp, Some(PLANE)).as_deref(),
            Some("web-1-2")
        );
        assert_eq!(
            latest_staged_name(dir.path(), "https://other.example", Some(PLANE)),
            None
        );
    }

    /// Clearing after a saved join drops that control plane's entries only.
    #[test]
    fn clearing_keeps_another_control_planes_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        stage_token(
            dir.path(),
            "web-1",
            "https://cp.example",
            Some(PLANE),
            "token-a",
        )
        .expect("staged");
        stage_token(
            dir.path(),
            "web-1",
            "https://other.example",
            Some(PLANE),
            "token-b",
        )
        .expect("staged");

        assert!(
            clear_staged_token(dir.path(), "web-1", "https://cp.example", Some(PLANE))
                .expect("cleared")
        );

        assert_eq!(
            staged_token(dir.path(), "web-1", "https://cp.example", Some(PLANE)),
            None
        );
        assert_eq!(
            staged_token(dir.path(), "web-1", "https://other.example", Some(PLANE)).as_deref(),
            Some("token-b")
        );
    }

    /// The two spellings of one control plane register at the same URL, so
    /// they find the same staged token; another control plane does not.
    #[test]
    fn a_control_plane_is_matched_by_its_registration_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        stage_token(
            dir.path(),
            "web-1",
            "https://cp.example/",
            Some(PLANE),
            "token-a",
        )
        .expect("staged");

        assert_eq!(
            staged_token(dir.path(), "web-1", "https://cp.example/api", Some(PLANE)).as_deref(),
            Some("token-a")
        );
        assert_eq!(
            latest_staged_name(dir.path(), "https://cp.example/api/", Some(PLANE)).as_deref(),
            Some("web-1")
        );
        assert_eq!(
            staged_token(dir.path(), "web-1", "https://cp.example/temps", Some(PLANE)),
            None
        );
        assert!(
            clear_staged_token(dir.path(), "web-1", "https://cp.example/api", Some(PLANE))
                .expect("cleared")
        );
        assert!(!dir.path().join(STAGED_TOKEN_FILE).exists());
    }

    /// Each write goes through a temporary file of its own, removed by the
    /// rename: nothing is left beside the staged file.
    #[test]
    fn each_write_uses_its_own_temporary_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        stage_token(dir.path(), "web-1", "https://cp.example", None, "token-a").expect("staged");
        stage_token(dir.path(), "web-2", "https://cp.example", None, "token-b").expect("staged");

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![STAGED_TOKEN_FILE.to_string()]);
    }

    /// A staged token goes only to the control plane identity it was staged
    /// for: another plane answering at the same URL gets none, and neither
    /// does one whose identity cannot be told now.
    #[test]
    fn a_staged_token_is_bound_to_the_verified_control_plane() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cp = "https://cp.example";
        stage_token(dir.path(), "web-1", cp, Some("ca:aaaa"), "token-a").expect("staged");

        assert_eq!(
            staged_token(dir.path(), "web-1", cp, Some("ca:aaaa")).as_deref(),
            Some("token-a")
        );
        assert_eq!(staged_token(dir.path(), "web-1", cp, Some("ca:bbbb")), None);
        assert_eq!(staged_token(dir.path(), "web-1", cp, None), None);
        assert_eq!(latest_staged_name(dir.path(), cp, Some("ca:bbbb")), None);
        assert_eq!(
            latest_staged_name(dir.path(), cp, Some("ca:aaaa")).as_deref(),
            Some("web-1")
        );
    }

    /// A token is sent only to the control plane identity it was staged
    /// for: one staged without an identity (a legacy entry, or a join whose
    /// control plane could not be identified) is never returned, so it is
    /// discarded rather than sent to whatever answers.
    #[test]
    fn a_token_staged_without_an_identity_is_never_sent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cp = "https://10.100.0.1:8443";
        stage_token(dir.path(), "web-1", cp, None, "token-legacy").expect("staged");
        assert_eq!(staged_token(dir.path(), "web-1", cp, None), None);
        assert_eq!(resumable_staged_token(dir.path(), "web-1", cp, None), None);
        assert_eq!(staged_token(dir.path(), "web-1", cp, Some("ca:aaaa")), None);
    }

    /// A refused registration (a 4xx such as an exhausted enrollment
    /// token) only stops its name being the next default: the control plane
    /// may still hold its token from an earlier attempt, so it stays the
    /// rejoin proof. Only a proof the control plane rejected drops it.
    #[test]
    fn a_refused_registration_keeps_its_token_for_the_rejoin_proof() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cp = "https://cp.example";
        stage_token(dir.path(), "web-1-2", cp, Some(PLANE), "token-t").expect("staged");

        mark_refused(dir.path(), "web-1-2", cp, Some(PLANE)).expect("marked");
        assert_eq!(latest_staged_name(dir.path(), cp, Some(PLANE)), None);
        assert_eq!(
            resumable_staged_token(dir.path(), "web-1-2", cp, Some(PLANE)).as_deref(),
            Some("token-t")
        );

        mark_unproven(dir.path(), "web-1-2", cp, Some(PLANE)).expect("marked");
        assert_eq!(
            resumable_staged_token(dir.path(), "web-1-2", cp, Some(PLANE)),
            None
        );
        // Still the token a new registration under that name reuses.
        assert_eq!(
            staged_token(dir.path(), "web-1-2", cp, Some(PLANE)).as_deref(),
            Some("token-t")
        );
    }

    /// One name at one URL staged for two planes keeps both: staging,
    /// refusing or saving it for one plane never replaces, marks or clears
    /// the other plane's unresolved attempt.
    #[test]
    fn another_planes_attempt_under_the_same_name_survives() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cp = "https://cp.example";
        stage_token(dir.path(), "web-1", cp, Some("ca:aaaa"), "token-a").expect("staged");
        stage_token(dir.path(), "web-1", cp, Some("ca:bbbb"), "token-b").expect("staged");
        assert_eq!(
            staged_token(dir.path(), "web-1", cp, Some("ca:aaaa")).as_deref(),
            Some("token-a")
        );

        mark_refused(dir.path(), "web-1", cp, Some("ca:bbbb")).expect("marked");
        assert_eq!(
            resumable_staged_token(dir.path(), "web-1", cp, Some("ca:aaaa")).as_deref(),
            Some("token-a")
        );

        assert!(clear_staged_token(dir.path(), "web-1", cp, Some("ca:bbbb")).expect("cleared"));
        assert_eq!(
            staged_token(dir.path(), "web-1", cp, Some("ca:aaaa")).as_deref(),
            Some("token-a")
        );
        assert_eq!(staged_token(dir.path(), "web-1", cp, Some("ca:bbbb")), None);
    }

    /// Saving one name's registration clears that entry only: another
    /// name's attempt, whose answer may have been lost, keeps its token.
    #[test]
    fn saving_one_name_keeps_another_names_unresolved_attempt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cp = "https://cp.example";
        stage_token(dir.path(), "worker-1", cp, Some(PLANE), "token-1").expect("staged");
        stage_token(dir.path(), "worker-2", cp, Some(PLANE), "token-2").expect("staged");

        assert!(clear_staged_token(dir.path(), "worker-2", cp, Some(PLANE)).expect("cleared"));

        assert_eq!(
            staged_token(dir.path(), "worker-1", cp, Some(PLANE)).as_deref(),
            Some("token-1")
        );
        assert_eq!(staged_token(dir.path(), "worker-2", cp, Some(PLANE)), None);
    }

    /// A refused attempt, or a name no node may have, is never resumed as
    /// the default name; a refused one keeps its token for an explicit
    /// retry, and staging the name again makes it resumable.
    #[test]
    fn a_refused_or_invalid_name_is_not_the_next_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cp = "https://cp.example";
        stage_token(dir.path(), "worker-1", cp, Some(PLANE), "token-1").expect("staged");
        stage_token(dir.path(), "bad name", cp, Some(PLANE), "token-x").expect("staged");
        assert_eq!(
            latest_staged_name(dir.path(), cp, Some(PLANE)).as_deref(),
            Some("worker-1")
        );

        stage_token(dir.path(), "worker-2", cp, Some(PLANE), "token-2").expect("staged");
        mark_refused(dir.path(), "worker-2", cp, Some(PLANE)).expect("marked");
        assert_eq!(
            latest_staged_name(dir.path(), cp, Some(PLANE)).as_deref(),
            Some("worker-1")
        );
        assert_eq!(
            staged_token(dir.path(), "worker-2", cp, Some(PLANE)).as_deref(),
            Some("token-2")
        );

        stage_token(dir.path(), "worker-2", cp, Some(PLANE), "token-2").expect("staged");
        assert_eq!(
            latest_staged_name(dir.path(), cp, Some(PLANE)).as_deref(),
            Some("worker-2")
        );
    }

    #[test]
    fn an_unreadable_staged_file_is_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(STAGED_TOKEN_FILE), "not json").expect("write");
        assert_eq!(
            staged_token(dir.path(), "worker-1", "https://cp.example", None),
            None
        );
    }
}
