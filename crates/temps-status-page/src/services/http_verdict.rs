// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What one HTTP answer says about a monitored environment.
//!
//! Two questions, in this order: did the application answer, or did Temps
//! answer in its place? And if it was the application, is its status one the
//! monitor accepts? A refusal Temps answered itself (an IP rule's 403, a rate
//! limit, the 404 of a host with no route) says nothing about the application,
//! so it is never healthy; unless it is itself an outage, it is unverified.
//!
//! The sign-in and password pages are the exception: they are what the owner
//! asked visitors to meet, so one that answers is judged by the accepted list
//! like the application's own answer, and says that nothing behind it was
//! checked.

use temps_core::environment_address::{
    TEMPS_ANSWERED_PREFIX, UNVERIFIED_CHECK_STATUS as UNVERIFIED_STATUS,
};
use temps_core::probe_auth::ResponseSource;
use temps_uptime_probe::spec::AcceptedStatuses;

/// Who produced the answer to a probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answerer {
    /// The proxy says its upstream, or the deployment's own files, answered.
    Application,
    /// Temps answered. `None` for a part of it this build does not know.
    Temps(Option<ResponseSource>),
    /// No marker at all: Temps answered, or a proxy from before the markers.
    Unmarked,
    /// A proxy built before it named the source: the answer came from its
    /// upstream, which may be Temps' console for a host with no route.
    OlderProxy,
    /// A direct probe of a public address, through whatever is in front of
    /// it. Nothing proves who answered.
    Unproven,
}

impl Answerer {
    /// Read from the answer to a signed probe that came through this server's
    /// own proxy, the only party able to set these headers there.
    pub(super) fn of_local_probe(source: Option<&str>, proxy_supports_markers: bool) -> Self {
        match source {
            Some(value) => match ResponseSource::parse(value) {
                Some(ResponseSource::Application) => Self::Application,
                known_or_newer => Self::Temps(known_or_newer),
            },
            None if proxy_supports_markers => Self::OlderProxy,
            None => Self::Unmarked,
        }
    }
}

/// The outcome to record for one answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Verdict {
    pub status: &'static str,
    pub message: Option<String>,
    /// The application's status code. `None` for an answer that was not its.
    pub http_status: Option<u16>,
    /// Ask again before believing this answer.
    pub retry: bool,
    /// A sign-in or password page answered, so what else Temps knows about the
    /// application behind it decides too.
    pub gate: bool,
}

/// A page Temps, or the sign-in of the address, puts in front of an
/// application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Gate {
    /// Temps' password page.
    Password,
    /// The sign-in an environment requires of its visitors.
    SignIn,
    /// The sign-in of a signed-in address (ADR 065): Temps' or Access's.
    SignedInAddress,
}

impl Gate {
    const fn name(self) -> &'static str {
        match self {
            Self::Password => "Temps' password page",
            Self::SignIn => "Temps' sign-in",
            Self::SignedInAddress => "the sign-in in front of this address",
        }
    }

    const fn note(self) -> &'static str {
        match self {
            Self::Password => {
                "Temps' password page answered; the application behind it was not checked"
            }
            Self::SignIn => "Temps' sign-in answered; the application behind it was not checked",
            Self::SignedInAddress => {
                "Behind sign-in: this address only lets in people who sign in, so the monitor \
                 sees the sign-in, not the app. Temps offers no way past it. Container health \
                 checks (restarts, out-of-memory kills, exits) watch the app itself."
            }
        }
    }
}

/// What a gate's own answer says. No code of it is the application's.
pub(super) fn judge_gate(
    gate: Gate,
    code: u16,
    accepted: &AcceptedStatuses,
    attempts: u32,
) -> Verdict {
    let verdict = judge_application(code, accepted.accepts(code), accepted, attempts);
    let message = if verdict.status == "operational" {
        gate.note().to_string()
    } else {
        format!(
            "HTTP {code} from {}, expected {}",
            gate.name(),
            accepted.describe()
        )
    };
    Verdict {
        message: Some(message),
        http_status: None,
        gate: true,
        ..verdict
    }
}

/// A gate answered, but Temps knows the application behind it is down.
pub(super) fn gate_in_front_of_an_outage(reason: &str) -> Verdict {
    Verdict {
        status: "major_outage",
        message: Some(format!(
            "The page in front of the application answers, but the application does not: {reason}"
        )),
        http_status: None,
        retry: false,
        gate: true,
    }
}

/// Statuses a CDN in front of the application answers with when it could not
/// reach it. They count as accepted only when the list names them one by one.
const CDN_ORIGIN_ERRORS: std::ops::RangeInclusive<u16> = 520..=530;

pub(super) fn classify(
    answerer: Answerer,
    code: u16,
    accepted: &AcceptedStatuses,
    attempts: u32,
) -> Verdict {
    match answerer {
        Answerer::Application => {
            judge_application(code, accepted.accepts(code), accepted, attempts)
        }
        Answerer::Unproven => {
            let is_accepted = accepted.accepts(code)
                && (!CDN_ORIGIN_ERRORS.contains(&code) || accepted.names(code));
            judge_application(code, is_accepted, accepted, attempts)
        }
        Answerer::OlderProxy if (400..500).contains(&code) => Verdict {
            message: Some(format!(
                "HTTP {code}, but this proxy does not say whether the application or Temps \
                 answered; it will once the proxy is upgraded"
            )),
            ..unverified(code, "")
        },
        Answerer::OlderProxy => judge_application(code, accepted.accepts(code), accepted, attempts),
        // A proxy from before the markers. Its successes were healthy then and
        // stay so; one that has the markers names every success it answers.
        Answerer::Unmarked if (200..300).contains(&code) => Verdict {
            http_status: None,
            ..judge_application(code, true, accepted, attempts)
        },
        Answerer::Unmarked => judge_temps(code, None, attempts),
        // Only an answer that does its job counts: a refusal to even show the
        // sign-in is a refusal like any other.
        Answerer::Temps(Some(ResponseSource::Password)) if code < 400 => {
            judge_gate(Gate::Password, code, accepted, attempts)
        }
        Answerer::Temps(Some(ResponseSource::SignIn)) if code < 400 => {
            judge_gate(Gate::SignIn, code, accepted, attempts)
        }
        Answerer::Temps(source) => judge_temps(code, source, attempts),
    }
}

fn judge_application(
    code: u16,
    is_accepted: bool,
    accepted: &AcceptedStatuses,
    attempts: u32,
) -> Verdict {
    let after = if attempts > 1 {
        format!(" (after {attempts} attempts)")
    } else {
        String::new()
    };
    if is_accepted {
        let message = match (code, attempts) {
            (200..=299, 1) => None,
            (200..=299, _) => Some(format!("Succeeded after {attempts} attempts")),
            _ => Some(format!("Returning HTTP {code}{after}")),
        };
        return Verdict {
            status: "operational",
            message,
            http_status: Some(code),
            retry: false,
            gate: false,
        };
    }
    let status = match code {
        500..=599 => "major_outage",
        200..=499 => "degraded",
        _ => "partial_outage",
    };
    Verdict {
        status,
        message: Some(format!(
            "HTTP {code}, expected {}{after}",
            accepted.describe()
        )),
        http_status: Some(code),
        retry: status == "major_outage",
        gate: false,
    }
}

fn judge_temps(code: u16, source: Option<ResponseSource>, attempts: u32) -> Verdict {
    let failing = |status, reason: &str| Verdict {
        status,
        message: Some(format!(
            "HTTP {code} from Temps: {reason} (after {attempts} attempts)"
        )),
        http_status: None,
        retry: true,
        gate: false,
    };
    match source {
        // Visitors cannot reach the application either.
        Some(ResponseSource::NoRoute) => {
            failing("degraded", "no application is routed at this address")
        }
        Some(ResponseSource::NoStaticFile) => Verdict {
            retry: false,
            ..failing("degraded", "the deployment has no file at this path")
        },
        Some(ResponseSource::NoBackend) => Verdict {
            retry: true,
            ..gate_in_front_of_an_outage("it has no running container that can be reached")
        },
        Some(ResponseSource::Asleep) => unverified(code, "the environment is asleep"),
        _ if code >= 500 => failing("major_outage", "the application could not be reached"),
        Some(ResponseSource::AccessRules) => unverified(code, "an access rule refused the check"),
        Some(ResponseSource::RateLimit) => unverified(code, "a rate limit refused the check"),
        Some(ResponseSource::SignIn) => unverified(code, "the sign-in refused the check"),
        Some(ResponseSource::Password) => unverified(code, "the password page refused the check"),
        Some(ResponseSource::Shield) => unverified(code, "Shield refused or challenged the check"),
        Some(ResponseSource::EdgeRule) => unverified(code, "an edge rule answered the check"),
        Some(ResponseSource::Platform) => unverified(code, "Temps' own API answers this path"),
        Some(ResponseSource::Application) | None => unverified(
            code,
            "the proxy answered before the request reached the application",
        ),
    }
}

/// Temps could not tell how the application is. Neither up nor down.
fn unverified(code: u16, reason: &str) -> Verdict {
    Verdict {
        status: UNVERIFIED_STATUS,
        message: Some(format!(
            "{TEMPS_ANSWERED_PREFIX}{code} itself, so the application was not checked: {reason}"
        )),
        http_status: None,
        retry: false,
        gate: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepted(patterns: &[&str]) -> AcceptedStatuses {
        let patterns: Vec<String> = patterns.iter().map(|p| p.to_string()).collect();
        AcceptedStatuses::parse(&patterns).expect("valid patterns")
    }

    fn status(answerer: Answerer, code: u16, patterns: &[&str]) -> &'static str {
        classify(answerer, code, &accepted(patterns), 1).status
    }

    const CODES: [u16; 10] = [200, 204, 301, 401, 403, 404, 405, 429, 500, 503];

    /// Every code of the table, for the application itself and for a direct
    /// probe, under each preset and a custom list.
    #[test]
    fn the_applications_status_is_judged_by_the_accepted_list() {
        const OK: &str = "operational";
        const DEG: &str = "degraded";
        const DOWN: &str = "major_outage";
        let table: [(&[&str], [&str; 10]); 5] = [
            // Any response below 500: the default.
            (&[], [OK, OK, OK, OK, OK, OK, OK, OK, DOWN, DOWN]),
            // 2xx and 3xx.
            (
                &["2xx", "3xx"],
                [OK, OK, OK, DEG, DEG, DEG, DEG, DEG, DOWN, DOWN],
            ),
            // Only 200.
            (
                &["200"],
                [OK, DEG, DEG, DEG, DEG, DEG, DEG, DEG, DOWN, DOWN],
            ),
            // Custom: a range and one code.
            (
                &["200-299", "401"],
                [OK, OK, DEG, OK, DEG, DEG, DEG, DEG, DOWN, DOWN],
            ),
            // Custom: a server error accepted on purpose.
            (
                &["200", "503"],
                [OK, DEG, DEG, DEG, DEG, DEG, DEG, DEG, DOWN, OK],
            ),
        ];
        for (patterns, expected) in table {
            for (code, expected) in CODES.into_iter().zip(expected) {
                for answerer in [Answerer::Application, Answerer::Unproven] {
                    assert_eq!(
                        status(answerer, code, patterns),
                        expected,
                        "HTTP {code} accepting {patterns:?} from {answerer:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_accepted_status_outside_2xx_is_healthy_and_says_which() {
        for code in [301, 401, 404, 429] {
            let verdict = classify(Answerer::Application, code, &accepted(&[]), 1);
            assert_eq!(verdict.status, "operational");
            assert_eq!(verdict.message, Some(format!("Returning HTTP {code}")));
            assert_eq!(verdict.http_status, Some(code));
        }
        let plain = classify(Answerer::Application, 200, &accepted(&[]), 1);
        assert_eq!(plain.message, None);
        assert_eq!(plain.http_status, Some(200));
        let retried = classify(Answerer::Application, 200, &accepted(&[]), 2);
        assert_eq!(
            retried.message.as_deref(),
            Some("Succeeded after 2 attempts")
        );
    }

    #[test]
    fn a_status_that_is_not_accepted_says_what_was_expected() {
        let verdict = classify(Answerer::Application, 404, &accepted(&["200"]), 1);
        assert_eq!(verdict.message.as_deref(), Some("HTTP 404, expected 200"));
        assert!(!verdict.retry);
        let verdict = classify(Answerer::Application, 503, &accepted(&[]), 4);
        assert_eq!(
            verdict.message.as_deref(),
            Some("HTTP 503, expected any response below 500 (after 4 attempts)")
        );
        assert!(verdict.retry);
    }

    /// A password or sign-in page that does its job is judged by the list, and
    /// its status is still not the application's.
    #[test]
    fn a_gate_that_answers_is_judged_by_the_accepted_list() {
        for (source, gate) in [
            (ResponseSource::Password, "Temps' password page"),
            (ResponseSource::SignIn, "Temps' sign-in"),
        ] {
            let judge = |code, patterns: &[&str]| {
                classify(Answerer::Temps(Some(source)), code, &accepted(patterns), 1)
            };
            for (code, patterns) in [(200, &[][..]), (200, &["200"]), (303, &[]), (302, &["3xx"])] {
                let verdict = judge(code, patterns);
                assert_eq!(verdict.status, "operational", "{source:?} {code}");
                assert_eq!(
                    verdict.message,
                    Some(format!(
                        "{gate} answered; the application behind it was not checked"
                    ))
                );
                assert_eq!(verdict.http_status, None);
                assert!(verdict.gate);
            }
            let verdict = judge(303, &["200"]);
            assert_eq!(verdict.status, "degraded");
            assert_eq!(
                verdict.message,
                Some(format!("HTTP 303 from {gate}, expected 200"))
            );
            assert_eq!(judge(403, &["4xx"]).status, UNVERIFIED_STATUS);
            assert_eq!(judge(503, &["5xx"]).status, "major_outage");
        }
        for code in CODES {
            let verdict = classify(
                Answerer::Temps(Some(ResponseSource::NoBackend)),
                code,
                &accepted(&["2xx", "3xx", "4xx", "5xx"]),
                1,
            );
            assert_eq!(verdict.status, "major_outage", "HTTP {code}");
        }
    }

    /// However wide the list, what Temps answered itself is never healthy,
    /// and never read as the application's status.
    #[test]
    fn temps_own_answers_are_never_the_application() {
        let everything = ["2xx", "3xx", "4xx", "5xx"];
        for source in ResponseSource::ALL {
            if source == ResponseSource::Application {
                continue;
            }
            let is_gate = matches!(source, ResponseSource::Password | ResponseSource::SignIn);
            for code in CODES {
                if is_gate && code < 400 {
                    continue;
                }
                let verdict = classify(
                    Answerer::Temps(Some(source)),
                    code,
                    &accepted(&everything),
                    1,
                );
                assert_ne!(verdict.status, "operational", "{source:?} HTTP {code}");
                assert_eq!(verdict.http_status, None, "{source:?} HTTP {code}");
                assert!(verdict.message.is_some());
                if source == ResponseSource::Asleep {
                    // Asleep is no outage: its next visitor wakes it.
                    assert_eq!(verdict.status, UNVERIFIED_STATUS, "HTTP {code}");
                    assert!(!verdict.retry, "HTTP {code}");
                } else if code >= 500 {
                    assert_ne!(
                        verdict.status, UNVERIFIED_STATUS,
                        "{source:?} HTTP {code}: an outage stays one"
                    );
                }
            }
        }
        for code in [301, 403, 404, 429] {
            for answerer in [Answerer::Temps(None), Answerer::Unmarked] {
                assert_eq!(status(answerer, code, &everything), UNVERIFIED_STATUS);
            }
        }
        assert_eq!(
            status(Answerer::Temps(None), 200, &everything),
            UNVERIFIED_STATUS,
            "a part of Temps this build does not know"
        );
        for answerer in [Answerer::Temps(None), Answerer::Unmarked] {
            assert_eq!(status(answerer, 503, &everything), "major_outage");
        }
    }

    #[test]
    fn an_address_that_serves_nothing_stays_failing() {
        for source in [ResponseSource::NoRoute, ResponseSource::NoStaticFile] {
            assert_eq!(
                status(Answerer::Temps(Some(source)), 404, &["4xx"]),
                "degraded"
            );
        }
    }

    /// A proxy that marks its upstream's answers but not their source: a 4xx
    /// may be the console's. Everything else is as it was.
    #[test]
    fn an_older_proxy_is_believed_except_about_4xx() {
        for (code, expected) in [
            (200, "operational"),
            (302, "operational"),
            (403, UNVERIFIED_STATUS),
            (404, UNVERIFIED_STATUS),
            (503, "major_outage"),
        ] {
            assert_eq!(status(Answerer::OlderProxy, code, &[]), expected, "{code}");
        }
        assert_eq!(
            status(Answerer::Unmarked, 200, &[]),
            "operational",
            "a proxy without any marker"
        );
    }

    #[test]
    fn a_cdn_error_is_an_outage_unless_it_is_named() {
        for code in [520, 522, 530] {
            assert_eq!(status(Answerer::Unproven, code, &[]), "major_outage");
            assert_eq!(
                status(Answerer::Unproven, code, &["2xx", "5xx"]),
                "major_outage"
            );
            assert_eq!(
                status(Answerer::Unproven, code, &["500-599"]),
                "major_outage"
            );
        }
        assert_eq!(
            status(Answerer::Unproven, 522, &["200", "522"]),
            "operational"
        );
    }

    #[test]
    fn the_answerer_is_read_only_from_what_the_proxy_says() {
        for (source, capable, expected) in [
            (Some("application"), true, Answerer::Application),
            (
                Some("access-rules"),
                false,
                Answerer::Temps(Some(ResponseSource::AccessRules)),
            ),
            // A newer proxy's word is not the application.
            (Some("something-newer"), true, Answerer::Temps(None)),
            (None, true, Answerer::OlderProxy),
            (None, false, Answerer::Unmarked),
        ] {
            assert_eq!(Answerer::of_local_probe(source, capable), expected);
        }
    }
}
