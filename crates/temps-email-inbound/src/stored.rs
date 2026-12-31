// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reading from a stored message what its lost notification said.
//!
//! SES puts its own headers in front of the ones the sender wrote: who the
//! message was for, and the result of each scan:
//!
//! ```text
//! Return-Path: <bounce@sender.example.net>
//! Received: from mail.example.net (mail.example.net [192.0.2.1])
//!  by inbound-smtp.us-east-1.amazonaws.com with SMTP id <SES message ID>
//!  for support@in.example.com;
//!  Mon, 07 Jul 2025 10:00:00 +0000 (UTC)
//! X-SES-Spam-Verdict: PASS
//! X-SES-Virus-Verdict: PASS
//! Received-SPF: pass (...)
//! Authentication-Results: amazonses.com; spf=pass ...; dkim=pass ...; dmarc=pass ...
//! X-SES-RECEIPT: ...
//! X-SES-DKIM-SIGNATURE: ...
//! ```
//!
//! A sender can write headers with the same names, so only this first block
//! counts, and only when its `Received` header carries the message ID SES
//! chose, which a sender cannot know.
//!
//! Who received the message is taken from that `Received` header only. `To`
//! and `Cc` are the sender's words: a blind copy or a forwarded message names
//! someone else's address there. And the receipt rule accepts every address
//! on the domain, also ones nobody registered or that were removed since, so
//! no set of addresses proves whose mail it is. A message without a recipient
//! from SES is therefore never taken in; the health check counts it.

use crate::error::InboundError;
use crate::mime;
use crate::notification::ReceivedMail;

/// Headers SES writes; the first other one ends its block.
const SES_HEADERS: &[&str] = &[
    "return-path",
    "received",
    "x-ses-spam-verdict",
    "x-ses-virus-verdict",
    "received-spf",
    "authentication-results",
    "x-ses-receipt",
    "x-ses-dkim-signature",
];

/// Name SES signs its `Authentication-Results` with.
const AUTH_SERVER: &str = "amazonses.com";

/// Where a stored message was found.
pub struct StoredObject<'a> {
    pub ses_message_id: &'a str,
    pub topic_arn: &'a str,
    pub bucket: &'a str,
    pub key: &'a str,
    pub stored_at: chrono::DateTime<chrono::Utc>,
}

/// The mail in `raw`, as its notification would have described it.
pub fn received_mail(raw: &[u8], object: &StoredObject<'_>) -> Result<ReceivedMail, InboundError> {
    let head = header_section(raw);
    let headers = unfold(head);

    let mut recipients = Vec::new();
    let mut received_by_ses = false;
    let mut envelope_from = None;
    let mut spam_verdict = None;
    let mut virus_verdict = None;
    let mut auth_results = None;
    for (name, value) in &headers {
        if !SES_HEADERS.contains(&name.as_str()) {
            break;
        }
        // The first of each counts: SES writes its own before the sender's.
        match name.as_str() {
            "received" => match ses_received(value, object.ses_message_id) {
                Some(found) => {
                    received_by_ses = true;
                    recipients.extend(found);
                }
                // The previous hop's header: SES' block is over.
                None => break,
            },
            "return-path" if envelope_from.is_none() => {
                let address = value.trim_matches(['<', '>']);
                envelope_from = Some(address.to_string()).filter(|a| !a.is_empty());
            }
            "x-ses-spam-verdict" if spam_verdict.is_none() => spam_verdict = verdict(value),
            "x-ses-virus-verdict" if virus_verdict.is_none() => virus_verdict = verdict(value),
            "authentication-results" if auth_results.is_none() => {
                auth_results = Some(value.clone());
            }
            _ => {}
        }
    }
    if !received_by_ses {
        return Err(InboundError::NotStoredBySes {
            bucket: object.bucket.to_string(),
            key: object.key.to_string(),
            ses_message_id: object.ses_message_id.to_string(),
        });
    }
    recipients.sort();
    recipients.dedup();
    if recipients.is_empty() {
        return Err(InboundError::RecipientUnknown {
            bucket: object.bucket.to_string(),
            key: object.key.to_string(),
        });
    }

    let parsed = mime::parse_message(head).unwrap_or_default();
    let from = parsed.from.map(|f| f.address);
    let auth = auth_results
        .as_deref()
        .map(|value| auth_verdicts(value, from.as_deref()))
        .unwrap_or_default();

    Ok(ReceivedMail {
        ses_message_id: object.ses_message_id.to_string(),
        topic_arn: object.topic_arn.to_string(),
        bucket: object.bucket.to_string(),
        key: object.key.to_string(),
        recipients,
        envelope_from,
        header_from: from,
        subject: parsed.subject,
        spam_verdict,
        virus_verdict,
        spf_verdict: auth.spf,
        dkim_verdict: auth.dkim,
        dmarc_verdict: auth.dmarc,
        received_at: object.stored_at,
    })
}

/// The bytes up to and including the empty line that ends the headers.
fn header_section(raw: &[u8]) -> &[u8] {
    let mut start = 0;
    while let Some(length) = raw[start..].iter().position(|b| *b == b'\n') {
        let line = &raw[start..start + length];
        start += length + 1;
        if line.is_empty() || line == b"\r" {
            return &raw[..start];
        }
    }
    raw
}

/// Header names (lowercase) and values, continuation lines joined and runs
/// of white space reduced to one space.
fn unfold(head: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(head);
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line);
            }
        } else if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.to_string()));
        }
    }
    for (_, value) in &mut headers {
        *value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    headers
}

/// The recipients in a `Received` header SES wrote for `message_id`, or
/// `None` when someone else wrote it. Empty when it does not clearly name any.
fn ses_received(value: &str, message_id: &str) -> Option<Vec<String>> {
    let (_, by) = value.split_once(" by ")?;
    if !by.starts_with("inbound-smtp.") {
        return None;
    }
    let (_, rest) = by.split_once(" id ")?;
    let (id, rest) = rest.split_once([' ', ';']).unwrap_or((rest, ""));
    if id != message_id {
        return None;
    }
    let Some(list) = rest.trim_start().strip_prefix("for ") else {
        return Some(Vec::new());
    };
    let list = list.split(';').next().unwrap_or_default();
    let recipients: Vec<&str> = list
        .split([',', ' '])
        .map(|address| address.trim_matches(['<', '>']))
        .filter(|address| !address.is_empty())
        .collect();
    // The sender chose these addresses. A quoted one can hold separators and
    // so look like several: read all of them, or none.
    let plain = |address: &&str| {
        !address.contains('"')
            && address
                .split_once('@')
                .is_some_and(|(local, domain)| !local.is_empty() && !domain.contains('@'))
    };
    if !recipients.iter().all(plain) {
        return Some(Vec::new());
    }
    Some(recipients.iter().map(|a| a.to_ascii_lowercase()).collect())
}

/// `PASS`, `FAIL`, `GRAY`, `PROCESSING_FAILED`... as in the notification.
fn verdict(value: &str) -> Option<String> {
    value
        .split_whitespace()
        .next()
        .map(|status| status.to_ascii_uppercase())
}

#[derive(Default)]
struct AuthVerdicts {
    spf: Option<String>,
    dkim: Option<String>,
    dmarc: Option<String>,
}

fn status(result: &str) -> &'static str {
    match result {
        "pass" => "PASS",
        "fail" => "FAIL",
        "temperror" | "permerror" => "PROCESSING_FAILED",
        _ => "GRAY",
    }
}

/// The verdicts in SES' `Authentication-Results`, with the meaning they have
/// in a notification.
fn auth_verdicts(value: &str, from: Option<&str>) -> AuthVerdicts {
    let mut parts = value.split(';').map(str::trim);
    if parts.next() != Some(AUTH_SERVER) {
        return AuthVerdicts::default();
    }
    let from_domain = from
        .and_then(|address| address.rsplit_once('@'))
        .map(|(_, domain)| domain.to_ascii_lowercase());
    let mut verdicts = AuthVerdicts::default();
    let mut signatures = Vec::new();
    for part in parts {
        let Some((method, rest)) = part.split_once('=') else {
            continue;
        };
        let result = rest.split_whitespace().next().unwrap_or_default();
        match method {
            "spf" if verdicts.spf.is_none() => verdicts.spf = Some(status(result).to_string()),
            "dmarc" if verdicts.dmarc.is_none() => {
                verdicts.dmarc = Some(status(result).to_string());
            }
            "dkim" => {
                // A valid signature of another domain says nothing about the
                // sender: SES reports it as GRAY.
                let signer = rest
                    .split_whitespace()
                    .find_map(|p| p.strip_prefix("header.i=").or(p.strip_prefix("header.d=")))
                    .map(|p| p.rsplit('@').next().unwrap_or(p).to_ascii_lowercase());
                signatures.push(match (status(result), &signer, &from_domain) {
                    ("PASS", Some(signer), Some(from)) if aligned(signer, from) => "PASS",
                    ("PASS", _, _) => "GRAY",
                    (other, _, _) => other,
                });
            }
            _ => {}
        }
    }
    verdicts.dkim = ["PASS", "FAIL", "PROCESSING_FAILED", "GRAY"]
        .into_iter()
        .find(|status| signatures.contains(status))
        .map(str::to_string);
    verdicts
}

/// The same domain, or one inside the other.
fn aligned(a: &str, b: &str) -> bool {
    let within = |inner: &str, outer: &str| {
        inner
            .strip_suffix(outer)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    };
    within(a, b) || within(b, a)
}

#[cfg(test)]
pub(crate) mod fixtures {
    /// `message` as SES stores it for `recipients`, with its own headers in
    /// front. Hosts and addresses are reserved example values.
    pub fn as_stored_by_ses(message: &[u8], ses_message_id: &str, recipients: &[&str]) -> Vec<u8> {
        let mut raw = format!(
            "Return-Path: <bounce@sender.example.net>\r\n\
             Received: from mail.sender.example.net (mail.sender.example.net [192.0.2.1])\r\n\
             \x20by inbound-smtp.us-east-1.amazonaws.com with SMTP id {ses_message_id}\r\n\
             \x20for {};\r\n\
             \x20Mon, 07 Jul 2025 10:00:00 +0000 (UTC)\r\n\
             X-SES-Spam-Verdict: PASS\r\n\
             X-SES-Virus-Verdict: PASS\r\n\
             Received-SPF: pass (spfCheck: domain of sender.example.net designates 192.0.2.1 as \
             permitted sender) client-ip=192.0.2.1; envelope-from=bounce@sender.example.net;\r\n\
             Authentication-Results: amazonses.com;\r\n\
             \x20spf=pass (spfCheck: domain of sender.example.net designates 192.0.2.1 as \
             permitted sender) client-ip=192.0.2.1; envelope-from=bounce@sender.example.net;\r\n\
             \x20dkim=pass header.i=@sender.example.net;\r\n\
             \x20dmarc=pass header.from=sender.example.net;\r\n\
             X-SES-RECEIPT: QUJD\r\n\
             X-SES-DKIM-SIGNATURE: a=rsa-sha256; q=dns/txt; b=QUJD; s=test; d=amazonses.com\r\n",
            recipients.join(", ")
        )
        .into_bytes();
        raw.extend_from_slice(message);
        raw
    }

    /// The same, with a `Received` header that names no recipient.
    pub fn without_recipient(message: &[u8], ses_message_id: &str) -> Vec<u8> {
        let raw = as_stored_by_ses(message, ses_message_id, &["nobody"]);
        String::from_utf8_lossy(&raw)
            .replacen("\r\n for nobody;", ";", 1)
            .into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mime::fixtures::multipart_message;

    const ID: &str = "0a1b2c3d4e5f6071829301a2b3c4d5e6f70819a2";

    fn read(raw: &[u8]) -> Result<ReceivedMail, InboundError> {
        received_mail(
            raw,
            &StoredObject {
                ses_message_id: ID,
                topic_arn: "arn:aws:sns:us-east-1:123456789012:t",
                bucket: "bucket-a",
                key: "mail/x",
                stored_at: chrono::Utc::now(),
            },
        )
    }

    #[test]
    fn a_stored_message_says_who_it_was_for_and_how_it_was_judged() {
        let raw = fixtures::as_stored_by_ses(
            &multipart_message("Support@In.Example.com"),
            ID,
            &["Support@In.Example.com"],
        );
        let mail = read(&raw).unwrap();
        assert_eq!(mail.ses_message_id, ID);
        assert_eq!(mail.recipients, ["support@in.example.com"]);
        assert_eq!(
            mail.envelope_from.as_deref(),
            Some("bounce@sender.example.net")
        );
        assert_eq!(
            mail.header_from.as_deref(),
            Some("sender@sender.example.net")
        );
        assert_eq!(mail.subject.as_deref(), Some("Your verification code"));
        for verdict in [
            &mail.spam_verdict,
            &mail.virus_verdict,
            &mail.spf_verdict,
            &mail.dkim_verdict,
            &mail.dmarc_verdict,
        ] {
            assert_eq!(verdict.as_deref(), Some("PASS"));
        }
    }

    /// The blind-copied recipient is in no header the sender wrote.
    #[test]
    fn every_address_ses_names_receives_it() {
        let raw = fixtures::as_stored_by_ses(
            &multipart_message("support@in.example.com"),
            ID,
            &["support@in.example.com", "hidden@in.example.com"],
        );
        assert_eq!(
            read(&raw).unwrap().recipients,
            ["hidden@in.example.com", "support@in.example.com"]
        );
    }

    /// `To` and `Cc` prove nothing: they are the sender's words.
    #[test]
    fn without_a_recipient_from_ses_nobody_is_guessed() {
        let raw = fixtures::without_recipient(&multipart_message("support@in.example.com"), ID);
        let error = read(&raw).unwrap_err();
        assert!(
            matches!(error, InboundError::RecipientUnknown { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("mail/x"), "{error}");
    }

    /// One quoted address that reads like several must not reach the others.
    #[test]
    fn a_quoted_recipient_never_names_someone_else() {
        for hostile in [
            "\"x,boss@in.example.com,y\"@in.example.com",
            "\"x boss@in.example.com \"@in.example.com",
            "\"x;boss@in.example.com\"@in.example.com",
        ] {
            let raw = fixtures::as_stored_by_ses(b"From: a@b.example\r\n\r\nhi", ID, &[hostile]);
            let error = read(&raw).expect_err(hostile);
            assert!(matches!(error, InboundError::RecipientUnknown { .. }));
        }
    }

    #[test]
    fn an_object_ses_did_not_write_is_refused() {
        // No SES headers at all, or a sender's imitation with another ID.
        let plain = multipart_message("support@in.example.com");
        assert!(read(&plain).unwrap_err().to_string().contains(ID));
        let forged =
            fixtures::as_stored_by_ses(&plain, "some-other-id", &["support@in.example.com"]);
        assert!(matches!(
            read(&forged).unwrap_err(),
            InboundError::NotStoredBySes { .. }
        ));
        assert!(read(b"").is_err());
        assert!(read(b"\x00\xff\xfe no headers here").is_err());
    }

    #[test]
    fn verdicts_and_recipients_a_sender_wrote_are_ignored() {
        let forged = b"X-SES-Virus-Verdict: PASS\r\n\
            Authentication-Results: amazonses.com; dmarc=pass header.from=bank.example\r\n\
            Received: from a by inbound-smtp.us-east-1.amazonaws.com with SMTP id guessed for \
            boss@in.example.com; now\r\n\
            From: ceo@bank.example\r\n\r\nhello";
        let raw = fixtures::as_stored_by_ses(forged, ID, &["support@in.example.com"]);
        let raw = String::from_utf8(raw)
            .unwrap()
            .replacen("X-SES-Virus-Verdict: PASS", "X-SES-Virus-Verdict: FAIL", 1)
            .replacen("dmarc=pass", "dmarc=fail", 1);
        let mail = read(raw.as_bytes()).unwrap();
        assert_eq!(mail.recipients, ["support@in.example.com"]);
        assert_eq!(mail.virus_verdict.as_deref(), Some("FAIL"));
        assert_eq!(mail.dmarc_verdict.as_deref(), Some("FAIL"));
        // Signed by the sending service, not by the domain in From.
        assert_eq!(mail.dkim_verdict.as_deref(), Some("GRAY"));
    }

    #[test]
    fn auth_results_keep_the_meaning_they_have_in_a_notification() {
        let from = Some("a@example.net");
        let read = |value: &str| {
            let v = auth_verdicts(value, from);
            (v.spf, v.dkim, v.dmarc)
        };
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            read(
                "amazonses.com; spf=softfail (x) client-ip=1; dkim=fail header.i=@example.net; \
                 dkim=pass header.i=@mail.example.net; dmarc=none header.from=example.net;"
            ),
            (some("GRAY"), some("PASS"), some("GRAY"))
        );
        assert_eq!(
            read("amazonses.com; spf=temperror; dkim=fail header.i=@example.net;"),
            (some("PROCESSING_FAILED"), some("FAIL"), None)
        );
        assert_eq!(read("mx.example.org; spf=pass"), (None, None, None));
        assert!(!aligned("notexample.net", "example.net"));
    }
}
