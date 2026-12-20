// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A data plane audit event reduced to what the access log may store.
//!
//! The conversion is the privacy boundary: it copies named fields and an
//! allowlist of details, so nothing the data plane adds later (or a header,
//! body, query string or credential) can reach the table by accident.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use temps_service_access_runtime::{AuditEvent, AuditOutcome};
use uuid::Uuid;

use crate::tokenless::{AGENT_KEY_LABEL, SANDBOX_LABEL};

/// The only details copied from an event. Everything else is dropped.
pub const DETAIL_ALLOWLIST: &[&str] = &[
    "reason",
    "request_id",
    "credential_id",
    "per_sec",
    "burst",
    "window_secs",
];

/// The action of a row the writer adds when it could not record events: the
/// log must never read as complete when it is not.
pub const DROPPED_ACTION: &str = "access_log.dropped";

/// The data plane answers this action after a brokered request, with the
/// upstream's status.
pub const RESPONSE_ACTION: &str = "proxy.response";

/// The data plane closes an open tunnel or stream when its session is
/// revoked or expires, or the lease runs out. It is recorded as denied, but
/// it is not a request the session asked for being refused.
pub const TUNNEL_CUT_ACTION: &str = "proxy.tunnel_cut";

/// Longest text kept from any one field. The data plane already caps paths
/// at 512 characters; this also bounds every other field.
const MAX_TEXT: usize = 512;
const MAX_SHORT_TEXT: usize = 64;

/// Path segments kept; the rest is cut and marked with [`CUT_PATH`].
const MAX_PATH_SEGMENTS: usize = 12;
/// What a segment that may be an identifier or a credential is stored as.
const MASKED_SEGMENT: &str = "*";
const CUT_PATH: &str = "…";
/// Longest segment kept as a route name.
const MAX_SEGMENT_LEN: usize = 32;
/// Longest segment kept without a `-`, `_` or `.` between words.
const MAX_UNBROKEN_SEGMENT_LEN: usize = 24;

/// An event as the writer queues it: owned, so the data plane's batcher can
/// return before it is stored, and already stripped of anything not stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessEvent {
    pub at: DateTime<Utc>,
    pub event_id: String,
    pub action: String,
    pub outcome: AuditOutcome,
    /// `grant_<uuid>`, from the event's `rule:<uuid>` target.
    pub grant_id: Option<String>,
    /// From the binding's `sandbox_id` label, or a projectless scope.
    pub sandbox_id: Option<i32>,
    /// An agent binding's key (ADR-132), from its `api_key_id` label or a
    /// projectless scope.
    pub api_key_id: Option<i32>,
    /// From a `temps:project:<id>` scope.
    pub project_id: Option<i32>,
    pub method: Option<String>,
    pub host: Option<String>,
    pub path: Option<String>,
    pub status: Option<i16>,
    pub duration_ms: Option<i64>,
    pub detail: BTreeMap<String, String>,
}

impl AccessEvent {
    pub fn from_audit(event: &AuditEvent) -> Self {
        let detail = |key: &str| event.detail.get(key).map(String::as_str);
        let scope = detail("scope");
        let sandbox_id = detail(&format!("label.{SANDBOX_LABEL}"))
            .and_then(positive_id)
            .or_else(|| {
                scope
                    .and_then(|s| s.strip_prefix("temps:sandbox:"))
                    .and_then(positive_id)
            });
        let api_key_id = detail(&format!("label.{AGENT_KEY_LABEL}"))
            .and_then(positive_id)
            .or_else(|| {
                scope
                    .and_then(|s| s.strip_prefix("temps:api_key:"))
                    .and_then(positive_id)
            });
        let raw_path = detail("path");
        let path = raw_path.map(sanitize_path);
        // A refusal's reason may quote the request's path: it is masked
        // there the same way.
        let mask_path = |value: &str| match (raw_path, &path) {
            (Some(raw), Some(masked)) if !raw.is_empty() => value
                .replace(raw, masked)
                .replace(&raw[..raw.find(['?', '#']).unwrap_or(raw.len())], masked),
            _ => value.to_owned(),
        };
        let kept_detail = DETAIL_ALLOWLIST
            .iter()
            .filter_map(|key| {
                detail(key).map(|v| ((*key).to_owned(), truncate(&mask_path(v), MAX_TEXT)))
            })
            .collect();
        Self {
            at: event.at,
            event_id: event.id.to_string(),
            action: truncate(&event.action, MAX_SHORT_TEXT),
            outcome: event.outcome,
            grant_id: event.target.as_deref().and_then(grant_id_of_target),
            sandbox_id,
            api_key_id,
            project_id: scope
                .and_then(|s| s.strip_prefix("temps:project:"))
                .and_then(positive_id),
            method: detail("method").map(|m| truncate(m, MAX_SHORT_TEXT)),
            host: detail("host").map(|h| truncate(h, MAX_TEXT)),
            path,
            status: detail("status").and_then(|s| s.parse().ok()),
            duration_ms: detail("duration_ms").and_then(|d| d.parse().ok()),
            detail: kept_detail,
        }
    }

    /// A refusal counts toward the denied-requests alarm.
    pub fn is_refusal(&self) -> bool {
        self.outcome == AuditOutcome::Denied && self.action != TUNNEL_CUT_ACTION
    }

    /// An upstream answered a brokered request with 401 or 403: the
    /// credential itself was turned away.
    pub fn is_credential_rejection(&self) -> bool {
        self.action == RESPONSE_ACTION && matches!(self.status, Some(401 | 403))
    }
}

/// Temps grant IDs are `grant_<uuid in simple form>`, and the data plane
/// names a grant's rule by the same UUID (`rule:<uuid>`).
pub fn grant_id_of_target(target: &str) -> Option<String> {
    let uuid = Uuid::parse_str(target.strip_prefix("rule:")?).ok()?;
    (!uuid.is_nil()).then(|| format!("grant_{}", uuid.simple()))
}

/// The deterministic consumer ID ADR-131 gives a sandbox, so a row still
/// says who made the request after the sandbox is gone.
pub fn sandbox_consumer_id(sandbox_id: i32) -> String {
    format!("consumer_sandbox_{sandbox_id}")
}

/// The deterministic consumer ID of an agent's API key.
pub fn api_key_consumer_id(api_key_id: i32) -> String {
    format!("consumer_api_key_{api_key_id}")
}

fn positive_id(value: &str) -> Option<i32> {
    value.parse().ok().filter(|id: &i32| *id > 0)
}

/// The path as stored. The data plane records `uri().path()`, which has no
/// query; it is cut at `?` and `#` anyway, so a query string can never be
/// stored whatever it sends. A path can still carry a credential
/// (`/hooks/<token>`) or an identifier (`/users/1234`), so only segments
/// that look like route names are kept: every other segment is stored as
/// `*`, and at most [`MAX_PATH_SEGMENTS`] segments are kept.
pub(super) fn sanitize_path(path: &str) -> String {
    let end = path.find(['?', '#']).unwrap_or(path.len());
    let mut kept = Vec::new();
    for (index, segment) in path[..end].split('/').enumerate() {
        // The first piece of an absolute path is the empty one before its
        // leading `/`.
        let position = if path.starts_with('/') {
            index
        } else {
            index + 1
        };
        if position > MAX_PATH_SEGMENTS {
            kept.push(CUT_PATH);
            break;
        }
        kept.push(if is_route_name(segment) {
            segment
        } else {
            MASKED_SEGMENT
        });
    }
    truncate(&kept.join("/"), MAX_TEXT)
}

/// A segment kept as it is: letters with `-`, `_` or `.` between words and
/// at most two capitals (`chat`, `chat-completions`, `listObjects`), or an
/// API version (`v1`, `v2beta1`). Anything with other digits or symbols,
/// longer, or in mixed case like a token is masked.
fn is_route_name(segment: &str) -> bool {
    if segment.is_empty() || segment == "." || segment == ".." || is_api_version(segment) {
        return true;
    }
    let len = segment.chars().count();
    let separated = segment.contains(['-', '_', '.']);
    let upper = segment.chars().filter(char::is_ascii_uppercase).count();
    let lower = segment.chars().filter(char::is_ascii_lowercase).count();
    len <= MAX_SEGMENT_LEN
        && (separated || len <= MAX_UNBROKEN_SEGMENT_LEN)
        && upper + lower > 0
        && segment
            .chars()
            .all(|c| c.is_ascii_alphabetic() || matches!(c, '-' | '_' | '.'))
        && (upper <= 2 || (lower == 0 && len <= 8))
}

/// `v` and one or two digits, optionally `alpha` or `beta` and up to two
/// more digits.
fn is_api_version(segment: &str) -> bool {
    let Some(rest) = segment.strip_prefix('v') else {
        return false;
    };
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if !(1..=2).contains(&digits) {
        return false;
    }
    let rest = &rest[digits..];
    let Some(rest) = rest
        .strip_prefix("alpha")
        .or_else(|| rest.strip_prefix("beta"))
        .or(rest.is_empty().then_some(""))
    else {
        return false;
    };
    rest.len() <= 2 && rest.chars().all(|c| c.is_ascii_digit())
}

fn truncate(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "tok-9Zq7Xw3Kp2Lm8Nv4Rt6Yb1Hc5";

    fn request(action: &str, outcome: AuditOutcome) -> AuditEvent {
        AuditEvent::new("node:00000000-0000-4000-8000-000000000001", action, outcome)
            .detail("method", "POST")
            .detail("path", format!("/hooks/{TOKEN}/notify?sig={TOKEN}"))
    }

    #[test]
    fn a_credential_in_the_path_of_an_allowed_request_is_never_stored() {
        let event = AccessEvent::from_audit(&request("proxy.inject", AuditOutcome::Success));
        assert_eq!(event.path.as_deref(), Some("/hooks/*/notify"));
        assert!(!format!("{event:?}").contains(TOKEN), "{event:?}");
    }

    #[test]
    fn a_credential_in_the_path_of_a_refused_request_is_never_stored() {
        let refused = request("proxy.deny", AuditOutcome::Denied).detail(
            "reason",
            format!("no rule allows POST /hooks/{TOKEN}/notify?sig={TOKEN}"),
        );
        let event = AccessEvent::from_audit(&refused);
        assert_eq!(event.path.as_deref(), Some("/hooks/*/notify"));
        assert_eq!(
            event.detail["reason"],
            "no rule allows POST /hooks/*/notify"
        );
        assert!(!format!("{event:?}").contains(TOKEN), "{event:?}");
    }

    #[test]
    fn paths_keep_route_names_and_mask_what_may_identify_or_authorize() {
        for (path, stored) in [
            ("/v1/messages", "/v1/messages"),
            ("/v1/chat/completions", "/v1/chat/completions"),
            ("/v1beta/models", "/v1beta/models"),
            ("/api/v2alpha1/listObjects", "/api/v2alpha1/listObjects"),
            (
                "/.well-known/openid-configuration",
                "/.well-known/openid-configuration",
            ),
            ("/repos/", "/repos/"),
            ("/users/1234/files", "/users/*/files"),
            ("/items/6b1f2a4c-0d3e-4f5a-9b8c-7d6e5f4a3b2c", "/items/*"),
            ("/blobs/deadbeefcafe0123", "/blobs/*"),
            ("/raw/dGVzdHRva2Vu==", "/raw/*"),
            ("/q/a%20b", "/q/*"),
            ("/t/AbCdEfGhIjKlMnOp", "/t/*"),
            ("/t/abcdefghijklmnopqrstuvwxyz", "/t/*"),
            ("/m/gemini-1.5-pro:generateContent", "/m/*"),
            ("/v123/x", "/*/x"),
            ("relative/path", "relative/path"),
            ("", ""),
            ("/a/b/c/d/e/f/g/h/i/j/k/l/m/n", "/a/b/c/d/e/f/g/h/i/j/k/l/…"),
        ] {
            assert_eq!(sanitize_path(path), stored, "{path}");
        }
    }
}
