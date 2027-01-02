// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How a change got past its second-person gate, for the write to confirm
//! (ADR-136 D5).
//!
//! A gate decides before the change is written, on rows it read without a
//! lock. Both of its answers can be out of date by the time the change
//! commits. An approved change was held against a state of its target that
//! may have changed since: an administrator who disables an identity
//! provider in an incident would see the approved change enable it again. A
//! change nobody was asked about, because approvals were off, may commit
//! after they were turned on.
//!
//! So a gate does not answer "go ahead": it returns a [`Clearance`], and the
//! write confirms it in its own transaction once it holds its locks, through
//! `temps_entities::approval_settings::confirm`. The type is `must_use`: a
//! gate whose answer reaches no write does not compile without a warning,
//! which the workspace denies.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::problemdetails::Problem;
use crate::{ApprovalRun, ApprovedChange};

/// What a second-person gate leaves for the write to confirm.
#[must_use = "the write confirms this in its own transaction; see temps_core::clearance"]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clearance {
    /// There is nobody to ask about this change, with approvals on or off:
    /// Temps makes it itself, an operator makes it from the host, or it does
    /// not change what the gate protects.
    Settled,
    /// Nobody was asked, because approvals were off when the gate looked.
    NotAsked { action: &'static str },
    /// A second person approved it, against `held_state` when the request
    /// recorded one.
    Approved {
        request_id: i32,
        action: String,
        held_state: Option<String>,
        /// Started by the write, unless its time is over.
        run: ApprovalRun,
    },
}

/// Why a change that passed its gate was refused where it is written.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClearanceRefused {
    /// Running the approved body now would write back what it held over what
    /// changed since.
    #[error(
        "Approval request {request_id} ({action}) was held against a state of its target that \
         has changed since; nothing was applied. Make the change again so it can be approved as \
         it stands now"
    )]
    Stale { request_id: i32, action: String },
    /// The request has been recorded as interrupted, and its target may have
    /// been checked since.
    #[error(
        "Approval request {request_id} ({action}) ran out of time before the change was made; \
         nothing was applied. Make the change again so it can be approved again"
    )]
    RunEnded { request_id: i32, action: String },
    #[error(
        "'{action}' needs a second person's approval since the request was checked: approvals \
         were turned on. Nothing was applied; send the request again"
    )]
    NowRequired { action: String },
}

impl Clearance {
    /// The clearance of an approved change.
    pub fn approved(approved: &ApprovedChange) -> Self {
        Self::Approved {
            request_id: approved.request_id(),
            action: approved.action().to_string(),
            held_state: approved.precondition().map(str::to_string),
            run: approved.run().clone(),
        }
    }

    /// The action nobody was asked about, when nobody was.
    pub fn not_asked(&self) -> Option<&'static str> {
        match self {
            Self::NotAsked { action } => Some(action),
            Self::Settled | Self::Approved { .. } => None,
        }
    }

    /// This clearance for a deployment made later from a queue, to be built
    /// from the project fingerprint `built_from`.
    pub fn queued(&self, built_from: impl FnOnce() -> String) -> QueuedClearance {
        match self {
            Self::Settled => QueuedClearance::Settled,
            Self::NotAsked { .. } => QueuedClearance::NotAsked,
            Self::Approved { request_id, .. } => QueuedClearance::Approved {
                request_id: *request_id,
                built_from: built_from(),
            },
        }
    }

    /// For the write: [`Self::still_current`], and then [`Self::start`]. A
    /// write calls `confirm`, which also covers the other half.
    pub fn ensure_current(&self, now: impl FnOnce() -> String) -> Result<(), ClearanceRefused> {
        self.still_current(now)?;
        self.start()
    }

    /// The write of an approved change is about to be made. Refused when the
    /// time its approval had is over; from here on the approval waits for it
    /// (see [`ApprovalRun`]). A later step of the same change may ask again.
    ///
    /// Called once nothing is left to wait for: right before a commit
    /// (`temps_entities::approval_settings::commit_cleared`), or before
    /// something a rollback does not undo. Started any earlier, a change that
    /// only waits for a lock could no longer be stopped.
    pub fn start(&self) -> Result<(), ClearanceRefused> {
        self.refuse_unless(ApprovalRun::start)
    }

    /// Refuse an approved change whose time is over. Starts nothing.
    pub fn in_time(&self) -> Result<(), ClearanceRefused> {
        self.refuse_unless(|run| !run.has_ended())
    }

    /// Whether this is an approved change whose write has not started, so that
    /// it is stopped when its time is over.
    pub fn can_be_stopped(&self) -> bool {
        matches!(self, Self::Approved { run, .. } if !run.has_started())
    }

    fn refuse_unless(
        &self,
        allowed: impl FnOnce(&ApprovalRun) -> bool,
    ) -> Result<(), ClearanceRefused> {
        match self {
            Self::Approved {
                request_id,
                action,
                run,
                ..
            } if !allowed(run) => Err(ClearanceRefused::RunEnded {
                request_id: *request_id,
                action: action.clone(),
            }),
            Self::Approved { .. } | Self::NotAsked { .. } | Self::Settled => Ok(()),
        }
    }

    /// Refuse an approved change whose time is over, or whose target is no
    /// longer what the approver read about. `now` builds the fingerprint the
    /// request was held with; it is only called when there is one to compare.
    /// Starts nothing, so it is for a look before the write.
    pub fn still_current(&self, now: impl FnOnce() -> String) -> Result<(), ClearanceRefused> {
        self.in_time()?;
        match self {
            Self::Approved {
                request_id,
                action,
                held_state: Some(held),
                ..
            } if *held != now() => Err(ClearanceRefused::Stale {
                request_id: *request_id,
                action: action.clone(),
            }),
            Self::Approved { .. } | Self::NotAsked { .. } | Self::Settled => Ok(()),
        }
    }
}

impl From<ClearanceRefused> for Problem {
    fn from(refused: ClearanceRefused) -> Self {
        let detail = refused.to_string();
        let (title, code, action) = match refused {
            ClearanceRefused::Stale { request_id, action } => {
                tracing::warn!(
                    request_id,
                    action = %action,
                    "An approved change was refused: its target changed after it was held"
                );
                (
                    "Approved Change Is Out Of Date",
                    "APPROVED_CHANGE_STALE",
                    action,
                )
            }
            ClearanceRefused::RunEnded { request_id, action } => {
                tracing::warn!(
                    request_id,
                    action = %action,
                    "An approved change was refused: its approval had run out of time"
                );
                ("Approval Ran Out Of Time", "APPROVAL_RUN_ENDED", action)
            }
            ClearanceRefused::NowRequired { action } => {
                tracing::warn!(
                    action = %action,
                    "A change was refused: approvals were turned on after it was checked"
                );
                ("Approval Now Required", "APPROVAL_NOW_REQUIRED", action)
            }
        };
        crate::error_builder::conflict()
            .title(title)
            .detail(detail)
            .value("error_code", code)
            .value("action", action)
            .build()
    }
}

/// [`Clearance`] of a deployment that waits in the queue, where it travels
/// with the job: the deployment is written by the consumer, which confirms
/// it there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueuedClearance {
    /// Nobody deploys by hand: a push, a preview, a recovery, or a job queued
    /// before this field existed.
    #[default]
    Settled,
    /// Nobody was asked: the environment was not protected, or approvals were
    /// off, when the request was checked.
    NotAsked,
    /// A second person approved it, to be built from this state of the
    /// project (`projects::Model::built_from`).
    Approved { request_id: i32, built_from: String },
}

impl QueuedClearance {
    /// Refuse an approved deployment of a project whose source or build
    /// settings are no longer the ones that were approved.
    pub fn ensure_built_from(&self, now: impl FnOnce() -> String) -> Result<(), ClearanceRefused> {
        match self {
            Self::Approved {
                request_id,
                built_from,
            } if *built_from != now() => Err(ClearanceRefused::Stale {
                request_id: *request_id,
                action: "deploy_to_protected_environment".to_string(),
            }),
            Self::Approved { .. } | Self::NotAsked | Self::Settled => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_approved_change_is_compared_and_only_with_what_it_was_held_against() {
        let approved = ApprovedChange::new(41, "update_oidc_provider");
        for clearance in [
            Clearance::Settled,
            Clearance::NotAsked {
                action: "update_oidc_provider",
            },
            // Recorded without a state: nothing to compare.
            Clearance::approved(&approved),
        ] {
            assert_eq!(
                clearance.ensure_current(|| panic!("nothing to compare")),
                Ok(())
            );
            assert!(!clearance.can_be_stopped(), "{clearance:?}");
        }

        let approved = approved.with_precondition(Some("before".to_string()));
        let clearance = Clearance::approved(&approved);
        assert_eq!(clearance.ensure_current(|| "before".to_string()), Ok(()));
        assert_eq!(
            clearance.ensure_current(|| "after".to_string()),
            Err(ClearanceRefused::Stale {
                request_id: 41,
                action: "update_oidc_provider".to_string(),
            })
        );
    }

    /// Its request is recorded as interrupted by then, with or without a state
    /// to compare.
    #[test]
    fn an_approved_change_is_refused_once_its_approval_stopped_waiting() {
        for held in [None, Some("before".to_string())] {
            let approved = ApprovedChange::new(41, "update_oidc_provider").with_precondition(held);
            let clearance = Clearance::approved(&approved);
            // A look before the write does not start it.
            assert_eq!(clearance.still_current(|| "before".to_string()), Ok(()));
            assert_eq!(clearance.in_time(), Ok(()));
            assert!(clearance.can_be_stopped());

            assert!(approved.run().end(), "nothing was being written");
            for refused in [
                clearance.ensure_current(|| "before".to_string()),
                clearance.still_current(|| "before".to_string()),
                clearance.in_time(),
                clearance.start(),
            ] {
                assert_eq!(
                    refused,
                    Err(ClearanceRefused::RunEnded {
                        request_id: 41,
                        action: "update_oidc_provider".to_string(),
                    })
                );
            }
        }
    }

    #[test]
    fn a_change_that_started_in_time_is_not_stopped() {
        let approved = ApprovedChange::new(41, "update_oidc_provider")
            .with_precondition(Some("before".to_string()));
        let clearance = Clearance::approved(&approved);
        // Refused, so not started.
        assert!(clearance.ensure_current(|| "after".to_string()).is_err());
        assert!(!approved.run().has_ended());
        assert!(clearance.can_be_stopped());

        assert_eq!(clearance.ensure_current(|| "before".to_string()), Ok(()));
        assert!(!clearance.can_be_stopped());
        assert!(!approved.run().end(), "its write goes on");
        assert!(!approved.run().has_ended());
        // So does the next step of the same change.
        assert_eq!(clearance.start(), Ok(()));
    }

    /// Two runs in the same state are still two runs: one can end without the
    /// other. A run is the same as its copies in every state.
    #[test]
    fn a_clearance_equals_only_one_of_the_same_run() {
        let approved = ApprovedChange::new(41, "update_oidc_provider");
        let another = ApprovedChange::new(41, "update_oidc_provider");
        let clearance = Clearance::approved(&approved);
        assert_ne!(clearance, Clearance::approved(&another));
        approved.run().end();
        assert_eq!(clearance, Clearance::approved(&approved));
    }

    #[test]
    fn a_refusal_says_whether_to_ask_again_or_only_to_send_again() {
        for (refused, code) in [
            (
                ClearanceRefused::Stale {
                    request_id: 4,
                    action: "create_user".to_string(),
                },
                "APPROVED_CHANGE_STALE",
            ),
            (
                ClearanceRefused::RunEnded {
                    request_id: 4,
                    action: "create_user".to_string(),
                },
                "APPROVAL_RUN_ENDED",
            ),
            (
                ClearanceRefused::NowRequired {
                    action: "create_user".to_string(),
                },
                "APPROVAL_NOW_REQUIRED",
            ),
        ] {
            let problem = Problem::from(refused);
            assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
            assert_eq!(problem.body["error_code"], code);
            assert_eq!(problem.body["action"], "create_user");
        }
    }

    #[test]
    fn a_job_queued_before_the_field_existed_is_settled() {
        #[derive(Deserialize)]
        struct Job {
            #[serde(default)]
            clearance: QueuedClearance,
        }
        let job: Job = serde_json::from_str("{}").unwrap();
        assert_eq!(job.clearance, QueuedClearance::Settled);

        let approved = QueuedClearance::Approved {
            request_id: 9,
            built_from: "then".to_string(),
        };
        let stored = serde_json::to_string(&approved).unwrap();
        let read: QueuedClearance = serde_json::from_str(&stored).unwrap();
        assert_eq!(read, approved);
        assert!(read.ensure_built_from(|| "then".to_string()).is_ok());
        assert!(read.ensure_built_from(|| "now".to_string()).is_err());
        assert!(QueuedClearance::NotAsked
            .ensure_built_from(|| panic!("nothing to compare"))
            .is_ok());
    }
}
