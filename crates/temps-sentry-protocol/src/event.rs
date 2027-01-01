// SPDX-FileCopyrightText: 2018-2024 Functional Software, Inc. dba Sentry
// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Adapted from Sentry's Relay 24.12.1 and changed by Temps Contributors:
// which fields an event has and how each reads a wrong type; the code is new.
// See PROVENANCE.md.

//! The fields of an event Temps stores in columns and groups by.
//!
//! [`Event`] borrows the event's JSON and reads a field when asked for it.
//! The JSON itself stays what the SDK sent, and is stored whole.

use std::borrow::Cow;
use std::fmt;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

/// The id an SDK gives an event: a UUID, written as 32 lowercase hex digits.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(transparent)]
pub struct EventId(Uuid);

impl EventId {
    pub fn parse(text: &str) -> Option<Self> {
        Uuid::parse_str(text).ok().map(Self)
    }

    /// All zeros, which names no event.
    pub fn is_nil(self) -> bool {
        self.0.is_nil()
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.as_simple().fmt(f)
    }
}

/// An event's JSON object.
#[derive(Clone, Copy, Debug)]
pub struct Event<'a>(&'a Map<String, Value>);

impl<'a> Event<'a> {
    /// `None` if the payload is not a JSON object.
    pub fn new(payload: &'a Value) -> Option<Self> {
        payload.as_object().map(Self)
    }

    pub fn id(self) -> Option<EventId> {
        EventId::parse(string(self.0, "event_id")?)
    }

    pub fn release(self) -> Option<Cow<'a, str>> {
        printed(self.0, "release")
    }

    pub fn environment(self) -> Option<&'a str> {
        string(self.0, "environment")
    }

    pub fn server_name(self) -> Option<&'a str> {
        string(self.0, "server_name")
    }

    pub fn platform(self) -> Option<&'a str> {
        string(self.0, "platform")
    }

    pub fn transaction(self) -> Option<&'a str> {
        string(self.0, "transaction")
    }

    pub fn sdk_name(self) -> Option<&'a str> {
        string(self.0.get("sdk")?.as_object()?, "name")
    }

    pub fn sdk_version(self) -> Option<&'a str> {
        string(self.0.get("sdk")?.as_object()?, "version")
    }

    pub fn user(self) -> Option<User<'a>> {
        let user = either(self.0, "user", "sentry.interfaces.User")?.as_object()?;
        Some(User {
            id: printed(user, "id"),
            email: string(user, "email"),
            username: printed(user, "username"),
            ip_address: string(user, "ip_address").filter(|ip| is_ip_address(ip)),
        })
    }

    /// The exceptions, oldest first, each with its position in the list the
    /// SDK sent; entries that are not objects are skipped.
    pub fn exceptions(self) -> impl Iterator<Item = (usize, Exception<'a>)> {
        let entries = either(self.0, "exception", "sentry.interfaces.Exception")
            .map(list)
            .unwrap_or_default();
        entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| Some((index, Exception(entry.as_object()?))))
    }

    /// A stack sent beside the exceptions rather than in one.
    pub fn stacktrace(self) -> Option<Stacktrace<'a>> {
        Stacktrace::of(self.0)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct User<'a> {
    pub id: Option<Cow<'a, str>>,
    pub email: Option<&'a str>,
    pub username: Option<Cow<'a, str>>,
    /// An address, or `{{auto}}` for "the one the event came from".
    pub ip_address: Option<&'a str>,
}

/// One error of a chain or group.
#[derive(Clone, Copy, Debug)]
pub struct Exception<'a>(&'a Map<String, Value>);

impl<'a> Exception<'a> {
    pub fn ty(self) -> Option<&'a str> {
        string(self.0, "type")
    }

    /// The message. SDKs also send what was thrown as it is, so anything
    /// but text reads as JSON, with sorted keys to keep its grouping stable.
    pub fn value(self) -> Option<Cow<'a, str>> {
        match self.0.get("value")? {
            Value::Null => None,
            Value::String(text) => Some(text.into()),
            other => serde_json::to_string(&SortedKeys(other))
                .ok()
                .map(Cow::Owned),
        }
    }

    pub fn module(self) -> Option<&'a str> {
        string(self.0, "module")
    }

    pub fn thread_id(self) -> Option<Cow<'a, str>> {
        match self.0.get("thread_id")? {
            Value::String(id) => Some(id.into()),
            // Thread ids are unsigned; some SDKs print them as signed.
            Value::Number(id) => id
                .as_u64()
                .or_else(|| id.as_i64().map(i64::cast_unsigned))
                .map(|id| id.to_string().into()),
            _ => None,
        }
    }

    pub fn stacktrace(self) -> Option<Stacktrace<'a>> {
        Stacktrace::of(self.0)
    }
}

/// A stack trace's JSON object.
#[derive(Clone, Copy, Debug)]
pub struct Stacktrace<'a>(&'a Map<String, Value>);

impl<'a> Stacktrace<'a> {
    fn of(owner: &'a Map<String, Value>) -> Option<Self> {
        either(owner, "stacktrace", "sentry.interfaces.Stacktrace")?
            .as_object()
            .map(Self)
    }

    /// The frames, oldest call first; entries that are not objects are
    /// skipped. `None` if there is no list of frames.
    pub fn frames(self) -> Option<impl Iterator<Item = Frame<'a>>> {
        let frames = self.0.get("frames")?.as_array()?;
        Some(
            frames
                .iter()
                .filter_map(|frame| frame.as_object().map(Frame::read)),
        )
    }
}

/// One call of a stack. Serializes to the frame's JSON without the fields
/// that were missing or malformed.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Frame<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abs_path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lineno: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colno: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_app: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_context: Option<Vec<&'a str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_line: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_context: Option<Vec<&'a str>>,
}

impl<'a> Frame<'a> {
    fn read(frame: &'a Map<String, Value>) -> Self {
        Self {
            filename: string(frame, "filename"),
            abs_path: string(frame, "abs_path"),
            function: string(frame, "function"),
            module: string(frame, "module"),
            lineno: unsigned(frame, "lineno"),
            colno: unsigned(frame, "colno"),
            in_app: frame.get("in_app").and_then(Value::as_bool),
            pre_context: strings(frame, "pre_context"),
            context_line: string(frame, "context_line"),
            post_context: strings(frame, "post_context"),
        }
    }
}

/// `key`, or its name in the older protocol. A `null` under the current name
/// still counts: the SDK said there is nothing.
fn either<'a>(fields: &'a Map<String, Value>, key: &str, older: &str) -> Option<&'a Value> {
    fields.get(key).or_else(|| fields.get(older))
}

fn string<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    fields.get(key)?.as_str()
}

fn strings<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<Vec<&'a str>> {
    let values = fields.get(key)?.as_array()?;
    Some(values.iter().filter_map(Value::as_str).collect())
}

/// Text, or a scalar as an SDK's language would print it: ids and releases
/// arrive as numbers, and stored values keep the spelling they always had
/// (`True`, and no fraction).
fn printed<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<Cow<'a, str>> {
    /// Beyond this a float no longer holds every integer exactly.
    const EXACT: f64 = 9_007_199_254_740_992.0;
    match fields.get(key)? {
        Value::String(text) => Some(text.into()),
        Value::Bool(true) => Some("True".into()),
        Value::Bool(false) => Some("False".into()),
        Value::Number(number) => {
            if number.is_f64() {
                let number = number.as_f64().filter(|n| n.abs() < EXACT)?;
                Some(number.trunc().to_string().into())
            } else {
                Some(number.to_string().into())
            }
        }
        _ => None,
    }
}

/// A line or column number; some SDKs send them as floats.
fn unsigned(fields: &Map<String, Value>, key: &str) -> Option<u64> {
    let number = fields.get(key)?.as_number()?;
    number.as_u64().or_else(|| {
        let float = number.as_f64().filter(|_| number.is_f64())?;
        // The cast truncates; out of range it would saturate instead.
        (float > -1.0 && float < 18_446_744_073_709_551_616.0).then_some(float as u64)
    })
}

/// The entries of `{"values": [..]}`, of a plain list, or a lone entry.
fn list(value: &Value) -> &[Value] {
    match value {
        Value::Array(entries) => entries,
        Value::Object(fields) => match fields.get("values") {
            Some(Value::Array(entries)) => entries,
            Some(_) => &[],
            None if fields.is_empty() => &[],
            None => std::slice::from_ref(value),
        },
        _ => &[],
    }
}

pub(crate) fn is_ip_address(text: &str) -> bool {
    text == "{{auto}}" || text.parse::<IpAddr>().is_ok()
}

/// Serializes objects by key, whatever order `serde_json` keeps them in.
struct SortedKeys<'a>(&'a Value);

impl Serialize for SortedKeys<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(fields) => {
                let mut fields: Vec<_> = fields.iter().collect();
                fields.sort_unstable_by_key(|(key, _)| *key);
                serializer.collect_map(fields.into_iter().map(|(k, v)| (k, SortedKeys(v))))
            }
            Value::Array(entries) => serializer.collect_seq(entries.iter().map(SortedKeys)),
            scalar => scalar.serialize(serializer),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "9ec79c33ec9942ab8353589fcb2e04dc";

    fn read(payload: &Value) -> Event<'_> {
        Event::new(payload).expect("an object")
    }

    fn values(payload: &Value) -> Vec<(usize, Option<String>)> {
        read(payload)
            .exceptions()
            .map(|(index, exception)| (index, exception.value().map(Cow::into_owned)))
            .collect()
    }

    #[test]
    fn only_an_object_is_an_event() {
        for payload in [json!(null), json!([]), json!("event"), json!(1)] {
            assert!(Event::new(&payload).is_none(), "{payload}");
        }
        assert!(Event::new(&json!({})).is_some());
    }

    #[test]
    fn event_ids_are_uuids_in_any_spelling() {
        for spelling in [
            ID.to_owned(),
            ID.to_uppercase(),
            "9ec79c33-ec99-42ab-8353-589fcb2e04dc".into(),
            "{9ec79c33-ec99-42ab-8353-589fcb2e04dc}".into(),
            "urn:uuid:9ec79c33-ec99-42ab-8353-589fcb2e04dc".into(),
        ] {
            let payload = json!({ "event_id": spelling });
            assert_eq!(read(&payload).id().unwrap().to_string(), ID);
        }
        for wrong in [
            json!(null),
            json!(7),
            json!(""),
            json!(&ID[1..]),
            json!([ID]),
        ] {
            assert_eq!(read(&json!({ "event_id": wrong })).id(), None, "{wrong}");
        }
        assert!(EventId::parse(&"0".repeat(32)).unwrap().is_nil());
    }

    #[test]
    fn releases_and_ids_may_be_scalars() {
        for (sent, read_as) in [
            (json!("shop@1.2.3"), Some("shop@1.2.3")),
            (json!(" x "), Some(" x ")),
            (json!(""), Some("")),
            (json!(42), Some("42")),
            (json!(-7), Some("-7")),
            (json!(u64::MAX), Some("18446744073709551615")),
            (json!(1.9), Some("1")),
            (json!(-0.5), Some("-0")),
            (json!(9007199254740991.0), Some("9007199254740991")),
            (json!(9007199254740992.0), None),
            (json!(1e300), None),
            (json!(true), Some("True")),
            (json!(false), Some("False")),
            (json!(null), None),
            (json!([1]), None),
            (json!({"a": 1}), None),
        ] {
            let payload = json!({"release": sent, "user": {"id": sent, "username": sent}});
            let event = read(&payload);
            let user = event.user().unwrap();
            assert_eq!(event.release().as_deref(), read_as, "{sent}");
            assert_eq!(user.id.as_deref(), read_as, "{sent}");
            assert_eq!(user.username.as_deref(), read_as, "{sent}");
        }
    }

    #[test]
    fn other_names_must_be_text() {
        let good = json!({"environment": "qa", "server_name": "h", "platform": "python",
            "transaction": "GET /", "sdk": {"name": "sentry.x", "version": "1"},
            "user": {"email": "a@example.com"}});
        let event = read(&good);
        assert_eq!(event.environment(), Some("qa"));
        assert_eq!(event.server_name(), Some("h"));
        assert_eq!(event.platform(), Some("python"));
        assert_eq!(event.transaction(), Some("GET /"));
        assert_eq!(event.sdk_name(), Some("sentry.x"));
        assert_eq!(event.sdk_version(), Some("1"));
        assert_eq!(event.user().unwrap().email, Some("a@example.com"));
        for wrong in [json!(null), json!(1), json!(true), json!(["x"]), json!({})] {
            let bad = json!({"environment": wrong, "server_name": wrong, "platform": wrong,
                "transaction": wrong, "sdk": {"name": wrong, "version": "1"},
                "user": {"email": wrong}});
            let event = read(&bad);
            assert_eq!(event.environment(), None);
            assert_eq!(event.server_name(), None);
            assert_eq!(event.platform(), None);
            assert_eq!(event.transaction(), None);
            assert_eq!(event.sdk_name(), None);
            assert_eq!(event.sdk_version(), Some("1"), "the other field is kept");
            assert_eq!(event.user().unwrap().email, None);
        }
        assert_eq!(read(&json!({"user": "x"})).user(), None);
        assert_eq!(read(&json!({"sdk": ["x"]})).sdk_name(), None);
    }

    #[test]
    fn user_addresses_are_checked_and_kept_as_written() {
        for (sent, kept) in [
            ("192.0.2.1", true),
            ("2001:DB8::1", true),
            ("{{auto}}", true),
            ("", false),
            ("192.0.2.1:80", false),
            ("host.example", false),
        ] {
            let payload = json!({"user": {"id": "u", "ip_address": sent}});
            let user = read(&payload).user().unwrap();
            assert_eq!(user.ip_address, kept.then_some(sent), "{sent}");
            assert_eq!(user.id.as_deref(), Some("u"));
        }
    }

    #[test]
    fn the_older_names_are_read_only_when_the_current_one_is_absent() {
        let older = json!({
            "sentry.interfaces.User": {"id": "old"},
            "sentry.interfaces.Exception": [{"value": "old",
                "sentry.interfaces.Stacktrace": {"frames": []}}],
            "sentry.interfaces.Stacktrace": {"frames": []},
        });
        let event = read(&older);
        assert_eq!(event.user().unwrap().id.as_deref(), Some("old"));
        assert_eq!(values(&older), [(0, Some("old".into()))]);
        assert!(event.exceptions().next().unwrap().1.stacktrace().is_some());
        assert!(event.stacktrace().is_some());

        let mut both = older;
        for key in ["user", "exception", "stacktrace"] {
            both[key] = Value::Null;
        }
        assert_eq!(read(&both).user(), None);
        assert_eq!(values(&both), []);
        assert!(read(&both).stacktrace().is_none());
    }

    #[test]
    fn exceptions_come_as_a_list_a_wrapped_list_or_one() {
        let one = json!({"type": "A", "value": "1"});
        for exception in [one.clone(), json!([one]), json!({"values": [one]})] {
            let payload = json!({ "exception": exception });
            assert_eq!(values(&payload), [(0, Some("1".into()))]);
        }
        let mixed = json!({"exception": {"values": [null, 7, one, "x", {}]}});
        assert_eq!(values(&mixed), [(2, Some("1".into())), (4, None)]);
        for none in [
            json!({}),
            json!(null),
            json!("A: 1"),
            json!([]),
            json!({"values": null}),
            json!({"values": one}),
        ] {
            assert_eq!(values(&json!({ "exception": none })), [], "{none}");
        }
    }

    #[test]
    fn thrown_values_that_are_not_text_read_as_json_with_sorted_keys() {
        let payload: Value =
            serde_json::from_str(r#"{"exception": [{"value": {"z": 1, "a": {"y": null, "b": [1.0, {"d": 2, "c": "é\u0000\""}]}}}, {"value": 7}, {"value": true}, {"value": ""}, {"value": null}]}"#)
                .unwrap();
        assert_eq!(
            values(&payload)
                .into_iter()
                .map(|(_, value)| value)
                .collect::<Vec<_>>(),
            [
                Some(r#"{"a":{"b":[1.0,{"c":"é\u0000\"","d":2}],"y":null},"z":1}"#.to_owned()),
                Some("7".into()),
                Some("true".into()),
                Some(String::new()),
                None,
            ]
        );
    }

    #[test]
    fn thread_ids_are_text_or_unsigned() {
        for (sent, read_as) in [
            (json!("main"), Some("main")),
            (json!(42), Some("42")),
            (json!(u64::MAX), Some("18446744073709551615")),
            (json!(-1), Some("18446744073709551615")),
            (json!(1.0), None),
            (json!(true), None),
            (json!(null), None),
        ] {
            let payload = json!({"exception": [{ "thread_id": sent }]});
            let (_, exception) = read(&payload).exceptions().next().unwrap();
            assert_eq!(exception.thread_id().as_deref(), read_as, "{sent}");
        }
    }

    #[test]
    fn a_frame_keeps_what_is_well_formed() {
        let good = json!({"filename": "a.py", "abs_path": "/a.py", "function": "f", "module": "a",
            "lineno": 7, "colno": 3, "in_app": true, "pre_context": ["x"], "context_line": "y",
            "post_context": []});
        let payload = json!({"stacktrace": {"frames": [good, null, 1,
            {"filename": 1, "abs_path": [], "function": {}, "module": null, "lineno": "7",
             "colno": -1, "in_app": "yes", "pre_context": "x", "context_line": 2, "post_context": {}},
            {"function": "g", "lineno": 7.9, "colno": -0.5, "pre_context": ["a", null, 3, "b"]},
            {"lineno": 1e40, "colno": u64::MAX}]}});
        let frames: Vec<_> = read(&payload)
            .stacktrace()
            .unwrap()
            .frames()
            .unwrap()
            .collect();
        assert_eq!(
            serde_json::to_value(frames).unwrap(),
            json!([good, {},
                {"function": "g", "lineno": 7, "colno": 0, "pre_context": ["a", "b"]},
                {"colno": u64::MAX}])
        );
        for none in [json!({}), json!({"frames": null}), json!({"frames": {}})] {
            let payload = json!({ "stacktrace": none });
            assert!(read(&payload).stacktrace().unwrap().frames().is_none());
        }
        assert!(read(&json!({"stacktrace": []})).stacktrace().is_none());
    }
}
