// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What may be added next to what a name already holds.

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

fn record(content: DnsRecordContent) -> DnsRecord {
    DnsRecord {
        id: None,
        zone: "example.com".into(),
        name: "send".into(),
        fqdn: "send.example.com".into(),
        content,
        ttl: 300,
        proxied: false,
        metadata: Default::default(),
    }
}

fn disabled(content: DnsRecordContent) -> DnsRecord {
    let mut record = record(content);
    record.metadata = [("disabled".to_string(), "true".to_string())].into();
    record
}

fn proxied(content: DnsRecordContent) -> DnsRecord {
    DnsRecord {
        proxied: true,
        ..record(content)
    }
}

fn plan_records(
    existing: &[DnsRecord],
    wanted: DnsRecordContent,
) -> Result<Option<DnsRecord>, DnsError> {
    plan_addition(
        "example.com",
        existing,
        &DnsRecordRequest {
            name: "send".into(),
            content: wanted,
            ttl: Some(300),
            proxied: false,
        },
    )
}

fn plan(
    existing: &[DnsRecordContent],
    wanted: DnsRecordContent,
) -> Result<Option<DnsRecord>, DnsError> {
    let existing: Vec<DnsRecord> = existing.iter().cloned().map(record).collect();
    plan_records(&existing, wanted)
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
        (txt("v=spf1 +include:MAIL.example.net. ~all"), txt(SPF)),
        (
            txt("v=DKIM1;k=rsa;p=AbC123"),
            txt("v=DKIM1; k=rsa; p=AbC123"),
        ),
        (txt("v=DMARC1;p=none;"), txt("v=DMARC1; p=none")),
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
    // TXT values are independent of each other, so it counts among others too.
    assert!(plan(
        &[txt("other=def456"), txt("site-verification=abc123")],
        txt("site-verification=abc123")
    )
    .unwrap()
    .is_some());
}

/// Values of these types answer together: the wanted one next to another does
/// not give the wanted answer.
#[test]
fn a_value_among_others_that_answer_with_it_is_a_conflict() {
    let message = refusal(
        &[mx(5, "mx.example.org"), mx(10, "feedback.example.net")],
        mx(10, "feedback.example.net"),
    );
    assert!(
        message.contains("10 feedback.example.net is already there"),
        "{message}"
    );
    assert!(
        message.contains("other MX values (5 mx.example.org)"),
        "{message}"
    );

    let a = |address: &str| DnsRecordContent::A {
        address: address.to_string(),
    };
    refusal(&[a("203.0.113.1"), a("203.0.113.2")], a("203.0.113.2"));
}

#[test]
fn a_policy_next_to_a_second_one_is_a_conflict() {
    let message = refusal(&[txt(SPF), txt("v=spf1 mx -all")], txt(SPF));
    assert!(message.contains("more than one SPF policy"), "{message}");
    assert!(message.contains("v=spf1 mx -all"), "{message}");

    let key = "v=DKIM1; p=NEWKEY";
    let message = refusal(&[txt("v=DKIM1; p=OLDKEY"), txt(key)], txt(key));
    assert!(message.contains(&format!("keep only {key}")), "{message}");
}

#[test]
fn a_value_that_is_stored_without_being_served_is_a_conflict() {
    let wanted = || cname("dkim.example.net");
    let refusal = |existing: DnsRecord| match plan_records(&[existing], wanted()) {
        Err(error @ DnsError::RecordConflict { .. }) => error.to_string(),
        other => panic!("expected a conflict, got {other:?}"),
    };
    let message = refusal(proxied(wanted()));
    assert!(message.contains("Turn off proxying"), "{message}");
    let message = refusal(disabled(wanted()));
    assert!(message.contains("Enable that record"), "{message}");
}

/// Only what is served answers, so a disabled value neither stands in the way
/// nor spoils a name that is right without it.
#[test]
fn a_disabled_value_is_not_part_of_the_answer() {
    let wanted = || mx(10, "feedback.example.net");
    let other = || disabled(mx(5, "mx.example.org"));
    assert!(plan_records(&[other()], wanted()).unwrap().is_none());
    assert!(plan_records(&[other(), record(wanted())], wanted())
        .unwrap()
        .is_some());
    assert!(plan_records(&[disabled(txt("v=spf1 mx -all"))], txt(SPF))
        .unwrap()
        .is_none());
}

/// Providers decode quoted TXT when they read it, so quotes that reach the
/// rule are published as they are: this is not an SPF policy.
#[test]
fn quotes_in_a_txt_value_are_part_of_it() {
    let quoted = txt(&format!("\"{SPF}\""));
    assert!(plan(std::slice::from_ref(&quoted), txt(SPF))
        .unwrap()
        .is_none());
}

#[test]
fn a_different_spf_is_refused_with_what_to_merge() {
    for existing in [
        "v=spf1 include:_spf.example.org -all",
        "V=SPF1 include:_spf.example.org -all",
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

#[test]
fn an_invalid_spf_is_refused_with_the_term_to_correct() {
    let message = refusal(
        &[txt("v=spf1 typo include:mail.example.net ~all")],
        txt(SPF),
    );
    assert!(
        message.contains("is invalid because of 'typo'"),
        "{message}"
    );
}

/// Spaces are part of a TXT value that no policy gives a meaning to.
#[test]
fn a_txt_value_with_other_spaces_is_another_value() {
    assert!(plan(
        &[txt(" site-verification=abc123 ")],
        txt("site-verification=abc123")
    )
    .unwrap()
    .is_none());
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
    // The key is case-sensitive.
    refusal(&[txt("v=DKIM1;p=abc123")], txt("v=DKIM1; p=AbC123"));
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
