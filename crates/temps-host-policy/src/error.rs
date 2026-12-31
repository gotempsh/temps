// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Typed errors: why a policy file was refused, and why an action was.

use std::path::PathBuf;

use temps_core::problemdetails::{self, Problem};
use temps_entities::compose_security::ComposeSecurityCheck;
use thiserror::Error;

use crate::policy::{HostCapability, HOST_POLICY_CHANGE_INSTRUCTIONS};

/// Problem `type` of a refusal by a host policy.
pub const HOST_POLICY_DENIED_PROBLEM_TYPE: &str = "https://temps.sh/probs/host-policy-denied";
/// Stable `code` of a refusal by a host policy, for clients that branch on it.
pub const HOST_POLICY_DENIED_CODE: &str = "host_policy_denied";
/// Problem `type` of a Compose exception a host policy pins.
pub const PINNED_COMPOSE_EXCEPTION_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/host-policy-compose-check-pinned";
/// Stable `code` of a Compose exception a host policy pins.
pub const PINNED_COMPOSE_EXCEPTION_CODE: &str = "host_policy_compose_check_pinned";

/// Why a host policy file was not loaded. Every variant refuses to start the
/// process: a file that cannot be understood in full must never be read as
/// "deny nothing".
#[derive(Debug, Error)]
pub enum HostPolicyError {
    #[error(
        "Host policy file {path} was given with --host-policy but does not exist. Create it, \
         or drop the flag to run without a host policy"
    )]
    Missing { path: PathBuf },

    #[error("Host policy file {path} cannot be read: {source}")]
    Unreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Host policy file {path} is not a regular file")]
    NotAFile { path: PathBuf },

    #[error(
        "Host policy file {path} cannot be reached: {link} is a symbolic link whose target does \
         not exist. Fix the link or remove it; a broken link is never read as \"no host policy\""
    )]
    BrokenSymlink { path: PathBuf, link: PathBuf },

    #[error(
        "Host policy file {path} is {bytes} bytes, more than the {limit} bytes a host policy \
         may be"
    )]
    TooLarge {
        path: PathBuf,
        bytes: u64,
        limit: u64,
    },

    #[error(
        "Host policy file {path} has mode {mode:04o}, which lets group or others write it. \
         Anyone who can write the file can lift its restrictions: run `chmod go-w {path}`"
    )]
    WritableByOthers { path: PathBuf, mode: u32 },

    #[error(
        "Host policy file {path} cannot be trusted: {at} belongs to user {owner}, who could \
         change or replace the file. It must belong to root or to the user this process runs \
         as (user {expected})"
    )]
    UntrustedOwner {
        path: PathBuf,
        /// The file, or the link or directory on the way to it.
        at: PathBuf,
        owner: u32,
        expected: u32,
    },

    #[error(
        "Host policy file {path} cannot be trusted: directory {directory} has mode {mode:04o}, \
         which lets group or others replace what is in it. Run `chmod go-w {directory}`"
    )]
    ReplaceableByOthers {
        path: PathBuf,
        directory: PathBuf,
        mode: u32,
    },

    #[error("Host policy file {path} cannot be trusted: too many symbolic links lead to it")]
    TooManyLinks { path: PathBuf },

    #[error("Host policy file {path} is not valid TOML: {reason}")]
    InvalidToml { path: PathBuf, reason: String },

    #[error(
        "Host policy file {path} has an unknown key `{key}`. Known keys are `version`, \
         `deny.capabilities` and `deny.compose_exceptions`; a misspelt key would deny nothing"
    )]
    UnknownKey { path: PathBuf, key: String },

    #[error("Host policy file {path}: `{key}` must be {expected}")]
    InvalidValue {
        path: PathBuf,
        key: String,
        expected: &'static str,
    },

    #[error(
        "Host policy file {path} has no `version`. Add `version = {supported}` as its first line"
    )]
    MissingVersion { path: PathBuf, supported: u32 },

    #[error(
        "Host policy file {path} has no `{key}`. A file cut short looks like this, so nothing is \
         assumed: write both lists under `[deny]`, `capabilities` and `compose_exceptions`, and \
         leave one empty (`[]`) to deny nothing in it"
    )]
    MissingKey { path: PathBuf, key: &'static str },

    #[error(
        "Host policy file {path} is version {version}, and this binary understands up to \
         version {supported}. Upgrade Temps, or rewrite the file for version {supported}; \
         starting anyway could drop restrictions the file asks for"
    )]
    UnsupportedVersion {
        path: PathBuf,
        version: i64,
        supported: u32,
    },

    #[error(
        "Host policy file {path} denies an unknown capability `{name}`. Known capabilities: \
         {known}"
    )]
    UnknownCapability {
        path: PathBuf,
        name: String,
        known: String,
    },

    #[error(
        "Host policy file {path} denies `{name}`, which this version of Temps does not enforce \
         yet. Starting anyway would leave it allowed. Remove the entry, or upgrade to a version \
         that enforces it. This version enforces `deny.compose_exceptions` and these \
         capabilities: {enforced}"
    )]
    CapabilityNotEnforced {
        path: PathBuf,
        name: String,
        enforced: String,
    },

    #[error(
        "Host policy file {path} pins an unknown Compose check `{name}`. Use a Compose security \
         check name such as `privileged` or `docker_socket`, or `all`"
    )]
    UnknownComposeCheck { path: PathBuf, name: String },
}

/// A capability this host's policy file denies. The same error is returned by
/// the handler and by the execution site, so a caller sees one cause whichever
/// of the two refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "Host policy on {node} denies `{capability}` ({what}). {instructions}",
    capability = capability.as_str(),
    what = capability.refuses(),
    instructions = HOST_POLICY_CHANGE_INSTRUCTIONS
)]
pub struct HostPolicyDenied {
    pub capability: HostCapability,
    /// The machine that refused: `control-plane`, or a worker node's name.
    pub node: String,
}

/// Response header in which a worker's agent repeats its
/// [`HostPolicyDenialBody`]. A WebSocket client that is refused an upgrade
/// receives the headers whole but only as much of the body as happened to
/// arrive with them, so the terminal reads the refusal from here.
pub const HOST_POLICY_DENIED_HEADER: &str = "x-temps-host-policy-denied";

/// How a worker's agent reports a refusal by its own host policy to the
/// control plane: the `host_policy_denied` field of its error response. The
/// control plane turns it back into a [`HostPolicyDenied`], so the caller
/// gets the same typed `403` whichever machine refused.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HostPolicyDenialBody {
    /// The capability's catalog name.
    pub capability: String,
    /// The machine that refused.
    pub node: String,
}

impl From<&HostPolicyDenied> for HostPolicyDenialBody {
    fn from(denied: &HostPolicyDenied) -> Self {
        Self {
            capability: denied.capability.as_str().to_string(),
            node: denied.node.clone(),
        }
    }
}

impl HostPolicyDenialBody {
    /// The value of [`HOST_POLICY_DENIED_HEADER`] for this refusal. `None`
    /// only for a node name no header can carry; the body still has it.
    pub fn header_value(&self) -> Option<http::HeaderValue> {
        http::HeaderValue::from_bytes(&serde_json::to_vec(self).ok()?).ok()
    }

    /// The refusal in a response's [`HOST_POLICY_DENIED_HEADER`], if it has
    /// one that can be read.
    pub fn from_headers(headers: &http::HeaderMap) -> Option<Self> {
        serde_json::from_slice(headers.get(HOST_POLICY_DENIED_HEADER)?.as_bytes()).ok()
    }

    /// The typed refusal, or `None` for a capability this binary does not
    /// know (a newer worker): the caller then keeps the agent's message.
    pub fn into_denied(self) -> Option<HostPolicyDenied> {
        Some(HostPolicyDenied {
            capability: HostCapability::from_name(&self.capability)?,
            node: self.node,
        })
    }
}

impl From<HostPolicyDenied> for Problem {
    fn from(error: HostPolicyDenied) -> Self {
        problemdetails::new(http::StatusCode::FORBIDDEN)
            .with_type(HOST_POLICY_DENIED_PROBLEM_TYPE)
            .with_title("Denied by host policy")
            .with_detail(error.to_string())
            .with_value("code", HOST_POLICY_DENIED_CODE)
            .with_value("capability", error.capability.as_str())
            .with_value("node", error.node)
    }
}

/// A Compose exception that cannot be stored because this host pins its check.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "Host policy on {node} pins the Compose security check(s) {checks}, so an exception for \
     them cannot be stored. {instructions}",
    checks = display_checks(checks),
    instructions = HOST_POLICY_CHANGE_INSTRUCTIONS
)]
pub struct PinnedComposeException {
    /// The pinned checks the request asked to disable, sorted.
    pub checks: Vec<ComposeSecurityCheck>,
    /// The machine whose policy pins them.
    pub node: String,
}

fn display_checks(checks: &[ComposeSecurityCheck]) -> String {
    checks
        .iter()
        .map(|check| format!("`{}`", check.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

impl From<PinnedComposeException> for Problem {
    fn from(error: PinnedComposeException) -> Self {
        let checks: Vec<serde_json::Value> = error
            .checks
            .iter()
            .map(|check| serde_json::Value::from(check.as_str()))
            .collect();
        problemdetails::new(http::StatusCode::BAD_REQUEST)
            .with_type(PINNED_COMPOSE_EXCEPTION_PROBLEM_TYPE)
            .with_title("Compose check pinned by host policy")
            .with_detail(error.to_string())
            .with_value("code", PINNED_COMPOSE_EXCEPTION_CODE)
            .with_value("checks", checks)
            .with_value("node", error.node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_denial_is_a_403_naming_the_capability_and_the_node() {
        let problem: Problem = HostPolicyDenied {
            capability: HostCapability::ContainerExec,
            node: "worker-1".to_string(),
        }
        .into();
        assert_eq!(problem.status_code, http::StatusCode::FORBIDDEN);
        assert_eq!(problem.body["type"], HOST_POLICY_DENIED_PROBLEM_TYPE);
        assert_eq!(problem.body["code"], "host_policy_denied");
        assert_eq!(problem.body["capability"], "container_exec");
        assert_eq!(problem.body["node"], "worker-1");
        let detail = problem.body["detail"].as_str().unwrap();
        assert!(detail.contains("worker-1"), "{detail}");
        assert!(detail.contains("container_exec"), "{detail}");
        assert!(detail.contains("restart Temps"), "{detail}");
    }

    #[test]
    fn a_denial_survives_the_trip_from_a_worker_to_the_control_plane() {
        let denied = HostPolicyDenied {
            capability: HostCapability::ContainerExec,
            node: "worker-1".to_string(),
        };
        let wire = serde_json::to_value(HostPolicyDenialBody::from(&denied)).unwrap();
        let back: HostPolicyDenialBody = serde_json::from_value(wire).unwrap();
        assert_eq!(back.into_denied(), Some(denied.clone()));
        // The same in the header, including a name outside ASCII.
        let named = HostPolicyDenied {
            node: "trabajador-ñ".to_string(),
            ..denied.clone()
        };
        let mut headers = http::HeaderMap::new();
        assert_eq!(HostPolicyDenialBody::from_headers(&headers), None);
        headers.insert(
            HOST_POLICY_DENIED_HEADER,
            HostPolicyDenialBody::from(&named).header_value().unwrap(),
        );
        assert_eq!(
            HostPolicyDenialBody::from_headers(&headers)
                .unwrap()
                .into_denied(),
            Some(named)
        );
        // A capability from a newer worker is not guessed at.
        assert_eq!(
            HostPolicyDenialBody {
                capability: "something_newer".into(),
                node: "worker-1".into()
            }
            .into_denied(),
            None
        );
    }

    #[test]
    fn a_pinned_exception_is_a_400_naming_each_check() {
        let problem: Problem = PinnedComposeException {
            checks: vec![
                ComposeSecurityCheck::Privileged,
                ComposeSecurityCheck::DockerSocket,
            ],
            node: "control-plane".to_string(),
        }
        .into();
        assert_eq!(problem.status_code, http::StatusCode::BAD_REQUEST);
        assert_eq!(problem.body["code"], PINNED_COMPOSE_EXCEPTION_CODE);
        assert_eq!(
            problem.body["checks"],
            serde_json::json!(["privileged", "docker_socket"])
        );
        let detail = problem.body["detail"].as_str().unwrap();
        assert!(detail.contains("`privileged`"), "{detail}");
        assert!(detail.contains("`docker_socket`"), "{detail}");
        assert!(detail.contains("control-plane"), "{detail}");
    }
}
