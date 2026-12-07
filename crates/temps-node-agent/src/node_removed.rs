// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stopping the agent once the control plane has removed its node (F-node-7).
//!
//! After `DELETE /internal/nodes/{id}` the node row is gone, so every
//! heartbeat answers `404 Node Not Found`. An agent that kept retrying would
//! log a warning every 30 seconds forever and keep its routes, sync loops
//! and mesh up for a cluster it no longer belongs to. Instead, once the
//! control plane has said so for [`REMOVED_AFTER_ANSWERS`] heartbeats in a
//! row, the agent records it in [`MARKER_FILE`] in its data directory, says
//! so plainly and stops with a zero exit status, so a service manager that
//! restarts it only on failure leaves it stopped. Started again (a reboot),
//! it finds the marker and stops at once with the same explanation, until
//! the machine joins again (`temps join` replaces `agent.json` and removes
//! the marker) or leaves (`temps agent leave`).
//!
//! Only a 404 problem titled "Node Not Found" counts: a proxy in front of
//! the control plane answering 404 for its own reasons, or a 401 for a
//! rotated token, does not stop the agent.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The file in the agent's data directory recording that its node was
/// removed.
pub const MARKER_FILE: &str = "node-removed.json";

/// How many heartbeats in a row must find the node gone before the agent
/// stops: one 404 could be a control plane restoring a backup.
pub const REMOVED_AFTER_ANSWERS: u32 = 3;

/// The problem title the control plane answers with for a node ID it does
/// not know.
const NODE_NOT_FOUND_TITLE: &str = "Node Not Found";

/// Counts heartbeat answers saying the node is gone.
#[derive(Debug, Default)]
pub struct RemovalWatch {
    consecutive: u32,
}

impl RemovalWatch {
    /// Record one heartbeat answer of `status` with `body`. `true` once the
    /// node has been reported gone [`REMOVED_AFTER_ANSWERS`] times in a row;
    /// any other answer starts the count again.
    pub fn observe(&mut self, status: u16, body: &[u8]) -> bool {
        if says_node_not_found(status, body) {
            self.consecutive = self.consecutive.saturating_add(1);
        } else {
            self.consecutive = 0;
        }
        self.consecutive >= REMOVED_AFTER_ANSWERS
    }

    /// What one heartbeat answer of `status` with `body` means for the
    /// heartbeat loop, `may_retry` whether attempts remain this beat. Every
    /// answer goes through [`Self::observe`] first, a retryable server error
    /// included: it interrupts a run of not-found answers, so the agent stops
    /// only after [`REMOVED_AFTER_ANSWERS`] of them with nothing in between.
    /// A network error is no answer and is not seen here.
    pub fn answer(&mut self, status: u16, body: &[u8], may_retry: bool) -> HeartbeatAnswer {
        if self.observe(status, body) {
            return HeartbeatAnswer::NodeRemoved;
        }
        match status {
            200..=299 => HeartbeatAnswer::Accepted,
            500..=599 if may_retry => HeartbeatAnswer::Retry,
            _ => HeartbeatAnswer::Failed,
        }
    }
}

/// What one heartbeat answer means for the heartbeat loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeartbeatAnswer {
    /// The control plane recorded the beat.
    Accepted,
    /// A server error, with attempts left this beat.
    Retry,
    /// The control plane said it does not know this node,
    /// [`REMOVED_AFTER_ANSWERS`] times in a row: stop.
    NodeRemoved,
    /// Any other answer: give up this beat, try again next one.
    Failed,
}

/// Whether an answer of `status` with `body` is the control plane saying it
/// does not know this node.
fn says_node_not_found(status: u16, body: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Problem {
        title: Option<String>,
    }
    status == 404
        && serde_json::from_slice::<Problem>(body)
            .ok()
            .and_then(|problem| problem.title)
            .is_some_and(|title| title == NODE_NOT_FOUND_TITLE)
}

/// What [`MARKER_FILE`] records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRemoved {
    pub node_id: i32,
    pub control_plane_url: String,
    pub removed_at: chrono::DateTime<chrono::Utc>,
}

impl NodeRemoved {
    /// What the agent says when it stops for this.
    pub fn explanation(&self) -> String {
        removal_explanation(self.node_id, &self.control_plane_url)
    }
}

/// The explanation for an agent whose node `node_id` the control plane at
/// `control_plane_url` removed.
pub fn removal_explanation(node_id: i32, control_plane_url: &str) -> String {
    format!(
        "This machine's node (id {node_id}) was removed from the Temps control plane at \
         {control_plane_url}, so the agent has stopped and will not start again. To clean up \
         what joining set up here (the mesh interface, overlay bridge and VXLAN device, \
         nftables tables, Docker networks and keys), run `sudo temps agent leave`. To use this \
         machine again, join it again with `temps join`; it gets a new node."
    )
}

fn marker_path(data_dir: &Path) -> PathBuf {
    data_dir.join(MARKER_FILE)
}

/// Record that node `node_id` was removed, in `data_dir`.
pub fn record(
    data_dir: &Path,
    node_id: i32,
    control_plane_url: &str,
) -> std::io::Result<NodeRemoved> {
    let removed = NodeRemoved {
        node_id,
        control_plane_url: control_plane_url.to_string(),
        removed_at: chrono::Utc::now(),
    };
    let json = serde_json::to_vec_pretty(&removed).map_err(std::io::Error::other)?;
    std::fs::write(marker_path(data_dir), json)?;
    Ok(removed)
}

/// The removal recorded in `data_dir` for node `node_id` of the control
/// plane at `control_plane_url`, if any. A marker for another node or
/// control plane (the machine joined again elsewhere) does not count.
pub fn recorded(data_dir: &Path, node_id: i32, control_plane_url: &str) -> Option<NodeRemoved> {
    let bytes = std::fs::read(marker_path(data_dir)).ok()?;
    let removed: NodeRemoved = serde_json::from_slice(&bytes).ok()?;
    (removed.node_id == node_id
        && removed.control_plane_url.trim_end_matches('/')
            == control_plane_url.trim_end_matches('/'))
    .then_some(removed)
}

/// Remove the marker from `data_dir`: the machine joined again, or left.
/// `true` when there was one.
pub fn clear(data_dir: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(marker_path(data_dir)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOT_FOUND: &[u8] =
        br#"{"type":"about:blank","title":"Node Not Found","status":404,"detail":"Node with id 4 not found"}"#;

    #[test]
    fn the_agent_stops_after_three_answers_in_a_row_that_its_node_is_gone() {
        let mut watch = RemovalWatch::default();
        assert!(!watch.observe(404, NOT_FOUND));
        assert!(!watch.observe(404, NOT_FOUND));
        // A network error between them says nothing either way: the loop
        // only observes answers, so the count stands.
        assert!(watch.observe(404, NOT_FOUND));
    }

    #[test]
    fn any_other_answer_starts_the_count_again() {
        let mut watch = RemovalWatch::default();
        assert!(!watch.observe(404, NOT_FOUND));
        assert!(!watch.observe(404, NOT_FOUND));
        assert!(!watch.observe(200, b"{}"));
        assert!(!watch.observe(404, NOT_FOUND));
        assert!(!watch.observe(404, NOT_FOUND));
        assert!(watch.observe(404, NOT_FOUND));
    }

    /// A server error between not-found answers interrupts the run, even
    /// when the beat retries it: the agent does not stop on the next 404.
    #[test]
    fn a_retried_server_error_interrupts_a_run_of_not_found_answers() {
        let mut watch = RemovalWatch::default();
        assert_eq!(watch.answer(404, NOT_FOUND, true), HeartbeatAnswer::Failed);
        assert_eq!(watch.answer(404, NOT_FOUND, true), HeartbeatAnswer::Failed);
        assert_eq!(watch.answer(503, b"", true), HeartbeatAnswer::Retry);
        assert_eq!(watch.answer(404, NOT_FOUND, false), HeartbeatAnswer::Failed);
        assert_eq!(watch.answer(404, NOT_FOUND, true), HeartbeatAnswer::Failed);
        assert_eq!(
            watch.answer(404, NOT_FOUND, true),
            HeartbeatAnswer::NodeRemoved
        );
    }

    #[test]
    fn a_heartbeat_answer_is_accepted_retried_or_given_up() {
        let mut watch = RemovalWatch::default();
        assert_eq!(watch.answer(200, b"{}", true), HeartbeatAnswer::Accepted);
        assert_eq!(watch.answer(502, b"", true), HeartbeatAnswer::Retry);
        assert_eq!(watch.answer(502, b"", false), HeartbeatAnswer::Failed);
        assert_eq!(watch.answer(401, b"", true), HeartbeatAnswer::Failed);
    }

    /// A 404 from something other than the control plane's node lookup (a
    /// proxy, a wrong path), or a refused token, never stops the agent.
    #[test]
    fn only_the_control_plane_saying_the_node_is_unknown_counts() {
        let mut watch = RemovalWatch::default();
        for _ in 0..5 {
            assert!(!watch.observe(404, b"<html>Not Found</html>"));
            assert!(!watch.observe(404, br#"{"title":"Route Not Found"}"#));
            assert!(!watch.observe(401, NOT_FOUND));
        }
    }

    #[test]
    fn the_marker_is_found_only_for_the_same_node_and_control_plane() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(recorded(dir.path(), 4, "https://cp.example.test"), None);

        let written = record(dir.path(), 4, "https://cp.example.test/").expect("written");
        assert_eq!(
            recorded(dir.path(), 4, "https://cp.example.test"),
            Some(written.clone())
        );
        assert_eq!(recorded(dir.path(), 5, "https://cp.example.test"), None);
        assert_eq!(recorded(dir.path(), 4, "https://other.example.test"), None);

        let explanation = written.explanation();
        assert!(explanation.contains("(id 4)"), "{explanation}");
        assert!(explanation.contains("temps agent leave"), "{explanation}");
        assert!(explanation.contains("temps join"), "{explanation}");

        assert!(clear(dir.path()).expect("cleared"));
        assert!(!clear(dir.path()).expect("nothing left"));
        assert_eq!(recorded(dir.path(), 4, "https://cp.example.test"), None);
    }
}
