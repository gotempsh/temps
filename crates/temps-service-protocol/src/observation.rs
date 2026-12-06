// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Ordering what a node agent saw of its containers' overlay addresses.
//!
//! The control plane learns a container's address from several places: the
//! agent's heartbeat report, its answer to a status call, and its answer to
//! a create. They reach the control plane in no reliable order: a heartbeat
//! is retried with the body it was first built with, and waits in a queue
//! before it is followed. So no receipt time says which one saw the
//! container last, and no clock is compared across machines.
//!
//! Every such observation carries an [`ObservationStamp`] instead: the agent
//! process's `boot` (a random identifier chosen when it starts) and a
//! counter `seq` that process increments for each observation it makes. Two
//! stamps of one process are ordered by `seq`. Stamps of different
//! processes are not comparable; the stamp from the other process wins, as
//! only the running process can answer a status or create call (a report
//! from a process that has since restarted can only be a heartbeat already
//! in flight, and the next report corrects it).

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// When, in the reporting agent process's own order, an overlay address
/// was observed. See the [module documentation](self).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
pub struct ObservationStamp {
    /// The agent process that observed it, chosen at random when it starts.
    pub boot: String,
    /// The observation's place among that process's observations.
    pub seq: u64,
}

impl ObservationStamp {
    /// Whether an observation stamped `self` may replace what was observed
    /// at `stored`: nothing stamped, another process, or the same process no
    /// earlier (the same observation again replaces nothing it did not set).
    pub fn may_replace(&self, stored: Option<&ObservationStamp>) -> bool {
        stored.is_none_or(|stored| self.boot != stored.boot || self.seq >= stored.seq)
    }

    /// Whether `self` is a later observation than `other`: another process,
    /// or the same process later. A resent observation is not.
    pub fn is_newer_than(&self, other: &ObservationStamp) -> bool {
        self.boot != other.boot || self.seq > other.seq
    }

    /// The stamp as one string, `<boot>/<seq>`, to store beside an address.
    pub fn to_parameter(&self) -> String {
        format!("{}/{}", self.boot, self.seq)
    }

    /// A stamp stored by [`Self::to_parameter`]; `None` for anything else.
    pub fn from_parameter(value: &str) -> Option<Self> {
        let (boot, seq) = value.trim().rsplit_once('/')?;
        if boot.is_empty() {
            return None;
        }
        Some(Self {
            boot: boot.to_string(),
            seq: seq.parse().ok()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(boot: &str, seq: u64) -> ObservationStamp {
        ObservationStamp {
            boot: boot.to_string(),
            seq,
        }
    }

    #[test]
    fn one_process_orders_its_observations_by_sequence() {
        let earlier = stamp("a", 4);
        let later = stamp("a", 7);
        assert!(later.may_replace(Some(&earlier)));
        assert!(!earlier.may_replace(Some(&later)));
        assert!(later.is_newer_than(&earlier));
        assert!(!earlier.is_newer_than(&later));
        // The same observation resent replaces nothing newer, and is not new.
        assert!(later.may_replace(Some(&later)));
        assert!(!later.is_newer_than(&later));
        assert!(earlier.may_replace(None));
    }

    /// No clock is compared: another process's stamp wins whatever its
    /// sequence, as a restarted agent starts counting again.
    #[test]
    fn another_process_wins_whatever_its_sequence() {
        let before_restart = stamp("a", 900);
        let after_restart = stamp("b", 1);
        assert!(after_restart.may_replace(Some(&before_restart)));
        assert!(after_restart.is_newer_than(&before_restart));
    }

    #[test]
    fn the_parameter_form_round_trips_and_rejects_anything_else() {
        let s = stamp("4f6c1a2e-0000-4000-8000-000000000001", 42);
        assert_eq!(ObservationStamp::from_parameter(&s.to_parameter()), Some(s));
        for bad in ["", "42", "/42", "a/", "a/x", "a/-1"] {
            assert_eq!(ObservationStamp::from_parameter(bad), None, "{bad:?}");
        }
    }
}
