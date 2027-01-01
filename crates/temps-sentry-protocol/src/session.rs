// SPDX-FileCopyrightText: 2018-2024 Functional Software, Inc. dba Sentry
// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Adapted from Sentry's Relay 24.12.1 and changed by Temps Contributors:
// reduced to what Temps counts, with bounds and the "unhandled" status added.
// See PROVENANCE.md.

//! Release-health sessions: one update per session, or counts an SDK summed.
//!
//! Unlike an event, a session is a count and nothing else, so one with a
//! field of the wrong type is refused rather than counted wrongly.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use uuid::Uuid;

use crate::event::is_ip_address;

/// Most rows in one `sessions` item. SDKs send one per minute and user.
pub const MAX_AGGREGATES: usize = 1000;

/// How a session is going, or how it ended.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(from = "String")]
pub enum SessionStatus {
    /// Running, without an error so far.
    #[default]
    Ok,
    Exited,
    Crashed,
    /// Ended without saying so, such as a killed or frozen app.
    Abnormal,
    Errored,
    /// An error nothing caught, in a process that kept running.
    Unhandled,
    /// A status this version does not know. Counted as errored.
    Unknown,
}

impl From<String> for SessionStatus {
    fn from(status: String) -> Self {
        match status.as_str() {
            "ok" => Self::Ok,
            "exited" => Self::Exited,
            "crashed" => Self::Crashed,
            "abnormal" => Self::Abnormal,
            "errored" => Self::Errored,
            "unhandled" => Self::Unhandled,
            _ => Self::Unknown,
        }
    }
}

/// What an SDK says about the app a session ran in.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SessionAttributes {
    pub release: String,
    pub environment: Option<String>,
    #[serde(default, deserialize_with = "ip_address")]
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
}

/// One session starting, changing or ending.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SessionUpdate {
    #[serde(rename = "sid", default = "Uuid::new_v4")]
    pub session_id: Uuid,
    /// Whose session it is.
    #[serde(rename = "did")]
    pub distinct_id: Option<String>,
    #[serde(rename = "seq", default)]
    pub sequence: u64,
    /// The first update of this session, the one that counts it.
    #[serde(default)]
    pub init: bool,
    #[serde(default = "Utc::now")]
    pub timestamp: DateTime<Utc>,
    pub started: DateTime<Utc>,
    pub duration: Option<f64>,
    #[serde(default)]
    pub status: SessionStatus,
    #[serde(default)]
    pub errors: u64,
    #[serde(rename = "attrs")]
    pub attributes: SessionAttributes,
    /// Why it is abnormal, such as `anr_foreground`.
    pub abnormal_mechanism: Option<String>,
}

impl SessionUpdate {
    pub fn parse(payload: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(payload)
    }

    /// Whether the session saw an error, crashes included.
    pub fn is_errored(&self) -> bool {
        self.errors > 0 || !matches!(self.status, SessionStatus::Ok | SessionStatus::Exited)
    }
}

/// Sessions that started in the same minute, counted by how they ended. Each
/// is in one count only.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SessionAggregateItem {
    pub started: DateTime<Utc>,
    #[serde(rename = "did")]
    pub distinct_id: Option<String>,
    #[serde(default)]
    pub exited: u32,
    #[serde(default)]
    pub errored: u32,
    #[serde(default)]
    pub unhandled: u32,
    #[serde(default)]
    pub abnormal: u32,
    #[serde(default)]
    pub crashed: u32,
}

impl SessionAggregateItem {
    pub fn total(&self) -> u32 {
        self.exited.saturating_add(self.all_errored())
    }

    /// Sessions that saw an error, crashes included.
    pub fn all_errored(&self) -> u32 {
        self.errored
            .saturating_add(self.unhandled)
            .saturating_add(self.abnormal)
            .saturating_add(self.crashed)
    }
}

/// Sessions an SDK summed before sending, as servers do.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SessionAggregates {
    #[serde(default, deserialize_with = "bounded")]
    pub aggregates: Vec<SessionAggregateItem>,
    #[serde(rename = "attrs")]
    pub attributes: SessionAttributes,
}

impl SessionAggregates {
    /// Refuses more than [`MAX_AGGREGATES`] rows, before reading them all.
    pub fn parse(payload: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(payload)
    }
}

fn ip_address<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let text = Option::<String>::deserialize(d)?;
    match text {
        Some(text) if !is_ip_address(&text) => Err(de::Error::custom("expected an IP address")),
        text => Ok(text),
    }
}

fn bounded<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<SessionAggregateItem>, D::Error> {
    struct Rows;
    impl<'de> Visitor<'de> for Rows {
        type Value = Vec<SessionAggregateItem>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "at most {MAX_AGGREGATES} session counts")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut rows = Vec::new();
            while let Some(row) = seq.next_element()? {
                if rows.len() >= MAX_AGGREGATES {
                    return Err(de::Error::invalid_length(rows.len() + 1, &self));
                }
                rows.push(row);
            }
            Ok(rows)
        }
    }
    d.deserialize_seq(Rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn update(change: Value) -> Result<SessionUpdate, serde_json::Error> {
        let mut session = json!({
            "sid": "8333339f-5675-4f89-a9a0-1c935255ab58",
            "init": true,
            "started": "2026-12-29T13:00:00Z",
            "attrs": {"release": "shop@1.0.0"},
        });
        for (key, value) in change.as_object().unwrap() {
            session[key] = value.clone();
        }
        SessionUpdate::parse(session.to_string().as_bytes())
    }

    fn aggregates(rows: Value) -> Result<SessionAggregates, serde_json::Error> {
        let item = json!({"aggregates": rows, "attrs": {"release": "shop@1.0.0"}});
        SessionAggregates::parse(item.to_string().as_bytes())
    }

    #[test]
    fn an_update_with_only_the_required_fields() {
        let session = update(json!({})).unwrap();
        assert!(session.init);
        assert_eq!(session.status, SessionStatus::Ok);
        assert_eq!(session.distinct_id, None);
        assert_eq!(session.attributes.release, "shop@1.0.0");
        assert_eq!(session.attributes.environment, None);
        assert!(!session.is_errored());
    }

    #[test]
    fn every_status_but_ok_and_exited_is_errored() {
        for (sent, status, errored) in [
            ("ok", SessionStatus::Ok, false),
            ("exited", SessionStatus::Exited, false),
            ("crashed", SessionStatus::Crashed, true),
            ("abnormal", SessionStatus::Abnormal, true),
            ("errored", SessionStatus::Errored, true),
            ("unhandled", SessionStatus::Unhandled, true),
            ("something-new", SessionStatus::Unknown, true),
        ] {
            let session = update(json!({ "status": sent })).unwrap();
            assert_eq!(session.status, status);
            assert_eq!(session.is_errored(), errored, "{sent}");
        }
        assert!(update(json!({"errors": 1})).unwrap().is_errored());
    }

    #[test]
    fn a_field_of_the_wrong_type_refuses_the_session() {
        for wrong in [
            json!({"sid": "x"}),
            json!({"did": 7}),
            json!({"seq": -1}),
            json!({"init": null}),
            json!({"started": 1.5}),
            json!({"started": "2026-12-29T13:00:00"}),
            json!({"status": null}),
            json!({"errors": "1"}),
            json!({"attrs": {}}),
            json!({"attrs": {"release": 1}}),
            json!({"attrs": {"release": "r", "ip_address": "nowhere"}}),
        ] {
            assert!(update(wrong.clone()).is_err(), "{wrong}");
        }
        for right in [
            json!({"did": null, "duration": null, "abnormal_mechanism": null}),
            json!({"attrs": {"release": "r", "ip_address": "{{auto}}", "environment": null}}),
            json!({"abnormal_mechanism": "anr_foreground", "new_field": [1]}),
        ] {
            assert!(update(right.clone()).is_ok(), "{right}");
        }
    }

    #[test]
    fn each_aggregated_session_is_counted_once() {
        let sessions = aggregates(json!([{"started": "2026-12-29T13:00:00Z",
            "exited": 10, "errored": 4, "unhandled": 3, "abnormal": 2, "crashed": 1}]))
        .unwrap();
        assert_eq!(sessions.aggregates[0].total(), 20);
        assert_eq!(sessions.aggregates[0].all_errored(), 10);
        assert!(aggregates(json!([])).unwrap().aggregates.is_empty());
    }

    #[test]
    fn counts_that_do_not_fit_saturate() {
        let most = u32::MAX;
        let sessions = aggregates(json!([{"started": "2026-12-29T13:00:00Z",
            "exited": most, "errored": most, "abnormal": most, "crashed": most}]))
        .unwrap();
        assert_eq!(sessions.aggregates[0].total(), most);
        assert_eq!(sessions.aggregates[0].all_errored(), most);
    }

    #[test]
    fn rows_are_bounded() {
        let rows = |count| {
            aggregates(vec![json!({"started": "2026-12-29T13:00:00Z", "exited": 1}); count].into())
        };
        assert_eq!(
            rows(MAX_AGGREGATES).unwrap().aggregates.len(),
            MAX_AGGREGATES
        );
        let error = rows(MAX_AGGREGATES + 1).unwrap_err().to_string();
        assert!(error.contains("at most 1000 session counts"), "{error}");
    }
}
