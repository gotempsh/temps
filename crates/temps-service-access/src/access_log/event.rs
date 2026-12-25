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

use crate::tokenless::{
    AGENT_KEY_LABEL, CONSUMER_LABEL, PROJECT_LABEL, SANDBOX_LABEL, SESSION_LABEL, VAULT_LABEL,
};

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
/// What every path segment is stored as, unless the rule that matched the
/// request records its own literal segments (`log_path`).
const MASKED_SEGMENT: &str = "*";
const CUT_PATH: &str = "…";
/// A word of free text (a refusal reason) at least this long that mixes
/// letters and digits is stored as `*`: it may be a token.
const MIN_TOKEN_LIKE_WORD: usize = 16;

/// The request path as the data plane sent it, held only until the event's
/// rule is known (a rule marked `log_path` keeps its literal segments) and
/// never stored or printed.
#[derive(Clone, PartialEq, Eq)]
pub struct RequestPath(String);

impl RequestPath {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for RequestPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RequestPath(..)")
    }
}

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
    /// From a `temps:project:<id>` scope, or an agent binding's
    /// `project_id` label.
    pub project_id: Option<i32>,
    /// An agent binding's access session and vault, from the labels the
    /// control plane set from the session row when it planned the binding.
    /// They stand in for the grant of a refusal that matched no rule.
    pub session_id: Option<String>,
    pub vault_id: Option<String>,
    pub method: Option<String>,
    pub host: Option<String>,
    /// Every segment masked ([`mask_path`]); a rule marked `log_path`
    /// restores its literal segments when the event is resolved.
    pub path: Option<String>,
    /// Not stored: see [`RequestPath`].
    pub raw_path: Option<RequestPath>,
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
        // Session labels are taken only from an agent binding whose consumer
        // label is its key's own consumer, and only in the shape Temps writes.
        let agent_session = api_key_id.is_some_and(|id| {
            detail(&format!("label.{CONSUMER_LABEL}")) == Some(api_key_consumer_id(id).as_str())
        });
        let session_label = |key: &str, prefix: &str| {
            detail(&format!("label.{key}"))
                .filter(|_| agent_session)
                .filter(|value| value.starts_with(prefix) && value.len() <= MAX_SHORT_TEXT)
                .map(str::to_owned)
        };
        let session_id = session_label(SESSION_LABEL, "session_");
        let vault_id = session_label(VAULT_LABEL, "vault_");
        let label_project = detail(&format!("label.{PROJECT_LABEL}"))
            .filter(|_| agent_session)
            .and_then(positive_id);
        let raw_path = detail("path");
        let path = raw_path.map(mask_path);
        let kept_detail = DETAIL_ALLOWLIST
            .iter()
            .filter_map(|key| {
                detail(key).map(|v| {
                    let v = match (raw_path, &path) {
                        (Some(raw), Some(masked)) => mask_quoted_path(v, raw, masked),
                        _ => v.to_owned(),
                    };
                    let v = if *key == "reason" {
                        mask_free_text(&v)
                    } else {
                        v
                    };
                    ((*key).to_owned(), truncate(&v, MAX_TEXT))
                })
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
                .and_then(positive_id)
                .or(label_project),
            session_id,
            vault_id,
            method: detail("method").map(|m| truncate(m, MAX_SHORT_TEXT)),
            host: detail("host").map(|h| truncate(h, MAX_TEXT)),
            path,
            raw_path: raw_path.map(|raw| RequestPath(truncate(raw, MAX_TEXT))),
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

/// The path cut at `?` and `#` (the data plane records `uri().path()`,
/// which has none, but a query string must never be stored whatever it
/// sends), split into its segments, at most [`MAX_PATH_SEGMENTS`] of them.
/// The first piece of an absolute path is the empty one before its `/`.
fn path_segments(path: &str) -> (Vec<&str>, bool) {
    let end = path.find(['?', '#']).unwrap_or(path.len());
    let limit = MAX_PATH_SEGMENTS + usize::from(path.starts_with('/'));
    let mut segments: Vec<&str> = path[..end].split('/').collect();
    let cut = segments.len() > limit;
    segments.truncate(limit);
    (segments, cut)
}

fn join_segments(segments: impl Iterator<Item = String>, cut: bool) -> String {
    let mut joined: Vec<String> = segments.collect();
    if cut {
        joined.push(CUT_PATH.to_owned());
    }
    truncate(&joined.join("/"), MAX_TEXT)
}

/// The path as stored by default: its shape, every segment `*`. A segment
/// that looks like a route name can still be a credential (a webhook token
/// of lower-case letters) or an identifier, so none is kept.
pub(super) fn mask_path(path: &str) -> String {
    let (segments, cut) = path_segments(path);
    join_segments(
        segments.into_iter().map(|segment| {
            if segment.is_empty() {
                String::new()
            } else {
                MASKED_SEGMENT.to_owned()
            }
        }),
        cut,
    )
}

/// The path as stored when the rule that matched it is marked `log_path`:
/// the segments of the rule's longest matching prefix as the rule spells
/// them, every segment past it `*`. What a request adds beyond the prefix is
/// never kept. `None` when no prefix matches (the caller keeps the masked
/// path).
pub(super) fn path_with_rule_literals(path: &str, prefixes: &[String]) -> Option<String> {
    let (segments, cut) = path_segments(path);
    let request = segments.join("/");
    let prefix = prefixes
        .iter()
        // As the data plane matches them: `/v1` is `/v1` and `/v1/...`,
        // never `/v10`; `/v1/` is only `/v1/...`.
        .filter(|prefix| {
            if prefix.ends_with('/') {
                request.starts_with(prefix.as_str())
            } else {
                request == **prefix
                    || request
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        })
        .max_by_key(|prefix| prefix.len())?;
    let literal: Vec<&str> = prefix.trim_end_matches('/').split('/').collect();
    Some(join_segments(
        segments
            .iter()
            .enumerate()
            .map(|(index, segment)| match literal.get(index) {
                Some(literal) => (*literal).to_owned(),
                None if segment.is_empty() => String::new(),
                None => MASKED_SEGMENT.to_owned(),
            }),
        cut,
    ))
}

/// Where a detail quotes the request's path (with or without its query),
/// the masked path stands in for it.
fn mask_quoted_path(value: &str, raw: &str, masked: &str) -> String {
    if raw.is_empty() {
        return value.to_owned();
    }
    let bare = &raw[..raw.find(['?', '#']).unwrap_or(raw.len())];
    let value = value.replace(raw, masked);
    if bare.is_empty() {
        value
    } else {
        value.replace(bare, masked)
    }
}

/// Free text (a refusal reason) as stored: a word that holds a path or URL,
/// a query or an assignment (`/`, `?`, `=`, `@`) or looks like a token (long,
/// with letters and digits) is masked, whether or not it is the request's
/// own path spelled the way the event recorded it.
fn mask_free_text(text: &str) -> String {
    text.split(' ')
        .map(|word| {
            let token_like = word.chars().count() >= MIN_TOKEN_LIKE_WORD
                && word.chars().any(|c| c.is_ascii_digit())
                && word.chars().any(|c| c.is_ascii_alphabetic());
            if word.contains('/') {
                if word.contains("://") {
                    MASKED_SEGMENT.to_owned()
                } else {
                    mask_path(word)
                }
            } else if word.contains(['?', '=', '@']) || token_like {
                MASKED_SEGMENT.to_owned()
            } else {
                word.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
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
        assert_eq!(event.path.as_deref(), Some("/*/*/*"));
        assert!(!format!("{event:?}").contains(TOKEN), "{event:?}");
        assert!(!format!("{event:?}").contains("hooks"), "{event:?}");
    }

    #[test]
    fn a_credential_in_the_path_of_a_refused_request_is_never_stored() {
        let refused = request("proxy.deny", AuditOutcome::Denied).detail(
            "reason",
            format!("no rule allows POST /hooks/{TOKEN}/notify?sig={TOKEN}"),
        );
        let event = AccessEvent::from_audit(&refused);
        assert_eq!(event.path.as_deref(), Some("/*/*/*"));
        assert_eq!(event.detail["reason"], "no rule allows POST /*/*/*");
        assert!(!format!("{event:?}").contains(TOKEN), "{event:?}");
    }

    /// Paths that look like route names are masked too: a webhook token can
    /// be twelve lower-case letters, a secret can be four digits, and a rule
    /// can name a secret literally.
    #[test]
    fn every_segment_is_masked_by_default() {
        for (path, stored) in [
            ("/v1/messages", "/*/*"),
            ("/hooks/abcdefghijkl", "/*/*"),
            ("/pin/1234", "/*/*"),
            ("/v1/sk-live-never-stored/messages", "/*/*/*"),
            ("/repos/", "/*/"),
            ("relative/path", "*/*"),
            ("", ""),
            ("/?q=secret", "/"),
            ("/a/b/c/d/e/f/g/h/i/j/k/l/m/n", "/*/*/*/*/*/*/*/*/*/*/*/*/…"),
        ] {
            assert_eq!(mask_path(path), stored, "{path}");
        }
    }

    #[test]
    fn a_rule_marked_log_path_keeps_only_its_own_literal_segments() {
        let prefixes = vec!["/v1".to_owned(), "/v1/messages".to_owned()];
        for (path, stored) in [
            ("/v1", Some("/v1")),
            ("/v1/messages", Some("/v1/messages")),
            // What the request adds beyond the rule is masked.
            ("/v1/messages/abcdefghijkl", Some("/v1/messages/*")),
            ("/v1/1234", Some("/v1/*")),
            ("/v1/messages?key=secret", Some("/v1/messages")),
            // Not under any prefix: the caller keeps the masked path.
            ("/v10/messages", None),
            ("/other", None),
        ] {
            assert_eq!(
                path_with_rule_literals(path, &prefixes).as_deref(),
                stored,
                "{path}"
            );
        }
        // A trailing slash is significant, as in the data plane.
        let slash = vec!["/hooks/".to_owned()];
        assert_eq!(
            path_with_rule_literals("/hooks/abcdefghijkl", &slash).as_deref(),
            Some("/hooks/*")
        );
        assert_eq!(path_with_rule_literals("/hooks", &slash), None);
    }

    /// A refusal or error can quote a credential however the data plane
    /// spells it: in another path, a URL, a query or on its own.
    #[test]
    fn credentials_in_refusal_or_error_text_are_masked() {
        let refused = request("proxy.deny", AuditOutcome::Denied).detail(
            "reason",
            format!(
                "upstream refused https://api.example.com/hooks/{TOKEN} at /pin/1234 \
                 with token={TOKEN} and key {TOKEN}"
            ),
        );
        let event = AccessEvent::from_audit(&refused);
        let reason = &event.detail["reason"];
        assert_eq!(
            reason, "upstream refused * at /*/* with * and key *",
            "{reason}"
        );
        assert!(!reason.contains("1234"));
    }

    #[test]
    fn the_raw_path_is_never_printed() {
        let event = AccessEvent::from_audit(&request("proxy.inject", AuditOutcome::Success));
        assert_eq!(
            event.raw_path.as_ref().map(RequestPath::as_str),
            Some(format!("/hooks/{TOKEN}/notify?sig={TOKEN}").as_str())
        );
        assert_eq!(format!("{:?}", event.raw_path), "Some(RequestPath(..))");
    }
}
