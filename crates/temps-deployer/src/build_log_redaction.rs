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
//!   alone. Values that overlap in the output are masked together.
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
        needles.scan(text, 0, true).0
    }

    /// A stream for output that arrives in chunks.
    pub fn stream(&self) -> RedactingStream {
        RedactingStream {
            redactor: self.clone(),
            pending: String::new(),
            covered: 0,
        }
    }
}

impl Needles {
    /// Mask `text`, whose first `covered` bytes are the rest of a value whose
    /// mask is already out. Values that overlap are masked together, so the end
    /// of one never shows because another began before it. Unless `at_end`,
    /// stop before a tail that is the start of a value, and return where it
    /// begins and how much of it is covered, so the caller can prepend it to
    /// the next chunk.
    fn scan<'a>(
        &self,
        text: &'a str,
        covered: usize,
        at_end: bool,
    ) -> (Cow<'a, str>, usize, usize) {
        let bytes = text.as_bytes();
        let mut masked: Option<String> = None;
        // Everything before this is already out, as itself or as a mask.
        let mut written_to = covered;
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
                if position > written_to {
                    out.push_str(&text[written_to..position]);
                }
                return (
                    Cow::Owned(out),
                    position,
                    written_to.saturating_sub(position),
                );
            }
            if let Some(value) = self
                .values
                .iter()
                .find(|value| rest.starts_with(value.as_str()))
            {
                if position >= written_to {
                    let out = masked.get_or_insert_with(|| String::with_capacity(text.len()));
                    out.push_str(&text[written_to..position]);
                    out.push_str(SECRET_MASK);
                }
                written_to = written_to.max(position + value.len());
            }
            // Keep looking inside the match: another value may begin there and
            // end after it.
            position += 1;
        }
        let tail = &text[written_to..];
        match masked {
            Some(mut out) => {
                out.push_str(tail);
                (Cow::Owned(out), text.len(), 0)
            }
            None => (Cow::Borrowed(tail), text.len(), 0),
        }
    }
}

/// Masks one stream of output that arrives in chunks. The end of a chunk that
/// could be the start of a value is held back until the next chunk (or
/// [`RedactingStream::finish`]), so it holds at most one value's length.
/// Cloning it keeps the state to return to when what it released was not stored.
#[derive(Clone)]
pub struct RedactingStream {
    redactor: BuildLogRedactor,
    pending: String,
    /// How many bytes at the start of `pending` belong to a value whose mask
    /// is already out.
    covered: usize,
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
        let (masked, held_from, covered) = needles.scan(&text, self.covered, false);
        let masked = masked.into_owned();
        self.pending = text[held_from..].to_string();
        self.covered = covered;
        masked
    }

    /// Whatever is still held back, masked. The stream is empty afterwards.
    pub fn finish(&mut self) -> String {
        let pending = std::mem::take(&mut self.pending);
        let covered = std::mem::take(&mut self.covered);
        match &self.redactor.needles {
            Some(needles) => needles.scan(&pending, covered, true).0.into_owned(),
            None => pending,
        }
    }

    /// Like [`finish`](Self::finish), for output that was cut off rather than
    /// ended, such as a build that was stopped. See [`may_be_cut`](Self::may_be_cut).
    pub fn finish_cut_off(&mut self) -> String {
        let mut masked = self.may_be_cut();
        masked.push_str(&self.finish());
        masked
    }

    /// Call it after a chunk whose sender may have cut off its end. The rest of
    /// a value may be missing, so a held-back end that is the first
    /// [`MIN_MASKED_SECRET_LEN`] or more characters of one is masked now: this
    /// returns the mask, if one is due. It stays held back as already masked,
    /// because the chunk may be complete and the next one hold the rest.
    pub fn may_be_cut(&mut self) -> String {
        if !is_maskable(&self.pending) {
            return String::new();
        }
        // Something is covered only when this continues or overlaps a value
        // whose mask is already out, and overlapping values share one mask.
        let mask_is_out = self.covered > 0;
        self.covered = self.pending.len();
        if mask_is_out {
            String::new()
        } else {
            SECRET_MASK.to_string()
        }
    }

    /// Whether some output is held back.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

/// A log whose entries are the pieces of one build's output, in the order a
/// worker sent them: a value split across consecutive entries is still masked.
///
/// A worker does not say which step printed an entry, so a value split by
/// another step's output in between is not recognised. No secret is sent to a
/// worker; this covers a public value that equals one.
pub struct RedactingLog {
    stream: RedactingStream,
    callback: Option<crate::LogCallback>,
}

impl RedactingLog {
    pub fn new(redactor: &BuildLogRedactor, callback: Option<crate::LogCallback>) -> Self {
        Self {
            stream: redactor.stream(),
            callback,
        }
    }

    /// Log `text`, less an end that may be the start of a value.
    pub async fn entry(&mut self, text: &str) {
        let released = self.stream.push(text);
        self.emit(released).await;
    }

    /// Log what is still held back. Call it however the build ended.
    pub async fn finish(&mut self) {
        let rest = self.stream.finish();
        self.emit(rest).await;
    }

    async fn emit(&self, text: String) {
        if text.is_empty() {
            return;
        }
        if let Some(callback) = &self.callback {
            callback(text).await;
        }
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

    /// A connection URL's host and a credential that starts with that host:
    /// masking the first must not leave the rest of the second readable.
    #[test]
    fn overlapping_secrets_are_masked_together_however_they_are_split() {
        let redactor =
            BuildLogRedactor::new(["https://example.test", "example.test:private-password"]);
        let text = "url https://example.test:private-password end";
        assert_eq!(redactor.redact(text), "url *** end");
        for first in 1..text.len() {
            for second in first..text.len() {
                let mut stream = redactor.stream();
                let mut out = stream.push(&text[..first]);
                out.push_str(&stream.push(&text[first..second]));
                out.push_str(&stream.push(&text[second..]));
                out.push_str(&stream.finish());
                assert_eq!(out, "url *** end", "split at {first} and {second}");
            }
        }
        // The second value never completes: its start was masked with the first
        // one, and the rest is ordinary output.
        let mut stream = redactor.stream();
        let mut out = stream.push("https://example.test");
        out.push_str(&stream.push(":priv"));
        out.push_str(&stream.push("ilege"));
        out.push_str(&stream.finish());
        assert_eq!(out, "***:privilege");
    }

    /// A value that overlaps itself would grow one match without end; what a
    /// stream holds back stays within one value's length.
    #[test]
    fn a_self_overlapping_secret_holds_back_at_most_its_length() {
        let secret = "abababababab";
        let redactor = BuildLogRedactor::new([secret]);
        let mut stream = redactor.stream();
        let mut out = String::new();
        for _ in 0..500 {
            out.push_str(&stream.push("ab"));
            assert!(stream.pending.len() < secret.len(), "{}", stream.pending);
        }
        out.push_str(&stream.push("\n"));
        out.push_str(&stream.finish());
        assert_eq!(out, "***\n");
    }

    #[test]
    fn output_that_was_cut_off_does_not_show_the_start_of_a_secret() {
        let redactor = BuildLogRedactor::new([SECRET, "https://example.test"]);
        let cut_off = |text: &str| {
            let mut stream = redactor.stream();
            let mut out = stream.push(text);
            out.push_str(&stream.finish_cut_off());
            assert!(!stream.has_pending());
            out
        };
        assert_eq!(cut_off(&format!("value {}", &SECRET[..21])), "value ***");
        assert_eq!(cut_off(&format!("value {}", &SECRET[..8])), "value ***");
        // Too short to tell apart from ordinary text, like a short value.
        assert_eq!(cut_off(&format!("value {}", &SECRET[..7])), "value s3cr3t-");
        assert_eq!(cut_off("an ordinary end"), "an ordinary end");

        // The start of a value that overlaps one already masked adds no mask.
        let redactor = BuildLogRedactor::new(["https://example.test", "example.test:private"]);
        let mut stream = redactor.stream();
        let mut out = stream.push("https://example.test:priv");
        out.push_str(&stream.finish_cut_off());
        assert_eq!(out, "***");
    }

    #[test]
    fn a_chunk_that_may_be_cut_hides_a_secret_whether_or_not_the_rest_follows() {
        let redactor = BuildLogRedactor::new([SECRET]);
        for split in 1..SECRET.len() {
            let after = |next: &[&str]| {
                let mut stream = redactor.stream();
                let mut out = stream.push(&format!("value {}", &SECRET[..split]));
                out.push_str(&stream.may_be_cut());
                for chunk in next {
                    out.push_str(&stream.push(chunk));
                }
                out.push_str(&stream.finish());
                out
            };
            let rest = &SECRET[split..];
            // It was complete: the rest follows, whole or in pieces.
            assert_eq!(after(&[rest, " end"]), "value *** end", "at {split}");
            assert_eq!(
                after(&[&rest[..1], &rest[1..], " end"]),
                "value *** end",
                "at {split}"
            );
            // It was cut: something else follows, and may hold a value too.
            let start = if split < MIN_MASKED_SECRET_LEN {
                &SECRET[..split]
            } else {
                SECRET_MASK
            };
            assert_eq!(
                after(&["|next ", SECRET, " end"]),
                format!("value {start}|next *** end"),
                "at {split}"
            );
        }
    }

    #[tokio::test]
    async fn a_worker_log_masks_a_secret_split_across_entries() {
        let entries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = entries.clone();
        let callback: crate::LogCallback = Arc::new(move |line: String| {
            let sink = sink.clone();
            Box::pin(async move {
                sink.lock().expect("recording callback lock").push(line);
            })
        });
        let mut log = RedactingLog::new(&BuildLogRedactor::new([SECRET]), Some(callback));
        log.entry("plain line\n").await;
        log.entry(&format!("value {}", &SECRET[..9])).await;
        log.entry(&format!("{}\n", &SECRET[9..])).await;
        // Held back as the possible start of the value, then released.
        log.entry("ends in s3cr").await;
        log.finish().await;
        assert_eq!(
            *entries.lock().expect("recording callback lock"),
            ["plain line\n", "value ", "***\n", "ends in ", "s3cr"]
        );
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
