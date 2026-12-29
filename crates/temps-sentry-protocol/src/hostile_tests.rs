// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: Apache-2.0

//! Generated input, from a fixed seed so a failure repeats.

use std::fmt::Write as _;

use serde_json::{json, Map, Value};

use crate::envelope::{peek_envelope_dsn, Envelope, EnvelopeItem, MAX_ENVELOPE_BYTES};
use crate::event::Event;
use crate::security::{csp_event, MAX_REPORT_BYTES};
use crate::session::{SessionAggregates, SessionUpdate};

/// xorshift64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, end: usize) -> usize {
        (self.next() % end.max(1) as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    fn junk(&mut self) -> Value {
        let scalars = [
            json!(null),
            json!(true),
            json!(0),
            json!(-1),
            json!(i64::MIN),
            json!(u64::MAX),
            json!(1.5),
            json!(-1e300),
            json!(""),
            json!("\u{0}é\u{10ffff}"),
            json!("https://[::1"),
            json!("%"),
            json!([]),
            json!({}),
            json!({"values": [null, [], {}]}),
        ];
        let mut value = self.pick(&scalars).clone();
        for _ in 0..self.below(4) {
            value = match self.below(3) {
                0 => json!([value]),
                1 => json!({ "values": value }),
                _ => json!({ "frames": [value], "type": value }),
            };
        }
        value
    }
}

/// An event with every field Temps reads.
fn full_event() -> Value {
    json!({
        "event_id": "9ec79c33ec9942ab8353589fcb2e04dc",
        "release": "shop@1.0.0", "environment": "qa", "server_name": "h",
        "platform": "python", "transaction": "GET /",
        "sdk": {"name": "sentry.x", "version": "1"},
        "user": {"id": "u", "email": "e", "username": "n", "ip_address": "192.0.2.1"},
        "stacktrace": {"frames": [{"function": "top"}]},
        "exception": {"values": [
            {"type": "A", "value": "1", "module": "m", "thread_id": 7,
             "stacktrace": {"frames": [{"filename": "a.py", "function": "f", "lineno": 1}]}},
            {"type": "B", "value": {"b": 1, "a": 2}, "stacktrace": {"frames": []}},
        ]},
    })
}

/// Everything read from an event, by field.
fn read(payload: &Value) -> Map<String, Value> {
    let Some(event) = Event::new(payload) else {
        return Map::new();
    };
    let frames = |stack: Option<crate::event::Stacktrace<'_>>| {
        json!(stack
            .and_then(|s| s.frames())
            .map(|f| f.collect::<Vec<_>>()))
    };
    let mut fields = Map::new();
    let mut add = |key: &str, value: Value| fields.insert(key.to_owned(), value);
    add("event_id", json!(event.id().map(|id| id.to_string())));
    add("release", json!(event.release()));
    add("environment", json!(event.environment()));
    add("server_name", json!(event.server_name()));
    add("platform", json!(event.platform()));
    add("transaction", json!(event.transaction()));
    add("sdk/name", json!(event.sdk_name()));
    add("sdk/version", json!(event.sdk_version()));
    let user = event.user().unwrap_or_default();
    add("user/id", json!(user.id));
    add("user/email", json!(user.email));
    add("user/username", json!(user.username));
    add("user/ip_address", json!(user.ip_address));
    add("stacktrace", frames(event.stacktrace()));
    for (index, exception) in event.exceptions() {
        let mut add = |key: &str, value| add(&format!("exception/values/{index}/{key}"), value);
        add("type", json!(exception.ty()));
        add("value", json!(exception.value()));
        add("module", json!(exception.module()));
        add("thread_id", json!(exception.thread_id()));
        add("stacktrace", frames(exception.stacktrace()));
    }
    fields
}

/// Every place in `value`, as JSON pointers.
fn places(value: &Value, at: &str, out: &mut Vec<String>) {
    let mut child = |key: &str, value: &Value| {
        let at = format!("{at}/{key}");
        out.push(at.clone());
        places(value, &at, out);
    };
    match value {
        Value::Object(fields) => fields.iter().for_each(|(key, value)| child(key, value)),
        Value::Array(entries) => entries
            .iter()
            .enumerate()
            .for_each(|(index, value)| child(&index.to_string(), value)),
        _ => {}
    }
}

/// The rule this crate exists to keep: whatever arrives in one place, every
/// field outside that place reads as it did before.
#[test]
fn junk_in_one_field_never_changes_another() {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let good = full_event();
    let expected = read(&good);
    let mut paths = Vec::new();
    places(&good, "", &mut paths);
    assert!(paths.len() > 30, "only {} places", paths.len());
    for path in &paths {
        for _ in 0..60 {
            let mut payload = good.clone();
            let junk = random.junk();
            *payload.pointer_mut(path).expect("a place") = junk.clone();
            let actual = read(&payload);
            for (field, value) in &expected {
                let field_path = format!("/{field}/");
                let touched = field_path.starts_with(&format!("{path}/"))
                    || format!("{path}/").starts_with(&field_path);
                if !touched {
                    assert_eq!(actual.get(field), Some(value), "{path} = {junk}");
                }
            }
        }
    }
}

#[test]
fn damaged_envelopes_never_panic_and_never_invent_bytes() {
    const PIECES: &[&[u8]] = &[
        b"\n",
        b"\r\n",
        b"{",
        b"}",
        b"[",
        b"\"",
        b"\\",
        b"\xff",
        b"\0",
        b"-",
        b"9",
        b"null",
        b"{}\n",
        b"{\"type\":\"event\"}\n",
        b"\"length\":",
        b"\"length\":18446744073709551615",
    ];
    let mut random = Random(0x2545_f491_4f6c_dd1d);
    let event = full_event().to_string();
    let seed = format!(
        "{{\"event_id\":\"9ec79c33ec9942ab8353589fcb2e04dc\",\"dsn\":\"https://k@h.example/1\"}}\n\
         {{\"type\":\"event\",\"length\":{}}}\n{event}\n\
         {{\"type\":\"attachment\",\"length\":3,\"filename\":\"a\"}}\n\0\n\0\n\
         {{\"type\":\"session\"}}\n{{\"sid\":\"x\"}}\n",
        event.len()
    )
    .into_bytes();
    let (mut accepted, mut refused) = (0, 0);
    for _ in 0..20_000 {
        let mut data = seed.clone();
        for _ in 0..=random.below(3) {
            let at = random.below(data.len() + 1);
            match random.below(5) {
                0 => data.truncate(at),
                1 => {
                    let end = data.len().min(at + random.below(20));
                    data.drain(at..end);
                }
                2 if at < data.len() => data[at] = random.next() as u8,
                _ => {
                    data.splice(at..at, random.pick(PIECES).iter().copied());
                }
            }
        }
        let _ = peek_envelope_dsn(&data);
        match Envelope::from_slice(&data) {
            Err(error) => {
                refused += 1;
                assert!(!error.to_string().is_empty());
            }
            Ok(envelope) => {
                accepted += 1;
                let mut bytes = 0;
                for (header, item) in envelope.into_items() {
                    match item {
                        EnvelopeItem::Event(event) => drop(read(&event)),
                        EnvelopeItem::Other(payload) => {
                            assert!(header.length.is_none_or(|length| length == payload.len()));
                            bytes += payload.len();
                        }
                    }
                }
                assert!(bytes <= data.len());
            }
        }
    }
    assert!(accepted > 500 && refused > 500, "{accepted} / {refused}");
}

#[test]
fn reports_and_sessions_with_junk_never_panic() {
    let mut random = Random(0xd1b5_4a32_d192_ed03);
    let report = json!({"csp-report": {
        "document-uri": "https://shop.example/", "referrer": "", "blocked-uri": "inline",
        "effective-directive": "script-src", "violated-directive": "script-src 'self' a:b",
        "original-policy": "x", "status-code": 200, "source-file": "f", "line-number": 1,
        "column-number": 2, "script-sample": "s", "disposition": "enforce"}});
    let session = json!({"sid": "8333339f-5675-4f89-a9a0-1c935255ab58", "did": "u", "seq": 1,
        "init": true, "timestamp": "2026-12-29T13:00:00Z", "started": "2026-12-29T13:00:00Z",
        "duration": 1.5, "status": "ok", "errors": 0, "abnormal_mechanism": "x",
        "attrs": {"release": "r", "environment": "e", "ip_address": "::1", "user_agent": "a"}});
    let sessions = json!({"attrs": {"release": "r"}, "aggregates": [
        {"started": "2026-12-29T13:00:00Z", "did": "u", "exited": 1, "errored": 1,
         "unhandled": 1, "abnormal": 1, "crashed": 1}]});
    for seed in [report, session, sessions] {
        let mut paths = Vec::new();
        places(&seed, "", &mut paths);
        for _ in 0..4_000 {
            let mut payload = seed.clone();
            *payload.pointer_mut(random.pick(&paths)).expect("a place") = random.junk();
            let bytes = payload.to_string().into_bytes();
            if let Ok(Some(event)) = csp_event(&bytes) {
                read(&event);
            }
            if let Ok(update) = SessionUpdate::parse(&bytes) {
                update.is_errored();
            }
            if let Ok(sums) = SessionAggregates::parse(&bytes) {
                for item in &sums.aggregates {
                    assert!(item.total() >= item.all_errored());
                }
            }
        }
    }
}

#[test]
fn nesting_is_refused_before_it_exhausts_the_stack() {
    let deep = "[".repeat(1_000_000);
    let error = |data: String| {
        Envelope::from_slice(data.as_bytes())
            .unwrap_err()
            .to_string()
    };
    assert!(error(format!("{{}}\n{{\"type\":\"event\"}}\n{{\"a\":{deep}")).contains("recursion"));
    let short = &deep[..4000];
    assert_eq!(
        error(format!("{{}}\n{{\"type\":\"x\",\"a\":{short}")),
        "invalid item header"
    );
    assert!(csp_event(format!("{{\"csp-report\":{{\"a\":{short}").as_bytes()).is_err());
    assert!(SessionUpdate::parse(format!("{{\"attrs\":{deep}").as_bytes()).is_err());
    assert_eq!(
        peek_envelope_dsn(format!("{{\"dsn\":{short}").as_bytes()),
        None
    );

    // The deepest value that is accepted, read as an exception's message.
    let value = format!("{}{}", "[".repeat(120), "]".repeat(120));
    let payload: Value =
        serde_json::from_str(&format!("{{\"exception\":[{{\"value\":{value}}}]}}")).unwrap();
    let (_, exception) = Event::new(&payload).unwrap().exceptions().next().unwrap();
    assert_eq!(exception.value().unwrap(), value);
}

/// The largest envelope, in the shapes that cost most per byte. Quadratic
/// work would take hours here.
#[test]
fn the_largest_envelopes_are_read_in_linear_time() {
    let room = MAX_ENVELOPE_BYTES - 200;
    let event = |entry: &str, before: &str, after: &str| {
        let mut data = format!("{{}}\n{{\"type\":\"event\"}}\n{before}");
        data.push_str(&format!("{entry},").repeat(room / (entry.len() + 1)));
        write!(data, "{entry}{after}").expect("written");
        data
    };
    for (data, exceptions) in [
        (event("null", "{\"exception\":[", "]}"), 0),
        (event("{}", "{\"exception\":[", "]}"), room / 3 + 1),
        (event("1", "{\"exception\":[{\"value\":[", "]}]}"), 1),
    ] {
        let envelope = Envelope::from_slice(data.as_bytes()).unwrap();
        let (_, EnvelopeItem::Event(event)) = envelope.into_items().next().unwrap() else {
            panic!("an event");
        };
        let event = Event::new(&event).unwrap();
        assert_eq!(event.exceptions().count(), exceptions);
        let first = event.exceptions().next();
        first.and_then(|(_, exception)| exception.value());
    }
    let policy = "https://a.example ".repeat(3_000);
    let report = json!({"csp-report": {"violated-directive": format!("img-src {policy}"),
        "document-uri": "https://a.example/"}});
    let event = csp_event(report.to_string().as_bytes()).unwrap().unwrap();
    assert_eq!(event["culprit"].as_str().unwrap().len(), 7 + 3_000 * 7);
}

/// The largest reports, with each pair of fields filled in several ways.
#[test]
fn events_made_from_reports_keep_to_a_size_limit() {
    let half = MAX_REPORT_BYTES / 2 - 200;
    let fillings = [
        "a".repeat(half),
        " b".repeat(half / 2),
        format!("{}:", "a".repeat(half)),
        "https://a.example ".repeat(half / 18),
        "app://page".to_owned(),
    ];
    let fields = [
        "document-uri",
        "blocked-uri",
        "referrer",
        "original-policy",
        "violated-directive",
    ];
    for (at, first) in fields.iter().enumerate() {
        for second in &fields[at + 1..] {
            for a in &fillings {
                for b in &fillings {
                    let mut report = json!({"effective-directive": "img-src"});
                    report[first] = json!(a);
                    report[second] = json!(b);
                    let report = json!({ "csp-report": report }).to_string();
                    let event = csp_event(report.as_bytes()).unwrap().unwrap();
                    let bytes = event.to_string().len();
                    assert!(
                        bytes < 8 * MAX_REPORT_BYTES,
                        "{first} and {second}: an event of {bytes} bytes"
                    );
                }
            }
        }
    }
}
