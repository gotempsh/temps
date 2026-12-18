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
            path: detail("path").map(redacted_path),
            status: detail("status").and_then(|s| s.parse().ok()),
            duration_ms: detail("duration_ms").and_then(|d| d.parse().ok()),
            detail: DETAIL_ALLOWLIST
                .iter()
                .filter_map(|key| detail(key).map(|v| ((*key).to_owned(), truncate(v, MAX_TEXT))))
                .collect(),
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

/// What a path segment that may carry a secret or an identifier is stored as.
pub const REDACTED_SEGMENT: &str = "*";
/// Longest path segment kept as written.
const MAX_KEPT_SEGMENT: usize = 24;
/// Most digits a path segment kept as written may hold.
const MAX_KEPT_DIGITS: usize = 4;
/// How common credentials start. A segment with one of these prefixes is
/// redacted even when it otherwise looks like a word (`sk-live-...`).
const CREDENTIAL_PREFIXES: &[&str] = &[
    "sk-",
    "sk_",
    "rk_",
    "pk_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xox",
    "key-",
    "key_",
    "token-",
    "token_",
    "secret",
    "bearer",
];

/// The path as stored (ADR-132 §4). The data plane records `uri().path()`,
/// which has no query; it is cut at `?` and `#` anyway, so a query string can
/// never be stored whatever it sends. A segment can carry a secret
/// (`/v1/<token>/...`), so only words are kept as written: at most 24
/// lower-case ASCII letters, digits, `.`, `-` and `_`, with at most 4 digits
/// (`v1`, `messages`, `chat`, `completions`), not starting with a common
/// credential prefix ([`CREDENTIAL_PREFIXES`]). Every other segment becomes
/// [`REDACTED_SEGMENT`], so tokens and identifiers never reach the table.
pub fn redacted_path(path: &str) -> String {
    let end = path.find(['?', '#']).unwrap_or(path.len());
    let redacted = path[..end]
        .split('/')
        .map(|segment| {
            if segment.is_empty() || plain_word(segment) {
                segment
            } else {
                REDACTED_SEGMENT
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    truncate(&redacted, MAX_TEXT)
}

fn plain_word(segment: &str) -> bool {
    segment.len() <= MAX_KEPT_SEGMENT
        && segment.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
        })
        && segment.bytes().filter(u8::is_ascii_digit).count() <= MAX_KEPT_DIGITS
        // `.` and `..` are kept as written by no client; redact them too.
        && segment.bytes().any(|b| b.is_ascii_alphanumeric())
        && !CREDENTIAL_PREFIXES
            .iter()
            .any(|prefix| segment.starts_with(prefix))
}

fn truncate(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn words_are_kept_and_anything_that_may_be_a_secret_is_redacted() {
        for (path, stored) in [
            ("/v1/messages", "/v1/messages"),
            ("/v1/chat/completions", "/v1/chat/completions"),
            ("/2024-06-01/models", "/*/models"),
            // A token or an identifier in a segment never reaches the table.
            (
                "/v1/sk-ant-api03-AbCdEf0123456789/messages",
                "/v1/*/messages",
            ),
            // A word-like secret is caught by its credential prefix.
            ("/v1/sk-live-never-stored/messages", "/v1/*/messages"),
            ("/hooks/xoxb-abc-def/post", "/hooks/*/post"),
            // Mixed case is redacted too: a word kept must be plainly lower case.
            (
                "/bot123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw/getMe",
                "/*/*",
            ),
            ("/v1/files/file_0a1b2c3d4e5f6a7b", "/v1/files/*"),
            ("/repos/acme/app/issues/12345", "/repos/acme/app/issues/*"),
            ("/v1/tokens/9f86d081884c7d659a2feaa0", "/v1/tokens/*"),
            ("/v1/%73ecret", "/v1/*"),
            ("/a/../b", "/a/*/b"),
            // The query string and fragment are cut first.
            ("/v1/messages?key=secret#frag", "/v1/messages"),
            ("/", "/"),
            ("", ""),
        ] {
            assert_eq!(redacted_path(path), stored, "{path}");
        }
    }

    #[test]
    fn a_long_path_stays_bounded() {
        let long = "/v1".repeat(1_000);
        assert!(redacted_path(&long).chars().count() <= MAX_TEXT);
    }
}
