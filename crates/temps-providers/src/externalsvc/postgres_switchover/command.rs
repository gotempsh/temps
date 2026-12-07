// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How a command Temps sends to a cluster member or its monitor failed, by
//! what it may have done. A switchover's next step depends on it: a fence
//! that never ran leaves nothing to undo, a fence whose answer was lost may
//! still be applying (and an undo racing it could be overtaken by it), and a
//! promotion whose answer was lost may have committed.

use std::time::Duration;

/// How long the failover monitor may run one `perform_promotion` statement
/// (its `statement_timeout`, set on every promotion call). Once this has
/// passed since a promotion call was abandoned, the statement has ended, so
/// what the monitor shows is final.
pub const MONITOR_STATEMENT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long after a promotion call was sent, or abandoned, it may still
/// commit: the monitor's statement timeout and a margin for the call to
/// reach it. A monitor read that began before then may show the cluster as
/// it was before the promotion committed.
pub const PROMOTION_OUTCOME_SETTLES: Duration =
    Duration::from_secs(MONITOR_STATEMENT_TIMEOUT.as_secs() + 5);

/// A command to a member (a script) or the monitor that did not answer with
/// a result, by what it may have done.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    /// It never reached the member or the monitor (no connection, no exec,
    /// a node agent busy with other work): nothing changed.
    #[error("{command} never ran: {reason}")]
    NotStarted { command: String, reason: String },
    /// The monitor ran it and answered with an error, rolling it back:
    /// nothing changed.
    #[error("{command} was refused: {reason}")]
    Refused { command: String, reason: String },
    /// It was sent, but its answer was lost or late: it may have taken
    /// effect, or may still.
    #[error("{command} may have taken effect, but its answer was lost: {reason}")]
    OutcomeUnknown { command: String, reason: String },
}

impl CommandError {
    /// Whether the command certainly changed nothing.
    pub fn changed_nothing(&self) -> bool {
        matches!(self, Self::NotStarted { .. } | Self::Refused { .. })
    }
}

/// A script run in a cluster member that did not give a result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MemberScriptError {
    /// It did not answer ([`CommandError`] says whether it may have run).
    #[error("{what} on '{member}': {source}")]
    Command {
        what: String,
        member: String,
        #[source]
        source: CommandError,
    },
    /// It ran and exited non-zero: it stopped part way.
    #[error("{what} on '{member}' exited with {exit_code}: {detail}")]
    Exited {
        what: String,
        member: String,
        exit_code: i64,
        detail: String,
    },
    /// It exited 0 but printed no result Temps could read.
    #[error("{what} on '{member}' gave no result Temps could read: {reason}")]
    Unparsed {
        what: String,
        member: String,
        reason: String,
    },
}

impl MemberScriptError {
    /// Whether the script certainly never ran.
    pub fn changed_nothing(&self) -> bool {
        matches!(self, Self::Command { source, .. } if source.changed_nothing())
    }

    /// Whether the script may still be running or its effect unknown: its
    /// answer was lost or late.
    pub fn outcome_unknown(&self) -> bool {
        matches!(
            self,
            Self::Command {
                source: CommandError::OutcomeUnknown { .. },
                ..
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_command_that_never_ran_or_was_refused_changed_nothing() {
        let error = |source: CommandError| MemberScriptError::Command {
            what: "the fence".to_string(),
            member: "pg-1".to_string(),
            source,
        };
        let not_started = error(CommandError::NotStarted {
            command: "exec".to_string(),
            reason: "node busy".to_string(),
        });
        assert!(not_started.changed_nothing() && !not_started.outcome_unknown());
        let lost = error(CommandError::OutcomeUnknown {
            command: "exec".to_string(),
            reason: "no answer within 15s".to_string(),
        });
        assert!(!lost.changed_nothing() && lost.outcome_unknown());
        let exited = MemberScriptError::Exited {
            what: "the fence".to_string(),
            member: "pg-1".to_string(),
            exit_code: 6,
            detail: "sessions had not exited".to_string(),
        };
        assert!(!exited.changed_nothing() && !exited.outcome_unknown());
        assert_eq!(
            exited.to_string(),
            "the fence on 'pg-1' exited with 6: sessions had not exited"
        );
    }
}
