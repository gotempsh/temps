// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Masking secret values in build output.
//!
//! A build can print a secret build variable's value: BuildKit puts build
//! arguments into the names of `RUN` steps, and a step may echo one. Every
//! piece of build output passes a [`BuildLogRedactor`] before it reaches the
//! deployment log, the build's log file or the server log.
//!
//! - Values are matched exactly, longest first, so a secret that contains
//!   another is masked whole and the shorter one is masked wherever it appears
//!   alone.
//! - A value shorter than [`MIN_MASKED_SECRET_LEN`] characters is not masked:
//!   masking `true` or `8080` everywhere would make logs unreadable without
//!   protecting anything. Callers report such names (see
//!   [`unmasked_secret_names`]).
//! - Output that arrives in chunks (a step's stdout, the legacy builder's
//!   stream) goes through a [`RedactingStream`], which holds back the end of a
//!   chunk while it could be the start of a value, so a value split across
//!   chunks is still masked.
//! - A value that spans several lines is also masked line by line, because
//!   BuildKit prefixes each line a step prints.
//!
//! Cost: one pass over each piece of output, testing only the positions whose
//! byte starts some value, so a build with a few secrets pays a byte scan per
//! log line. This is the build path, not the request path.

use std::borrow::Cow;
use std::sync::Arc;

/// The shortest secret value, in characters, masked in build output.
pub const MIN_MASKED_SECRET_LEN: usize = 8;

/// What a masked value is replaced with.
pub const SECRET_MASK: &str = "***";

/// Masks a fixed set of secret values. Cheap to clone; `Debug` prints only how
/// many values it holds.
#[derive(Clone, Default)]
pub struct BuildLogRedactor {
    needles: Option<Arc<Needles>>,
}

struct Needles {
    /// Longest first, so the first match at a position is the longest.
    values: Vec<String>,
    /// Whether some value starts with this byte.
    first_bytes: [bool; 256],
    longest: usize,
}

impl std::fmt::Debug for BuildLogRedactor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BuildLogRedactor")
            .field(
                "values",
                &self
                    .needles
                    .as_ref()
                    .map_or(0, |needles| needles.values.len()),
            )
            .finish()
    }
}

/// Whether `value` is long enough to be masked.
pub fn is_maskable(value: &str) -> bool {
    value.chars().count() >= MIN_MASKED_SECRET_LEN
}

/// The names among `secrets` whose non-empty value is too short to mask, sorted.
pub fn unmasked_secret_names<'a>(
    secrets: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<String> {
    let mut names: Vec<String> = secrets
        .into_iter()
        .filter(|(_, value)| !value.is_empty() && !is_maskable(value))
        .map(|(name, _)| name.to_string())
        .collect();
    names.sort();
    names.dedup();
    names
}

impl BuildLogRedactor {
    /// A redactor for `values`. Values shorter than [`MIN_MASKED_SECRET_LEN`]
    /// are ignored; a multi-line value is also masked one line at a time.
    pub fn new<S: AsRef<str>>(values: impl IntoIterator<Item = S>) -> Self {
        let mut needles: Vec<String> = Vec::new();
        for value in values {
            let value = value.as_ref();
            if !is_maskable(value) {
                continue;
            }
            needles.push(value.to_string());
            if value.contains('\n') {
                needles.extend(
                    value
                        .split('\n')
                        .map(|line| line.trim_end_matches('\r'))
                        .filter(|line| is_maskable(line))
                        .map(str::to_string),
                );
            }
        }
        needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        needles.dedup();
        if needles.is_empty() {
            return Self::default();
        }
        let mut first_bytes = [false; 256];
        for value in &needles {
            if let Some(&byte) = value.as_bytes().first() {
                first_bytes[usize::from(byte)] = true;
            }
        }
        let longest = needles.first().map_or(0, String::len);
        Self {
            needles: Some(Arc::new(Needles {
                values: needles,
                first_bytes,
                longest,
            })),
        }
    }

    /// Whether this redactor masks nothing.
    pub fn is_empty(&self) -> bool {
        self.needles.is_none()
    }

    /// `text` with every value masked. Use for output that arrives whole (a
    /// step name, an error message).
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let Some(needles) = &self.needles else {
            return Cow::Borrowed(text);
        };
        let (masked, _) = needles.scan(text, true);
        masked
    }

    /// `callback` with every line it is given masked first. Each call is
    /// masked on its own; use a [`RedactingStream`] where output arrives in
    /// arbitrary chunks.
    pub fn wrap_callback(
        &self,
        callback: Option<crate::LogCallback>,
    ) -> Option<crate::LogCallback> {
        let callback = callback?;
        if self.is_empty() {
            return Some(callback);
        }
        let redactor = self.clone();
        Some(Arc::new(move |line: String| {
            let line = redactor.redact(&line).into_owned();
            callback(line)
        }))
    }

    /// A stream for output that arrives in chunks.
    pub fn stream(&self) -> RedactingStream {
        RedactingStream {
            redactor: self.clone(),
            pending: String::new(),
        }
    }
}

impl Needles {
    /// Mask `text`. Unless `at_end`, stop before a tail that is the start of a
    /// value, and return where it begins, so the caller can prepend it to the
    /// next chunk.
    fn scan<'a>(&self, text: &'a str, at_end: bool) -> (Cow<'a, str>, usize) {
        let bytes = text.as_bytes();
        let mut masked: Option<String> = None;
        let mut copied_from = 0;
        let mut position = 0;
        while position < bytes.len() {
            if !self.first_bytes[usize::from(bytes[position])] {
                position += 1;
                continue;
            }
            // A value's first byte never continues a UTF-8 sequence, so this
            // is a character boundary.
            let rest = &text[position..];
            // Prefer waiting for a longer value that may still complete over
            // masking a shorter one that already has.
            let incomplete = !at_end
                && rest.len() < self.longest
                && self
                    .values
                    .iter()
                    .any(|value| value.len() > rest.len() && value.starts_with(rest));
            if incomplete {
                let mut out = masked.unwrap_or_default();
                out.push_str(&text[copied_from..position]);
                return (Cow::Owned(out), position);
            }
            match self
                .values
                .iter()
                .find(|value| rest.starts_with(value.as_str()))
            {
                Some(value) => {
                    let out = masked.get_or_insert_with(|| String::with_capacity(text.len()));
                    out.push_str(&text[copied_from..position]);
                    out.push_str(SECRET_MASK);
                    position += value.len();
                    copied_from = position;
                }
                None => position += 1,
            }
        }
        match masked {
            Some(mut out) => {
                out.push_str(&text[copied_from..]);
                (Cow::Owned(out), text.len())
            }
            None => (Cow::Borrowed(text), text.len()),
        }
    }
}

/// Masks one stream of output that arrives in chunks. The end of a chunk that
/// could be the start of a value is held back until the next chunk (or
/// [`RedactingStream::finish`]), so it holds at most one value's length.
pub struct RedactingStream {
    redactor: BuildLogRedactor,
    pending: String,
}

impl RedactingStream {
    /// The masked output `chunk` releases. May be empty, or include what an
    /// earlier chunk held back.
    pub fn push(&mut self, chunk: &str) -> String {
        let Some(needles) = &self.redactor.needles else {
            return chunk.to_string();
        };
        let mut text = std::mem::take(&mut self.pending);
        text.push_str(chunk);
        let (masked, held_from) = needles.scan(&text, false);
        let masked = masked.into_owned();
        self.pending = text[held_from..].to_string();
        masked
    }

    /// Whatever is still held back, masked. The stream is empty afterwards.
    pub fn finish(&mut self) -> String {
        let pending = std::mem::take(&mut self.pending);
        self.redactor.redact(&pending).into_owned()
    }

    /// Whether some output is held back.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "s3cr3t-value-0123456789";

    #[test]
    fn a_secret_in_a_buildkit_step_name_is_masked() {
        let redactor = BuildLogRedactor::new([SECRET]);
        let step = format!(
            "[DONE] [builder 2/2] RUN |1 MY_SECRET={SECRET} /bin/sh -c test -n \"$MY_SECRET\"\n"
        );
        let masked = redactor.redact(&step);
        assert_eq!(
            masked,
            "[DONE] [builder 2/2] RUN |1 MY_SECRET=*** /bin/sh -c test -n \"$MY_SECRET\"\n"
        );
    }

    #[test]
    fn several_secrets_are_masked_each_time_they_appear() {
        let redactor = BuildLogRedactor::new(["first-secret-aaaa", "second-secret-bbbb"]);
        let masked = redactor.redact(
            "a=first-secret-aaaa b=second-secret-bbbb again first-secret-aaaasecond-secret-bbbb",
        );
        assert_eq!(masked, "a=*** b=*** again ******");
    }

    #[test]
    fn a_secret_that_contains_another_is_masked_whole() {
        let redactor = BuildLogRedactor::new(["token-12345678", "token-12345678-extended-part"]);
        assert_eq!(
            redactor.redact("x token-12345678-extended-part y token-12345678 z"),
            "x *** y *** z"
        );
        // And in a stream, split right after the shorter one.
        let mut stream = redactor.stream();
        let mut out = stream.push("x token-12345678");
        out.push_str(&stream.push("-extended-part y"));
        out.push_str(&stream.finish());
        assert_eq!(out, "x *** y");
    }

    #[test]
    fn a_secret_split_across_chunks_is_masked() {
        let redactor = BuildLogRedactor::new([SECRET]);
        for split in 1..SECRET.len() {
            let mut stream = redactor.stream();
            let mut out = stream.push(&format!("value: {}", &SECRET[..split]));
            assert_eq!(out, "value: ", "the start of the value is held back");
            out.push_str(&stream.push(&format!("{}\nnext line\n", &SECRET[split..])));
            out.push_str(&stream.finish());
            assert_eq!(out, "value: ***\nnext line\n", "split at {split}");
        }
    }

    #[test]
    fn a_secret_split_across_many_one_byte_chunks_is_masked() {
        let redactor = BuildLogRedactor::new([SECRET]);
        let mut stream = redactor.stream();
        let mut out = String::new();
        for byte in format!("<{SECRET}>").chars() {
            out.push_str(&stream.push(&byte.to_string()));
        }
        out.push_str(&stream.finish());
        assert_eq!(out, "<***>");
    }

    #[test]
    fn a_held_back_tail_that_is_not_a_secret_is_released() {
        let redactor = BuildLogRedactor::new([SECRET]);
        let mut stream = redactor.stream();
        // "s3cr" could start the secret, so it waits for the next chunk.
        assert_eq!(stream.push("abc s3cr"), "abc ");
        assert!(stream.has_pending());
        assert_eq!(stream.push("ew\n"), "s3crew\n");
        assert!(!stream.has_pending());
        assert_eq!(stream.push("tail s3"), "tail ");
        assert_eq!(stream.finish(), "s3");
    }

    #[test]
    fn a_multi_line_secret_is_masked_whole_and_line_by_line() {
        let key =
            "-----BEGIN KEY-----\nline-one-of-the-key\r\nline-two-of-the-key\n-----END KEY-----";
        let redactor = BuildLogRedactor::new([key]);
        assert_eq!(redactor.redact(&format!("key={key};")), "key=***;");
        // BuildKit prefixes each printed line, so the value is never whole.
        assert_eq!(
            redactor.redact("#7 0.21 line-one-of-the-key\n#7 0.21 line-two-of-the-key\n"),
            "#7 0.21 ***\n#7 0.21 ***\n"
        );
        // A split inside the line break is masked too.
        let mut stream = redactor.stream();
        let mut out = stream.push(&key[..25]);
        out.push_str(&stream.push(&key[25..]));
        out.push_str(&stream.finish());
        assert_eq!(out, "***");
    }

    #[test]
    fn empty_and_short_values_are_not_masked_and_are_reported() {
        let redactor = BuildLogRedactor::new(["", "true", "1234567"]);
        assert!(redactor.is_empty());
        assert_eq!(redactor.redact("true 1234567 8080"), "true 1234567 8080");
        assert_eq!(
            unmasked_secret_names([("B", "true"), ("A", "1234567"), ("C", ""), ("D", SECRET)]),
            vec!["A".to_string(), "B".to_string()]
        );
        // Eight characters is the minimum.
        assert_eq!(
            BuildLogRedactor::new(["12345678"]).redact("a12345678b"),
            "a***b"
        );
    }

    #[test]
    fn non_ascii_output_and_secrets_are_handled_on_character_boundaries() {
        let redactor = BuildLogRedactor::new(["clé-secrète-ü-42"]);
        let mut stream = redactor.stream();
        let mut out = stream.push("é→ clé-sec");
        out.push_str(&stream.push("rète-ü-42 ✓"));
        out.push_str(&stream.finish());
        assert_eq!(out, "é→ *** ✓");
    }

    #[test]
    fn output_without_secrets_is_borrowed_and_debug_hides_values() {
        let redactor = BuildLogRedactor::new([SECRET]);
        assert!(matches!(redactor.redact("nothing here"), Cow::Borrowed(_)));
        let debug = format!("{redactor:?}");
        assert!(!debug.contains(SECRET), "{debug}");
        assert!(debug.contains("values: 1"), "{debug}");
    }
}
