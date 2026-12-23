// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The state of its target an approved change was held against, for the
//! write to compare with the row it locked.
//!
//! [`ApprovalGate::require`](super::ApprovalGate::require) compares it too,
//! but on a row it read without a lock. Another change can commit between
//! that and the write: an administrator who disables an identity provider in
//! an incident would see an approved change enable it again. So a service
//! that writes for the gate takes a [`HeldState`] and calls
//! [`HeldState::ensure`] once it holds the row.

use temps_core::problemdetails::Problem;
use temps_core::ApprovedChange;
use thiserror::Error;

/// What an approved change was held against. The default is a change that is
/// not an approved one, which has nothing to compare.
#[derive(Debug, Clone, Default)]
pub struct HeldState(Option<Held>);

#[derive(Debug, Clone)]
struct Held {
    request_id: i32,
    action: String,
    fingerprint: String,
}

/// An approved change whose target is no longer in the state it was held
/// against: running the approved body now would write back what it held over
/// what changed since.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "Approval request {request_id} ({action}) was held against a state of its target that has \
     changed since; nothing was applied. Make the change again so it can be approved as it \
     stands now"
)]
pub struct StaleApprovedChange {
    pub request_id: i32,
    pub action: String,
}

impl HeldState {
    /// `approved` is the handler's `Option<Extension<ApprovedChange>>`.
    pub fn of(approved: Option<&ApprovedChange>) -> Self {
        Self(approved.and_then(|approved| {
            Some(Held {
                request_id: approved.request_id(),
                action: approved.action().to_string(),
                fingerprint: approved.precondition()?.to_string(),
            })
        }))
    }

    /// Refuse when the target, read under the lock the write holds, is no
    /// longer what the approver read about. `now` builds the fingerprint the
    /// request was held with, and is only called for an approved change.
    pub fn ensure(&self, now: impl FnOnce() -> String) -> Result<(), StaleApprovedChange> {
        match &self.0 {
            Some(held) if held.fingerprint != now() => Err(StaleApprovedChange {
                request_id: held.request_id,
                action: held.action.clone(),
            }),
            Some(_) | None => Ok(()),
        }
    }
}

impl From<StaleApprovedChange> for Problem {
    fn from(stale: StaleApprovedChange) -> Self {
        tracing::warn!(
            request_id = stale.request_id,
            action = %stale.action,
            "An approved change was refused: its target changed after it was held"
        );
        temps_core::error_builder::conflict()
            .title("Approved Change Is Out Of Date")
            .detail(stale.to_string())
            .value("error_code", "APPROVED_CHANGE_STALE")
            .value("action", stale.action)
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_approved_change_is_compared_and_only_with_what_it_was_held_against() {
        let approved = ApprovedChange::new(41, "update_oidc_provider");
        for held in [
            HeldState::default(),
            HeldState::of(None),
            // Recorded without a state: nothing to compare.
            HeldState::of(Some(&approved)),
        ] {
            assert_eq!(held.ensure(|| panic!("nothing to compare")), Ok(()));
        }

        let approved = approved.with_precondition(Some("before".to_string()));
        let held = HeldState::of(Some(&approved));
        assert_eq!(held.ensure(|| "before".to_string()), Ok(()));
        assert_eq!(
            held.ensure(|| "after".to_string()),
            Err(StaleApprovedChange {
                request_id: 41,
                action: "update_oidc_provider".to_string(),
            })
        );
    }
}
