// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What Temps makes of recorded Sentry input: `testdata/sentry` holds the
//! input, `testdata/sentry/expected` the events, grouping fingerprints and
//! session counts it must produce. A changed fingerprint splits an existing
//! issue, so a diff here is a change operators see.
//!
//! `TEMPS_UPDATE_SENTRY_FIXTURES=1 cargo test -p temps-error-tracking golden`
//! rewrites the expected files; review the diff before committing it.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use super::{dsn_service::DSNService, security};
use crate::providers::{
    sentry::{ParsedSentryEnvelope, SentryProvider},
    AuthContext, ErrorProvider, ParsedErrorEvent,
};
use crate::services::{
    error_ingestion_service::ErrorIngestionService,
    release_health::recorder::{delta_from_update, deltas_from_aggregates},
};

fn testdata() -> PathBuf {
    // Tests run from the crate's directory, also out of a nextest archive.
    PathBuf::from("testdata/sentry")
}

fn auth() -> AuthContext {
    AuthContext {
        project_id: 7,
        environment_id: Some(8),
        deployment_id: Some(9),
        rate_limit_per_minute: None,
    }
}

fn provider() -> SentryProvider {
    SentryProvider::new(Arc::new(DSNService::new(Arc::new(
        sea_orm::DatabaseConnection::Disconnected,
    ))))
}

/// The recorded sessions started around this time.
fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-29T14:00:00Z")
        .expect("a valid time")
        .to_utc()
}

fn event(parsed: &ParsedErrorEvent) -> Value {
    let service = ErrorIngestionService::new(Arc::new(sea_orm::DatabaseConnection::Disconnected));
    let (fingerprint, previous) = service.generate_fingerprint_versions(&parsed.error_data);
    let mut data = serde_json::to_value(&parsed.error_data).expect("error data serializes");
    let fields = data.as_object_mut().expect("error data is an object");
    assert_eq!(
        fields.remove("raw_sentry_event").as_ref(),
        Some(&parsed.raw_event),
        "both copies of the submitted event are the same"
    );
    fields.retain(|_, value| !value.is_null());
    json!({
        "event_id": parsed.event_id,
        "raw_event": parsed.raw_event,
        "error_data": data,
        "fingerprint": fingerprint,
        "previous_fingerprint": previous,
    })
}

fn envelope(parsed: &ParsedSentryEnvelope) -> Value {
    let mut out = Map::new();
    let mut add = |key: &str, value: Value| {
        let empty = match &value {
            Value::Array(items) => items.is_empty(),
            Value::Object(fields) => fields.is_empty(),
            other => other.is_null() || *other == json!(0),
        };
        if !empty {
            out.insert(key.to_owned(), value);
        }
    };
    add("events", parsed.events.iter().map(event).collect());
    add("logs", json!(parsed.logs.len()));
    add("spans", json!(parsed.spans.len()));
    add("metrics", json!(parsed.metrics.len()));
    add("feedback", json!(parsed.feedback.len()));
    add("check_ins", json!(parsed.check_ins.len()));
    add("client_reports", json!(parsed.client_outcomes.len()));
    add(
        "attachments",
        json!(parsed
            .attachments
            .iter()
            .flat_map(|a| &a.items)
            .map(|a| a.filename.clone())
            .collect::<Vec<_>>()),
    );
    add(
        "sessions",
        parsed
            .sessions
            .iter()
            .map(|session| json!(format!("{:?}", delta_from_update(7, session, now()))))
            .chain(parsed.session_aggregates.iter().flat_map(|item| {
                deltas_from_aggregates(7, item, now())
                    .into_iter()
                    .map(|delta| json!(format!("{delta:?}")))
            }))
            .collect(),
    );
    add("unsupported", json!(parsed.unsupported));
    Value::Object(out)
}

fn parse(bytes: &[u8]) -> Value {
    match provider().parse_envelope(bytes, &auth()) {
        Ok(parsed) => envelope(&parsed),
        Err(error) => json!({ "error": error.to_string() }),
    }
}

fn framed(kind: &str, payload: &Value) -> Vec<u8> {
    let payload = payload.to_string();
    let length = payload.len();
    format!(
        "{{\"event_id\":\"{:032x}\"}}\n{{\"type\":\"{kind}\",\"length\":{length}}}\n{payload}\n",
        3
    )
    .into_bytes()
}

/// An event through the envelope and through the older single-event endpoint;
/// the second is recorded only when it differs.
async fn both_event_routes(payload: &Value) -> Value {
    let bytes = [
        b"{}\n{\"type\":\"event\"}\n",
        payload.to_string().as_bytes(),
    ]
    .concat();
    let enveloped = parse(&bytes);
    let single = match provider().parse_json_event(payload.clone(), &auth()).await {
        Ok(parsed) => json!({ "events": [event(&parsed)] }),
        Err(error) => json!({ "error": error.to_string() }),
    };
    if single == enveloped {
        enveloped
    } else {
        json!({ "envelope": enveloped, "single": single })
    }
}

/// A browser report as an envelope item, and as posted to the report endpoint
/// (which only adds framing, checked here).
fn report(payload: &Value) -> Value {
    let recorded = parse(&framed("raw_security", payload));
    if !payload.is_array() {
        let posted =
            security::frame_browser_reports(payload.to_string().as_bytes(), false, &HashMap::new())
                .expect("a single report frames");
        let posted = parse(&posted);
        assert_eq!(posted.get("error"), recorded.get("error"));
        assert_eq!(
            posted.pointer("/events/0/fingerprint"),
            recorded.pointer("/events/0/fingerprint")
        );
    }
    recorded
}

fn cases(name: &str) -> BTreeMap<String, Value> {
    let path = testdata().join(format!("{name}.cases.json"));
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Object keys in a fixed order, whichever `serde_json` features are on.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let fields: BTreeMap<_, _> = fields.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            Value::Object(fields.into_iter().collect())
        }
        Value::Array(items) => items.into_iter().map(sorted).collect(),
        other => other,
    }
}

/// Compare with the recorded output, one line per case.
fn check(name: &str, actual: BTreeMap<String, Value>) {
    let path = testdata().join(format!("expected/{name}.json"));
    if std::env::var_os("TEMPS_UPDATE_SENTRY_FIXTURES").is_some() {
        let lines: Vec<_> = actual
            .into_iter()
            .map(|(case, value)| format!("{}: {}", json!(case), sorted(value)))
            .collect();
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("directory");
        std::fs::write(&path, format!("{{\n{}\n}}\n", lines.join(",\n"))).expect("written");
        return;
    }
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let expected: BTreeMap<String, Value> =
        serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut differences = Vec::new();
    for (case, value) in &actual {
        if expected.get(case) != Some(value) {
            differences.push(format!(
                "{case}\n  expected: {}\n  actual:   {value}",
                expected.get(case).unwrap_or(&Value::Null)
            ));
        }
    }
    let missing: Vec<_> = expected
        .keys()
        .filter(|c| !actual.contains_key(*c))
        .collect();
    assert!(missing.is_empty(), "{name}: cases not run: {missing:?}");
    assert!(
        differences.is_empty(),
        "{name}: {} cases differ from the recorded output:\n{}",
        differences.len(),
        differences.join("\n")
    );
}

#[test]
fn golden_real_sdk_envelopes() {
    let mut actual = BTreeMap::new();
    for entry in std::fs::read_dir(testdata()).expect("testdata") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|e| e == "envelope") {
            let name = path.file_stem().expect("name").to_string_lossy();
            let bytes = std::fs::read(&path).expect("readable");
            actual.insert(name.into_owned(), parse(&bytes));
        }
    }
    assert!(actual.len() >= 25, "only {} SDK envelopes", actual.len());
    check("sdk", actual);
}

#[tokio::test]
async fn golden_events_with_wrong_and_unusual_fields() {
    let mut actual = BTreeMap::new();
    for (case, payload) in cases("events") {
        actual.insert(case, both_event_routes(&payload).await);
    }
    check("events", actual);
}

#[test]
fn golden_browser_reports() {
    check(
        "csp",
        cases("csp")
            .iter()
            .map(|(case, payload)| (case.clone(), report(payload)))
            .collect(),
    );
}

#[test]
fn golden_sessions() {
    for (name, kind) in [("sessions", "session"), ("aggregates", "sessions")] {
        let actual = cases(name)
            .iter()
            .map(|(case, payload)| (case.clone(), parse(&framed(kind, payload))))
            .collect();
        check(name, actual);
    }
}

#[test]
fn golden_envelope_framing() {
    let actual = cases("envelopes")
        .iter()
        .map(|(case, text)| {
            let text = text.as_str().expect("envelope text");
            (case.clone(), parse(text.as_bytes()))
        })
        .collect();
    check("envelopes", actual);
}
