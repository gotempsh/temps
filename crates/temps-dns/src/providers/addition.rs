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
    truncate_error_body, DnsRecord, DnsRecordContent, DnsRecordRequest, DnsRecordType,
};
use crate::errors::DnsError;
use crate::{spf, tag_list};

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
/// - `Ok(Some(record))`: the name, as a whole and as it is served, already
///   answers what was asked for. `record` is the one that says it;
/// - `Ok(None)`: the value can be added next to `existing`;
/// - [`DnsError::RecordConflict`]: the value is there without having its
///   effect, or adding it would change what the others mean. The reason
///   names them and says what to do.
///
/// TXT values are independent of each other, except the policies a name may
/// hold only once (SPF, DKIM, DMARC). The values of every other type answer
/// together, so a second one changes where the name's traffic or mail goes,
/// also when one of them is the value asked for.
///
/// A disabled record is stored but not served: it neither answers nor stands
/// in the way.
pub(crate) fn plan_addition(
    domain: &str,
    existing: &[DnsRecord],
    request: &DnsRecordRequest,
) -> Result<Option<DnsRecord>, DnsError> {
    let refuse = |reason: String| {
        Err(conflict(
            domain,
            &request.name,
            request.content.record_type(),
            reason,
        ))
    };
    let value = request.content.to_value_string();
    let (disabled, served): (Vec<&DnsRecord>, Vec<&DnsRecord>) =
        existing.iter().partition(|record| record.is_disabled());

    match find_in_place(&served, &request.content) {
        Ok(Some(record)) if record.proxied == request.proxied => Ok(Some(record.clone())),
        Ok(Some(_)) if request.proxied => refuse(format!(
            "{value} is already there, but it is not proxied, so nothing was changed. Turn on proxying for that record at the DNS provider"
        )),
        Ok(Some(_)) => refuse(format!(
            "{value} is already there, but the record is proxied, so the DNS provider answers with its own addresses instead of it, and nothing was changed. Turn off proxying for that record at the DNS provider (\"DNS only\" in Cloudflare, CDN acceleration in Bunny)"
        )),
        Ok(None)
            if disabled
                .iter()
                .any(|record| same_value(&record.content, &request.content)) =>
        {
            refuse(format!(
                "{value} is already there, but the record is disabled, so the DNS provider does not publish it, and nothing was changed. Enable that record at the DNS provider"
            ))
        }
        Ok(None) => Ok(None),
        Err(reason) => refuse(reason),
    }
}

/// The record of `served` that already gives `wanted` its effect, `None` when
/// `wanted` can go next to all of them, or why it cannot.
fn find_in_place<'a>(
    served: &[&'a DnsRecord],
    wanted: &DnsRecordContent,
) -> Result<Option<&'a DnsRecord>, String> {
    let value = wanted.to_value_string();
    let (matching, others): (Vec<&DnsRecord>, Vec<&DnsRecord>) = served
        .iter()
        .partition(|record| same_value(&record.content, wanted));
    let matching = matching.first().copied();
    match wanted {
        DnsRecordContent::TXT { content } => match TxtPolicy::of(content) {
            Some(policy) => find_policy(served, content, policy),
            None => Ok(matching),
        },
        _ if others.is_empty() => Ok(matching),
        _ if matching.is_some() => Err(format!(
            "{value} is already there, but so are other {} values ({}), and they answer together, so nothing was changed. If nothing uses the others any more, remove them at the DNS provider",
            wanted.record_type(),
            describe(&others)
        )),
        DnsRecordContent::CNAME { .. } => Err(format!(
            "the name already points to {}, and a name has only one CNAME target, so nothing was changed. If that target is no longer used, change it at the DNS provider to {value}",
            describe(&others)
        )),
        DnsRecordContent::A { .. }
        | DnsRecordContent::AAAA { .. }
        | DnsRecordContent::MX { .. }
        | DnsRecordContent::NS { .. }
        | DnsRecordContent::SRV { .. }
        | DnsRecordContent::CAA { .. }
        | DnsRecordContent::PTR { .. } => Err(format!(
            "the name already has other {} values ({}), and adding one would change how it is answered, so nothing was changed. Decide at the DNS provider whether {value} goes next to them or replaces them",
            wanted.record_type(),
            describe(&others)
        )),
    }
}

/// [`find_in_place`] for the TXT `wanted`, a `policy` a name holds only once.
fn find_policy<'a>(
    served: &[&'a DnsRecord],
    wanted: &str,
    policy: TxtPolicy,
) -> Result<Option<&'a DnsRecord>, String> {
    let policies: Vec<(&DnsRecord, &str)> = served
        .iter()
        .filter_map(|record| match &record.content {
            DnsRecordContent::TXT { content } => {
                (TxtPolicy::of(content) == Some(policy)).then_some((*record, content.as_str()))
            }
            _ => None,
        })
        .collect();
    let found = describe(
        &policies
            .iter()
            .map(|(record, _)| *record)
            .collect::<Vec<_>>(),
    );
    let (record, present) = match policies.as_slice() {
        [] => return Ok(None),
        [only] => *only,
        _ => {
            let remedy = match policy {
                TxtPolicy::Spf => "Merge them at the DNS provider into one record that also covers",
                TxtPolicy::Dkim | TxtPolicy::Dmarc => "At the DNS provider, keep only",
            };
            return Err(format!(
                "more than one {policy} policy is already there ({found}), which makes all of them invalid, so nothing was changed. {remedy} {wanted}"
            ));
        }
    };
    let remedy = match policy {
        TxtPolicy::Spf => {
            if let Some(term) = spf::invalid_term(present) {
                return Err(format!(
                    "the SPF policy already there ({found}) is invalid because of '{term}', so receivers reject all of it, and nothing was changed. Correct it at the DNS provider so that it also covers {wanted}"
                ));
            }
            let missing = spf::missing_terms(wanted, present);
            if missing.is_empty() {
                return Ok(Some(record));
            }
            format!(
                "Merge them at the DNS provider: add {} to the existing record, right after its v=spf1",
                missing.join(" ")
            )
        }
        TxtPolicy::Dkim | TxtPolicy::Dmarc => {
            if tag_list::same(present, wanted) {
                return Ok(Some(record));
            }
            format!(
                "If the existing one is no longer used, replace it at the DNS provider with {wanted}"
            )
        }
    };
    Err(format!(
        "a different {policy} policy is already there ({found}), and two at one name make both invalid, so nothing was changed. {remedy}"
    ))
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

/// Whether two contents hold the same data. TXT content is compared as the
/// text it is: a provider that returns it quoted decodes it when reading, so
/// a quote or a space found here is part of the value.
fn same_value(left: &DnsRecordContent, right: &DnsRecordContent) -> bool {
    left.canonical() == right.canonical()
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
        if spf::is_policy(text) {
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

#[cfg(test)]
mod tests;
