// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The sweep and the ingest worker together, against a fake AWS and a real
//! (Docker) database.

use chrono::Duration as Span;
use sea_orm::QuerySelect;
use temps_entities::{email_inbound_messages, email_inbound_unrouted};

use super::*;
use crate::mime::fixtures::multipart_message;
use crate::notification::fixtures::receipt_json;
use crate::services::ingest::tests::{outbox, stored_for, Harness};
use crate::services::test_support::FakeFactory;
use crate::stored::fixtures::as_stored_by_ses;

const SUPPORT: &str = "support@in.example.com";

/// A domain that has been receiving for ten days, with one address as old.
async fn receiving() -> Option<(Harness, RecoveryService)> {
    let h = Harness::new().await?;
    h.address("support", false).await;
    execute(
        &h,
        "UPDATE email_inbound_domains SET created_at = now() - interval '10 days'",
    )
    .await;
    execute(
        &h,
        "UPDATE email_inbound_addresses SET created_at = now() - interval '10 days'",
    )
    .await;
    let service = RecoveryService::new(
        h.db.clone(),
        h.fx.provider_service.clone(),
        Arc::new(FakeFactory(h.aws.clone())),
    );
    Some((h, service))
}

async fn execute(h: &Harness, sql: &str) {
    h.db.execute(Statement::from_string(
        DatabaseBackend::Postgres,
        sql.to_string(),
    ))
    .await
    .unwrap();
}

/// SES stored a message for `recipients` this long ago.
fn store(h: &Harness, id: &str, recipients: &[&str], age: Span) {
    let raw = as_stored_by_ses(&multipart_message(recipients[0]), id, recipients);
    h.aws
        .put_object_at(&h.bucket(), &format!("mail/{id}"), &raw, Utc::now() - age);
}

/// Give the worker everything that waits, once. Returns the errors.
async fn work(h: &Harness) -> Vec<InboundError> {
    execute(
        h,
        "UPDATE email_inbound_receipts SET updated_at = now() - interval '10 minutes'",
    )
    .await;
    let mut errors = Vec::new();
    for id in h.ingest.unfinished_receipts().await.unwrap() {
        if let Err(error) = h.ingest.process_receipt(id).await {
            errors.push(error);
        }
    }
    errors
}

async fn found(h: &Harness) -> RecoveryStatus {
    status(h.db.as_ref(), &h.domain).await.unwrap()
}

/// Let the next run look at the whole bucket again, as if no scan had
/// passed it.
async fn rewind(h: &Harness) {
    execute(
        h,
        "UPDATE email_inbound_recovery SET swept_through = now() - interval '10 days'",
    )
    .await;
}

#[tokio::test]
async fn mail_whose_notification_was_lost_is_taken_in_once() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    store(&h, "missed-1", &[SUPPORT], Span::hours(3));

    assert_eq!(recovery.run_once().await.unwrap(), 1);
    assert_eq!(found(&h).await.waiting, 1);
    assert!(work(&h).await.is_empty());

    let message = email_inbound_messages::Entity::find()
        .one(h.db.as_ref())
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(message.ses_message_id, "missed-1");
    assert_eq!(message.recipient, SUPPORT);
    assert_eq!(message.project_id, h.fx.project_id);
    assert_eq!(message.s3_key, "mail/missed-1");
    assert_eq!(message.virus_verdict.as_deref(), Some("PASS"));
    assert!(message.text_body.unwrap().contains("424242"));
    let age = Utc::now() - message.received_at;
    assert!(
        age > Span::hours(2),
        "received when SES stored it, not when it was found: {age}"
    );
    assert_eq!(outbox(&h).await.len(), 1, "announced like any other mail");
    let status = found(&h).await;
    assert_eq!((status.recovered, status.waiting), (1, 0));
    assert!(status.last_recovered_at.is_some());
    assert!(status.last_swept_at.is_some());

    // Neither a later run nor the notification, should it still come, takes
    // the message in again.
    rewind(&h).await;
    assert_eq!(recovery.run_once().await.unwrap(), 0);
    let late = receipt_json(
        "missed-1",
        &[SUPPORT],
        &h.bucket(),
        "mail/missed-1",
        &h.topic(),
    );
    h.ingest.ingest(&h.topic(), &late).await.unwrap();
    assert_eq!(stored_for(&h, SUPPORT).await, 1);
    assert_eq!(outbox(&h).await.len(), 1);
    assert_eq!(found(&h).await.recovered, 1);
}

#[tokio::test]
async fn a_notification_that_arrives_at_the_same_moment_stores_nothing_twice() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    // Announced and waiting for the worker: not the sweep's business.
    store(&h, "announced", &[SUPPORT], Span::hours(1));
    let body = |id: &str| {
        receipt_json(
            id,
            &[SUPPORT],
            &h.bucket(),
            &format!("mail/{id}"),
            &h.topic(),
        )
    };
    h.ingest
        .accept(&h.topic(), "sns-1", &body("announced"))
        .await
        .unwrap();
    assert_eq!(recovery.run_once().await.unwrap(), 0);

    // The notification comes right after the sweep created its receipt.
    rewind(&h).await;
    store(&h, "raced", &[SUPPORT], Span::hours(1));
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    h.ingest
        .accept(&h.topic(), "sns-2", &body("raced"))
        .await
        .unwrap();
    assert!(work(&h).await.is_empty());
    assert_eq!(stored_for(&h, SUPPORT).await, 2);
    assert_eq!(outbox(&h).await.len(), 2);
    assert_eq!(
        email_inbound_receipts::Entity::find()
            .count(h.db.as_ref())
            .await
            .unwrap(),
        0
    );
}

/// Deleting a message leaves its object in the bucket until it expires.
#[tokio::test]
async fn a_deleted_message_is_not_brought_back() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    store(&h, "read-and-deleted", &[SUPPORT], Span::hours(1));
    let body = receipt_json(
        "read-and-deleted",
        &[SUPPORT],
        &h.bucket(),
        "mail/read-and-deleted",
        &h.topic(),
    );
    h.ingest.ingest(&h.topic(), &body).await.unwrap();
    let message = email_inbound_messages::Entity::find()
        .one(h.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    h.mailbox.delete_message(message.id).await.unwrap();
    assert!(h.aws.has_object(&h.bucket(), "mail/read-and-deleted"));

    assert_eq!(recovery.run_once().await.unwrap(), 0);
    assert_eq!(stored_for(&h, SUPPORT).await, 0);
}

#[tokio::test]
async fn a_new_setup_is_not_flooded_with_mail_from_before() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let recovery = RecoveryService::new(
        h.db.clone(),
        h.fx.provider_service.clone(),
        Arc::new(FakeFactory(h.aws.clone())),
    );
    h.address("support", false).await;
    execute(
        &h,
        "UPDATE email_inbound_domains SET created_at = now() - interval '2 hours'",
    )
    .await;
    store(&h, "from-an-earlier-setup", &[SUPPORT], Span::days(3));
    // SES' own check of the bucket, and mail still being announced.
    h.aws.put_object_at(
        &h.bucket(),
        "mail/AMAZON_SES_SETUP_NOTIFICATION",
        b"x",
        Utc::now() - Span::hours(1),
    );
    store(&h, "just-arrived", &[SUPPORT], Span::minutes(2));
    assert_eq!(recovery.run_once().await.unwrap(), 0);

    // Arrived after the setup, but before anyone created its address: it is
    // logged, never handed to the project that took the name later.
    store(&h, "before-the-address", &[SUPPORT], Span::hours(1));
    rewind_to_setup(&h).await;
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    assert!(work(&h).await.is_empty());
    assert_eq!(stored_for(&h, SUPPORT).await, 0);
    let logged: Vec<String> = email_inbound_unrouted::Entity::find()
        .select_only()
        .column(email_inbound_unrouted::Column::SesMessageId)
        .into_tuple()
        .all(h.db.as_ref())
        .await
        .unwrap();
    assert_eq!(logged, ["before-the-address"]);
    assert_eq!(found(&h).await.recovered, 0);
    // Read from headers, so its recipients may be incomplete: kept.
    assert!(h.aws.has_object(&h.bucket(), "mail/before-the-address"));
}

async fn rewind_to_setup(h: &Harness) {
    execute(
        h,
        "UPDATE email_inbound_recovery SET swept_through = now() - interval '2 hours'",
    )
    .await;
}

#[tokio::test]
async fn unreadable_objects_are_counted_and_given_up() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    store(&h, "denied", &[SUPPORT], Span::hours(1));
    h.aws.put_object_at(
        &h.bucket(),
        "mail/not-a-message",
        b"backup of something else",
        Utc::now() - Span::hours(1),
    );
    assert_eq!(recovery.run_once().await.unwrap(), 2);

    h.aws.state.lock().unwrap().deny = Some("s3:GetObject");
    for _ in 0..crate::services::MAX_RECEIPT_ATTEMPTS {
        for error in work(&h).await {
            assert!(matches!(error, InboundError::MessageFetch { .. }));
        }
    }
    assert!(work(&h).await.is_empty(), "no pass is left");
    let status = found(&h).await;
    assert_eq!(
        (status.waiting, status.unrecoverable, status.recovered),
        (0, 2, 0)
    );
    assert!(status
        .unrecoverable_reason
        .unwrap()
        .contains("AccessDenied"));
    rewind(&h).await;
    assert_eq!(recovery.run_once().await.unwrap(), 0, "not tried forever");

    // Readable, but nothing SES wrote: refused at the first look.
    execute(&h, "DELETE FROM email_inbound_receipts").await;
    h.aws.state.lock().unwrap().deny = None;
    rewind(&h).await;
    assert_eq!(recovery.run_once().await.unwrap(), 2);
    let errors = work(&h).await;
    assert_eq!(errors.len(), 1);
    assert!(errors[0].to_string().contains("mail/not-a-message"));
    let status = found(&h).await;
    assert_eq!((status.recovered, status.unrecoverable), (1, 1));
}

#[tokio::test]
async fn a_bucket_that_cannot_be_listed_is_reported_and_tried_again() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    store(&h, "missed", &[SUPPORT], Span::hours(1));
    h.aws.state.lock().unwrap().deny = Some("s3:ListBucket");
    assert_eq!(recovery.run_once().await.unwrap(), 0);
    let error = found(&h).await.last_error.expect("reported");
    assert!(error.contains("AccessDenied"), "{error}");

    h.aws.state.lock().unwrap().deny = None;
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    assert_eq!(found(&h).await.last_error, None);
}

/// An object that expired between the listing and the read is nobody's
/// failure.
#[tokio::test]
async fn an_object_that_is_gone_ends_its_receipt() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    store(&h, "expired", &[SUPPORT], Span::hours(1));
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    h.aws
        .state
        .lock()
        .unwrap()
        .objects
        .remove(&(h.bucket(), "mail/expired".to_string()));
    assert!(work(&h).await.is_empty());
    let status = found(&h).await;
    assert_eq!(
        (status.waiting, status.unrecoverable, status.recovered),
        (0, 0, 0)
    );
}

#[tokio::test]
async fn a_long_outage_is_worked_off_in_bounded_runs() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    let recovery = recovery.with_limits(Limits {
        pages: 2,
        page_size: 2,
        waiting: 3,
        time: Duration::from_secs(60),
    });
    for n in 0..8 {
        store(&h, &format!("missed-{n}"), &[SUPPORT], Span::hours(2));
    }
    // Three fit; no more until the worker finished some.
    assert_eq!(recovery.run_once().await.unwrap(), 3);
    assert_eq!(recovery.run_once().await.unwrap(), 0);
    assert_eq!(found(&h).await.waiting, 3);

    let lists = |h: &Harness| {
        h.aws
            .calls()
            .iter()
            .filter(|c| *c == "s3:ListBucket")
            .count()
    };
    let mut runs = 0;
    while stored_for(&h, SUPPORT).await < 8 {
        assert!(work(&h).await.is_empty());
        let before = lists(&h);
        recovery.run_once().await.unwrap();
        assert!(lists(&h) - before <= 2, "at most two pages a run");
        runs += 1;
        assert!(runs < 10, "the scan goes on where it stopped");
    }
    assert_eq!(found(&h).await.recovered, 8);

    // Once a scan reached the end, the next one starts at the newer mail.
    let state = || async {
        email_inbound_recovery::Entity::find_by_id(h.domain.id)
            .one(h.db.as_ref())
            .await
            .unwrap()
            .unwrap()
    };
    recovery.run_once().await.unwrap();
    recovery.run_once().await.unwrap();
    recovery.run_once().await.unwrap();
    let passed = Utc::now() - state().await.swept_through;
    assert!(passed < Span::minutes(SETTLE_MINUTES + 5), "{passed}");
}
