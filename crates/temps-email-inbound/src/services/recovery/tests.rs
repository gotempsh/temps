// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The sweep and the ingest worker together, against a fake AWS and a real
//! (Docker) database.

use chrono::Duration as Span;
use sea_orm::{ActiveModelTrait, IntoActiveModel, QuerySelect};
use temps_entities::{email_inbound_messages, email_inbound_receipts, email_inbound_unrouted};

use super::*;
use crate::mime::fixtures::multipart_message;
use crate::notification::fixtures::receipt_json;
use crate::services::ingest::tests::{outbox, stored_for, Harness};
use crate::services::ingest::{MAX_RECEIPT_ATTEMPTS, MAX_RECEIPT_PASSES};
use crate::services::test_support::FakeFactory;
use crate::stored::fixtures::{as_stored_by_ses, without_recipient};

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
    for table in ["email_inbound_receipts", "email_inbound_missed"] {
        execute(
            h,
            &format!("UPDATE {table} SET updated_at = now() - interval '10 minutes'"),
        )
        .await;
    }
    let mut errors = Vec::new();
    for id in h.ingest.unfinished_receipts().await.unwrap() {
        if let Err(error) = h.ingest.process_receipt(id).await {
            errors.push(error);
        }
    }
    for id in h.ingest.unfinished_missed(100).await.unwrap() {
        if let Err(error) = h.ingest.process_missed(id).await {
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
    assert_eq!(
        email_inbound_receipts::Entity::find()
            .count(h.db.as_ref())
            .await
            .unwrap(),
        0,
        "an older release would read a receipt as a notification and give up"
    );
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
    // Announced and waiting for the worker, which takes that first.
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
    assert_eq!(recovery.run_once().await.unwrap(), 1);

    // The notification comes right after the sweep queued the message.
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

/// Nor while it is queued: its notification came late, and someone read and
/// deleted the message before the worker got to it.
#[tokio::test]
async fn a_message_deleted_while_it_is_queued_is_not_brought_back() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    store(&h, "late", &[SUPPORT], Span::hours(1));
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    let queued = email_inbound_missed::Entity::find()
        .one(h.db.as_ref())
        .await
        .unwrap()
        .expect("queued");
    let body = receipt_json("late", &[SUPPORT], &h.bucket(), "mail/late", &h.topic());
    h.ingest.ingest(&h.topic(), &body).await.unwrap();
    assert_eq!(found(&h).await.waiting, 0, "the notification settled it");
    let message = email_inbound_messages::Entity::find()
        .one(h.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    h.mailbox.delete_message(message.id).await.unwrap();

    // As a sweep that compared the bucket just before would queue it.
    email_inbound_missed::Entity::insert(queued.into_active_model().reset_all())
        .exec(h.db.as_ref())
        .await
        .unwrap();
    assert!(work(&h).await.is_empty());
    assert_eq!(stored_for(&h, SUPPORT).await, 0);
    let status = found(&h).await;
    assert_eq!((status.waiting, status.recovered), (0, 0));
    assert_eq!(outbox(&h).await.len(), 1, "announced once");
}

/// Only the binary was rolled back for a while. The older release stores and
/// deletes mail without a record of it, and leaves the queue as it was.
#[tokio::test]
async fn mail_deleted_under_an_older_release_is_not_brought_back() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    for id in ["queued", "never-seen"] {
        store(&h, id, &[SUPPORT], Span::hours(1));
        let key = format!("mail/{id}");
        let body = receipt_json(id, &[SUPPORT], &h.bucket(), &key, &h.topic());
        h.ingest.ingest(&h.topic(), &body).await.unwrap();
    }
    execute(&h, "DELETE FROM email_inbound_handled").await;
    execute(
        &h,
        "INSERT INTO email_inbound_missed (inbound_domain_id, ses_message_id, s3_key, stored_at) \
         SELECT inbound_domain_id, ses_message_id, s3_key, received_at \
         FROM email_inbound_messages WHERE ses_message_id = 'queued'",
    )
    .await;
    for message in email_inbound_messages::Entity::find()
        .all(h.db.as_ref())
        .await
        .unwrap()
    {
        h.mailbox.delete_message(message.id).await.unwrap();
    }

    rewind(&h).await;
    assert_eq!(recovery.run_once().await.unwrap(), 0);
    assert!(work(&h).await.is_empty());
    assert_eq!(stored_for(&h, SUPPORT).await, 0);
    assert_eq!(outbox(&h).await.len(), 2, "announced once each");
}

/// Deleting a domain deletes its messages, which must not leave a record for
/// a domain that is gone.
#[tokio::test]
async fn a_domain_with_stored_mail_can_be_deleted() {
    let Some((h, _)) = receiving().await else {
        return;
    };
    let body = h.deliver("last", &[SUPPORT]);
    h.ingest.ingest(&h.topic(), &body).await.unwrap();
    assert_eq!(stored_for(&h, SUPPORT).await, 1);
    execute(&h, "DELETE FROM email_inbound_domains").await;
    assert_eq!(stored_for(&h, SUPPORT).await, 0);
    let handled = email_inbound_handled::Entity::find()
        .count(h.db.as_ref())
        .await
        .unwrap();
    assert_eq!(handled, 0);
}

/// The outage was short: the sweep found the message, someone deleted it, and
/// SNS' next try only comes now. A recipient SES' header left out still gets
/// it.
#[tokio::test]
async fn a_late_notification_only_reaches_who_did_not_have_the_message() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    h.address("sales", false).await;
    execute(
        &h,
        "UPDATE email_inbound_addresses SET created_at = now() - interval '10 days'",
    )
    .await;
    store(&h, "late", &[SUPPORT], Span::minutes(30));
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    assert!(work(&h).await.is_empty());
    let message = email_inbound_messages::Entity::find()
        .one(h.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    h.mailbox.delete_message(message.id).await.unwrap();

    const SALES: &str = "sales@in.example.com";
    let recipients = [SUPPORT, SALES];
    let body = receipt_json("late", &recipients, &h.bucket(), "mail/late", &h.topic());
    for _ in 0..2 {
        h.ingest.ingest(&h.topic(), &body).await.unwrap();
        assert_eq!(stored_for(&h, SUPPORT).await, 0, "deleted stays deleted");
        assert_eq!(stored_for(&h, SALES).await, 1);
        assert_eq!(outbox(&h).await.len(), 2, "announced once to each");
    }
    let handled = email_inbound_handled::Entity::find()
        .one(h.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        handled.recipients,
        serde_json::json!([SUPPORT, SUPPORT, SALES])
    );
}

/// Temps stopped during each pass. The last one may still succeed, so until
/// the worker looks at the message again it is waiting, not lost.
#[tokio::test]
async fn a_message_whose_passes_never_finish_is_given_up_after_the_last() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    store(&h, "fatal", &[SUPPORT], Span::hours(1));
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    execute(
        &h,
        &format!(
            "UPDATE email_inbound_missed SET attempts = {}",
            MAX_RECEIPT_PASSES
        ),
    )
    .await;
    let status = found(&h).await;
    assert_eq!((status.waiting, status.unrecoverable), (1, 0));

    assert!(work(&h).await.is_empty());
    let status = found(&h).await;
    assert_eq!((status.waiting, status.unrecoverable), (0, 1));
    assert!(status.unrecoverable_reason.unwrap().contains("stopped"));
    assert_eq!(stored_for(&h, SUPPORT).await, 0);

    // The health check says "during the last 7 days".
    execute(
        &h,
        "UPDATE email_inbound_missed SET updated_at = now() - interval '8 days'",
    )
    .await;
    assert_eq!(found(&h).await.unrecoverable, 0);
}

/// The bucket still has the object, so a late notification or a queued copy
/// could still bring the message back.
#[tokio::test]
async fn a_finished_message_is_remembered_until_its_object_expires() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    execute(
        &h,
        "INSERT INTO email_inbound_handled (inbound_domain_id, ses_message_id, arrived_at) \
         SELECT id, 'kept', now() - make_interval(days => retention_days - 1) \
             FROM email_inbound_domains \
         UNION ALL SELECT id, 'expired', now() - make_interval(days => retention_days + 4) \
             FROM email_inbound_domains",
    )
    .await;
    // The first run finishes its scan, so the next one looks at newer mail.
    recovery.run_once().await.unwrap();
    recovery.run_once().await.unwrap();
    let kept: Vec<String> = email_inbound_handled::Entity::find()
        .select_only()
        .column(email_inbound_handled::Column::SesMessageId)
        .into_tuple()
        .all(h.db.as_ref())
        .await
        .unwrap();
    assert_eq!(kept, ["kept"]);
}

/// The notification still waited when the sweep passed the message, and was
/// given up later (S3 refused the read for hours, say).
#[tokio::test]
async fn a_message_whose_notification_is_given_up_is_not_lost() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    store(&h, "refused", &[SUPPORT], Span::hours(1));
    let body = receipt_json(
        "refused",
        &[SUPPORT],
        &h.bucket(),
        "mail/refused",
        &h.topic(),
    );
    h.ingest.accept(&h.topic(), "sns-1", &body).await.unwrap();
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    execute(
        &h,
        &format!("UPDATE email_inbound_receipts SET failures = {MAX_RECEIPT_ATTEMPTS}"),
    )
    .await;
    assert!(work(&h).await.is_empty());
    assert_eq!(stored_for(&h, SUPPORT).await, 1);
}

/// The notification logged its unknown recipient, and then S3 refused the read
/// until it was given up. The registered recipient still has to get the mail.
#[tokio::test]
async fn an_unknown_recipient_does_not_hide_a_message_the_others_never_got() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    let recipients = [SUPPORT, "nobody@in.example.com"];
    store(&h, "half", &recipients, Span::hours(1));
    h.aws.state.lock().unwrap().deny = Some("s3:GetObject");
    let body = receipt_json("half", &recipients, &h.bucket(), "mail/half", &h.topic());
    let error = h.ingest.ingest(&h.topic(), &body).await.unwrap_err();
    assert!(matches!(error, InboundError::MessageFetch { .. }));
    assert_eq!(unrouted_count(&h).await, 1);
    assert_eq!(stored_for(&h, SUPPORT).await, 0);

    h.aws.state.lock().unwrap().deny = None;
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    assert!(work(&h).await.is_empty());
    assert_eq!(stored_for(&h, SUPPORT).await, 1);
    assert_eq!(outbox(&h).await.len(), 1);
    assert_eq!(unrouted_count(&h).await, 1, "logged once");
}

async fn unrouted_count(h: &Harness) -> u64 {
    email_inbound_unrouted::Entity::find()
        .count(h.db.as_ref())
        .await
        .unwrap()
}

/// A pass that ended after it logged the unknown recipient leaves the same
/// result as one that was not interrupted.
#[tokio::test]
async fn a_pass_cut_short_after_the_unrouted_log_still_finishes_the_message() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    execute(
        &h,
        "UPDATE email_inbound_addresses SET created_at = now() - interval '65 minutes'",
    )
    .await;
    let recipients = [SUPPORT, "nobody@in.example.com"];
    store(&h, "cut", &recipients, Span::hours(1));
    for pass in ["whole", "after one cut short"] {
        assert_eq!(recovery.run_once().await.unwrap(), 1, "{pass}");
        let errors = work(&h).await;
        assert!(
            matches!(errors[..], [InboundError::AddressTooNew { .. }]),
            "{pass}: {errors:?}"
        );
        assert_eq!(unrouted_count(&h).await, 1, "{pass}");
        assert_eq!(found(&h).await.unrecoverable, 1, "{pass}");
        let domain = email_inbound_domains::Entity::find_by_id(h.domain.id)
            .one(h.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert!(domain.last_received_at.is_some(), "{pass}");
        let handled = email_inbound_handled::Entity::find()
            .count(h.db.as_ref())
            .await
            .unwrap();
        assert_eq!(handled, 1, "{pass}");

        // Only what the log kept, as if the rest was never written.
        execute(&h, "DELETE FROM email_inbound_handled").await;
        execute(&h, "DELETE FROM email_inbound_missed").await;
        execute(
            &h,
            "UPDATE email_inbound_domains SET last_received_at = NULL",
        )
        .await;
        rewind(&h).await;
    }
}

/// The two clocks differ, so an address that another project created after the
/// message arrived can look a little older than it.
#[tokio::test]
async fn an_address_made_at_about_the_time_the_mail_came_does_not_get_it() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    store(&h, "whose", &[SUPPORT], Span::hours(1));
    for minutes_older in [SETTLE_MINUTES - 1, 1 - SETTLE_MINUTES] {
        execute(
            &h,
            &format!(
                "UPDATE email_inbound_addresses \
                 SET created_at = now() - interval '{} minutes'",
                60 + minutes_older
            ),
        )
        .await;
        execute(&h, "DELETE FROM email_inbound_missed").await;
        rewind(&h).await;
        assert_eq!(recovery.run_once().await.unwrap(), 1);
        let errors = work(&h).await;
        assert!(
            matches!(errors[..], [InboundError::AddressTooNew { .. }]),
            "{minutes_older}: {errors:?}"
        );
        assert_eq!(stored_for(&h, SUPPORT).await, 0);
        assert!(outbox(&h).await.is_empty());
        assert_eq!(found(&h).await.unrecoverable, 1, "and it shows");
        let domain = email_inbound_domains::Entity::find_by_id(h.domain.id)
            .one(h.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(domain.last_received_at, None, "nothing was received");
    }

    // The notification was only slow. This host accepted it after it made the
    // address, by one clock, so the mail is delivered and nothing is lost.
    let body = receipt_json("whose", &[SUPPORT], &h.bucket(), "mail/whose", &h.topic());
    h.ingest.accept(&h.topic(), "sns-1", &body).await.unwrap();
    assert!(work(&h).await.is_empty());
    assert_eq!(stored_for(&h, SUPPORT).await, 1);
    assert_eq!(found(&h).await.unrecoverable, 0);
}

/// One recipient's address is too new to tell whose mail it was. The other's
/// is not, and must not miss the message for it.
#[tokio::test]
async fn one_doubtful_address_does_not_hold_the_message_back_from_the_others() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    const SALES: &str = "sales@in.example.com";
    const NOBODY: &str = "nobody@in.example.com";
    h.address("sales", false).await;
    execute(
        &h,
        "UPDATE email_inbound_addresses SET created_at = now() - interval '65 minutes' \
         WHERE local_part = 'sales'",
    )
    .await;
    let recipients = [SALES, SUPPORT, NOBODY];
    store(&h, "both", &recipients, Span::hours(1));
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    let errors = work(&h).await;
    assert!(
        matches!(errors[..], [InboundError::AddressTooNew { .. }]),
        "{errors:?}"
    );
    assert_eq!(stored_for(&h, SUPPORT).await, 1);
    assert_eq!(stored_for(&h, SALES).await, 0);
    assert_eq!(outbox(&h).await.len(), 1);
    let unrouted: Vec<String> = email_inbound_unrouted::Entity::find()
        .select_only()
        .column(email_inbound_unrouted::Column::Recipient)
        .into_tuple()
        .all(h.db.as_ref())
        .await
        .unwrap();
    assert_eq!(unrouted, [NOBODY], "the doubtful one has no outcome yet");
    let status = found(&h).await;
    assert_eq!((status.recovered, status.unrecoverable), (1, 1));
    assert_eq!(status.waiting, 0);

    // Neither the worker nor a later run starts it again.
    rewind(&h).await;
    assert_eq!(recovery.run_once().await.unwrap(), 0);
    assert!(work(&h).await.is_empty());
    assert_eq!(found(&h).await.unrecoverable, 1);

    // Its notification still settles it, and only for the doubtful one.
    let body = receipt_json("both", &recipients, &h.bucket(), "mail/both", &h.topic());
    h.ingest.accept(&h.topic(), "sns-1", &body).await.unwrap();
    assert!(work(&h).await.is_empty());
    assert_eq!(stored_for(&h, SUPPORT).await, 1);
    assert_eq!(stored_for(&h, SALES).await, 1);
    assert_eq!(outbox(&h).await.len(), 2);
    assert_eq!(found(&h).await.unrecoverable, 0);
}

#[tokio::test]
async fn an_address_clearly_older_than_the_mail_gets_it() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    store(&h, "mine", &[SUPPORT], Span::hours(1));
    execute(
        &h,
        &format!(
            "UPDATE email_inbound_addresses SET created_at = now() - interval '{} minutes'",
            60 + SETTLE_MINUTES + 1
        ),
    )
    .await;
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    assert!(work(&h).await.is_empty());
    assert_eq!(stored_for(&h, SUPPORT).await, 1);
}

/// S3 accepts the call and never answers: the other domains must not wait.
#[tokio::test]
async fn a_listing_that_hangs_ends_with_the_run() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    let recovery = recovery.with_limits(Limits {
        time: Duration::from_millis(100),
        ..Limits::default()
    });
    store(&h, "missed", &[SUPPORT], Span::hours(1));
    h.aws.state.lock().unwrap().list_hangs = true;
    let run = tokio::time::timeout(Duration::from_secs(20), recovery.run_once());
    assert_eq!(run.await.expect("ends by itself").unwrap(), 0);
    assert_eq!(found(&h).await.last_swept_at, None, "not a sweep");

    h.aws.state.lock().unwrap().list_hangs = false;
    let recovery = recovery.with_limits(Limits::default());
    assert_eq!(recovery.run_once().await.unwrap(), 1);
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
    execute(&h, "DELETE FROM email_inbound_missed").await;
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
async fn an_object_that_is_gone_is_no_longer_waited_for() {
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

/// Whoever sent it wrote another project's address in `To`. SES did not say
/// who received it, so nobody gets it, and the health check shows it.
#[tokio::test]
async fn mail_without_a_recipient_from_ses_reaches_no_project() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    let raw = without_recipient(&multipart_message(SUPPORT), "blind-copy");
    h.aws.put_object_at(
        &h.bucket(),
        "mail/blind-copy",
        &raw,
        Utc::now() - Span::hours(1),
    );
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    let errors = work(&h).await;
    assert!(
        matches!(errors[..], [InboundError::RecipientUnknown { .. }]),
        "{errors:?}"
    );

    assert_eq!(stored_for(&h, SUPPORT).await, 0, "not stored");
    assert!(outbox(&h).await.is_empty(), "no webhook queued");
    assert!(h.jobs.received().is_empty(), "nothing announced");
    let unrouted = email_inbound_unrouted::Entity::find()
        .count(h.db.as_ref())
        .await
        .unwrap();
    assert_eq!(unrouted, 0, "not logged under an address either");
    assert!(h.aws.has_object(&h.bucket(), "mail/blind-copy"), "kept");
    let status = found(&h).await;
    assert_eq!((status.unrecoverable, status.recovered), (1, 0));
    assert!(status
        .unrecoverable_reason
        .unwrap()
        .contains("mail/blind-copy"));
    assert!(work(&h).await.is_empty(), "not tried again");
}

/// SES says it was for sales; `To` names the address of the first project.
#[tokio::test]
async fn recovered_mail_goes_where_ses_sent_it_not_where_it_is_written_to() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    let other_project: i32 =
        h.db.query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "INSERT INTO projects(name,repo_name,repo_owner,directory,main_branch,preset,slug,\
             created_at,updated_at) \
             VALUES('Other','','','.','main','dockerfile','other-recovery',now(),now()) \
             RETURNING id",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();
    execute(
        &h,
        &format!(
            "INSERT INTO email_inbound_addresses (inbound_domain_id, project_id, local_part, \
             created_at) VALUES ({}, {other_project}, 'sales', now() - interval '10 days')",
            h.domain.id
        ),
    )
    .await;
    let raw = as_stored_by_ses(
        &multipart_message(SUPPORT),
        "forwarded",
        &["sales@in.example.com"],
    );
    h.aws.put_object_at(
        &h.bucket(),
        "mail/forwarded",
        &raw,
        Utc::now() - Span::hours(1),
    );
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    assert!(work(&h).await.is_empty());

    let stored = email_inbound_messages::Entity::find()
        .all(h.db.as_ref())
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].project_id, other_project);
    assert_eq!(stored[0].recipient, "sales@in.example.com");
    assert!(
        outbox(&h).await.is_empty(),
        "the project in To hears nothing"
    );
}

/// A paused scan whose time range has expired, or that another run finished
/// meanwhile, would otherwise never move again.
#[tokio::test]
async fn a_scan_that_cannot_go_on_starts_again() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    recovery.run_once().await.unwrap();
    for (n, scan_started) in ["40 days", "9 days"].iter().enumerate() {
        execute(
            &h,
            &format!(
                "UPDATE email_inbound_recovery SET swept_through = now() - interval '8 days', \
                 last_swept_at = NULL, scan_started_at = now() - interval '{scan_started}', \
                 scan_after_key = 'mail/zzz'"
            ),
        )
        .await;
        store(&h, &format!("missed-{n}"), &[SUPPORT], Span::hours(1));
        assert_eq!(recovery.run_once().await.unwrap(), 1, "{scan_started}");
        assert!(work(&h).await.is_empty());
        let state = email_inbound_recovery::Entity::find_by_id(h.domain.id)
            .one(h.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((state.scan_started_at, state.scan_after_key), (None, None));
        assert!(state.last_swept_at.is_some());
    }
    assert_eq!(stored_for(&h, SUPPORT).await, 2);
}

/// A run that read the state before another one finished must not put its
/// older cursor back.
#[tokio::test]
async fn a_slower_run_does_not_undo_a_finished_scan() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    // The row starts at the time the harness set the domain up, just now.
    recovery.state(&h.domain).await.unwrap();
    rewind(&h).await;
    let before = recovery.state(&h.domain).await.unwrap();
    recovery.run_once().await.unwrap();
    recovery
        .update_state(
            &before,
            email_inbound_recovery::ActiveModel {
                scan_started_at: Set(Some(Utc::now() - Span::days(1))),
                scan_after_key: Set(Some("mail/a".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let after = recovery.state(&h.domain).await.unwrap();
    assert!(after.swept_through > before.swept_through);
    assert_eq!((after.scan_started_at, after.scan_after_key), (None, None));
}

/// While the worker cannot keep up, no sweep is claimed to have happened, so
/// the health check notices.
/// Two processes overlap during a restart: the one that failed reports last.
#[tokio::test]
async fn an_older_failure_does_not_hide_a_newer_sweep() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    let before = Utc::now() - Span::minutes(1);
    recovery.run_once().await.unwrap();
    let error = InboundError::BucketList {
        bucket: h.bucket(),
        reason: "AccessDenied".to_string(),
    };
    recovery.record_error(h.domain.id, &error, before).await;
    assert_eq!(found(&h).await.last_error, None);
    recovery.record_error(h.domain.id, &error, Utc::now()).await;
    assert!(found(&h).await.last_error.unwrap().contains("AccessDenied"));
}

#[tokio::test]
async fn a_run_that_could_not_look_is_not_recorded_as_a_sweep() {
    let Some((h, recovery)) = receiving().await else {
        return;
    };
    let recovery = recovery.with_limits(Limits {
        waiting: 1,
        ..Limits::default()
    });
    store(&h, "missed-1", &[SUPPORT], Span::hours(2));
    store(&h, "missed-2", &[SUPPORT], Span::hours(2));
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    execute(&h, "UPDATE email_inbound_recovery SET last_swept_at = NULL").await;
    assert_eq!(recovery.run_once().await.unwrap(), 0);
    assert_eq!(found(&h).await.last_swept_at, None);

    assert!(work(&h).await.is_empty());
    assert_eq!(recovery.run_once().await.unwrap(), 1);
    assert!(found(&h).await.last_swept_at.is_some());
}
