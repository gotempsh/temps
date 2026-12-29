// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The headers that make an email a reply: `In-Reply-To` and `References`
//! (RFC 5322, 3.6.4).
//!
//! Both take message ids only. Every other custom header stays refused (see
//! `validate_custom_headers`), so these values are checked strictly enough
//! that none can start another header or carry anything but an id.

use crate::errors::EmailError;

/// Longest message id accepted, angle brackets included.
pub const MAX_MESSAGE_ID_CHARS: usize = 512;
/// Most ids accepted in `references`.
pub const MAX_REFERENCES: usize = 100;
/// Longest `References` value sent. A header line may hold 998 characters
/// (RFC 5322, 2.1.1), and SES accepts 996 for the header's name and value.
const MAX_REFERENCES_VALUE_CHARS: usize = 980;

/// The message id in `value` as the headers carry it: `<left@right>`.
///
/// The angle brackets may be left out, because that is how Temps itself
/// reports the Message-ID of received mail. The error never repeats the
/// value.
fn message_id(field: &str, value: &str) -> Result<String, EmailError> {
    let inner = match (value.strip_prefix('<'), value.ends_with('>')) {
        (Some(rest), true) => &rest[..rest.len() - 1],
        (None, false) => value,
        _ => "",
    };
    let valid_characters = inner
        .bytes()
        .all(|byte| byte.is_ascii_graphic() && byte != b'<' && byte != b'>');
    let has_both_sides = inner
        .rsplit_once('@')
        .is_some_and(|(left, right)| !left.is_empty() && !right.is_empty());
    if !valid_characters || !has_both_sides || inner.len() + 2 > MAX_MESSAGE_ID_CHARS {
        return Err(EmailError::Validation(format!(
            "Invalid {field}: use a message id like <id@example.com>, in printable ASCII \
             without spaces or line breaks, at most {MAX_MESSAGE_ID_CHARS} characters long"
        )));
    }
    Ok(format!("<{inner}>"))
}

/// Check `in_reply_to` and return it as the header carries it.
pub(crate) fn normalize_in_reply_to(value: Option<&str>) -> Result<Option<String>, EmailError> {
    value
        .map(|value| message_id("in_reply_to", value))
        .transpose()
}

/// Check every id of `references` and return them as the header carries
/// them. An empty list means no header.
pub(crate) fn normalize_references(
    values: Option<&[String]>,
) -> Result<Option<Vec<String>>, EmailError> {
    let Some(values) = values.filter(|values| !values.is_empty()) else {
        return Ok(None);
    };
    if values.len() > MAX_REFERENCES {
        return Err(EmailError::Validation(format!(
            "Too many references: {} given, at most {MAX_REFERENCES} are accepted",
            values.len()
        )));
    }
    values
        .iter()
        .enumerate()
        .map(|(index, value)| message_id(&format!("references entry {}", index + 1), value))
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Both checks, for a caller that only needs to know whether they pass.
pub(crate) fn validate_reply_ids(
    in_reply_to: Option<&str>,
    references: Option<&[String]>,
) -> Result<(), EmailError> {
    normalize_in_reply_to(in_reply_to)?;
    normalize_references(references)?;
    Ok(())
}

/// The `References` header for `ids`, oldest first.
///
/// A long conversation does not fit in one header, so the ids in the middle
/// are left out: mail programs thread on the first id (the start of the
/// conversation) and the most recent ones.
pub(crate) fn references_value(ids: &[String]) -> Option<String> {
    let (first, rest) = ids.split_first()?;
    let mut length = first.len();
    let mut kept: Vec<&str> = rest
        .iter()
        .rev()
        .take_while(|id| {
            length += 1 + id.len();
            length <= MAX_REFERENCES_VALUE_CHARS
        })
        .map(String::as_str)
        .collect();
    match (kept.is_empty(), rest.last()) {
        // The first id and the newest do not fit together: the newest one,
        // the message being answered, matters more.
        (true, Some(newest)) => return Some(newest.clone()),
        _ => kept.push(first),
    }
    kept.reverse();
    Some(kept.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_is_accepted_with_or_without_its_angle_brackets() {
        for given in ["<a.b+1@mail.example.com>", "a.b+1@mail.example.com"] {
            assert_eq!(
                normalize_in_reply_to(Some(given)).unwrap().as_deref(),
                Some("<a.b+1@mail.example.com>")
            );
        }
        assert_eq!(normalize_in_reply_to(None).unwrap(), None);
    }

    #[test]
    fn anything_but_one_message_id_is_refused_without_repeating_it() {
        let too_long = format!("<{}@example.com>", "x".repeat(MAX_MESSAGE_ID_CHARS));
        for bad in [
            "",
            "<>",
            "<@>",
            "<a@>",
            "<@example.com>",
            "<secret>",
            "<secret@example.com",
            "secret@example.com>",
            "<secret@example.com>\r\nBcc: victim@example.net",
            "<secret@example.com\r\nBcc: victim@example.net>",
            "<secret@example.com\n>",
            "<secret@example.com\0>",
            "<secret@example.com> <second@example.com>",
            "<secret id@example.com>",
            "<secret<x@example.com>",
            "<sécret@example.com>",
            " <secret@example.com>",
            too_long.as_str(),
        ] {
            let error = normalize_in_reply_to(Some(bad)).expect_err(bad).to_string();
            assert!(error.contains("in_reply_to"), "{error}");
            assert!(!error.contains("secret"), "{error}");
            assert!(normalize_references(Some(&[bad.to_string()])).is_err());
        }
    }

    #[test]
    fn the_longest_id_is_accepted() {
        let id = format!("<{}@e.com>", "x".repeat(MAX_MESSAGE_ID_CHARS - 8));
        assert_eq!(id.len(), MAX_MESSAGE_ID_CHARS);
        assert_eq!(normalize_in_reply_to(Some(&id)).unwrap(), Some(id));
    }

    #[test]
    fn references_name_the_bad_entry_and_are_bounded_in_number() {
        let mut ids = vec!["<a@example.com>".to_string(), "nope".to_string()];
        let error = normalize_references(Some(&ids)).unwrap_err().to_string();
        assert!(error.contains("references entry 2"), "{error}");

        ids = vec!["<a@example.com>".to_string(); MAX_REFERENCES];
        assert!(normalize_references(Some(&ids)).is_ok());
        ids.push("<b@example.com>".to_string());
        assert!(normalize_references(Some(&ids)).is_err());

        assert_eq!(normalize_references(Some(&[])).unwrap(), None);
    }

    #[test]
    fn a_short_conversation_is_sent_whole_and_in_order() {
        let ids = ["<1@e.com>", "<2@e.com>", "<3@e.com>"].map(String::from);
        assert_eq!(
            references_value(&ids).as_deref(),
            Some("<1@e.com> <2@e.com> <3@e.com>")
        );
        assert_eq!(references_value(&ids[..1]).as_deref(), Some("<1@e.com>"));
        assert_eq!(references_value(&[]), None);
    }

    #[test]
    fn a_long_conversation_keeps_its_start_and_its_most_recent_messages() {
        let ids: Vec<String> = (0..MAX_REFERENCES)
            .map(|n| format!("<{n:03}{}@example.com>", "x".repeat(60)))
            .collect();
        let value = references_value(&ids).unwrap();
        assert!(value.len() <= MAX_REFERENCES_VALUE_CHARS);
        let sent: Vec<&str> = value.split(' ').collect();
        assert_eq!(sent[0], ids[0]);
        assert_eq!(sent[1..], ids[ids.len() - (sent.len() - 1)..]);
        assert!(sent.len() > 5, "{sent:?}");
    }

    #[test]
    fn when_only_one_id_fits_it_is_the_message_being_answered() {
        let ids: Vec<String> = ["a", "b"]
            .iter()
            .map(|n| format!("<{}@e.com>", n.repeat(MAX_MESSAGE_ID_CHARS - 8)))
            .collect();
        assert_eq!(references_value(&ids).as_ref(), Some(&ids[1]));
    }
}
