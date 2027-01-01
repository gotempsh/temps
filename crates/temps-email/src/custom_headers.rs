// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The `X-Temps-*` headers a caller adds to an email, for the providers that
//! take headers as a list of names and values instead of a finished message.

use std::collections::HashMap;

use base64::{engine::general_purpose::STANDARD, Engine};

const PREFIX: &str = "X-Temps-";
/// Most bytes of text in one encoded word. RFC 2047 allows 75 characters for
/// the whole word; `=?utf-8?b?` and `?=` take 12, and 45 bytes are 60 in base64.
const MAX_ENCODED_WORD_BYTES: usize = 45;

/// Whether a caller may set this header: an `X-Temps-*` name and a value of
/// one line. The service checks it before it accepts an email; providers
/// check it again because another header could change who receives it.
pub(crate) fn is_allowed(name: &str, value: &str) -> bool {
    name.len() > PREFIX.len()
        && name
            .get(..PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !value.bytes().any(|byte| byte == b'\r' || byte == b'\n')
}

/// The headers in a fixed order, with values in printable ASCII. `None` when
/// one of them is not allowed.
pub(crate) fn for_api(headers: Option<&HashMap<String, String>>) -> Option<Vec<(String, String)>> {
    let mut list = headers
        .into_iter()
        .flatten()
        .map(|(name, value)| is_allowed(name, value).then(|| (name.clone(), encoded(value))))
        .collect::<Option<Vec<_>>>()?;
    list.sort();
    Some(list)
}

/// `value` as a header carries it: unchanged when it is printable ASCII, else
/// as RFC 2047 encoded words, which is also what the SMTP provider sends.
fn encoded(value: &str) -> String {
    if value.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
        return value.to_string();
    }
    let mut words = Vec::new();
    let mut rest = value;
    while !rest.is_empty() {
        // A character is never split between two words.
        let mut end = rest.len().min(MAX_ENCODED_WORD_BYTES);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (word, after) = rest.split_at(end);
        words.push(format!("=?utf-8?b?{}?=", STANDARD.encode(word)));
        rest = after;
    }
    words.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn headers_come_out_sorted_with_plain_values_unchanged() {
        assert_eq!(for_api(None), Some(Vec::new()));
        assert_eq!(
            for_api(Some(&headers(&[
                ("X-Temps-B", "2"),
                ("x-temps-A", "1 ~"),
                ("X-Temps-A", "")
            ]))),
            Some(vec![
                ("X-Temps-A".to_string(), String::new()),
                ("X-Temps-B".to_string(), "2".to_string()),
                ("x-temps-A".to_string(), "1 ~".to_string()),
            ])
        );
    }

    #[test]
    fn one_header_that_is_not_allowed_refuses_them_all() {
        for bad in [
            ("Bcc", "victim@example.net"),
            ("X-Temps-", "empty name"),
            ("X-Other", "1"),
            ("X-Temps-A:", "1"),
            ("X-Temps-A", "1\r\nBcc: victim@example.net"),
        ] {
            assert_eq!(for_api(Some(&headers(&[("X-Temps-Ok", "1"), bad]))), None);
        }
    }

    #[test]
    fn other_characters_are_sent_as_encoded_words_that_decode_to_the_value() {
        let value = "é€".repeat(40);
        let sent = encoded(&value);
        let mut decoded = String::new();
        for word in sent.split(' ') {
            assert!(word.len() <= 75, "{word}");
            let text = word
                .strip_prefix("=?utf-8?b?")
                .and_then(|word| word.strip_suffix("?="))
                .expect("an encoded word");
            // Each word holds whole characters.
            decoded.push_str(&String::from_utf8(STANDARD.decode(text).unwrap()).unwrap());
        }
        assert_eq!(decoded, value);
        assert_eq!(encoded("a\tb"), "=?utf-8?b?YQli?=");
    }
}
