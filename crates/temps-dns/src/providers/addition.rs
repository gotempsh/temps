// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What adding a value to a name that may already be in use is allowed to do.
//!
//! These are the rules behind [`DnsProvider::add_record_keeping_existing`],
//! the write for callers that do not own what is already at the name. They
//! are the same for every provider; how a value is added next to others is
//! each provider's own.
//!
//! [`DnsProvider::add_record_keeping_existing`]: super::traits::DnsProvider::add_record_keeping_existing

use super::traits::{
    decode_txt_presentation, truncate_error_body, DnsRecord, DnsRecordContent, DnsRecordRequest,
    DnsRecordType,
};
use crate::errors::DnsError;

/// Result of [`DnsProvider::add_record_keeping_existing`].
///
/// [`DnsProvider::add_record_keeping_existing`]: super::traits::DnsProvider::add_record_keeping_existing
#[derive(Debug, Clone)]
#[must_use = "a value that was already there was not created"]
pub enum RecordAddition {
    /// The value was not there, and now is.
    Added(DnsRecord),
    /// This record already says what was asked for. Nothing was written.
    AlreadyPresent(DnsRecord),
}

/// Decide what adding `request` to a name that holds `existing` (every value
/// of the request's name and type) may do:
///
/// - `Ok(Some(record))`: `record` already says it, so there is nothing to do;
/// - `Ok(None)`: the value can be added next to `existing`;
/// - [`DnsError::RecordConflict`]: adding it would change what the existing
///   values mean. The reason names them and says what to do.
///
/// TXT values are independent of each other, except the policies a name may
/// hold only once (SPF, DKIM, DMARC). The values of every other type answer
/// together, so a second one changes where the name's traffic or mail goes.
pub(crate) fn plan_addition(
    domain: &str,
    existing: &[DnsRecord],
    request: &DnsRecordRequest,
) -> Result<Option<DnsRecord>, DnsError> {
    let wanted = comparable(&request.content);
    if let Some(record) = existing
        .iter()
        .find(|record| comparable(&record.content) == wanted)
    {
        return Ok(Some(record.clone()));
    }

    let record_type = request.content.record_type();
    let value = request.content.to_value_string();
    let reason = match &wanted {
        DnsRecordContent::TXT { content } => {
            let Some(policy) = TxtPolicy::of(content) else {
                return Ok(None);
            };
            let same_policy: Vec<&DnsRecord> = existing
                .iter()
                .filter(|record| match comparable(&record.content) {
                    DnsRecordContent::TXT { content } => TxtPolicy::of(&content) == Some(policy),
                    _ => false,
                })
                .collect();
            if same_policy.is_empty() {
                return Ok(None);
            }
            let found = describe(&same_policy);
            let remedy = match (policy, same_policy.as_slice()) {
                (TxtPolicy::Spf, [only]) => {
                    let missing = missing_spf_terms(content, &only.content);
                    if missing.is_empty() {
                        return Ok(Some((*only).clone()));
                    }
                    format!(
                        "Merge them at the DNS provider: add {} to the existing record, before its 'all' or 'redirect' term",
                        missing.join(" ")
                    )
                }
                (TxtPolicy::Spf, _) => {
                    format!("Merge them at the DNS provider into one record that also covers {value}")
                }
                (TxtPolicy::Dkim | TxtPolicy::Dmarc, _) => format!(
                    "If the existing one is no longer used, replace it at the DNS provider with {value}"
                ),
            };
            format!(
                "a different {policy} policy is already there ({found}), and two at one name make both invalid, so nothing was changed. {remedy}"
            )
        }
        _ if existing.is_empty() => return Ok(None),
        DnsRecordContent::CNAME { .. } => format!(
            "the name already points to {}, and a name has only one CNAME target, so nothing was changed. If that target is no longer used, change it at the DNS provider to {value}",
            describe(&existing.iter().collect::<Vec<_>>())
        ),
        DnsRecordContent::A { .. }
        | DnsRecordContent::AAAA { .. }
        | DnsRecordContent::MX { .. }
        | DnsRecordContent::NS { .. }
        | DnsRecordContent::SRV { .. }
        | DnsRecordContent::CAA { .. }
        | DnsRecordContent::PTR { .. } => format!(
            "the name already has other {record_type} values ({}), and adding one would change how it is answered, so nothing was changed. Decide at the DNS provider whether {value} goes next to them or replaces them",
            describe(&existing.iter().collect::<Vec<_>>())
        ),
    };
    Err(conflict(domain, &request.name, record_type, reason))
}

pub(crate) fn conflict(
    domain: &str,
    name: &str,
    record_type: DnsRecordType,
    reason: String,
) -> DnsError {
    DnsError::RecordConflict {
        domain: domain.to_string(),
        name: name.to_string(),
        record_type: record_type.to_string(),
        reason,
    }
}

/// `content` in the one spelling to compare it by: canonical, and TXT without
/// the quotes some providers return around it.
fn comparable(content: &DnsRecordContent) -> DnsRecordContent {
    match content.canonical() {
        DnsRecordContent::TXT { content } => {
            let trimmed = content.trim();
            let quoted = trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"');
            DnsRecordContent::TXT {
                content: if quoted {
                    decode_txt_presentation(trimmed)
                } else {
                    trimmed.to_string()
                },
            }
        }
        other => other,
    }
}

/// The values of `records` for a message, bounded.
fn describe(records: &[&DnsRecord]) -> String {
    let values: Vec<String> = records
        .iter()
        .map(|record| record.content.to_value_string())
        .collect();
    truncate_error_body(&values.join(", "))
}

/// A policy published as TXT that a name may hold only once: with two, a
/// receiver uses neither (RFC 7208 §4.5, RFC 6376 §3.6.2.2, RFC 7489 §6.6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxtPolicy {
    Spf,
    Dkim,
    Dmarc,
}

impl std::fmt::Display for TxtPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Spf => "SPF",
            Self::Dkim => "DKIM",
            Self::Dmarc => "DMARC",
        })
    }
}

impl TxtPolicy {
    fn of(text: &str) -> Option<Self> {
        if text
            .split_whitespace()
            .next()
            .is_some_and(|term| term.eq_ignore_ascii_case("v=spf1"))
        {
            return Some(Self::Spf);
        }
        let mut tags = text.split(';').filter_map(|tag| tag.split_once('='));
        let (name, value) = tags.next().map(|(n, v)| (n.trim(), v.trim()))?;
        if name.eq_ignore_ascii_case("v") && value.eq_ignore_ascii_case("DMARC1") {
            return Some(Self::Dmarc);
        }
        // `v=DKIM1` is optional in a DKIM key record; the key `p` is not.
        let dkim = (name.eq_ignore_ascii_case("v") && value.eq_ignore_ascii_case("DKIM1"))
            || name == "p"
            || tags.any(|(name, _)| name.trim() == "p");
        dkim.then_some(Self::Dkim)
    }
}

/// The terms of the SPF policy `wanted`, other than its `all`, that the
/// policy `present` does not have.
fn missing_spf_terms(wanted: &str, present: &DnsRecordContent) -> Vec<String> {
    let DnsRecordContent::TXT { content: present } = comparable(present) else {
        return Vec::new();
    };
    wanted
        .split_whitespace()
        .skip(1)
        .filter(|term| {
            !term
                .trim_start_matches(['+', '-', '~', '?'])
                .eq_ignore_ascii_case("all")
        })
        .filter(|term| {
            !present
                .split_whitespace()
                .any(|other| other.eq_ignore_ascii_case(term))
        })
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPF: &str = "v=spf1 include:mail.example.net ~all";

    fn txt(content: &str) -> DnsRecordContent {
        DnsRecordContent::TXT {
            content: content.to_string(),
        }
    }

    fn mx(priority: u16, target: &str) -> DnsRecordContent {
        DnsRecordContent::MX {
            priority,
            target: target.to_string(),
        }
    }

    fn cname(target: &str) -> DnsRecordContent {
        DnsRecordContent::CNAME {
            target: target.to_string(),
        }
    }

    fn plan(
        existing: &[DnsRecordContent],
        wanted: DnsRecordContent,
    ) -> Result<Option<DnsRecord>, DnsError> {
        let existing: Vec<DnsRecord> = existing
            .iter()
            .map(|content| DnsRecord {
                id: None,
                zone: "example.com".into(),
                name: "send".into(),
                fqdn: "send.example.com".into(),
                content: content.clone(),
                ttl: 300,
                proxied: false,
                metadata: Default::default(),
            })
            .collect();
        plan_addition(
            "example.com",
            &existing,
            &DnsRecordRequest {
                name: "send".into(),
                content: wanted,
                ttl: Some(300),
                proxied: false,
            },
        )
    }

    fn refusal(existing: &[DnsRecordContent], wanted: DnsRecordContent) -> String {
        match plan(existing, wanted) {
            Err(error @ DnsError::RecordConflict { .. }) => error.to_string(),
            other => panic!("expected a conflict, got {other:?}"),
        }
    }

    #[test]
    fn unrelated_txt_values_do_not_stop_an_addition() {
        for existing in [
            vec![],
            vec![txt("site-verification=abc123")],
            vec![txt("v=DMARC1; p=none"), txt("site-verification=abc123")],
        ] {
            assert!(plan(&existing, txt(SPF)).unwrap().is_none(), "{existing:?}");
        }
        assert!(plan(&[txt(SPF)], txt("site-verification=abc123"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn the_same_value_in_another_spelling_is_present() {
        for (existing, wanted) in [
            (txt(SPF), txt(SPF)),
            (txt(&format!("\"{SPF}\"")), txt(SPF)),
            (
                mx(10, "Feedback.Example.NET."),
                mx(10, "feedback.example.net"),
            ),
            (cname("dkim.example.net."), cname("dkim.example.net")),
        ] {
            assert!(
                plan(std::slice::from_ref(&existing), wanted)
                    .unwrap()
                    .is_some(),
                "{existing:?}"
            );
        }
        // Found among others too.
        assert!(plan(
            &[mx(5, "mx.example.org"), mx(10, "feedback.example.net")],
            mx(10, "feedback.example.net")
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn a_different_spf_is_refused_with_what_to_merge() {
        for existing in [
            "v=spf1 include:_spf.example.org -all",
            "V=SPF1 include:_spf.example.org -all",
            "\"v=spf1 include:_spf.example.org -all\"",
        ] {
            let message = refusal(&[txt("other"), txt(existing)], txt(SPF));
            assert!(message.contains(existing), "{message}");
            assert!(
                message.contains("add include:mail.example.net to the existing record"),
                "{message}"
            );
        }
        // Two policies are already broken; a third would not help.
        let message = refusal(&[txt("v=spf1 mx -all"), txt("v=spf1 a -all")], txt(SPF));
        assert!(message.contains("into one record"), "{message}");
    }

    /// What the operator has after following the advice above.
    #[test]
    fn a_merged_spf_needs_nothing_more() {
        assert!(plan(
            &[txt(
                "v=spf1 include:_spf.example.org include:mail.example.net -all"
            )],
            txt(SPF)
        )
        .unwrap()
        .is_some());
        // The same host with another qualifier does not allow the sender.
        refusal(&[txt("v=spf1 -include:mail.example.net ~all")], txt(SPF));
    }

    #[test]
    fn a_second_dkim_key_or_dmarc_policy_is_refused() {
        let message = refusal(&[txt("k=rsa; p=OLDKEY")], txt("v=DKIM1; k=rsa; p=NEWKEY"));
        assert!(
            message.contains("DKIM") && message.contains("OLDKEY"),
            "{message}"
        );
        let message = refusal(&[txt("v=DMARC1; p=reject")], txt("v=DMARC1; p=none"));
        assert!(message.contains("DMARC"), "{message}");
    }

    #[test]
    fn other_values_of_a_type_that_answers_together_are_refused() {
        let message = refusal(&[mx(5, "mx.example.org")], mx(10, "feedback.example.net"));
        assert!(message.contains("5 mx.example.org"), "{message}");
        assert!(message.contains("10 feedback.example.net"), "{message}");

        // Same host, another priority: still a different answer.
        refusal(&[mx(5, "mx.example.org")], mx(10, "mx.example.org"));

        let message = refusal(&[cname("old.example.net")], cname("new.example.net"));
        assert!(message.contains("old.example.net"), "{message}");
        assert!(message.contains("new.example.net"), "{message}");

        let a = |address: &str| DnsRecordContent::A {
            address: address.to_string(),
        };
        refusal(&[a("203.0.113.1")], a("203.0.113.2"));
    }

    #[test]
    fn a_long_existing_value_is_cut_in_the_message() {
        let message = refusal(
            &[txt(&format!("v=DKIM1; p={}", "A".repeat(5_000)))],
            txt("v=DKIM1; p=NEW"),
        );
        assert!(message.len() < 1_200, "{} bytes", message.len());
    }
}
