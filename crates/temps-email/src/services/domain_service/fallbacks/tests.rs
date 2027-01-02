// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What is published when providers need different records at one name. The
//! rest is tested through the router, in `handlers/fallbacks/tests.rs`.

use super::*;
use crate::providers::DnsRecordStatus;

fn record(record_type: &str, name: &str, value: &str) -> DnsRecord {
    DnsRecord {
        record_type: record_type.to_string(),
        name: name.to_string(),
        value: value.to_string(),
        priority: None,
        status: DnsRecordStatus::Pending,
    }
}

#[test]
fn one_spf_record_covers_every_provider() {
    let before = [
        record("TXT", "send.example.test", "v=spf1 include:one.test ~all"),
        record("TXT", "send.example.test", "some-verification=1"),
    ];
    let wanted = record("TXT", "SEND.example.test", "v=spf1 include:two.test -all");
    let found = &beside(&before, std::slice::from_ref(&wanted))[0];
    assert_eq!(found.record, wanted);
    assert_eq!(
        found.combined_value.as_deref(),
        Some("v=spf1 include:one.test include:two.test ~all")
    );
    assert!(found.note.as_ref().unwrap().contains("only one SPF record"));
    let combined = found.combined_value.as_deref().unwrap();
    assert!(temps_dns::spf::authorizes(
        [combined],
        "v=spf1 include:one.test ~all"
    ));
    assert!(temps_dns::spf::authorizes(
        [combined],
        "v=spf1 include:two.test ~all"
    ));
}

#[test]
fn the_mx_record_of_the_first_provider_is_kept() {
    let before = [record("MX", "send.example.test", "feedback.one.test")];
    let wanted = record("MX", "send.example.test", "feedback.two.test");
    let found = &beside(&before, &[wanted])[0];
    assert!(found.note.as_ref().unwrap().contains("feedback.one.test"));
    assert_eq!(found.combined_value, None);
}

#[test]
fn records_that_do_not_collide_are_published_as_they_are() {
    let before = [
        record("TXT", "send.example.test", "v=spf1 include:one.test ~all"),
        record("CNAME", "a._domainkey.example.test", "a.one.test"),
    ];
    for free in [
        // The same policy, another name, another type, another key.
        before[0].clone(),
        record("TXT", "example.test", "v=spf1 include:two.test ~all"),
        record("MX", "send.example.test", "feedback.two.test"),
        record("CNAME", "b._domainkey.example.test", "b.two.test"),
    ] {
        let found = &beside(&before, std::slice::from_ref(&free))[0];
        assert_eq!(
            (&found.note, &found.combined_value),
            (&None, &None),
            "{free:?}"
        );
    }
}
