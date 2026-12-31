// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The answer to a settings write that a plugin did not allow.
//!
//! The guard itself is `temps_config::settings_guard`. The refusal lives here
//! so that crates which cannot depend on `temps-config` can carry it in their
//! own errors, and every endpoint gives the same response.

use std::time::Duration;

use axum::http::StatusCode;
use thiserror::Error;

use crate::problemdetails::{self, Problem};

/// Why a settings write was not stored.
#[derive(Error, Debug)]
pub enum SettingsWriteRefusal {
    #[error("The change to the settings was refused: {reason}")]
    Refused { reason: String },

    /// The source is not in the message: errors that carry a refusal are shown
    /// to API clients as text, and the source is a plugin's own error. Whoever
    /// makes this value logs it.
    #[error("The settings were not changed, because the check that has to allow it failed")]
    CheckFailed {
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error(
        "The settings were not changed, because the check that has to allow it did not answer \
         within {} seconds",
        .after.as_secs()
    )]
    CheckTimedOut { after: Duration },
}

impl SettingsWriteRefusal {
    /// The API response for this refusal, the same from every endpoint that
    /// stores settings.
    pub fn to_problem(&self) -> Problem {
        match self {
            Self::Refused { reason } => problemdetails::new(StatusCode::CONFLICT)
                .with_type("https://temps.sh/probs/settings-change-refused")
                .with_title("Settings Change Refused")
                .with_detail(reason.clone()),
            Self::CheckFailed { .. } | Self::CheckTimedOut { .. } => {
                problemdetails::new(StatusCode::SERVICE_UNAVAILABLE)
                    .with_type("https://temps.sh/probs/settings-check-unavailable")
                    .with_title("Settings Not Changed")
                    .with_detail(
                        "The check that has to allow this settings change could not be completed, \
                         so the change was not made. Try again, and see the server logs if it keeps \
                         failing.",
                    )
            }
        }
    }
}

impl From<SettingsWriteRefusal> for Problem {
    fn from(refusal: SettingsWriteRefusal) -> Self {
        refusal.to_problem()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_shows_its_reason() {
        let problem = SettingsWriteRefusal::Refused {
            reason: "Sessions may last at most 12 hours.".to_string(),
        }
        .to_problem();
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(
            problem.body["detail"],
            "Sessions may last at most 12 hours."
        );
    }

    #[test]
    fn a_check_that_did_not_finish_does_not_show_its_error() {
        for refusal in [
            SettingsWriteRefusal::CheckFailed {
                source: "connection to 10.0.0.1 lost".into(),
            },
            SettingsWriteRefusal::CheckTimedOut {
                after: Duration::from_secs(10),
            },
        ] {
            // Some callers show the message itself, inside an error of theirs.
            let message = refusal.to_string();
            assert!(!message.contains("10.0.0.1"), "{message}");
            let problem = refusal.to_problem();
            assert_eq!(problem.status_code, StatusCode::SERVICE_UNAVAILABLE);
            let detail = problem.body["detail"].to_string();
            assert!(detail.contains("the change was not made"), "{detail}");
            assert!(!detail.contains("10.0.0.1"), "{detail}");
        }
    }
}
