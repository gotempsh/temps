// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Turning a raw received message into what Temps stores.
//!
//! Bodies are capped; the complete message stays in S3. Attachments are
//! listed with their MIME part index so a download can re-read the message
//! and stream exactly that part, without Temps keeping a second copy.

use mail_parser::{AddressList, MessageParser, MessagePart};

/// Largest message Temps reads from S3. SES accepts up to 40 MB with an S3
/// action, so every message SES delivers fits.
pub const MAX_MESSAGE_BYTES: u64 = 40 * 1024 * 1024;

/// Cap on each stored body (text and HTML). Longer bodies are cut at a
/// character boundary and the message is flagged `body_truncated`.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAddress {
    pub address: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAttachment {
    pub part_index: i32,
    pub filename: Option<String>,
    pub content_type: String,
    pub content_id: Option<String>,
    pub size_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedEmail {
    pub from: Option<ParsedAddress>,
    pub reply_to: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: Option<String>,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub text_body: Option<String>,
    pub html_body: Option<String>,
    pub body_truncated: bool,
    pub attachments: Vec<ParsedAttachment>,
}

fn addresses(list: Option<AddressList<'_>>) -> Vec<String> {
    list.map(|list| {
        list.mailboxes()
            .filter_map(|mailbox| mailbox.address().map(|s| s.to_ascii_lowercase()))
            .collect()
    })
    .unwrap_or_default()
}

fn content_type(part: &MessagePart<'_>) -> String {
    part.content_type()
        .map(|ct| match ct.subtype() {
            Some(sub) => format!("{}/{}", ct.ctype(), sub),
            None => ct.ctype().to_string(),
        })
        .unwrap_or_else(|| "application/octet-stream".to_string())
        .to_ascii_lowercase()
}

/// Cut `text` to at most `max` bytes on a character boundary.
fn cap(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_string(), false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

/// Parse a raw RFC 5322 message. Returns `None` when the bytes are not a
/// message at all; a message with odd parts still parses.
pub fn parse_message(raw: &[u8]) -> Option<ParsedEmail> {
    let message = MessageParser::default().parse(raw)?;

    let from = message
        .from()
        .and_then(|list| list.first())
        .and_then(|mailbox| {
            mailbox.address().map(|address| ParsedAddress {
                address: address.to_ascii_lowercase(),
                name: mailbox.name().map(str::to_string),
            })
        });
    let reply_to = addresses(message.reply_to()).into_iter().next();

    let mut truncated = false;
    let text_body = message.body_text(0).map(|body| {
        let (body, cut) = cap(&body, MAX_BODY_BYTES);
        truncated |= cut;
        body
    });
    let html_body = message.body_html(0).map(|body| {
        let (body, cut) = cap(&body, MAX_BODY_BYTES);
        truncated |= cut;
        body
    });

    let attachments = message
        .attachments()
        .filter_map(|part| {
            Some(ParsedAttachment {
                part_index: i32::try_from(part.id()).ok()?,
                filename: part.attachment_name().map(str::to_string),
                content_type: content_type(&part),
                content_id: part.content_id().map(str::to_string),
                size_bytes: part.decoded_len() as i64,
            })
        })
        .collect();

    Some(ParsedEmail {
        from,
        reply_to,
        to: addresses(message.to()),
        cc: addresses(message.cc()),
        subject: message.subject().map(str::to_string),
        message_id: message.message_id().map(str::to_string),
        in_reply_to: message
            .in_reply_to()
            .and_then(|ids| ids.first().map(str::to_string)),
        text_body,
        html_body,
        body_truncated: truncated,
        attachments,
    })
}

/// The decoded bytes of the attachment at `part_index`, with its content
/// type and file name.
pub fn extract_attachment(
    raw: &[u8],
    part_index: i32,
) -> Option<(Vec<u8>, String, Option<String>)> {
    let message = MessageParser::default().parse(raw)?;
    let part_id = u32::try_from(part_index).ok()?;
    let part = message.attachments().find(|part| part.id() == part_id)?;
    Some((
        part.decoded().into_owned(),
        content_type(&part),
        part.attachment_name().map(str::to_string),
    ))
}

/// Split `local+tag` into `(local, Some(tag))`, lowercased.
pub fn split_plus_tag(local_part: &str) -> (String, Option<String>) {
    let lower = local_part.to_ascii_lowercase();
    match lower.split_once('+') {
        Some((local, tag)) if !local.is_empty() => (local.to_string(), Some(tag.to_string())),
        _ => (lower, None),
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    /// A multipart message with a text body, an HTML body and one attachment.
    pub fn multipart_message(to: &str) -> Vec<u8> {
        format!(
            "From: Sender Name <Sender@Sender.Example.net>\r\n\
             To: {to}\r\n\
             Cc: other@example.org\r\n\
             Reply-To: replies@sender.example.net\r\n\
             Subject: Your verification code\r\n\
             Message-ID: <abc123@sender.example.net>\r\n\
             In-Reply-To: <prev1@in.example.com>\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"outer\"\r\n\
             \r\n\
             --outer\r\n\
             Content-Type: multipart/alternative; boundary=\"inner\"\r\n\
             \r\n\
             --inner\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             \r\n\
             Your code is 424242.\r\n\
             --inner\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             \r\n\
             <p>Your code is <b>424242</b>.</p>\r\n\
             --inner--\r\n\
             --outer\r\n\
             Content-Type: application/pdf; name=\"invoice.pdf\"\r\n\
             Content-Disposition: attachment; filename=\"invoice.pdf\"\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             JVBERi0xLjQKJcfsj6IKMSAwIG9iago8PD4+CmVuZG9iagp0cmFpbGVyCjw8Pj4KJSVFT0YK\r\n\
             --outer--\r\n"
        )
        .into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_message_yields_headers_bodies_and_attachment() {
        let raw = fixtures::multipart_message("Support <support+signup@in.example.com>");
        let parsed = parse_message(&raw).unwrap();
        assert_eq!(
            parsed.from,
            Some(ParsedAddress {
                address: "sender@sender.example.net".into(),
                name: Some("Sender Name".into())
            })
        );
        assert_eq!(parsed.to, ["support+signup@in.example.com"]);
        assert_eq!(parsed.cc, ["other@example.org"]);
        assert_eq!(
            parsed.reply_to.as_deref(),
            Some("replies@sender.example.net")
        );
        assert_eq!(parsed.subject.as_deref(), Some("Your verification code"));
        assert_eq!(
            parsed.message_id.as_deref(),
            Some("abc123@sender.example.net")
        );
        assert_eq!(parsed.in_reply_to.as_deref(), Some("prev1@in.example.com"));
        assert!(parsed.text_body.unwrap().contains("424242"));
        assert!(parsed.html_body.unwrap().contains("<b>424242</b>"));
        assert!(!parsed.body_truncated);
        assert_eq!(parsed.attachments.len(), 1);
        let attachment = &parsed.attachments[0];
        assert_eq!(attachment.filename.as_deref(), Some("invoice.pdf"));
        assert_eq!(attachment.content_type, "application/pdf");

        let (bytes, content_type, name) = extract_attachment(&raw, attachment.part_index).unwrap();
        assert!(bytes.starts_with(b"%PDF-1.4"));
        assert_eq!(bytes.len() as i64, attachment.size_bytes);
        assert_eq!(content_type, "application/pdf");
        assert_eq!(name.as_deref(), Some("invoice.pdf"));
    }

    #[test]
    fn extracting_a_non_attachment_part_is_refused() {
        let raw = fixtures::multipart_message("a@in.example.com");
        // Part 0 is the message root, never an attachment.
        assert!(extract_attachment(&raw, 0).is_none());
        assert!(extract_attachment(&raw, -1).is_none());
        assert!(extract_attachment(&raw, 999).is_none());
    }

    #[test]
    fn long_bodies_are_capped_on_a_char_boundary() {
        let body = "é".repeat(MAX_BODY_BYTES); // 2 bytes each
        let raw = format!(
            "From: a@example.org\r\nTo: b@in.example.com\r\nSubject: big\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\r\n{body}"
        );
        let parsed = parse_message(raw.as_bytes()).unwrap();
        let text = parsed.text_body.unwrap();
        assert!(parsed.body_truncated);
        assert!(text.len() <= MAX_BODY_BYTES);
        assert!(text.chars().all(|c| c == 'é'));
    }

    #[test]
    fn plus_tags_split_and_lowercase() {
        assert_eq!(split_plus_tag("Support"), ("support".into(), None));
        assert_eq!(
            split_plus_tag("Support+Signup-42"),
            ("support".into(), Some("signup-42".into()))
        );
        // A leading '+' is not a tag separator.
        assert_eq!(split_plus_tag("+weird"), ("+weird".into(), None));
    }
}
