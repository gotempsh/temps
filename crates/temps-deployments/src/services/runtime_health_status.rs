// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which answers to an HTTP runtime probe are healthy.
//!
//! The node reports the status code it was answered with and this decides, so
//! what counts as healthy needs no agreement with the node: the assignment a
//! node is given is the same whatever the setting is. A node whose agent
//! predates status reporting only says whether the code was the one it was
//! told to compare with; what that does not settle is unknown, never healthy
//! or unhealthy by guess.

use temps_runtime_health::{HealthReason, HealthState, Observation};
use temps_uptime_probe::{spec::AcceptedStatuses, CheckConfigError};

/// The reason of a replica whose node cannot tell which code it answered.
pub(super) const AGENT_UPDATE_REQUIRED: &str = "agent_update_required";

/// The default when nothing is configured: any answer below 500. It is a
/// superset of what the deployment gate passes (2xx, 3xx, 404 and 405), so an
/// application that passed the gate is never unhealthy for its code alone.
#[derive(Clone, Debug, Default)]
pub(super) struct StatusPolicy {
    accepted: AcceptedStatuses,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Verdict {
    pub state: HealthState,
    /// Stored next to the state: a [`HealthReason`] or
    /// [`AGENT_UPDATE_REQUIRED`].
    pub reason: String,
    pub http_status: Option<u16>,
    /// "HTTP 401, accepted 2xx", when the code is why it is not healthy.
    pub detail: Option<String>,
}

impl StatusPolicy {
    pub fn parse(patterns: &[String]) -> Result<Self, CheckConfigError> {
        AcceptedStatuses::parse(patterns).map(|accepted| Self { accepted })
    }

    /// Canonical patterns; empty is the default.
    pub fn patterns(&self) -> Vec<String> {
        self.accepted.patterns()
    }

    pub fn describe(&self) -> String {
        self.accepted.describe()
    }

    /// The code accepted when it is the only one, however it is written.
    pub fn only_code(&self) -> Option<u16> {
        let mut accepted = (100..=599).filter(|code| self.accepted.accepts(*code));
        match (accepted.next(), accepted.next()) {
            (Some(code), None) => Some(code),
            _ => None,
        }
    }

    /// The code a node compares the answer with. Nodes only take a 2xx one:
    /// an accepted one if there is any, so that a node without status
    /// reporting can tell as much as possible.
    pub fn reference(&self) -> u16 {
        if self.accepted.accepts(200) {
            return 200;
        }
        (201..300)
            .find(|code| self.accepted.accepts(*code))
            .unwrap_or(200)
    }

    /// What an observation of an HTTP probe means. Only an answered probe is
    /// judged here; every other outcome stands as the node reported it.
    pub fn judge(&self, observation: &Observation) -> Verdict {
        let passed = match observation.reason {
            HealthReason::Passed => true,
            HealthReason::HttpStatusMismatch => false,
            HealthReason::Stabilizing
            | HealthReason::NotRunning
            | HealthReason::Restarted
            | HealthReason::RuntimeUnavailable
            | HealthReason::Unauthorized
            | HealthReason::IdentityMismatch
            | HealthReason::EndpointUnavailable
            | HealthReason::ConnectionFailed
            | HealthReason::ProbeTimeout
            | HealthReason::InvalidHttpResponse
            | HealthReason::LeaseExpired
            | HealthReason::Cancelled
            | HealthReason::Stale => return Verdict::reported(observation),
        };
        let reference = self.reference();
        match observation.http_status.or(passed.then_some(reference)) {
            Some(status) if self.accepted.accepts(status) => Verdict {
                state: HealthState::Healthy,
                reason: reason_text(HealthReason::Passed),
                http_status: Some(status),
                detail: None,
            },
            Some(status) => Verdict {
                state: HealthState::Unhealthy,
                reason: reason_text(HealthReason::HttpStatusMismatch),
                http_status: Some(status),
                detail: Some(format!("HTTP {status}, accepted {}", self.describe())),
            },
            // Not the one code accepted, so not accepted, whichever it was.
            None if self.only_code() == Some(reference) => Verdict {
                state: HealthState::Unhealthy,
                reason: reason_text(HealthReason::HttpStatusMismatch),
                http_status: None,
                detail: Some(format!("HTTP status other than {reference}")),
            },
            None => Verdict {
                state: HealthState::Unknown,
                reason: AGENT_UPDATE_REQUIRED.into(),
                http_status: None,
                detail: Some(format!(
                    "HTTP status other than {reference}; the worker's agent must be updated to \
                     report which (accepted {})",
                    self.describe()
                )),
            },
        }
    }
}

impl Verdict {
    /// The node's own verdict, for what its status code does not decide.
    pub fn reported(observation: &Observation) -> Self {
        Self {
            state: observation.state,
            reason: reason_text(observation.reason),
            http_status: observation.http_status,
            detail: None,
        }
    }
}

/// The stored text of a reason, as it is serialized.
fn reason_text(reason: HealthReason) -> String {
    match reason {
        HealthReason::Passed => "passed",
        HealthReason::Stabilizing => "stabilizing",
        HealthReason::NotRunning => "not_running",
        HealthReason::Restarted => "restarted",
        HealthReason::RuntimeUnavailable => "runtime_unavailable",
        HealthReason::Unauthorized => "unauthorized",
        HealthReason::IdentityMismatch => "identity_mismatch",
        HealthReason::EndpointUnavailable => "endpoint_unavailable",
        HealthReason::ConnectionFailed => "connection_failed",
        HealthReason::ProbeTimeout => "probe_timeout",
        HealthReason::InvalidHttpResponse => "invalid_http_response",
        HealthReason::HttpStatusMismatch => "http_status_mismatch",
        HealthReason::LeaseExpired => "lease_expired",
        HealthReason::Cancelled => "cancelled",
        HealthReason::Stale => "stale",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn policy(patterns: &[&str]) -> StatusPolicy {
        let patterns: Vec<String> = patterns.iter().map(ToString::to_string).collect();
        StatusPolicy::parse(&patterns).expect("valid patterns")
    }

    fn observation(reason: HealthReason, http_status: Option<u16>) -> Observation {
        Observation {
            assignment_id: Uuid::nil(),
            revision: Uuid::nil(),
            placement_generation: 1,
            epoch: 1,
            sequence: 1,
            state: match reason {
                HealthReason::Passed => HealthState::Healthy,
                HealthReason::EndpointUnavailable | HealthReason::Stabilizing => {
                    HealthState::Unknown
                }
                _ => HealthState::Unhealthy,
            },
            reason,
            http_status,
        }
    }

    /// As an up-to-date node reports an answer: compared with its reference
    /// code, and with the code itself.
    fn answered(policy: &StatusPolicy, status: u16) -> Verdict {
        let reason = if status == policy.reference() {
            HealthReason::Passed
        } else {
            HealthReason::HttpStatusMismatch
        };
        policy.judge(&observation(reason, Some(status)))
    }

    #[test]
    fn every_preset_classifies_every_kind_of_answer() {
        let default = policy(&[]);
        let redirects = policy(&["2xx", "3xx"]);
        let only_200 = policy(&["200"]);
        let only_204 = policy(&["204"]);
        let custom = policy(&["200-204", "401", "503"]);
        // status: default, 2xx and 3xx, only 200, only 204, custom
        for (status, expected) in [
            (101, [true, false, false, false, false]),
            (200, [true, true, true, false, true]),
            (204, [true, true, false, true, true]),
            (301, [true, true, false, false, false]),
            (401, [true, false, false, false, true]),
            (403, [true, false, false, false, false]),
            (404, [true, false, false, false, false]),
            (405, [true, false, false, false, false]),
            (429, [true, false, false, false, false]),
            (499, [true, false, false, false, false]),
            (500, [false, false, false, false, false]),
            (502, [false, false, false, false, false]),
            (503, [false, false, false, false, true]),
            (599, [false, false, false, false, false]),
            (999, [false, false, false, false, false]),
        ] {
            let policies = [&default, &redirects, &only_200, &only_204, &custom];
            for (policy, healthy) in policies.into_iter().zip(expected) {
                let verdict = answered(policy, status);
                assert_eq!(
                    verdict.state,
                    if healthy {
                        HealthState::Healthy
                    } else {
                        HealthState::Unhealthy
                    },
                    "{status} with {}",
                    policy.describe()
                );
                assert_eq!(verdict.http_status, Some(status));
                assert_eq!(verdict.detail.is_none(), healthy);
            }
        }
    }

    /// Whatever passes the deployment gate is healthy by default.
    #[test]
    fn the_default_accepts_everything_the_deployment_gate_accepts() {
        for status in 100..=599u16 {
            let gate = reqwest::StatusCode::from_u16(status)
                .is_ok_and(crate::jobs::deploy_image::http_probe_status_is_healthy);
            if gate {
                assert_eq!(
                    answered(&StatusPolicy::default(), status).state,
                    HealthState::Healthy,
                    "{status}"
                );
            }
        }
    }

    #[test]
    fn a_failure_names_the_code_and_what_was_accepted() {
        assert_eq!(
            answered(&policy(&["2xx"]), 401).detail.as_deref(),
            Some("HTTP 401, accepted 2xx")
        );
        assert_eq!(
            answered(&policy(&[]), 503).detail.as_deref(),
            Some("HTTP 503, accepted any response below 500")
        );
    }

    /// An agent that predates status reporting says only whether the code was
    /// the reference one.
    #[test]
    fn an_older_agent_is_never_read_as_healthy_or_unhealthy_by_guess() {
        // patterns, reference, the reference answered, another code answered
        for (patterns, reference, matched, other) in [
            (&[][..], 200, HealthState::Healthy, HealthState::Unknown),
            (
                &["2xx", "3xx"][..],
                200,
                HealthState::Healthy,
                HealthState::Unknown,
            ),
            (
                &["200"][..],
                200,
                HealthState::Healthy,
                HealthState::Unhealthy,
            ),
            (
                &["204"][..],
                204,
                HealthState::Healthy,
                HealthState::Unhealthy,
            ),
            (
                &["204-204"][..],
                204,
                HealthState::Healthy,
                HealthState::Unhealthy,
            ),
            (
                &["204", "401"][..],
                204,
                HealthState::Healthy,
                HealthState::Unknown,
            ),
            // No 2xx accepted: an answered 200 is not accepted.
            (
                &["401"][..],
                200,
                HealthState::Unhealthy,
                HealthState::Unknown,
            ),
            (
                &["5xx"][..],
                200,
                HealthState::Unhealthy,
                HealthState::Unknown,
            ),
        ] {
            let policy = policy(patterns);
            assert_eq!(policy.reference(), reference, "{patterns:?}");
            let verdict = policy.judge(&observation(HealthReason::Passed, None));
            assert_eq!(verdict.state, matched, "{patterns:?}");
            assert_eq!(verdict.http_status, Some(reference), "{patterns:?}");
            let verdict = policy.judge(&observation(HealthReason::HttpStatusMismatch, None));
            assert_eq!(verdict.state, other, "{patterns:?}");
            assert_eq!(verdict.http_status, None, "{patterns:?}");
            if other == HealthState::Unknown {
                assert_eq!(verdict.reason, AGENT_UPDATE_REQUIRED);
                assert!(verdict.detail.unwrap().contains("must be updated"));
            }
        }
    }

    /// A control plane that took over a lease from an older one still reads
    /// the code, whatever the node compared it with.
    #[test]
    fn the_reported_code_decides_over_the_nodes_own_comparison() {
        let verdict = policy(&["204"]).judge(&observation(HealthReason::Passed, Some(200)));
        assert_eq!(verdict.state, HealthState::Unhealthy);
        let verdict = policy(&[]).judge(&observation(HealthReason::HttpStatusMismatch, Some(404)));
        assert_eq!(verdict.state, HealthState::Healthy);
        assert_eq!(verdict.reason, "passed");
    }

    #[test]
    fn an_unanswered_probe_keeps_the_nodes_verdict_and_stored_reasons_match_the_wire() {
        for reason in [
            HealthReason::Stabilizing,
            HealthReason::NotRunning,
            HealthReason::Restarted,
            HealthReason::RuntimeUnavailable,
            HealthReason::Unauthorized,
            HealthReason::IdentityMismatch,
            HealthReason::EndpointUnavailable,
            HealthReason::ConnectionFailed,
            HealthReason::ProbeTimeout,
            HealthReason::InvalidHttpResponse,
            HealthReason::LeaseExpired,
            HealthReason::Cancelled,
            HealthReason::Stale,
        ] {
            let reported = observation(reason, None);
            let verdict = StatusPolicy::default().judge(&reported);
            assert_eq!(verdict, Verdict::reported(&reported));
            assert_eq!(serde_json::to_value(reason).unwrap(), verdict.reason);
        }
        for reason in [HealthReason::Passed, HealthReason::HttpStatusMismatch] {
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                reason_text(reason),
                "{reason:?}"
            );
        }
    }
}
