// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Files attached to a sent email: the checks every one passes, and the size
//! limit of a whole send.
//!
//! The name, type and content id end up in MIME headers written by the
//! provider, so each is checked before any provider sees it.

use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use sha2::{Digest, Sha256};

use crate::errors::EmailError;

/// Largest `POST /emails` body, and so the limit on the whole message:
/// addresses, bodies and base64 attachments together. Base64 adds a third,
/// so this is about 7.5 MiB of files. Many mail servers refuse messages over
/// 10 MB, so a higher limit would mostly produce bounces.
pub const MAX_SEND_BODY_BYTES: usize = 10 * 1024 * 1024;
/// Most files on one email.
pub const MAX_ATTACHMENTS: usize = 20;
/// Longest file name, in bytes of UTF-8 (the limit of SES and of most file
/// systems).
pub const MAX_FILENAME_BYTES: usize = 255;
/// Longest content type and longest content id (the limits of SES).
pub const MAX_TOKEN_CHARS: usize = 78;

/// A checked file, ready to hand to a provider. The fields are private so
/// that none exists whose name or type was not checked.
#[derive(Clone, PartialEq, Eq)]
pub struct EmailAttachment {
    filename: String,
    content_type: String,
    content_id: Option<String>,
    content: Bytes,
    sha256: String,
}

/// Names and sizes only: the content of a file never reaches a log.
impl std::fmt::Debug for EmailAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmailAttachment")
            .field("filename", &self.filename)
            .field("content_type", &self.content_type)
            .field("content_id", &self.content_id)
            .field("size_bytes", &self.content.len())
            .finish()
    }
}

impl EmailAttachment {
    /// Decode and check the file at the 1-based `position` of the request.
    pub fn from_base64(
        position: usize,
        filename: &str,
        content_type: &str,
        content_id: Option<&str>,
        content: &str,
    ) -> Result<Self, EmailError> {
        let content = STANDARD.decode(content).map_err(|_| {
            invalid(
                position,
                "content",
                "it is not standard base64 with padding",
            )
        })?;
        Self::new(position, filename, content_type, content_id, content.into())
    }

    /// Check the file at the 1-based `position` of the request. Errors name
    /// the position and the field, never what was in it.
    pub fn new(
        position: usize,
        filename: &str,
        content_type: &str,
        content_id: Option<&str>,
        content: Bytes,
    ) -> Result<Self, EmailError> {
        let invalid = |field: &str, rule: &str| invalid(position, field, rule);
        if !is_valid_filename(filename) {
            return Err(invalid(
                "filename",
                &format!(
                    "use a plain file name of 1 to {MAX_FILENAME_BYTES} bytes, without line \
                     breaks, control characters, quotes or slashes"
                ),
            ));
        }
        let content_type = normalize_content_type(content_type).ok_or_else(|| {
            invalid(
                "content_type",
                &format!(
                    "use a media type like application/pdf or text/csv; charset=utf-8, at most \
                     {MAX_TOKEN_CHARS} characters; multipart and message types cannot be attached"
                ),
            )
        })?;
        let content_id = content_id
            .map(|id| {
                let bare = id
                    .strip_prefix('<')
                    .and_then(|rest| rest.strip_suffix('>'))
                    .unwrap_or(id);
                if is_valid_content_id(bare) {
                    Ok(bare.to_string())
                } else {
                    Err(invalid(
                        "content_id",
                        &format!(
                            "use 1 to {MAX_TOKEN_CHARS} letters, digits or any of . _ - + @ $ ="
                        ),
                    ))
                }
            })
            .transpose()?;
        if content.is_empty() {
            return Err(invalid("content", "the file is empty"));
        }
        Ok(Self {
            filename: filename.to_string(),
            content_type,
            content_id,
            sha256: hex::encode(Sha256::digest(&content)),
            content,
        })
    }

    pub fn filename(&self) -> &str {
        &self.filename
    }

    pub fn content_type(&self) -> &str {
        &self.content_type
    }

    /// Set on a file the HTML body shows through `cid:<content_id>`, without
    /// angle brackets.
    pub fn content_id(&self) -> Option<&str> {
        self.content_id.as_deref()
    }

    pub fn content(&self) -> &Bytes {
        &self.content
    }

    /// SHA-256 of the content, in hex.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

fn invalid(position: usize, field: &str, rule: &str) -> EmailError {
    EmailError::Validation(format!("Invalid {field} of attachment {position}: {rule}"))
}

/// Refuse too many files, and two inline files with one content id: the body
/// could not say which one it shows.
pub fn validate_attachments(attachments: &[EmailAttachment]) -> Result<(), EmailError> {
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(EmailError::Validation(format!(
            "Too many attachments: {} given, at most {MAX_ATTACHMENTS} are accepted",
            attachments.len()
        )));
    }
    let mut seen = std::collections::HashSet::new();
    for (index, attachment) in attachments.iter().enumerate() {
        if let Some(content_id) = &attachment.content_id {
            if !seen.insert(content_id) {
                return Err(EmailError::Validation(format!(
                    "Invalid content_id of attachment {}: another attachment already uses it",
                    index + 1
                )));
            }
        }
    }
    Ok(())
}

/// A bare file name. Control characters could end the header; a quote or a
/// backslash could end the quoted name; a slash is a path; and characters
/// that change the reading direction can make `exe.pdf` out of `fdp.exe`.
fn is_valid_filename(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= MAX_FILENAME_BYTES
        && name != "."
        && name != ".."
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '"' | '\\'
                        | '/'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{2028}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                )
        })
}

/// An RFC 2045 token.
fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`{|}~".contains(&byte))
}

/// `type/subtype`, optionally followed by `; name=value` parameters, written
/// the one way every provider accepts. `None` when it is not valid.
/// `multipart/*` and `message/*` are structure, not files: a mail program
/// would look for parts inside, and neither may be base64-encoded.
fn normalize_content_type(value: &str) -> Option<String> {
    let mut parts = value.split(';').map(|part| part.trim_matches(' '));
    let essence = parts.next()?;
    let (kind, subtype) = essence.split_once('/')?;
    if !is_token(kind)
        || !is_token(subtype)
        || kind.eq_ignore_ascii_case("multipart")
        || kind.eq_ignore_ascii_case("message")
    {
        return None;
    }
    let mut normalized = essence.to_string();
    for parameter in parts {
        let (name, value) = parameter.split_once('=')?;
        if !is_token(name) || !is_token(value) {
            return None;
        }
        normalized.push_str("; ");
        normalized.push_str(parameter);
    }
    // SMTP mail is built with a parser stricter than the RFC. What it cannot
    // read is refused here, not after the email was recorded.
    (normalized.len() <= MAX_TOKEN_CHARS
        && lettre::message::header::ContentType::parse(&normalized).is_ok())
    .then_some(normalized)
}

fn is_valid_content_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TOKEN_CHARS
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-+@$=".contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attach(
        filename: &str,
        content_type: &str,
        content_id: Option<&str>,
        content: &str,
    ) -> Result<EmailAttachment, EmailError> {
        EmailAttachment::from_base64(2, filename, content_type, content_id, content)
    }

    #[test]
    fn a_file_is_decoded_and_its_content_id_loses_its_brackets() {
        let file = attach("Rechnung März.pdf", "application/pdf", None, "aGVsbG8=").unwrap();
        assert_eq!(&file.content[..], b"hello");
        assert_eq!(file.filename, "Rechnung März.pdf");
        assert_eq!(
            file.sha256(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        for id in ["logo@app", "<logo@app>"] {
            let file = attach("logo.png", "image/png", Some(id), "aGVsbG8=").unwrap();
            assert_eq!(file.content_id.as_deref(), Some("logo@app"));
        }
        let word = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
        for (content_type, stored) in [
            ("text/csv; charset=utf-8", "text/csv; charset=utf-8"),
            ("text/csv;charset=utf-8", "text/csv; charset=utf-8"),
            ("text/csv; charset=utf-8 ", "text/csv; charset=utf-8"),
            (
                "text/csv ;  charset=utf-8 ;header=present",
                "text/csv; charset=utf-8; header=present",
            ),
            (word, word),
            ("image/svg+xml", "image/svg+xml"),
        ] {
            let file = attach("a", content_type, None, "aA==").expect(content_type);
            assert_eq!(file.content_type(), stored);
            // What is stored is read back the same way for a resend.
            let again = attach("a", stored, None, "aA==").expect(stored);
            assert_eq!(again, file);
        }
    }

    #[test]
    fn nothing_that_could_write_a_header_is_accepted() {
        let too_long = "x".repeat(MAX_FILENAME_BYTES + 1);
        for name in [
            "",
            "  ",
            ".",
            "..",
            "hidden.pdf\r\nBcc: a@example.net",
            "hidden\n.pdf",
            "hidden\0.pdf",
            "hidden\u{85}.pdf",
            "hidden\u{2028}.pdf",
            "hidden\u{202e}fdp.exe",
            "hidden\"; x=\"",
            "../hidden",
            "a\\hidden",
            too_long.as_str(),
        ] {
            let error = attach(name, "text/plain", None, "aA==")
                .expect_err(name)
                .to_string();
            assert!(error.contains("filename of attachment 2"), "{error}");
            assert!(!error.contains("hidden"), "{error}");
        }
        let too_long = format!("text/{}", "x".repeat(MAX_TOKEN_CHARS));
        for content_type in [
            "",
            "text",
            "text/",
            "/plain",
            "text/plain\r\nBcc: a@example.net",
            "text/plain; charset=utf-8\r\nX: y",
            "text/plain; name=\"a\"",
            "text/plain;",
            "text /plain",
            "text/plain/x",
            "multipart/mixed",
            "Message/rfc822",
            too_long.as_str(),
        ] {
            let error = attach("a.txt", content_type, None, "aA==")
                .expect_err(content_type)
                .to_string();
            assert!(error.contains("content_type of attachment 2"), "{error}");
        }
        let too_long = "x".repeat(MAX_TOKEN_CHARS + 1);
        for id in ["", "<>", "a b", "a>\r\nX: y", "<a", "é", too_long.as_str()] {
            let error = attach("a.txt", "text/plain", Some(id), "aA==")
                .expect_err(id)
                .to_string();
            assert!(error.contains("content_id of attachment 2"), "{error}");
        }
    }

    #[test]
    fn content_must_be_base64_and_not_empty() {
        for content in ["", "not base64!", "aGVsbG8", "aGVs\nbG8=", "_-8="] {
            let error = attach("a.txt", "text/plain", None, content)
                .expect_err(content)
                .to_string();
            assert!(error.contains("content of attachment 2"), "{error}");
        }
    }

    #[test]
    fn the_number_of_files_and_repeated_content_ids_are_refused() {
        let file = attach("a.txt", "text/plain", None, "aA==").unwrap();
        assert!(validate_attachments(&vec![file.clone(); MAX_ATTACHMENTS]).is_ok());
        assert!(validate_attachments(&vec![file; MAX_ATTACHMENTS + 1]).is_err());

        let inline = attach("a.png", "image/png", Some("logo"), "aA==").unwrap();
        let error = validate_attachments(&[inline.clone(), inline])
            .unwrap_err()
            .to_string();
        assert!(error.contains("attachment 2"), "{error}");
    }

    #[test]
    fn debug_output_leaves_the_content_out() {
        let file = attach("a.txt", "text/plain", None, "c2VjcmV0").unwrap();
        let text = format!("{file:?}");
        assert!(text.contains("size_bytes: 6"), "{text}");
        assert!(
            !text.contains("secret") && !text.contains("115, 101"),
            "{text}"
        );
    }
}
