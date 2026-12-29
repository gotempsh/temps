// SPDX-FileCopyrightText: 2018-2024 Functional Software, Inc. dba Sentry
// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Adapted from Sentry's Relay 24.12.1 and changed by Temps Contributors:
// the wording of the framing errors is Relay's; the parser is Temps's own.
// See PROVENANCE.md.

//! Envelopes: the framing Sentry SDKs send everything in.
//!
//! Headers are single-line JSON. A payload with a `length` may hold any
//! bytes, newlines included; one without ends at the next newline.
//!
//! ```text
//! {envelope header}\n
//! {item header}\n
//! payload\n
//! {item header}\n
//! payload
//! ```

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

use crate::event::EventId;

/// Largest envelope read, after decompression.
pub const MAX_ENVELOPE_BYTES: usize = 10 * 1024 * 1024;
/// Longest header line, of the envelope or of an item.
pub const MAX_HEADER_BYTES: usize = 8 * 1024;
/// Most items in one envelope.
pub const MAX_ITEMS: usize = 1000;

/// Why an envelope was refused as a whole. The text reaches SDK users in the
/// HTTP response.
#[derive(Debug, Error)]
pub enum EnvelopeError {
    #[error("unexpected end of file")]
    UnexpectedEof,
    #[error("missing envelope header")]
    MissingHeader,
    #[error("missing newline after header or payload")]
    MissingNewline,
    #[error("invalid envelope header")]
    InvalidHeader(#[source] serde_json::Error),
    #[error("invalid item header")]
    InvalidItemHeader(#[source] serde_json::Error),
    #[error("envelope exceeds the 10 MiB body, 8 KiB header, or 1000 item limit")]
    LimitExceeded,
    #[error("Invalid item payload: {reason}")]
    InvalidPayload { reason: String },
}

/// What an item holds, from the `type` of its header.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ItemType {
    Event,
    Transaction,
    /// A CSP report already in event form.
    Security,
    /// A browser report as the browser sent it.
    RawSecurity,
    /// A Network Error Logging report.
    Nel,
    Attachment,
    FormData,
    UnrealReport,
    /// The older form of user feedback.
    UserReport,
    #[serde(rename = "feedback")]
    Feedback,
    Session,
    /// Sessions already summed by the SDK.
    Sessions,
    /// Metrics of the retired StatsD format.
    Statsd,
    MetricBuckets,
    ClientReport,
    Profile,
    ProfileChunk,
    ReplayEvent,
    ReplayRecording,
    ReplayVideo,
    CheckIn,
    Log,
    TraceMetric,
    Span,
    /// A type this version does not know.
    #[serde(other)]
    Unknown,
}

impl ItemType {
    /// The type's name on the wire. A fixed set, safe as a metric label.
    pub fn name(self) -> &'static str {
        match self {
            Self::Event => "event",
            Self::Transaction => "transaction",
            Self::Security => "security",
            Self::RawSecurity => "raw_security",
            Self::Nel => "nel",
            Self::Attachment => "attachment",
            Self::FormData => "form_data",
            Self::UnrealReport => "unreal_report",
            Self::UserReport => "user_report",
            Self::Feedback => "feedback",
            Self::Session => "session",
            Self::Sessions => "sessions",
            Self::Statsd => "statsd",
            Self::MetricBuckets => "metric_buckets",
            Self::ClientReport => "client_report",
            Self::Profile => "profile",
            Self::ProfileChunk => "profile_chunk",
            Self::ReplayEvent => "replay_event",
            Self::ReplayRecording => "replay_recording",
            Self::ReplayVideo => "replay_video",
            Self::CheckIn => "check_in",
            Self::Log => "log",
            Self::TraceMetric => "trace_metric",
            Self::Span => "span",
            Self::Unknown => "unknown",
        }
    }
}

/// The header line of an item.
#[derive(Clone, Debug, Deserialize)]
pub struct ItemHeader {
    #[serde(rename = "type")]
    pub ty: ItemType,
    /// Payload bytes. Absent means "up to the next newline"; `null` is
    /// refused, since guessing would read the payload as headers.
    #[serde(default, deserialize_with = "present")]
    pub length: Option<usize>,
    pub content_type: Option<String>,
    pub item_count: Option<usize>,
    /// Every other field, such as an attachment's `filename`.
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    usize::deserialize(d).map(Some)
}

#[derive(Debug)]
pub enum EnvelopeItem<'a> {
    /// An error event, as the JSON the SDK sent. Read it with
    /// [`crate::event::Event`].
    Event(Value),
    /// The untouched payload of any other type.
    Other(&'a [u8]),
}

/// The envelope header. Only the event id matters to Temps; the rest (SDK,
/// trace, send time) is not looked at, so a mistake there loses nothing.
#[derive(Deserialize)]
struct EnvelopeHeader {
    event_id: Option<EventId>,
}

#[derive(Deserialize)]
struct DsnHeader {
    dsn: Option<String>,
}

/// An envelope split into its items.
#[derive(Debug)]
pub struct Envelope<'a> {
    event_id: Option<EventId>,
    items: Vec<(ItemHeader, EnvelopeItem<'a>)>,
}

impl<'a> Envelope<'a> {
    /// Split `data` into items. Payloads are not checked, except that an
    /// event must be JSON.
    pub fn from_slice(data: &'a [u8]) -> Result<Self, EnvelopeError> {
        if data.len() > MAX_ENVELOPE_BYTES {
            return Err(EnvelopeError::LimitExceeded);
        }
        if data.is_empty() {
            return Err(EnvelopeError::MissingHeader);
        }
        let (line, mut rest) = header_line(data)?;
        let header: EnvelopeHeader = json_object(line).map_err(EnvelopeError::InvalidHeader)?;

        let mut items = Vec::new();
        while !rest.is_empty() {
            if items.len() >= MAX_ITEMS {
                return Err(EnvelopeError::LimitExceeded);
            }
            let (line, after) = header_line(rest)?;
            let header: ItemHeader =
                serde_json::from_slice(line).map_err(EnvelopeError::InvalidItemHeader)?;
            if line.len() == rest.len() {
                // No newline, so no payload either.
                return Err(EnvelopeError::UnexpectedEof);
            }
            let payload;
            (payload, rest) = match header.length {
                None => split_line(after),
                Some(length) => {
                    let (payload, after) = after
                        .split_at_checked(length)
                        .ok_or(EnvelopeError::UnexpectedEof)?;
                    match after.split_first() {
                        None => (payload, after),
                        Some((b'\n', after)) => (payload, after),
                        Some(_) => return Err(EnvelopeError::MissingNewline),
                    }
                }
            };
            let item = if header.ty == ItemType::Event {
                EnvelopeItem::Event(serde_json::from_slice(payload).map_err(|error| {
                    EnvelopeError::InvalidPayload {
                        reason: format!("Failed to parse event: {error}"),
                    }
                })?)
            } else {
                EnvelopeItem::Other(payload)
            };
            items.push((header, item));
        }
        Ok(Self {
            event_id: header.event_id,
            items,
        })
    }

    /// The event id of the envelope header. It wins over the one in the
    /// event's payload, which SDKs may leave out.
    pub fn event_id(&self) -> Option<EventId> {
        self.event_id
    }

    pub fn items(&self) -> impl ExactSizeIterator<Item = &(ItemHeader, EnvelopeItem<'a>)> {
        self.items.iter()
    }

    pub fn into_items(self) -> impl ExactSizeIterator<Item = (ItemHeader, EnvelopeItem<'a>)> {
        self.items.into_iter()
    }
}

/// The DSN an envelope header names, reading nothing else.
///
/// Browser SDKs that go through a tunnel put it there so the tunnel can tell
/// which project the envelope is for. This runs before authentication, so a
/// missing, oversized or malformed header is "no DSN", not an error.
pub fn peek_envelope_dsn(data: &[u8]) -> Option<String> {
    let (line, _) = header_line(data).ok()?;
    let header: DsnHeader = json_object(line).ok()?;
    header.dsn.filter(|dsn| !dsn.is_empty())
}

/// The first line and what follows it.
fn split_line(data: &[u8]) -> (&[u8], &[u8]) {
    match data.iter().position(|byte| *byte == b'\n') {
        Some(end) => (&data[..end], &data[end + 1..]),
        None => (data, &[]),
    }
}

fn header_line(data: &[u8]) -> Result<(&[u8], &[u8]), EnvelopeError> {
    let (line, rest) = split_line(data);
    if line.len() > MAX_HEADER_BYTES {
        return Err(EnvelopeError::LimitExceeded);
    }
    Ok((line, rest))
}

/// `serde` also reads a struct from an array of its fields; a header is
/// always an object.
fn json_object<'de, T: Deserialize<'de>>(line: &'de [u8]) -> Result<T, serde_json::Error> {
    if line.trim_ascii_start().first() == Some(&b'[') {
        return Err(serde::de::Error::custom("expected an object"));
    }
    serde_json::from_slice(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "9ec79c33ec9942ab8353589fcb2e04dc";

    fn error(data: &[u8]) -> String {
        Envelope::from_slice(data).expect_err("refused").to_string()
    }

    #[test]
    fn payloads_are_byte_exact_and_the_items_after_them_are_read() {
        let payload = b"\xff\x00first\nsecond\r\n";
        let mut data = format!(
            "{{\"event_id\":\"{ID}\"}}\n{{\"type\":\"attachment\",\"length\":{},\"filename\":\"synthetic.bin\"}}\n",
            payload.len()
        )
        .into_bytes();
        data.extend_from_slice(payload);
        data.extend_from_slice(b"\n{\"type\":\"event\"}\n{\"level\":\"error\"}");
        data.extend_from_slice(b"\n{\"type\":\"log\",\"item_count\":0}\n{\"items\":[]}");
        let envelope = Envelope::from_slice(&data).unwrap();
        assert_eq!(envelope.event_id().unwrap().to_string(), ID);
        let items: Vec<_> = envelope.into_items().collect();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].0.other["filename"], "synthetic.bin");
        assert!(matches!(items[0].1, EnvelopeItem::Other(bytes) if bytes == payload));
        assert!(matches!(&items[1].1, EnvelopeItem::Event(event) if event["level"] == "error"));
        assert_eq!(items[2].0.ty, ItemType::Log);
        assert_eq!(items[2].0.item_count, Some(0));
        assert!(matches!(items[2].1, EnvelopeItem::Other(b"{\"items\":[]}")));
    }

    #[test]
    fn a_length_counts_bytes_and_allows_newlines() {
        let payload = "{\n\"message\":\"Synthetic ☃\"\n}";
        let data = format!(
            "{{}}\n{{\"type\":\"event\",\"length\":{}}}\n{payload}",
            payload.len()
        );
        assert_eq!(
            Envelope::from_slice(data.as_bytes()).unwrap().items().len(),
            1
        );
    }

    #[test]
    fn without_a_length_the_payload_ends_at_the_newline_and_keeps_a_carriage_return() {
        for data in [
            b"{}\n{\"type\":\"future\"}\nabc\r\n".as_slice(),
            b"{}\n{\"type\":\"future\"}\nabc\r",
        ] {
            let envelope = Envelope::from_slice(data).unwrap();
            let (header, item) = envelope.items().next().unwrap();
            assert_eq!(header.ty, ItemType::Unknown);
            assert!(matches!(item, EnvelopeItem::Other(b"abc\r")));
        }
    }

    #[test]
    fn empty_envelopes_and_empty_payloads() {
        for data in [b"{}".as_slice(), b"{}\n"] {
            assert_eq!(Envelope::from_slice(data).unwrap().items().len(), 0);
        }
        for suffix in ["", "\n", "\n{\"type\":\"future\",\"length\":0}\n"] {
            let data = format!("{{}}\n{{\"type\":\"attachment\",\"length\":0}}\n{suffix}");
            assert!(Envelope::from_slice(data.as_bytes()).is_ok(), "{suffix:?}");
        }
    }

    #[test]
    fn broken_framing_is_refused_with_its_reason() {
        for (data, reason) in [
            ("", "missing envelope header"),
            ("[]", "invalid envelope header"),
            (" [\"x\"]", "invalid envelope header"),
            ("{\"event_id\":7}", "invalid envelope header"),
            ("{\"event_id\":\"xyz\"}", "invalid envelope header"),
            ("{}\n\n", "invalid item header"),
            ("{}\nnot-json\n{}", "invalid item header"),
            ("{}\n{\"length\":1}\nx", "invalid item header"),
            (
                "{}\n{\"type\":\"attachment\",\"length\":null}\nx",
                "invalid item header",
            ),
            (
                "{}\n{\"type\":\"attachment\",\"length\":-1}\nx",
                "invalid item header",
            ),
            (
                "{}\n{\"type\":\"attachment\",\"length\":1.5}\nx",
                "invalid item header",
            ),
            (
                "{}\n{\"type\":\"attachment\",\"length\":999999999999999999999999999}\nx",
                "invalid item header",
            ),
            (
                "{}\n{\"type\":\"attachment\",\"length\":18446744073709551615}\nx",
                "unexpected end of file",
            ),
            (
                "{}\n{\"type\":\"attachment\",\"length\":4}\nabc",
                "unexpected end of file",
            ),
            (
                "{}\n{\"type\":\"attachment\",\"length\":0}",
                "unexpected end of file",
            ),
            (
                "{}\n{\"type\":\"attachment\",\"length\":1}\nab",
                "missing newline after header or payload",
            ),
            (
                "{}\n{\"type\":\"attachment\",\"length\":1}\na\r\n",
                "missing newline after header or payload",
            ),
        ] {
            assert_eq!(error(data.as_bytes()), reason, "{data:?}");
        }
        assert!(error(b"{}\n{\"type\":\"event\"}\n\xff")
            .starts_with("Invalid item payload: Failed to parse event: "));
    }

    #[test]
    fn a_mistake_in_an_unused_header_field_loses_nothing() {
        let data = b"{\"sent_at\":\"yesterday\",\"trace\":7,\"sdk\":[],\"dsn\":{}}\n{\"type\":\"event\"}\n{}";
        assert_eq!(Envelope::from_slice(data).unwrap().items().len(), 1);
    }

    #[test]
    fn size_header_and_item_limits() {
        let limit = "envelope exceeds the 10 MiB body, 8 KiB header, or 1000 item limit";
        assert_eq!(error(&vec![b'x'; MAX_ENVELOPE_BYTES + 1]), limit);
        let long = "x".repeat(MAX_HEADER_BYTES);
        assert_eq!(error(format!("{{\"pad\":\"{long}\"}}").as_bytes()), limit);
        assert_eq!(
            error(format!("{{}}\n{{\"type\":\"future\",\"pad\":\"{long}\"}}\nx").as_bytes()),
            limit
        );
        let items = |count| {
            format!(
                "{{}}\n{}",
                "{\"type\":\"future\",\"length\":0}\n\n".repeat(count)
            )
        };
        assert!(Envelope::from_slice(items(MAX_ITEMS).as_bytes()).is_ok());
        assert_eq!(error(items(MAX_ITEMS + 1).as_bytes()), limit);
    }

    #[test]
    fn every_item_type_reads_its_own_name() {
        for name in [
            "event",
            "transaction",
            "security",
            "raw_security",
            "nel",
            "attachment",
            "form_data",
            "unreal_report",
            "user_report",
            "feedback",
            "session",
            "sessions",
            "statsd",
            "metric_buckets",
            "client_report",
            "profile",
            "profile_chunk",
            "replay_event",
            "replay_recording",
            "replay_video",
            "check_in",
            "log",
            "trace_metric",
            "span",
        ] {
            let ty: ItemType = serde_json::from_value(json!(name)).unwrap();
            assert_ne!(ty, ItemType::Unknown, "{name}");
            assert_eq!(ty.name(), name);
        }
        for name in ["", "Event", "something_new"] {
            let ty: ItemType = serde_json::from_value(json!(name)).unwrap();
            assert_eq!(ty, ItemType::Unknown, "{name}");
        }
    }

    #[test]
    fn the_dsn_is_read_from_the_envelope_header_only() {
        let dsn = "https://abc123@temps.example/7";
        let peek = |data: String| peek_envelope_dsn(data.as_bytes());
        let header = format!("{{\"event_id\":\"{ID}\",\"dsn\":\"{dsn}\"}}");
        assert_eq!(peek(header.clone()).as_deref(), Some(dsn));
        assert_eq!(
            peek(format!("{header}\r\n{{\"type\":\"event\"}}\n{{}}\n")).as_deref(),
            Some(dsn)
        );
        // Not even when the event id would be refused.
        assert_eq!(
            peek(format!("{{\"event_id\":1,\"dsn\":\"{dsn}\"}}")).as_deref(),
            Some(dsn)
        );
        for none in [
            String::new(),
            "not json\n{}\n".into(),
            "{}\n".into(),
            "{\"dsn\":\"\"}\n".into(),
            "{\"dsn\":7}\n".into(),
            "[\"https://abc123@temps.example/7\"]".into(),
            format!("{{}}\n{{\"type\":\"event\"}}\n{{\"dsn\":\"{dsn}\"}}\n"),
            format!(
                "{{\"dsn\":\"{dsn}\",\"pad\":\"{}\"}}",
                "x".repeat(MAX_HEADER_BYTES)
            ),
        ] {
            assert_eq!(peek(none.clone()), None, "{none:.80}");
        }
        assert_eq!(peek_envelope_dsn(&[0xff, 0xfe, b'\n']), None);
    }
}
