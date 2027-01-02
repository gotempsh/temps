// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What is published when providers need different records at one name. The
//! rest is tested through the router, in `handlers/fallbacks/tests.rs`.

use super::super::tests::{create_test_domain, create_test_provider, setup_test_env};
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

fn verified_fallback(domain_id: i32, provider_id: i32) -> email_domain_fallbacks::ActiveModel {
    email_domain_fallbacks::ActiveModel {
        domain_id: Set(domain_id),
        provider_id: Set(provider_id),
        position: Set(0),
        status: Set("verified".to_string()),
        dns_records: Set(serde_json::json!([])),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_domain_can_send_through_any_active_provider_it_is_verified_at() {
    let Some((db, service, providers)) = setup_test_env().await else {
        return;
    };
    let own = create_test_provider(&providers).await.id;
    let other = create_test_provider(&providers).await.id;
    let domain = create_test_domain(&db.db, own, "Mail.example.test").await;
    let set = |verified, active: i32| {
        let (db, domain) = (db.db.clone(), domain.id);
        async move {
            db.execute_unprepared(&format!(
                "UPDATE email_domains SET status = '{}' WHERE id = {domain}; \
                 UPDATE email_providers SET is_active = (id = {active})",
                if verified { "verified" } else { "pending" }
            ))
            .await
            .unwrap();
        }
    };
    let sendable = ["mail.example.test".to_string()];

    set(true, own).await;
    assert_eq!(service.sendable_domains().await.unwrap(), sendable);
    set(true, other).await;
    assert!(service.sendable_domains().await.unwrap().is_empty());
    set(false, own).await;
    assert!(service.sendable_domains().await.unwrap().is_empty());

    let fallback = verified_fallback(domain.id, other)
        .insert(db.db.as_ref())
        .await
        .unwrap();
    assert!(service.sendable_domains().await.unwrap().is_empty());
    // Whether its own provider is the one that is off, or does not know it.
    for verified in [false, true] {
        set(verified, other).await;
        assert_eq!(service.sendable_domains().await.unwrap(), sendable);
    }
    let mut fallback: email_domain_fallbacks::ActiveModel = fallback.into();
    fallback.status = Set("pending".to_string());
    fallback.update(db.db.as_ref()).await.unwrap();
    assert!(service.sendable_domains().await.unwrap().is_empty());
}

/// What a provider said with the credentials it had then is not stored once it
/// has others.
#[tokio::test]
async fn an_answer_of_a_provider_that_changed_since_is_not_stored() {
    let Some((db, service, providers)) = setup_test_env().await else {
        return;
    };
    let own = create_test_provider(&providers).await.id;
    let asked = create_test_provider(&providers).await;
    let domain = create_test_domain(&db.db, own, "mail.example.test").await;
    let mut changed: email_providers::ActiveModel = asked.clone().into();
    changed.credentials = Set("others".to_string());
    changed.update(db.db.as_ref()).await.unwrap();

    let row = verified_fallback(domain.id, asked.id);
    let stored = service.store_fallback(&asked, domain.id, row).await;
    assert!(
        matches!(&stored, Err(EmailError::Validation(why)) if why.contains(&asked.name)),
        "{stored:?}"
    );
    assert!(service.fallbacks(domain.id).await.unwrap().is_empty());
}
