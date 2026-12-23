// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};
use sea_orm::{ActiveModelTrait, ActiveValue::Set, DatabaseConnection};
use temps_entities::{email_inbound_domains, email_inbound_messages, email_inbound_unrouted};
use uuid::Uuid;

use super::*;
use crate::services::test_support::{database, fixture, fixture_for_domain, Fixture};
use crate::services::{MailboxService, MessageFilter};

/// Noon UTC on a fixed day, so day boundaries are predictable.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap()
}

async fn inbound_domain(db: &DatabaseConnection, fx: &Fixture, name: &str) -> i32 {
    email_inbound_domains::ActiveModel {
        provider_id: Set(fx.email_domain.provider_id),
        domain_id: Set(fx.email_domain.id),
        domain: Set(name.to_string()),
        region: Set("us-east-1".into()),
        status: Set("active".into()),
        rule_name: Set(format!("temps-{name}")),
        retention_days: Set(30),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

#[derive(Default, Clone, Copy)]
struct Verdicts {
    spam: Option<&'static str>,
    virus: Option<&'static str>,
    spf: Option<&'static str>,
    dkim: Option<&'static str>,
    dmarc: Option<&'static str>,
}

const PASS: Verdicts = Verdicts {
    spam: Some("PASS"),
    virus: Some("PASS"),
    spf: Some("PASS"),
    dkim: Some("PASS"),
    dmarc: Some("PASS"),
};

async fn message(
    db: &DatabaseConnection,
    domain_id: i32,
    project_id: i32,
    from: &str,
    received_at: DateTime<Utc>,
    v: Verdicts,
) -> Uuid {
    let id = Uuid::new_v4();
    let s = |v: Option<&str>| v.map(str::to_string);
    email_inbound_messages::ActiveModel {
        id: Set(id),
        inbound_domain_id: Set(domain_id),
        address_id: Set(None),
        project_id: Set(project_id),
        recipient: Set("support@in.example.com".into()),
        ses_message_id: Set(id.to_string()),
        from_address: Set(from.to_string()),
        to_addresses: Set(serde_json::json!([])),
        cc_addresses: Set(serde_json::json!([])),
        body_truncated: Set(false),
        s3_bucket: Set("bucket".into()),
        s3_key: Set(id.to_string()),
        size_bytes: Set(100),
        spam_verdict: Set(s(v.spam)),
        virus_verdict: Set(s(v.virus)),
        spf_verdict: Set(s(v.spf)),
        dkim_verdict: Set(s(v.dkim)),
        dmarc_verdict: Set(s(v.dmarc)),
        received_at: Set(received_at),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    id
}

async fn unrouted(db: &DatabaseConnection, domain_id: i32, received_at: DateTime<Utc>) {
    email_inbound_unrouted::ActiveModel {
        inbound_domain_id: Set(domain_id),
        ses_message_id: Set(Uuid::new_v4().to_string()),
        recipient: Set("nobody@in.example.com".into()),
        from_address: Set("someone@sender.test".into()),
        received_at: Set(received_at),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
}

/// Mail on two domains over several days, with every kind of failure.
struct Seeded {
    db: Arc<DatabaseConnection>,
    _test_db: temps_test_utils::TestDatabase,
    fx: Fixture,
    domain: i32,
    other_domain: i32,
    ids: Vec<(Uuid, &'static str)>,
}

async fn seeded() -> Option<Seeded> {
    let test_db = database().await?;
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let domain = inbound_domain(&db, &fx, "in.example.com").await;
    let other_fx = fixture_for_domain(&db, None, "in.example.org").await;
    let other_domain = inbound_domain(&db, &other_fx, "in.example.org").await;
    let today = now() - Duration::hours(1);
    let p = fx.project_id;
    let mut ids = Vec::new();
    for (label, from, at, v) in [
        ("clean-today", "a@good.test", today, PASS),
        ("clean-null", "b@Good.test", today, Verdicts::default()),
        (
            "spam",
            "x@bad.test",
            today - Duration::days(2),
            Verdicts {
                spam: Some("FAIL"),
                ..PASS
            },
        ),
        (
            "virus",
            "y@bad.test",
            today - Duration::days(2),
            Verdicts {
                virus: Some("FAIL"),
                ..PASS
            },
        ),
        (
            "dmarc-spf",
            "z@bad.test",
            today - Duration::days(5),
            Verdicts {
                dmarc: Some("FAIL"),
                spf: Some("FAIL"),
                ..PASS
            },
        ),
        (
            "dkim-only",
            "c@good.test",
            today - Duration::days(5),
            Verdicts {
                dkim: Some("FAIL"),
                spam: Some("GRAY"),
                ..PASS
            },
        ),
        // Outside a 30-day window.
        ("old", "old@good.test", today - Duration::days(40), PASS),
    ] {
        ids.push((message(&db, domain, p, from, at, v).await, label));
    }
    message(&db, other_domain, p, "o@other.test", today, PASS).await;
    unrouted(&db, domain, today).await;
    unrouted(&db, domain, now() - Duration::days(10)).await;
    unrouted(&db, other_domain, today).await;
    Some(Seeded {
        db,
        _test_db: test_db,
        fx,
        domain,
        other_domain,
        ids,
    })
}

#[tokio::test]
async fn counts_mail_by_verdict_day_and_sender() {
    let Some(s) = seeded().await else {
        return;
    };
    let service = InboundStatsService::new(s.db.clone());
    let stats = service
        .stats_at(
            StatsFilter {
                inbound_domain_id: Some(s.domain),
                include_unrouted: true,
                ..Default::default()
            },
            now(),
        )
        .await
        .unwrap();

    assert_eq!(stats.days, DEFAULT_STATS_DAYS);
    assert_eq!(
        stats.since,
        Utc.with_ymd_and_hms(2026, 11, 11, 0, 0, 0).unwrap()
    );
    assert_eq!(
        stats.totals,
        VerdictCounts {
            received: 6,
            suspicious: 3,
            spam: 1,
            virus: 1,
            dmarc_fail: 1,
            spf_fail: 1,
            dkim_fail: 1,
        }
    );

    // Every day in the window, oldest first, zero-filled.
    assert_eq!(stats.daily.len(), 30);
    assert_eq!(stats.daily[0].day, stats.since);
    let day = |offset: i64| {
        let day = Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap() - Duration::days(offset);
        stats.daily.iter().find(|d| d.day == day).unwrap().clone()
    };
    assert_eq!((day(0).received, day(0).suspicious), (2, 0));
    assert_eq!((day(2).received, day(2).suspicious), (2, 2));
    assert_eq!((day(5).received, day(5).suspicious), (2, 1));
    assert_eq!((day(1).received, day(1).suspicious), (0, 0));
    let summed: i64 = stats.daily.iter().map(|d| d.received).sum();
    assert_eq!(summed, stats.totals.received);

    // Sender domains, lowercase, busiest first.
    assert_eq!(
        stats.senders,
        vec![
            SenderCount {
                domain: "bad.test".into(),
                received: 3,
                suspicious: 3,
                spf_fail: 1,
                dkim_fail: 0,
                dmarc_fail: 1,
            },
            SenderCount {
                domain: "good.test".into(),
                received: 3,
                suspicious: 0,
                spf_fail: 0,
                dkim_fail: 1,
                dmarc_fail: 0,
            },
        ]
    );

    // The unrouted log only goes back 7 days, and only this domain counts.
    assert_eq!(stats.unrouted, Some(1));
}

#[tokio::test]
async fn the_window_scope_and_unrouted_follow_the_filter() {
    let Some(s) = seeded().await else {
        return;
    };
    let service = InboundStatsService::new(s.db.clone());
    let stats = |filter| service.stats_at(filter, now());

    // A one-day window holds today's mail only; days are clamped.
    let today = stats(StatsFilter {
        days: Some(1),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(today.totals.received, 3, "both domains, today");
    assert_eq!(today.daily.len(), 1);
    assert_eq!(today.unrouted, None, "not asked for");
    let long = stats(StatsFilter {
        days: Some(10_000),
        include_unrouted: true,
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(long.days, MAX_STATS_DAYS);
    assert_eq!(long.totals.received, 8, "the 40-day-old message too");
    assert_eq!(long.unrouted, Some(2), "every domain, last 7 days");
    let zero = stats(StatsFilter {
        days: Some(0),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(zero.days, 1);

    // Another domain, a hidden project, and a project with no mail.
    let other = stats(StatsFilter {
        inbound_domain_id: Some(s.other_domain),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(other.totals.received, 1);
    let hidden = stats(StatsFilter {
        exclude_project_ids: vec![s.fx.project_id],
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(hidden.totals, VerdictCounts::default());
    assert!(hidden.senders.is_empty());
    assert!(hidden.daily.iter().all(|d| d.received == 0));
    let elsewhere = stats(StatsFilter {
        project_id: Some(s.fx.project_id + 1000),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(elsewhere.totals.received, 0);
}

#[tokio::test]
async fn messages_are_filtered_by_verdict() {
    let Some(s) = seeded().await else {
        return;
    };
    let mailbox = MailboxService::new(
        s.db.clone(),
        s.fx.provider_service.clone(),
        Arc::new(crate::services::test_support::FakeFactory(
            Default::default(),
        )),
    );
    let label = |id: Uuid| {
        s.ids
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, l)| *l)
            .unwrap_or("other-domain")
    };
    let mut cases = Vec::new();
    for verdict in [
        VerdictFilter::Suspicious,
        VerdictFilter::Clean,
        VerdictFilter::Spam,
        VerdictFilter::Virus,
        VerdictFilter::DmarcFail,
        VerdictFilter::SpfFail,
        VerdictFilter::DkimFail,
    ] {
        let (rows, total) = mailbox
            .list_messages(
                MessageFilter {
                    inbound_domain_id: Some(s.domain),
                    verdict: Some(verdict),
                    ..Default::default()
                },
                1,
                100,
            )
            .await
            .unwrap();
        assert_eq!(total, rows.len() as u64);
        let mut labels: Vec<_> = rows.iter().map(|r| label(r.id)).collect();
        labels.sort_unstable();
        cases.push((verdict, labels));
    }
    assert_eq!(
        cases,
        vec![
            (
                VerdictFilter::Suspicious,
                vec!["dmarc-spf", "spam", "virus"]
            ),
            // A missing or GRAY verdict is not a failure.
            (
                VerdictFilter::Clean,
                vec!["clean-null", "clean-today", "dkim-only", "old"]
            ),
            (VerdictFilter::Spam, vec!["spam"]),
            (VerdictFilter::Virus, vec!["virus"]),
            (VerdictFilter::DmarcFail, vec!["dmarc-spf"]),
            (VerdictFilter::SpfFail, vec!["dmarc-spf"]),
            (VerdictFilter::DkimFail, vec!["dkim-only"]),
        ]
    );

    // Lists carry SPF and DKIM verdicts too.
    let (rows, _) = mailbox
        .list_messages(
            MessageFilter {
                verdict: Some(VerdictFilter::DkimFail),
                ..Default::default()
            },
            1,
            20,
        )
        .await
        .unwrap();
    assert_eq!(rows[0].dkim_verdict.as_deref(), Some("FAIL"));
    assert_eq!(rows[0].spf_verdict.as_deref(), Some("PASS"));
}
