// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Incremental SSE usage extraction. Output strings and arrays are consumed,
//! never buffered. Each stream retains at most 128 JSON frames and one 128-byte
//! token, independently of the size of a terminal Responses event.
//!
//! Anthropic's Messages stream reports usage in pieces: `message_start` carries
//! `message.usage` (input and cache counts), and each `message_delta` carries a
//! top-level `usage` whose fields are cumulative and override what came before.
//! Fields a `message_delta` leaves out or sends as `null` keep their earlier
//! value, as Anthropic's SDKs accumulate them.

use crate::types::PromptTokensDetails;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum UsageKind {
    ChatCompletions,
    Responses,
    /// Anthropic's own Messages stream (`/ai/v1/messages`).
    AnthropicMessages,
}

/// Which Anthropic event a data line is, from its root `type`.
#[derive(Clone, Copy, PartialEq)]
enum AnthropicEvent {
    Other,
    MessageStart,
    MessageDelta,
    /// `message_stop`: the message ended as it should.
    MessageStop,
    /// An `error` event: the stream failed after its 200 status was sent.
    Error,
}

/// Bits of the Anthropic usage fields a line set to a number.
const INPUT_SET: u8 = 1;
const OUTPUT_SET: u8 = 2;
const CACHE_READ_SET: u8 = 4;
const CACHE_WRITE_SET: u8 = 8;

/// Anthropic usage so far in one stream. `input` is fresh input only:
/// Anthropic reports cache reads and writes beside it, not inside it.
#[derive(Clone, Copy, Default)]
struct AnthropicTotals {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
}

#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Root,
    Response,
    Usage,
    /// `usage.prompt_tokens_details` / `usage.input_tokens_details`.
    Details,
    /// Chat Completions only: the root `choices` array, and a choice in it.
    Choices,
    Choice,
    Other,
}

#[derive(Clone, Copy, PartialEq)]
enum Key {
    Type,
    Response,
    Usage,
    Input,
    Output,
    Details,
    Cached,
    CacheWrite,
    Choices,
    FinishReason,
    Other,
}

#[derive(Clone, Copy, PartialEq)]
enum Expect {
    KeyOrEnd,
    Key,
    Colon,
    ValueOrEnd,
    Value,
    CommaOrEnd,
}

struct Frame {
    object: bool,
    scope: Scope,
    expect: Expect,
    key: Key,
}

#[derive(Clone, Copy, PartialEq)]
enum Lex {
    Idle,
    String,
    Scalar,
}

#[derive(Clone, Copy)]
enum Number {
    Minus,
    Zero,
    Integer,
    Dot,
    Fraction,
    Exponent,
    Sign,
    ExponentDigits,
}

impl Number {
    fn next(self, byte: u8) -> Option<Self> {
        match (self, byte) {
            (Self::Minus, b'0') => Some(Self::Zero),
            (Self::Minus, b'1'..=b'9') | (Self::Integer, b'0'..=b'9') => Some(Self::Integer),
            (Self::Zero | Self::Integer, b'.') => Some(Self::Dot),
            (Self::Dot | Self::Fraction, b'0'..=b'9') => Some(Self::Fraction),
            (Self::Zero | Self::Integer | Self::Fraction, b'e' | b'E') => Some(Self::Exponent),
            (Self::Exponent, b'+' | b'-') => Some(Self::Sign),
            (Self::Exponent | Self::Sign | Self::ExponentDigits, b'0'..=b'9') => {
                Some(Self::ExponentDigits)
            }
            _ => None,
        }
    }

    fn complete(self) -> bool {
        matches!(
            self,
            Self::Zero | Self::Integer | Self::Fraction | Self::ExponentDigits
        )
    }
}

struct JsonUsage {
    kind: UsageKind,
    frames: Vec<Frame>,
    lex: Lex,
    number: Option<Number>,
    token: [u8; 128],
    len: usize,
    overflow: bool,
    escaped: bool,
    unicode_left: u8,
    invalid: bool,
    started: bool,
    terminal: bool,
    /// The line ends the reply as it should: a Responses `type` of
    /// `response.completed` or `response.incomplete`, or a chat choice's
    /// `finish_reason`. `fails`: a Responses `type` of `response.failed`.
    completes: bool,
    fails: bool,
    input: i64,
    output: i64,
    cache: PromptTokensDetails,
    /// Anthropic only: the event, the usage fields this line set, and where
    /// the last `usage` object sat (`Root` or `Response`, i.e. `message`).
    event: AnthropicEvent,
    set: u8,
    usage_parent: Option<Scope>,
}

/// What a key means for `kind`. Keys another kind uses mean nothing.
fn key_of(kind: UsageKind, name: Option<&str>) -> Key {
    use UsageKind::{AnthropicMessages as Anthropic, ChatCompletions as Chat, Responses};
    match (kind, name) {
        (_, Some("type")) => Key::Type,
        (_, Some("usage")) => Key::Usage,
        (Responses, Some("response")) | (Anthropic, Some("message")) => Key::Response,
        (Responses | Anthropic, Some("input_tokens")) | (Chat, Some("prompt_tokens")) => Key::Input,
        (Responses | Anthropic, Some("output_tokens")) | (Chat, Some("completion_tokens")) => {
            Key::Output
        }
        (Responses, Some("input_tokens_details")) | (Chat, Some("prompt_tokens_details")) => {
            Key::Details
        }
        (Responses | Chat, Some("cached_tokens"))
        | (Anthropic, Some("cache_read_input_tokens")) => Key::Cached,
        (Responses | Chat, Some("cache_write_tokens"))
        | (Anthropic, Some("cache_creation_input_tokens")) => Key::CacheWrite,
        (Chat, Some("choices")) => Key::Choices,
        (Chat, Some("finish_reason")) => Key::FinishReason,
        _ => Key::Other,
    }
}

impl JsonUsage {
    fn new(kind: UsageKind) -> Self {
        Self {
            kind,
            frames: Vec::new(),
            lex: Lex::Idle,
            number: None,
            token: [0; 128],
            len: 0,
            overflow: false,
            escaped: false,
            unicode_left: 0,
            invalid: false,
            started: false,
            terminal: false,
            completes: false,
            fails: false,
            input: 0,
            output: 0,
            cache: PromptTokensDetails::default(),
            event: AnthropicEvent::Other,
            set: 0,
            usage_parent: None,
        }
    }

    fn anthropic(&self) -> bool {
        self.kind == UsageKind::AnthropicMessages
    }

    fn token_byte(&mut self, byte: u8) {
        if self.len < self.token.len() {
            self.token[self.len] = byte;
            self.len += 1;
        } else {
            self.overflow = true;
        }
    }

    fn begin_token(&mut self, lex: Lex, byte: u8) {
        self.lex = lex;
        self.len = 0;
        self.overflow = false;
        self.number = match byte {
            b'-' => Some(Number::Minus),
            b'0' => Some(Number::Zero),
            b'1'..=b'9' => Some(Number::Integer),
            _ => None,
        };
        self.token_byte(byte);
    }

    fn finish_token(&mut self, string: bool) {
        self.lex = Lex::Idle;
        // Long strings can only be irrelevant keys/content: all keys and event
        // types we recognize fit in this buffer, including JSON \u escapes.
        let value = if let Some(number) = self.number {
            if !number.complete() {
                self.invalid = true;
                return;
            }
            // JSON numbers may exceed i64 (or even f64). They cannot supply
            // token counts, but must not prevent accounting for other fields.
            if self.overflow {
                None
            } else {
                serde_json::from_slice::<serde_json::Value>(&self.token[..self.len]).ok()
            }
        } else if self.overflow && string {
            None
        } else {
            match serde_json::from_slice::<serde_json::Value>(&self.token[..self.len]) {
                Ok(value) => Some(value),
                Err(_) => {
                    self.invalid = true;
                    return;
                }
            }
        };
        let Some(frame) = self.frames.last_mut() else {
            self.invalid = true;
            return;
        };
        if frame.object && matches!(frame.expect, Expect::KeyOrEnd | Expect::Key) {
            if !string {
                self.invalid = true;
                return;
            }
            frame.key = key_of(self.kind, value.as_ref().and_then(|v| v.as_str()));
            frame.expect = Expect::Colon;
            return;
        }
        if !matches!(frame.expect, Expect::Value | Expect::ValueOrEnd) {
            self.invalid = true;
            return;
        }
        let scope = frame.scope;
        let key = frame.key;
        frame.expect = Expect::CommaOrEnd;
        self.reset_field(scope, key);
        if self.anthropic() {
            let number = value.as_ref().and_then(|v| v.as_i64());
            match (scope, key) {
                (Scope::Root, Key::Type) => {
                    self.event = match value.as_ref().and_then(|v| v.as_str()) {
                        Some("message_start") => AnthropicEvent::MessageStart,
                        Some("message_delta") => AnthropicEvent::MessageDelta,
                        Some("message_stop") => AnthropicEvent::MessageStop,
                        Some("error") => AnthropicEvent::Error,
                        _ => AnthropicEvent::Other,
                    };
                }
                (Scope::Usage, Key::Input) => self.set_anthropic(INPUT_SET, number),
                (Scope::Usage, Key::Output) => self.set_anthropic(OUTPUT_SET, number),
                (Scope::Usage, Key::Cached) => self.set_anthropic(CACHE_READ_SET, number),
                (Scope::Usage, Key::CacheWrite) => self.set_anthropic(CACHE_WRITE_SET, number),
                _ => {}
            }
            return;
        }
        match (scope, key) {
            (Scope::Root, Key::Type) => {
                let event = value.as_ref().and_then(|v| v.as_str());
                self.terminal = matches!(
                    event,
                    Some("response.completed" | "response.incomplete" | "response.failed")
                );
                self.completes =
                    matches!(event, Some("response.completed" | "response.incomplete"));
                self.fails = event == Some("response.failed");
            }
            // A provider that ends a chat stream without `[DONE]` still says
            // why each choice stopped; `null` until then. "error" is no end.
            (Scope::Choice, Key::FinishReason) => {
                if value
                    .as_ref()
                    .and_then(|v| v.as_str())
                    .is_some_and(|reason| !reason.is_empty() && reason != "error")
                {
                    self.completes = true;
                }
            }
            (Scope::Usage, Key::Input) => self.input = value.and_then(|v| v.as_i64()).unwrap_or(0),
            (Scope::Usage, Key::Output) => {
                self.output = value.and_then(|v| v.as_i64()).unwrap_or(0)
            }
            (Scope::Details, Key::Cached) => {
                self.cache.cached_tokens = value.and_then(|v| v.as_i64()).unwrap_or(0)
            }
            (Scope::Details, Key::CacheWrite) => {
                self.cache.cache_write_tokens = value.and_then(|v| v.as_i64()).unwrap_or(0)
            }
            _ => {}
        }
    }

    /// A number sets an Anthropic field; `null` or anything else leaves it
    /// unset, so an earlier event's value stands.
    fn set_anthropic(&mut self, bit: u8, number: Option<i64>) {
        let Some(number) = number else {
            return;
        };
        self.set |= bit;
        match bit {
            INPUT_SET => self.input = number,
            OUTPUT_SET => self.output = number,
            CACHE_READ_SET => self.cache.cached_tokens = number,
            _ => self.cache.cache_write_tokens = number,
        }
    }

    fn usage_parent(&self, scope: Scope) -> bool {
        matches!(
            (self.kind, scope),
            (UsageKind::Responses, Scope::Response)
                | (UsageKind::ChatCompletions, Scope::Root)
                | (UsageKind::AnthropicMessages, Scope::Root | Scope::Response)
        )
    }

    // Match serde_json's last-key-wins behavior even when a repeated field is
    // null or another container. Old token counts must not survive replacement.
    fn reset_field(&mut self, scope: Scope, key: Key) {
        if (scope == Scope::Root
            && key == Key::Response
            && matches!(
                self.kind,
                UsageKind::Responses | UsageKind::AnthropicMessages
            ))
            || (self.usage_parent(scope) && key == Key::Usage)
        {
            self.input = 0;
            self.output = 0;
            self.cache = PromptTokensDetails::default();
            self.set = 0;
            self.usage_parent = None;
        }
        if scope == Scope::Usage && self.anthropic() {
            let bit = match key {
                Key::Input => INPUT_SET,
                Key::Output => OUTPUT_SET,
                Key::Cached => CACHE_READ_SET,
                Key::CacheWrite => CACHE_WRITE_SET,
                _ => 0,
            };
            self.set &= !bit;
        }
        if scope == Scope::Root && key == Key::Type {
            self.event = AnthropicEvent::Other;
        }
        if scope == Scope::Usage && self.anthropic() && key == Key::Cached {
            self.cache.cached_tokens = 0;
        }
        if scope == Scope::Usage && self.anthropic() && key == Key::CacheWrite {
            self.cache.cache_write_tokens = 0;
        }
        if scope == Scope::Usage && key == Key::Details {
            self.cache = PromptTokensDetails::default();
        }
        if scope == Scope::Details && key == Key::Cached {
            self.cache.cached_tokens = 0;
        }
        if scope == Scope::Details && key == Key::CacheWrite {
            self.cache.cache_write_tokens = 0;
        }
        if scope == Scope::Root && key == Key::Type {
            self.terminal = false;
        }
        if scope == Scope::Usage && key == Key::Input {
            self.input = 0;
        }
        if scope == Scope::Usage && key == Key::Output {
            self.output = 0;
        }
    }

    fn open(&mut self, object: bool) {
        let scope = if let Some(frame) = self.frames.last_mut() {
            if !matches!(frame.expect, Expect::Value | Expect::ValueOrEnd) {
                self.invalid = true;
                return;
            }
            let parent = frame.scope;
            let key = frame.key;
            frame.expect = Expect::CommaOrEnd;
            self.reset_field(parent, key);
            if object
                && parent == Scope::Root
                && key == Key::Response
                && matches!(
                    self.kind,
                    UsageKind::Responses | UsageKind::AnthropicMessages
                )
            {
                Scope::Response
            } else if object && self.usage_parent(parent) && key == Key::Usage {
                self.usage_parent = Some(parent);
                Scope::Usage
            } else if object && parent == Scope::Usage && key == Key::Details {
                Scope::Details
            } else if !object && parent == Scope::Root && key == Key::Choices {
                Scope::Choices
            } else if object && parent == Scope::Choices {
                Scope::Choice
            } else {
                Scope::Other
            }
        } else if !self.started && object {
            self.started = true;
            Scope::Root
        } else {
            self.invalid = true;
            return;
        };
        if self.frames.len() == 128 {
            self.invalid = true;
            return;
        }
        self.frames.push(Frame {
            object,
            scope,
            expect: if object {
                Expect::KeyOrEnd
            } else {
                Expect::ValueOrEnd
            },
            key: Key::Other,
        });
    }

    fn push(&mut self, byte: u8) {
        if self.invalid {
            return;
        }
        if self.lex == Lex::String {
            self.token_byte(byte);
            if self.unicode_left > 0 {
                if !byte.is_ascii_hexdigit() {
                    self.invalid = true;
                }
                self.unicode_left -= 1;
            } else if self.escaped {
                self.escaped = false;
                if byte == b'u' {
                    self.unicode_left = 4;
                } else if !matches!(byte, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') {
                    self.invalid = true;
                }
            } else if byte == b'\\' {
                self.escaped = true;
            } else if byte == b'"' {
                self.finish_token(true);
            } else if byte < 0x20 {
                self.invalid = true;
            }
            return;
        }
        if self.lex == Lex::Scalar {
            if !matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']') {
                if let Some(number) = self.number {
                    if let Some(next) = number.next(byte) {
                        self.number = Some(next);
                    } else {
                        self.invalid = true;
                    }
                }
                self.token_byte(byte);
                if self.overflow && self.number.is_none() {
                    self.invalid = true;
                }
                return;
            }
            self.finish_token(false);
            if self.invalid {
                return;
            }
        }
        match byte {
            b' ' | b'\t' | b'\r' | b'\n' => {}
            b'"' => self.begin_token(Lex::String, byte),
            b'{' => self.open(true),
            b'[' => self.open(false),
            b'}' | b']' => {
                let valid = self.frames.last().is_some_and(|frame| {
                    frame.object == (byte == b'}')
                        && (frame.expect == Expect::CommaOrEnd
                            || (frame.object && frame.expect == Expect::KeyOrEnd)
                            || (!frame.object && frame.expect == Expect::ValueOrEnd))
                });
                if valid {
                    self.frames.pop();
                } else {
                    self.invalid = true;
                }
            }
            b':' | b',' => {
                if let Some(frame) = self.frames.last_mut() {
                    if byte == b':' && frame.expect == Expect::Colon {
                        frame.expect = Expect::Value;
                    } else if byte == b',' && frame.expect == Expect::CommaOrEnd {
                        frame.expect = if frame.object {
                            Expect::Key
                        } else {
                            Expect::Value
                        };
                        frame.key = Key::Other;
                    } else {
                        self.invalid = true;
                    }
                } else {
                    self.invalid = true;
                }
            }
            b'-' | b'0'..=b'9' | b't' | b'f' | b'n' => self.begin_token(Lex::Scalar, byte),
            _ => self.invalid = true,
        }
    }

    fn complete(&self) -> bool {
        !self.invalid && self.started && self.frames.is_empty() && self.lex == Lex::Idle
    }

    fn usage(&self) -> Option<(i64, i64)> {
        (self.complete()
            && (matches!(self.kind, UsageKind::ChatCompletions) || self.terminal)
            && (self.input > 0 || self.output > 0))
            .then_some((self.input, self.output))
    }

    /// The usage fields an Anthropic line set: `message.usage` of a
    /// `message_start`, or the top-level `usage` of a `message_delta`.
    fn anthropic_usage(&self) -> Option<u8> {
        let placed = matches!(
            (self.event, self.usage_parent),
            (AnthropicEvent::MessageStart, Some(Scope::Response))
                | (AnthropicEvent::MessageDelta, Some(Scope::Root))
        );
        (self.complete() && placed && self.set != 0).then_some(self.set)
    }
}

pub(super) struct SseUsage {
    json: JsonUsage,
    prefix: usize,
    ignored: bool,
    /// Cache split of the usage `finish_line` last returned.
    cache: PromptTokensDetails,
    /// Anthropic only: the usage accumulated over the stream's events.
    anthropic: AnthropicTotals,
    /// The stream carried an event saying it failed: Anthropic's `error`,
    /// the Responses API's `response.failed`.
    errored: bool,
    /// The stream carried the event that ends a reply as it should: `[DONE]`,
    /// Anthropic's `message_stop`, the Responses API's `response.completed`.
    completed: bool,
    /// The first bytes of the current data line, to recognise `[DONE]`, and
    /// how many bytes it has.
    head: [u8; 8],
    data_len: usize,
}

impl SseUsage {
    pub(super) fn new(kind: UsageKind) -> Self {
        Self {
            json: JsonUsage::new(kind),
            prefix: 0,
            ignored: false,
            cache: PromptTokensDetails::default(),
            anthropic: AnthropicTotals::default(),
            errored: false,
            completed: false,
            head: [0; 8],
            data_len: 0,
        }
    }

    /// Whether the stream sent the event that ends a reply as it should.
    /// Whatever comes after it, the reply was served.
    pub(super) fn completed(&self) -> bool {
        self.completed
    }

    /// Whether the stream reported a failure in an event of its own, after
    /// a successful status: Anthropic sends `overloaded_error` and others so.
    pub(super) fn errored(&self) -> bool {
        self.errored
    }

    /// The cached share of the usage the last `finish_line` returned.
    pub(super) fn cache(&self) -> PromptTokensDetails {
        self.cache
    }

    /// Call `record` for complete data lines without changing forwarded bytes.
    pub(super) fn push(
        &mut self,
        bytes: &[u8],
        mut record: impl FnMut(i64, i64, PromptTokensDetails),
    ) {
        for &byte in bytes {
            if byte == b'\n' {
                if let Some((input, output)) = self.finish_line() {
                    record(input, output, self.cache);
                }
            } else if !self.ignored {
                if self.prefix < 5 {
                    if byte == b"data:"[self.prefix] {
                        self.prefix += 1;
                    } else {
                        self.ignored = true;
                    }
                } else {
                    if let Some(slot) = self.head.get_mut(self.data_len) {
                        *slot = byte;
                    }
                    self.data_len = self.data_len.saturating_add(1);
                    self.json.push(byte);
                }
            }
        }
    }

    pub(super) fn finish_line(&mut self) -> Option<(i64, i64)> {
        let data = self.prefix == 5 && !self.ignored;
        let usage = if !data {
            None
        } else if self.json.anthropic() {
            self.json
                .anthropic_usage()
                .and_then(|set| self.merge_anthropic(set))
        } else {
            self.json.usage()
        };
        if usage.is_some() && !self.json.anthropic() {
            self.cache = self.json.cache;
        }
        if data && self.json.complete() {
            match self.json.event {
                AnthropicEvent::Error => self.errored = true,
                AnthropicEvent::MessageStop => self.completed = true,
                _ => {}
            }
            if !self.json.anthropic() {
                self.completed |= self.json.completes;
                self.errored |= self.json.fails;
            }
        }
        if data
            && self
                .head
                .get(..self.data_len)
                .is_some_and(|head| head.trim_ascii() == b"[DONE]")
        {
            self.completed = true;
        }
        self.data_len = 0;
        let kind = self.json.kind;
        // Reuse the bounded stack allocation across data lines.
        let mut frames = std::mem::take(&mut self.json.frames);
        frames.clear();
        self.json = JsonUsage::new(kind);
        self.json.frames = frames;
        self.prefix = 0;
        self.ignored = false;
        usage
    }

    /// Fold one Anthropic usage line into the stream's totals and report them
    /// the way the Chat Completions adapter does: the whole prompt as input,
    /// with its cached and cache-written parts in the details.
    fn merge_anthropic(&mut self, set: u8) -> Option<(i64, i64)> {
        let line = &self.json;
        if line.event == AnthropicEvent::MessageStart {
            // A new message starts its own count.
            self.anthropic = AnthropicTotals::default();
        }
        let totals = &mut self.anthropic;
        if set & INPUT_SET != 0 {
            totals.input = line.input;
        }
        if set & OUTPUT_SET != 0 {
            totals.output = line.output;
        }
        if set & CACHE_READ_SET != 0 {
            totals.cache_read = line.cache.cached_tokens;
        }
        if set & CACHE_WRITE_SET != 0 {
            totals.cache_write = line.cache.cache_write_tokens;
        }
        let prompt = totals
            .input
            .saturating_add(totals.cache_read)
            .saturating_add(totals.cache_write);
        self.cache = PromptTokensDetails {
            cached_tokens: totals.cache_read,
            cache_write_tokens: totals.cache_write,
        };
        (prompt > 0 || totals.output > 0).then_some((prompt, totals.output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract(line: &str, kind: UsageKind, chunk_size: usize) -> Option<(i64, i64)> {
        let mut parser = SseUsage::new(kind);
        let mut usage = None;
        for chunk in line.as_bytes().chunks(chunk_size) {
            parser.push(chunk, |input, output, _| usage = Some((input, output)));
        }
        parser.finish_line().or(usage)
    }

    #[test]
    fn fragmented_fields_escapes_and_reordering_match_serde() {
        let lines = [
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7,"output_tokens":9}}}"#,
            r#"{"response":{"output":[{"text":"café 😀 \"usage\":{\"input_tokens\":999} \\"}],"usage":{"input_tokens":7,"output_tokens":9}},"type":"response.failed"}"#,
            r#"{"response":{"usage":{"input_tokens":7,"output_tokens":9}},"type":"response.incomplete"}"#,
            r#"{"type":"response.completed","response":{"\u0075sage":{"input_tokens":7,"output_tokens":9,"details":{"input_tokens":999}}}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":1,"input_tokens":7,"output_tokens":9}}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7,"output_tokens":9}},"response":{"usage":null}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7,"output_tokens":9,"input_tokens":null}}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7,"output_tokens":9}},"type":"response.created"}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7,"output_tokens":9}},"type":{}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7,"output_tokens":9},"usage":[]}}"#,
            r#"{"type":"response.created","response":{"usage":{"input_tokens":7,"output_tokens":9}}}"#,
        ];
        for json in lines {
            let value: serde_json::Value = serde_json::from_str(json).unwrap();
            let terminal = matches!(
                value["type"].as_str(),
                Some("response.completed" | "response.incomplete" | "response.failed")
            );
            let input = value["response"]["usage"]["input_tokens"]
                .as_i64()
                .unwrap_or(0);
            let output = value["response"]["usage"]["output_tokens"]
                .as_i64()
                .unwrap_or(0);
            let expected = (terminal && (input > 0 || output > 0)).then_some((input, output));
            for size in [1, 2, 3, 7, 4096] {
                for ending in ["", "\r\n\n"] {
                    assert_eq!(
                        extract(&format!("data: {json}{ending}"), UsageKind::Responses, size),
                        expected,
                        "{json}, chunk size {size}"
                    );
                }
            }
        }
    }

    #[test]
    fn malformed_and_nested_usage_are_not_accounted() {
        for json in [
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7}},}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7}}}{}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7}}"#,
            r#"{"type":"response.completed","response":{"output":[{"usage":{"input_tokens":7}}]}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":07}}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7}}]"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":7},"other":[1,]}}"#,
        ] {
            assert_eq!(
                extract(&format!("data: {json}\n"), UsageKind::Responses, 1),
                None,
                "{json}"
            );
        }
    }

    #[test]
    fn large_arrays_strings_and_keys_do_not_grow_parser_memory() {
        let mut parser = SseUsage::new(UsageKind::Responses);
        let mut recorded = Vec::new();
        parser.push(
            b"data: {\"type\":\"response.completed\",\"response\":{\"output\":[\"",
            |_, _, _| panic!("unfinished"),
        );
        let chunk = [b'x'; 8192];
        for _ in 0..4097 {
            parser.push(&chunk, |_, _, _| panic!("unfinished"));
        }
        parser.push(b"\",0", |_, _, _| panic!("unfinished"));
        for _ in 0..100_000 {
            parser.push(b",{\"usage\":{\"input_tokens\":999}}", |_, _, _| {
                panic!("nested usage")
            });
        }
        parser.push(b"],\"", |_, _, _| panic!("unfinished"));
        for _ in 0..32 {
            parser.push(&chunk, |_, _, _| panic!("unfinished"));
        }
        parser.push(
            b"\":\"ignored\",\"usage\":{\"input_tokens\":74122,\"output_tokens\":32989}}}\n\n",
            |input, output, _| recorded.push((input, output)),
        );
        assert_eq!(recorded, [(74122, 32989)]);
        assert!(parser.json.frames.capacity() <= 128);
        assert!(std::mem::size_of::<SseUsage>() < 1024);
    }

    #[test]
    fn ignores_non_data_lines_and_keeps_last_terminal_usage() {
        let line = "event: response.completed\n: comment\ndata: [DONE]\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":7}}}\ndata: {\"type\":\"response.failed\",\"response\":{\"usage\":{\"input_tokens\":9}}}\n";
        assert_eq!(extract(line, UsageKind::Responses, 1), Some((9, 0)));
        assert_eq!(
            extract(
                "data:{\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":9}}\n",
                UsageKind::ChatCompletions,
                1
            ),
            Some((7, 9))
        );
    }

    #[test]
    fn irrelevant_large_numbers_and_escaped_event_type_keep_usage() {
        let event_type: String = "response.completed"
            .chars()
            .map(|c| format!("\\u{:04x}", c as u32))
            .collect();
        let json = format!("data: {{\"type\":\"{event_type}\",\"response\":{{\"score\":{},\"usage\":{{\"input_tokens\":7,\"output_tokens\":9}}}}}}\n", "1".repeat(1024));
        assert_eq!(extract(&json, UsageKind::Responses, 1), Some((7, 9)));
        for number in ["1e9999", "0.5", "-2e-3", "12345678901234567890"] {
            let json = format!("data: {{\"type\":\"response.completed\",\"response\":{{\"usage\":{{\"input_tokens\":{number},\"output_tokens\":9}}}}}}\n");
            assert_eq!(extract(&json, UsageKind::Responses, 1), Some((0, 9)));
        }
    }

    fn extract_cache(line: &str, kind: UsageKind, chunk_size: usize) -> PromptTokensDetails {
        let mut parser = SseUsage::new(kind);
        let mut cache = PromptTokensDetails::default();
        for chunk in line.as_bytes().chunks(chunk_size) {
            parser.push(chunk, |_, _, seen| cache = seen);
        }
        if parser.finish_line().is_some() {
            cache = parser.cache();
        }
        cache
    }

    #[test]
    fn cached_and_written_tokens_are_read_from_the_usage_details() {
        let chat = r#"data: {"id":"x","choices":[],"usage":{"prompt_tokens":10000,"completion_tokens":50,"prompt_tokens_details":{"cached_tokens":8000,"cache_write_tokens":500,"audio_tokens":0}}}"#;
        let responses = r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":10000,"output_tokens":50,"input_tokens_details":{"cached_tokens":8000}}}}"#;
        for size in [1, 5, 4096] {
            for ending in ["", "\n\n"] {
                assert_eq!(
                    extract_cache(&format!("{chat}{ending}"), UsageKind::ChatCompletions, size),
                    PromptTokensDetails {
                        cached_tokens: 8000,
                        cache_write_tokens: 500
                    },
                    "chat, chunk size {size}"
                );
                assert_eq!(
                    extract_cache(&format!("{responses}{ending}"), UsageKind::Responses, size),
                    PromptTokensDetails {
                        cached_tokens: 8000,
                        cache_write_tokens: 0
                    },
                    "responses, chunk size {size}"
                );
            }
        }
    }

    #[test]
    fn cache_counts_outside_the_usage_details_are_not_accounted() {
        for line in [
            // Same key names, wrong place.
            r#"data: {"cached_tokens":9,"usage":{"prompt_tokens":10,"completion_tokens":1}}"#,
            r#"data: {"usage":{"cached_tokens":9,"prompt_tokens":10,"completion_tokens":1}}"#,
            r#"data: {"usage":{"prompt_tokens":10,"completion_tokens":1,"other":{"cached_tokens":9}}}"#,
            // A later, replaced usage must not inherit the earlier cache split.
            r#"data: {"usage":{"prompt_tokens":10,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":9}},"usage":{"prompt_tokens":10,"completion_tokens":1}}"#,
            // A repeated details object replaces the first.
            r#"data: {"usage":{"prompt_tokens":10,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":9},"prompt_tokens_details":null}}"#,
            // The Responses spelling means nothing to a chat-completions stream.
            r#"data: {"usage":{"prompt_tokens":10,"completion_tokens":1,"input_tokens_details":{"cached_tokens":9}}}"#,
        ] {
            assert_eq!(
                extract_cache(line, UsageKind::ChatCompletions, 3),
                PromptTokensDetails::default(),
                "{line}"
            );
        }
    }

    /// The last usage an Anthropic stream reported, as the stream wrapper
    /// keeps it, with its cache split.
    fn anthropic(stream: &str, chunk_size: usize) -> (Option<(i64, i64)>, PromptTokensDetails) {
        let mut parser = SseUsage::new(UsageKind::AnthropicMessages);
        let mut last = None;
        let mut cache = PromptTokensDetails::default();
        for chunk in stream.as_bytes().chunks(chunk_size) {
            parser.push(chunk, |input, output, seen| {
                last = Some((input, output));
                cache = seen;
            });
        }
        if let Some(usage) = parser.finish_line() {
            last = Some(usage);
            cache = parser.cache();
        }
        (last, cache)
    }

    const MESSAGE_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-opus-5-5\",\"stop_reason\":null,\"usage\":{\"input_tokens\":12,\"cache_creation_input_tokens\":300,\"cache_read_input_tokens\":4000,\"cache_creation\":{\"ephemeral_5m_input_tokens\":300,\"ephemeral_1h_input_tokens\":0},\"output_tokens\":1,\"service_tier\":\"standard\"}}}\n\n";

    #[test]
    fn anthropic_usage_adds_the_final_output_to_the_input_of_message_start() {
        let stream = [
            MESSAGE_START,
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
            // Text that looks like usage is text.
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"\\\"usage\\\":{\\\"output_tokens\\\":999}\"}}\n\n",
            "event: ping\ndata: {\"type\": \"ping\"}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":250}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ]
        .concat();
        for size in [1, 3, 7, 4096] {
            let (usage, cache) = anthropic(&stream, size);
            // The whole prompt is input, as the Chat Completions adapter reports it.
            assert_eq!(usage, Some((12 + 300 + 4000, 250)), "chunk size {size}");
            assert_eq!(
                cache,
                PromptTokensDetails {
                    cached_tokens: 4000,
                    cache_write_tokens: 300
                },
                "chunk size {size}"
            );
        }
    }

    #[test]
    fn a_stream_cut_after_message_start_still_reports_the_prompt() {
        let (usage, cache) = anthropic(MESSAGE_START, 5);
        assert_eq!(usage, Some((4312, 1)));
        assert_eq!(cache.cached_tokens, 4000);
    }

    #[test]
    fn message_delta_counts_are_cumulative_and_null_keeps_the_earlier_value() {
        // Server tools add input mid-turn; the delta's counts replace the
        // earlier ones, and a null or missing field leaves them be.
        let stream = [
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":70,\"cache_creation_input_tokens\":0,\"output_tokens\":1}}}\n",
            "data: {\"type\":\"message_delta\",\"usage\":{\"input_tokens\":25,\"cache_read_input_tokens\":null,\"cache_creation_input_tokens\":5,\"output_tokens\":40,\"server_tool_use\":{\"web_search_requests\":1}}}\n",
            "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":41}}\n",
        ]
        .concat();
        let (usage, cache) = anthropic(&stream, 2);
        assert_eq!(usage, Some((25 + 70 + 5, 41)));
        assert_eq!(
            cache,
            PromptTokensDetails {
                cached_tokens: 70,
                cache_write_tokens: 5
            }
        );
    }

    #[test]
    fn anthropic_usage_out_of_place_or_misspelled_is_not_accounted() {
        for line in [
            // message_start keeps its usage in `message`, message_delta at the root.
            r#"data: {"type":"message_start","usage":{"input_tokens":9,"output_tokens":9}}"#,
            r#"data: {"type":"message_delta","message":{"usage":{"input_tokens":9,"output_tokens":9}}}"#,
            r#"data: {"type":"content_block_start","content_block":{"usage":{"input_tokens":9}},"usage":{"input_tokens":9}}"#,
            r#"data: {"type":"message_delta","delta":{"usage":{"output_tokens":9}}}"#,
            // Other providers' spellings mean nothing here.
            r#"data: {"type":"message_delta","usage":{"prompt_tokens":9,"completion_tokens":9,"cached_tokens":9}}"#,
            // A later type replaces the first, like serde.
            r#"data: {"type":"message_delta","usage":{"output_tokens":9},"type":"ping"}"#,
            // Malformed JSON.
            r#"data: {"type":"message_delta","usage":{"output_tokens":9}"#,
            r#"data: {"type":"message_delta","usage":{"output_tokens":09}}"#,
        ] {
            assert_eq!(anthropic(&format!("{line}\n"), 3).0, None, "{line}");
        }
    }

    #[test]
    fn an_anthropic_error_event_marks_the_stream_failed() {
        let errored = |stream: &str, kind: UsageKind| {
            let mut parser = SseUsage::new(kind);
            for chunk in stream.as_bytes().chunks(3) {
                parser.push(chunk, |_, _, _| {});
            }
            parser.finish_line();
            parser.errored()
        };
        let failed = concat!(
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":1}}}"#,
            "\n\nevent: error\n",
            r#"data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            "\n\n",
        );
        assert!(errored(failed, UsageKind::AnthropicMessages));
        // Without the final line feed too.
        assert!(errored(failed.trim_end(), UsageKind::AnthropicMessages));
        for fine in [
            // "error" as content, or a nested type, is no error event.
            r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"{\"type\":\"error\"}"}}"#,
            r#"data: {"type":"content_block_start","content_block":{"type":"error"}}"#,
            // A later type replaces the first, like serde.
            r#"data: {"type":"error","type":"ping"}"#,
            // Malformed JSON.
            r#"data: {"type":"error""#,
        ] {
            assert!(
                !errored(&format!("{fine}\n"), UsageKind::AnthropicMessages),
                "{fine}"
            );
        }
        // Another provider's stream has no such event.
        assert!(!errored(
            "data: {\"type\":\"error\"}\n",
            UsageKind::ChatCompletions
        ));
    }

    #[test]
    fn a_reply_is_completed_only_by_the_event_that_ends_it() {
        let completed = |stream: &str, kind: UsageKind| {
            let mut parser = SseUsage::new(kind);
            for chunk in stream.as_bytes().chunks(3) {
                parser.push(chunk, |_, _, _| {});
            }
            parser.finish_line();
            (parser.completed(), parser.errored())
        };
        use UsageKind::{AnthropicMessages, ChatCompletions, Responses};
        for (stream, kind) in [
            (
                "data: {\"choices\":[]}\n\ndata: [DONE]\n\n",
                ChatCompletions,
            ),
            ("data:[DONE]\r\n", ChatCompletions),
            ("data: [DONE]", ChatCompletions),
            // A chat stream that closes after its last choice finished,
            // without `[DONE]`, as some OpenAI-compatible servers end one.
            (
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                ChatCompletions,
            ),
            (
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":null}\n",
                ChatCompletions,
            ),
            (
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                AnthropicMessages,
            ),
            (
                "data: {\"type\":\"response.completed\",\"response\":{}}\n",
                Responses,
            ),
            (
                "data: {\"type\":\"response.incomplete\",\"response\":{}}\n",
                Responses,
            ),
        ] {
            assert_eq!(completed(stream, kind), (true, false), "{stream}");
        }
        for (stream, kind) in [
            // Cut short: content, but no end.
            (
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n",
                ChatCompletions,
            ),
            (
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n",
                ChatCompletions,
            ),
            // Only a choice's own reason ends it, not one inside its content.
            (
                "data: {\"choices\":[{\"delta\":{\"finish_reason\":\"stop\"}}]}\n",
                ChatCompletions,
            ),
            (
                "data: {\"finish_reason\":\"stop\",\"choices\":[]}\n",
                ChatCompletions,
            ),
            (
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error\"}]}\n",
                ChatCompletions,
            ),
            (
                "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"[DONE]\"}}\n",
                AnthropicMessages,
            ),
            ("data: [DONE] and more\n", ChatCompletions),
            ("data: {\"type\":\"message_stop\"\n", AnthropicMessages),
            (
                "data: {\"type\":\"response.output_text.delta\"}\n",
                Responses,
            ),
        ] {
            assert_eq!(completed(stream, kind), (false, false), "{stream}");
        }
        assert_eq!(
            completed(
                "data: {\"type\":\"response.failed\",\"response\":{}}\n",
                Responses
            ),
            (false, true)
        );
    }

    #[test]
    fn a_repeated_cached_tokens_key_takes_the_last_value_like_serde() {
        let line = r#"data: {"usage":{"prompt_tokens":10,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":3,"cached_tokens":9}}}"#;
        assert_eq!(
            extract_cache(line, UsageKind::ChatCompletions, 7).cached_tokens,
            9
        );
    }
}
