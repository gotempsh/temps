// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A worker's effective denials as it advertises them in its heartbeat
//! `capacity` (ADR-135 §6).
//!
//! The advertisement is information for the control plane's views, never a
//! source of enforcement: the worker enforces its own file, and nothing the
//! control plane reads here can grant anything. A node that advertises
//! nothing (an older agent) is reported as such, not as unrestricted.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::policy::{HostCapability, HostPolicy};

/// Key under a node's agent-reported `capacity` JSON that carries its host
/// policy. Agent-derived and replaced on every heartbeat, like the Docker
/// socket grant next to it (`temps_core::docker_socket_grant::NODE_CAPACITY_KEY`).
pub const NODE_CAPACITY_KEY: &str = "host_policy";

/// Key under the same `capacity` JSON for the advertisement last written to
/// the audit log (ADR-135 §9). The control plane owns it: a value a worker
/// sends is discarded, and the stored one outlives every heartbeat until
/// [`HostPolicyAdvertisement`] is recorded again. Changes are measured from
/// it, so one whose audit row could not be written is found again by the
/// next heartbeat instead of being lost.
pub const NODE_RECORDED_CAPACITY_KEY: &str = "host_policy_recorded";

/// Key under the same `capacity` JSON for an advertisement whose audit row
/// is being written, or was written without
/// [`NODE_RECORDED_CAPACITY_KEY`] following it. Stored before the row and
/// removed when the recorded one catches up, so while it is there the audit
/// log may end with it rather than with the recorded one: a node that goes
/// back to the recorded policy meanwhile is still a change to record. The
/// control plane owns it like the recorded one.
pub const NODE_RECORDING_CAPACITY_KEY: &str = "host_policy_recording";

/// What one machine's host policy denies, in catalog names.
///
/// Both lists are required when one is read: an advertisement missing either
/// is not one that denies nothing, it is one that was not reported. Read as
/// empty, it would show the machine as unrestricted and record the removal
/// of every denial in the audit log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPolicyAdvertisement {
    /// Capabilities the machine refuses, in catalog order.
    pub denied_capabilities: Vec<String>,
    /// Compose checks a project can never disable there: check names, or
    /// `["all"]`.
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
    /// it reported cannot be read in full: a list missing, or not a list of
    /// names.
    pub fn from_capacity(capacity: &serde_json::Value) -> Option<Self> {
        Self::read(capacity, NODE_CAPACITY_KEY)
    }

    /// The advertisement last recorded in the audit log for the node with
    /// this stored `capacity`, or `None` when none ever was.
    pub fn recorded_in_capacity(capacity: &serde_json::Value) -> Option<Self> {
        Self::read(capacity, NODE_RECORDED_CAPACITY_KEY)
    }

    /// The advertisement whose audit row may have been written without
    /// being marked as recorded, or `None` when the recorded one is the last.
    pub fn recording_in_capacity(capacity: &serde_json::Value) -> Option<Self> {
        Self::read(capacity, NODE_RECORDING_CAPACITY_KEY)
    }

    fn read(capacity: &serde_json::Value, key: &str) -> Option<Self> {
        Self::from_reported(capacity.get(key)?)
    }

    /// The advertisement itself, as it sits under [`NODE_CAPACITY_KEY`], for
    /// a reader that selected only that part of the `capacity`. `None` on
    /// the same terms as [`Self::from_capacity`].
    pub fn from_reported(advertisement: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(advertisement.clone()).ok()
    }

    /// Keep the recorded advertisement of the `stored` capacity, and the one
    /// being recorded, in the capacity a heartbeat is about to replace it
    /// with. Whatever the worker put under those keys is dropped.
    pub fn carry_recorded(capacity: &mut serde_json::Value, stored: &serde_json::Value) {
        let Some(fields) = capacity.as_object_mut() else {
            return;
        };
        for key in [NODE_RECORDED_CAPACITY_KEY, NODE_RECORDING_CAPACITY_KEY] {
            fields.remove(key);
            if let Some(kept) = stored.get(key) {
                fields.insert(key.to_string(), kept.clone());
            }
        }
    }

    /// What changed from `previous` to `self`, for the policy-changed audit
    /// event (ADR-135 §9). Every list is sorted. The names come from a
    /// heartbeat, so the lists are compared as sets, not pairwise.
    pub fn changes_since(&self, previous: &Self) -> HostPolicyDiff {
        fn added(now: &[String], before: &[String]) -> Vec<String> {
            let before: BTreeSet<&String> = before.iter().collect();
            let now: BTreeSet<&String> = now.iter().collect();
            now.difference(&before)
                .map(|name| (*name).clone())
                .collect()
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
        // Every check in effect, not only the one the file lists.
        assert_eq!(
            read.pinned_compose_checks,
            vec![
                "privileged",
                "provider",
                "build_privileged",
                "build_entitlements"
            ]
        );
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

    /// The names are heartbeat-supplied. Pairwise comparison of these lists
    /// is 10^10 string comparisons per direction, minutes of work; as sets it
    /// is instant, so a regression shows as a test timeout.
    #[test]
    fn long_heartbeat_supplied_lists_are_compared_as_sets() {
        let names: Vec<String> = (0..100_000).map(|n| format!("name-{n:06}")).collect();
        let before = HostPolicyAdvertisement {
            denied_capabilities: names.clone(),
            pinned_compose_checks: names.clone(),
        };
        let mut after = before.clone();
        after.denied_capabilities.reverse();
        assert!(after.changes_since(&before).is_empty());
        // Names this binary does not know are still reported, once each.
        after
            .denied_capabilities
            .extend(["newer".to_string(), "newer".to_string()]);
        assert_eq!(
            after.changes_since(&before).added_capabilities,
            vec!["newer"]
        );
    }

    #[test]
    fn the_recorded_advertisement_is_the_control_planes_not_the_workers() {
        let recorded = serde_json::json!({
            "denied_capabilities": ["container_exec"], "pinned_compose_checks": []
        });
        let stored = serde_json::json!({ (NODE_RECORDED_CAPACITY_KEY): recorded.clone() });
        // A heartbeat that says nothing keeps it; one that claims another is overruled.
        for mut beat in [
            serde_json::json!({ "cpu_cores": 4 }),
            serde_json::json!({ (NODE_RECORDED_CAPACITY_KEY): {
                "denied_capabilities": ["self_update"], "pinned_compose_checks": []
            } }),
        ] {
            HostPolicyAdvertisement::carry_recorded(&mut beat, &stored);
            assert_eq!(beat[NODE_RECORDED_CAPACITY_KEY], recorded);
        }
        // Nothing recorded yet: a worker cannot invent it.
        let mut beat = serde_json::json!({
            (NODE_RECORDED_CAPACITY_KEY): recorded.clone(),
            (NODE_RECORDING_CAPACITY_KEY): recorded.clone(),
        });
        HostPolicyAdvertisement::carry_recorded(&mut beat, &serde_json::json!({}));
        assert_eq!(HostPolicyAdvertisement::recorded_in_capacity(&beat), None);
        assert_eq!(HostPolicyAdvertisement::recording_in_capacity(&beat), None);

        // The one being recorded is kept the same way.
        let stored = serde_json::json!({ (NODE_RECORDING_CAPACITY_KEY): recorded.clone() });
        let mut beat = serde_json::json!({ "cpu_cores": 4 });
        HostPolicyAdvertisement::carry_recorded(&mut beat, &stored);
        assert_eq!(beat[NODE_RECORDING_CAPACITY_KEY], recorded);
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

    /// Regression: `{}` and an advertisement with one list were read as
    /// "denies nothing", which showed the worker as unrestricted and audited
    /// the removal of everything it denied.
    #[test]
    fn an_incomplete_advertisement_is_not_reported_not_unrestricted() {
        for incomplete in [
            serde_json::json!({}),
            serde_json::json!({ "denied_capabilities": ["container_exec"] }),
            serde_json::json!({ "pinned_compose_checks": ["all"] }),
            serde_json::json!({ "denied_capabilities": null, "pinned_compose_checks": [] }),
            serde_json::json!({ "denied_capabilities": "container_exec", "pinned_compose_checks": [] }),
            serde_json::json!(null),
            serde_json::json!([]),
        ] {
            let capacity = serde_json::json!({ (NODE_CAPACITY_KEY): incomplete.clone() });
            assert_eq!(
                HostPolicyAdvertisement::from_capacity(&capacity),
                None,
                "{incomplete}"
            );
        }
        // Both lists, empty: a machine that denies nothing, and says so.
        let complete = serde_json::json!({ (NODE_CAPACITY_KEY): {
            "denied_capabilities": [], "pinned_compose_checks": []
        } });
        assert_eq!(
            HostPolicyAdvertisement::from_capacity(&complete),
            Some(HostPolicyAdvertisement::default())
        );
    }
}
