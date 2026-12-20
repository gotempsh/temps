// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A worker's effective denials as it advertises them in its heartbeat
//! `capacity` (ADR-133 §6).
//!
//! The advertisement is information for the control plane's views, never a
//! source of enforcement: the worker enforces its own file, and nothing the
//! control plane reads here can grant anything. A node that advertises
//! nothing (an older agent) is reported as such, not as unrestricted.

use serde::{Deserialize, Serialize};

use crate::policy::{HostCapability, HostPolicy};

/// Key under a node's agent-reported `capacity` JSON that carries its host
/// policy. Agent-derived and replaced on every heartbeat, like the Docker
/// socket grant next to it (`temps_core::docker_socket_grant::NODE_CAPACITY_KEY`).
pub const NODE_CAPACITY_KEY: &str = "host_policy";

/// What one machine's host policy denies, in catalog names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPolicyAdvertisement {
    /// Capabilities the machine refuses, in catalog order.
    #[serde(default)]
    pub denied_capabilities: Vec<String>,
    /// Compose checks a project can never disable there: check names, or
    /// `["all"]`.
    #[serde(default)]
    pub pinned_compose_checks: Vec<String>,
}

impl HostPolicyAdvertisement {
    /// The advertisement of a loaded policy.
    pub fn of(policy: &HostPolicy) -> Self {
        Self {
            denied_capabilities: policy
                .denied_capabilities()
                .map(|capability| capability.as_str().to_string())
                .collect(),
            pinned_compose_checks: policy.compose_pins().names(),
        }
    }

    /// Put the advertisement into a heartbeat's `capacity` object. A
    /// `capacity` that is not an object is left alone.
    pub fn write_to(&self, capacity: &mut serde_json::Value) {
        if let (Some(fields), Ok(value)) = (capacity.as_object_mut(), serde_json::to_value(self)) {
            fields.insert(NODE_CAPACITY_KEY.to_string(), value);
        }
    }

    /// The advertisement in a stored `capacity`, or `None` when the node
    /// never reported one (an agent older than the host policy file) or what
    /// it reported cannot be read.
    pub fn from_capacity(capacity: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(capacity.get(NODE_CAPACITY_KEY)?.clone()).ok()
    }

    /// What changed from `previous` to `self`, for the policy-changed audit
    /// event (ADR-133 §9). Every list is sorted.
    pub fn changes_since(&self, previous: &Self) -> HostPolicyDiff {
        fn added(now: &[String], before: &[String]) -> Vec<String> {
            let mut out: Vec<String> = now
                .iter()
                .filter(|name| !before.contains(name))
                .cloned()
                .collect();
            out.sort();
            out.dedup();
            out
        }
        HostPolicyDiff {
            added_capabilities: added(&self.denied_capabilities, &previous.denied_capabilities),
            removed_capabilities: added(&previous.denied_capabilities, &self.denied_capabilities),
            added_compose_pins: added(&self.pinned_compose_checks, &previous.pinned_compose_checks),
            removed_compose_pins: added(
                &previous.pinned_compose_checks,
                &self.pinned_compose_checks,
            ),
        }
    }

    /// Whether the advertisement says the node denies `capability`.
    pub fn denies(&self, capability: HostCapability) -> bool {
        self.denied_capabilities
            .iter()
            .any(|name| name == capability.as_str())
    }
}

/// How one machine's host policy changed between two observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPolicyDiff {
    pub added_capabilities: Vec<String>,
    pub removed_capabilities: Vec<String>,
    pub added_compose_pins: Vec<String>,
    pub removed_compose_pins: Vec<String>,
}

impl HostPolicyDiff {
    /// Whether nothing changed.
    pub fn is_empty(&self) -> bool {
        self.added_capabilities.is_empty()
            && self.removed_capabilities.is_empty()
            && self.added_compose_pins.is_empty()
            && self.removed_compose_pins.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::ComposePins;
    use temps_entities::compose_security::ComposeSecurityCheck;

    #[test]
    fn a_policy_round_trips_through_a_heartbeat_capacity() {
        let policy = HostPolicy::from_denials(
            [HostCapability::ContainerExec],
            ComposePins::Checks([ComposeSecurityCheck::Privileged].into_iter().collect()),
        );
        let mut capacity = serde_json::json!({ "cpu_cores": 4 });
        HostPolicyAdvertisement::of(&policy).write_to(&mut capacity);
        // The rest of the capacity is untouched.
        assert_eq!(capacity["cpu_cores"], 4);
        let read = HostPolicyAdvertisement::from_capacity(&capacity).unwrap();
        assert_eq!(read.denied_capabilities, vec!["container_exec"]);
        assert_eq!(read.pinned_compose_checks, vec!["privileged"]);
        assert!(read.denies(HostCapability::ContainerExec));
        assert!(!read.denies(HostCapability::SelfUpdate));
    }

    #[test]
    fn the_changes_name_what_was_added_and_removed() {
        let before = HostPolicyAdvertisement {
            denied_capabilities: vec!["container_exec".into()],
            pinned_compose_checks: vec!["privileged".into(), "devices".into()],
        };
        let after = HostPolicyAdvertisement {
            denied_capabilities: vec!["self_update".into(), "container_exec".into()],
            pinned_compose_checks: vec!["privileged".into()],
        };
        let diff = after.changes_since(&before);
        assert_eq!(diff.added_capabilities, vec!["self_update"]);
        assert!(diff.removed_capabilities.is_empty());
        assert!(diff.added_compose_pins.is_empty());
        assert_eq!(diff.removed_compose_pins, vec!["devices"]);
        assert!(!diff.is_empty());
        assert!(after.changes_since(&after).is_empty());
    }

    #[test]
    fn a_node_that_reported_nothing_is_unknown_not_unrestricted() {
        assert_eq!(
            HostPolicyAdvertisement::from_capacity(&serde_json::json!({ "cpu_cores": 4 })),
            None
        );
        // A worker with no file advertises an empty policy, which is known.
        let mut capacity = serde_json::json!({});
        HostPolicyAdvertisement::of(&HostPolicy::unrestricted()).write_to(&mut capacity);
        assert_eq!(
            HostPolicyAdvertisement::from_capacity(&capacity),
            Some(HostPolicyAdvertisement::default())
        );
    }
}
