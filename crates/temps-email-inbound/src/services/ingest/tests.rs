// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Ingest against a fake AWS and a real (Docker) database.

use std::sync::Arc;

use sea_orm::{ConnectionTrait, EntityTrait, PaginatorTrait, Statement};

use super::*;
use crate::mime::fixtures::multipart_message;
use crate::notification::fixtures::receipt_json;
use crate::services::test_support::{
    database, fixture, FakeAws, FakeFactory, FakeMx, Fixture, RecordingQueue,
};
use crate::services::{AddressInput, MailboxService, SetupService};

const WEBHOOK: &str = "https://temps.example.com/api/t/webhook/ses-inbound";

pub(in crate::services) struct Harness {
    _db: temps_test_utils::TestDatabase,
    pub db: Arc<DatabaseConnection>,
    pub fx: Fixture,
    pub aws: FakeAws,
    pub jobs: RecordingQueue,
    pub ingest: IngestService,
    pub mailbox: MailboxService,
    pub domain: email_inbound_domains::Model,
}

impl Harness {
    pub async fn new() -> Option<Self> {
        let test_db = database().await?;
        let db = test_db.db.clone();
        let fx = fixture(&db, None).await;
        let aws = FakeAws::default();
        let factory = Arc::new(FakeFactory(aws.clone()));
        let setup = SetupService::new(
            db.clone(),
            fx.provider_service.clone(),
            factory.clone(),
            Arc::new(FakeMx::default()),
        );
        let domain = setup
            .apply(fx.email_domain.id, None, WEBHOOK)
            .await
            .unwrap()
            .domain;
        let jobs = RecordingQueue::default();
        let ingest = IngestService::new(
            db.clone(),
            fx.provider_service.clone(),
            factory.clone(),
            Arc::new(jobs.clone()),
        );
        let mailbox = MailboxService::new(db.clone(), fx.provider_service.clone(), factory);
        Some(Self {
            _db: test_db,
            db,
            fx,
            aws,
            jobs,
            ingest,
            mailbox,
            domain,
        })
    }

    pub fn topic(&self) -> String {
        self.domain.topic_arn.clone().unwrap()
    }

    pub fn bucket(&self) -> String {
        self.domain.bucket.clone().unwrap()
    }

    pub async fn address(
        &self,
        local: &str,
        deliver_suspicious: bool,
    ) -> email_inbound_addresses::Model {
        self.mailbox
            .create_address(
                AddressInput {
                    inbound_domain_id: self.domain.id,
                    project_id: self.fx.project_id,
                    local_part: local.into(),
                    name: None,
                    deliver_suspicious,
                },
                temps_email::services::DomainAuthority::InstanceAdmin,
            )
            .await
            .unwrap()
    }

    /// Put a message in the bucket and return its notification body.
    pub fn deliver(&self, message_id: &str, recipients: &[&str]) -> String {
        let key = format!("mail/{message_id}");
        self.aws
            .put_object(&self.bucket(), &key, &multipart_message(recipients[0]));
        receipt_json(message_id, recipients, &self.bucket(), &key, &self.topic())
    }
}

#[tokio::test]
async fn routed_mail_is_stored_once_and_announced_once() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let support = h.address("support", false).await;
    let body = h.deliver(
        "ses-msg-1",
        &["support+signup@in.example.com", "sales@in.example.com"],
    );

    let outcome = h.ingest.ingest(&h.topic(), &body).await.unwrap();
    assert_eq!(
        outcome,
        IngestOutcome::Processed {
            stored: 1,
            duplicates: 0,
            unrouted: 1,
            probes: 0
        }
    );

    let (messages, total) = h
        .mailbox
        .list_messages(
            crate::services::MessageFilter {
                project_id: Some(h.fx.project_id),
                ..Default::default()
            },
            1,
            20,
        )
        .await
        .unwrap();
    assert_eq!(total, 1);
    let summary = &messages[0];
    assert_eq!(summary.recipient, "support+signup@in.example.com");
    assert_eq!(summary.plus_tag.as_deref(), Some("signup"));
    assert_eq!(summary.address_id, Some(support.id));
    assert_eq!(summary.from_address, "sender@sender.example.net");

    let full = h
        .mailbox
        .get_message(summary.id, Some(h.fx.project_id))
        .await
        .unwrap();
    assert!(full
        .message
        .text_body
        .as_deref()
        .unwrap()
        .contains("424242"));
    assert_eq!(full.message.spam_verdict.as_deref(), Some("PASS"));
    assert_eq!(full.attachments.len(), 1);
    // Another project cannot read it.
    assert!(matches!(
        h.mailbox
            .get_message(summary.id, Some(h.fx.project_id + 1000))
            .await,
        Err(InboundError::MessageNotFound { .. })
    ));
    // The attachment is read back from the raw message in S3.
    let (bytes, content_type, name) = h
        .mailbox
        .attachment(summary.id, full.attachments[0].id)
        .await
        .unwrap();
    assert!(bytes.starts_with(b"%PDF"));
    assert_eq!(content_type, "application/pdf");
    assert_eq!(name.as_deref(), Some("invoice.pdf"));

    let jobs = h.jobs.received();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].project_id, h.fx.project_id);
    assert_eq!(jobs[0].message_id, summary.id.to_string());
    assert_eq!(
        jobs[0].attachments[0].filename.as_deref(),
        Some("invoice.pdf")
    );

    // The event is stored with the message, for the webhook outbox to send.
    let events = outbox(&h).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, "email.received");
    assert_eq!(events[0].project_id, h.fx.project_id);
    assert_eq!(events[0].payload["message_id"], summary.id.to_string());
    assert!(events[0].settled_at.is_none());

    // The routed message's object is kept (attachments are read from it).
    assert!(h.aws.has_object(&h.bucket(), "mail/ses-msg-1"));

    // SNS redelivers: nothing is stored, logged or announced twice.
    let again = h.ingest.ingest(&h.topic(), &body).await.unwrap();
    assert_eq!(
        again,
        IngestOutcome::Processed {
            stored: 0,
            duplicates: 1,
            unrouted: 0,
            probes: 0
        }
    );
    assert_eq!(h.jobs.received().len(), 1);
    assert_eq!(outbox(&h).await.len(), 1);
    let unrouted = email_inbound_unrouted::Entity::find()
        .count(h.db.as_ref())
        .await
        .unwrap();
    assert_eq!(unrouted, 1);

    let (log, _) = h.mailbox.list_unrouted(h.domain.id, 1, 20).await.unwrap();
    assert_eq!(log[0].recipient, "sales@in.example.com");
    assert_eq!(log[0].subject.as_deref(), Some("Your verification code"));
}

#[tokio::test]
async fn unrouted_only_mail_is_logged_and_its_body_discarded() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let body = h.deliver("ses-msg-2", &["nobody@in.example.com"]);
    let outcome = h.ingest.ingest(&h.topic(), &body).await.unwrap();
    assert_eq!(
        outcome,
        IngestOutcome::Processed {
            stored: 0,
            duplicates: 0,
            unrouted: 1,
            probes: 0
        }
    );
    assert!(!h.aws.has_object(&h.bucket(), "mail/ses-msg-2"));
    assert!(!h.aws.calls().iter().any(|c| c == "s3:GetObject"));
    assert!(h.jobs.received().is_empty());
    let row = email_inbound_domains::Entity::find_by_id(h.domain.id)
        .one(h.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(row.last_received_at.is_some());
}

#[tokio::test]
async fn suspicious_mail_is_stored_but_announced_only_when_allowed() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.address("strict", false).await;
    h.address("open", true).await;

    let verdict = |body: String, field: &str| {
        let mut value: serde_json::Value = serde_json::from_str(&body).unwrap();
        value["receipt"][field]["status"] = "FAIL".into();
        value.to_string()
    };

    let spam = verdict(
        h.deliver("spam-1", &["strict@in.example.com", "open@in.example.com"]),
        "spamVerdict",
    );
    h.ingest.ingest(&h.topic(), &spam).await.unwrap();
    let jobs = h.jobs.received();
    assert_eq!(jobs.len(), 1, "only the opted-in address is announced");
    assert_eq!(jobs[0].recipient, "open@in.example.com");
    let events = outbox(&h).await;
    assert_eq!(events.len(), 1, "only the opted-in address gets an event");
    assert_eq!(events[0].payload["recipient"], "open@in.example.com");

    let virus = verdict(
        h.deliver("virus-1", &["open@in.example.com"]),
        "virusVerdict",
    );
    let outcome = h.ingest.ingest(&h.topic(), &virus).await.unwrap();
    assert!(matches!(
        outcome,
        IngestOutcome::Processed { stored: 1, .. }
    ));
    assert_eq!(h.jobs.received().len(), 1, "a virus is never announced");
    assert_eq!(outbox(&h).await.len(), 1, "a virus is never announced");
}

pub(in crate::services) async fn outbox(h: &Harness) -> Vec<temps_entities::webhook_outbox::Model> {
    temps_entities::webhook_outbox::Entity::find()
        .filter(temps_entities::webhook_outbox::Column::ProjectId.eq(h.fx.project_id))
        .all(h.db.as_ref())
        .await
        .unwrap()
}

#[tokio::test]
async fn after_a_message_lists_the_ones_stored_since_oldest_first() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.address("support", false).await;
    for n in 1..=3 {
        let body = h.deliver(&format!("cursor-{n}"), &["support@in.example.com"]);
        h.ingest.ingest(&h.topic(), &body).await.unwrap();
    }
    let filter = |after| crate::services::MessageFilter {
        project_id: Some(h.fx.project_id),
        after,
        ..Default::default()
    };
    // Storing order (every message here has the same `received_at`).
    let ids: Vec<Uuid> = email_inbound_messages::Entity::find()
        .filter(email_inbound_messages::Column::ProjectId.eq(h.fx.project_id))
        .order_by_asc(email_inbound_messages::Column::CreatedAt)
        .order_by_asc(email_inbound_messages::Column::Id)
        .all(h.db.as_ref())
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(ids.len(), 3);

    let (since_first, total) = h
        .mailbox
        .list_messages(filter(Some(ids[0])), 1, 20)
        .await
        .unwrap();
    assert_eq!(total, 2);
    assert_eq!(
        since_first.iter().map(|m| m.id).collect::<Vec<_>>(),
        ids[1..].to_vec()
    );
    // The page size bounds a catch-up; the last id continues it.
    let (one, _) = h
        .mailbox
        .list_messages(filter(Some(ids[0])), 1, 1)
        .await
        .unwrap();
    assert_eq!(one[0].id, ids[1]);
    let (rest, total) = h
        .mailbox
        .list_messages(filter(Some(ids[2])), 1, 20)
        .await
        .unwrap();
    assert!(rest.is_empty());
    assert_eq!(total, 0);

    // A cursor this caller cannot see is not found, not an empty page.
    let other_project = crate::services::MessageFilter {
        project_id: Some(h.fx.project_id + 1000),
        after: Some(ids[0]),
        ..Default::default()
    };
    assert!(matches!(
        h.mailbox.list_messages(other_project, 1, 20).await,
        Err(InboundError::MessageNotFound { id }) if id == ids[0]
    ));
}

#[tokio::test]
async fn probes_are_stamped_and_never_stored() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let probe_id = Uuid::new_v4();
    email_inbound_probes::ActiveModel {
        id: Set(probe_id),
        inbound_domain_id: Set(h.domain.id),
        recipient: Set(format!("temps-probe-{}@in.example.com", probe_id.simple())),
        sent_at: Set(Some(chrono::Utc::now())),
        ..Default::default()
    }
    .insert(h.db.as_ref())
    .await
    .unwrap();

    let recipient = format!("temps-probe-{}@in.example.com", probe_id.simple());
    let body = h.deliver("probe-1", &[recipient.as_str()]);
    let outcome = h.ingest.ingest(&h.topic(), &body).await.unwrap();
    assert_eq!(
        outcome,
        IngestOutcome::Processed {
            stored: 0,
            duplicates: 0,
            unrouted: 0,
            probes: 1
        }
    );
    let probe = email_inbound_probes::Entity::find_by_id(probe_id)
        .one(h.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(probe.received_at.is_some());
    assert!(h.jobs.received().is_empty());
    assert!(!h.aws.has_object(&h.bucket(), "mail/probe-1"));
}

#[tokio::test]
async fn notifications_for_another_topic_or_bucket_are_rejected() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let body = h.deliver("ses-msg-3", &["a@in.example.com"]);

    let error = h
        .ingest
        .ingest("arn:aws:sns:us-east-1:123456789012:other", &body)
        .await
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("arrived on arn:aws:sns:us-east-1:123456789012:other"));

    let foreign = receipt_json(
        "ses-msg-4",
        &["a@in.example.com"],
        "someone-elses-bucket",
        "mail/ses-msg-4",
        &h.topic(),
    );
    let error = h.ingest.ingest(&h.topic(), &foreign).await.unwrap_err();
    assert!(
        error.to_string().contains("someone-elses-bucket"),
        "{error}"
    );
}

#[tokio::test]
async fn a_missing_object_is_a_fetch_error_naming_the_object() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.address("support", false).await;
    let body = receipt_json(
        "gone-1",
        &["support@in.example.com"],
        &h.bucket(),
        "mail/gone-1",
        &h.topic(),
    );
    let error = h.ingest.ingest(&h.topic(), &body).await.unwrap_err();
    assert!(matches!(error, InboundError::MessageFetch { ref key, .. } if key == "mail/gone-1"));

    h.ingest.record_failure(&h.topic(), &error).await;
    let row = email_inbound_domains::Entity::find_by_id(h.domain.id)
        .one(h.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(row.last_error.unwrap().contains("mail/gone-1"));
}

pub(in crate::services) async fn stored_for(h: &Harness, recipient: &str) -> u64 {
    email_inbound_messages::Entity::find()
        .filter(email_inbound_messages::Column::Recipient.eq(recipient))
        .count(h.db.as_ref())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_recipient_keeps_its_first_outcome_on_redelivery() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.address("support", false).await;
    let body = h.deliver(
        "ses-msg-first",
        &["support@in.example.com", "sales@in.example.com"],
    );
    h.ingest.ingest(&h.topic(), &body).await.unwrap();
    assert_eq!(stored_for(&h, "sales@in.example.com").await, 0);

    // `sales` is registered afterwards (by anyone, for any project). A
    // redelivery of the old receipt must not hand them the old mail.
    h.address("sales", false).await;
    let again = h.ingest.ingest(&h.topic(), &body).await.unwrap();
    assert_eq!(
        again,
        IngestOutcome::Processed {
            stored: 0,
            duplicates: 1,
            unrouted: 0,
            probes: 0
        }
    );
    assert_eq!(stored_for(&h, "sales@in.example.com").await, 0);
    assert_eq!(h.jobs.received().len(), 1);

    // New mail to the new address routes normally.
    let fresh = h.deliver("ses-msg-after", &["sales@in.example.com"]);
    h.ingest.ingest(&h.topic(), &fresh).await.unwrap();
    assert_eq!(stored_for(&h, "sales@in.example.com").await, 1);
}

#[tokio::test]
async fn a_redelivery_after_its_address_is_removed_keeps_the_stored_body() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let support = h.address("support", false).await;
    let body = h.deliver("ses-msg-kept", &["support@in.example.com"]);
    h.ingest.ingest(&h.topic(), &body).await.unwrap();
    h.mailbox.delete_address(support.id).await.unwrap();

    let again = h.ingest.ingest(&h.topic(), &body).await.unwrap();
    assert_eq!(
        again,
        IngestOutcome::Processed {
            stored: 0,
            duplicates: 1,
            unrouted: 0,
            probes: 0
        }
    );
    // The stored message still downloads its attachment from this object.
    assert!(h.aws.has_object(&h.bucket(), "mail/ses-msg-kept"));
    assert!(!h.aws.calls().iter().any(|c| c == "s3:DeleteObject"));
}

#[tokio::test]
async fn an_accepted_receipt_is_kept_until_its_mail_is_stored() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.address("support", false).await;
    let body = h.deliver("ses-msg-durable", &["support@in.example.com"]);

    let id = h
        .ingest
        .accept(&h.topic(), "sns-1", &body)
        .await
        .unwrap()
        .expect("stored");
    // SNS redelivers the same notification: stored once.
    assert_eq!(
        h.ingest.accept(&h.topic(), "sns-1", &body).await.unwrap(),
        None
    );
    // Fresh receipts are in flight; the sweep leaves them to the worker.
    assert!(h.ingest.unfinished_receipts().await.unwrap().is_empty());

    // The process stopped before the worker ran: once stale, the sweep
    // finds the receipt and processing stores the mail.
    h.db.execute(Statement::from_string(
        sea_orm::DbBackend::Postgres,
        "UPDATE email_inbound_receipts SET updated_at = now() - interval '10 minutes'",
    ))
    .await
    .unwrap();
    assert_eq!(h.ingest.unfinished_receipts().await.unwrap(), vec![id]);
    h.ingest.process_receipt(id).await.unwrap();
    assert_eq!(stored_for(&h, "support@in.example.com").await, 1);
    assert!(email_inbound_receipts::Entity::find_by_id(id)
        .one(h.db.as_ref())
        .await
        .unwrap()
        .is_none());
    // Processing a finished receipt again is a no-op.
    h.ingest.process_receipt(id).await.unwrap();
    assert_eq!(h.jobs.received().len(), 1);
}

#[tokio::test]
async fn a_receipt_that_can_never_be_processed_is_not_retried() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let other_topic = "arn:aws:sns:us-east-1:123456789012:someone-else";
    let body = receipt_json(
        "ses-x",
        &["a@in.example.com"],
        &h.bucket(),
        "mail/x",
        other_topic,
    );
    let id = h
        .ingest
        .accept(other_topic, "sns-x", &body)
        .await
        .unwrap()
        .unwrap();
    assert!(h.ingest.process_receipt(id).await.is_err());
    let receipt = email_inbound_receipts::Entity::find_by_id(id)
        .one(h.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.attempts, 1);
    assert_eq!(receipt.failures, MAX_RECEIPT_ATTEMPTS);
    assert!(receipt.last_error.unwrap().contains("not bound"));
    h.db.execute(Statement::from_string(
        sea_orm::DbBackend::Postgres,
        "UPDATE email_inbound_receipts SET updated_at = now() - interval '10 minutes'",
    ))
    .await
    .unwrap();
    assert!(h.ingest.unfinished_receipts().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_delayed_receipt_never_reaches_an_address_recreated_for_another_project() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let original = h.address("support", false).await;
    let body = h.deliver("ses-msg-delayed", &["support@in.example.com"]);
    // Accepted for the original address; processing is delayed (S3 down).
    let id = h
        .ingest
        .accept(&h.topic(), "sns-delayed", &body)
        .await
        .unwrap()
        .unwrap();

    // Meanwhile the address is removed and created again for another project.
    h.mailbox.delete_address(original.id).await.unwrap();
    let other_project: i32 = h
        .db
        .query_one(Statement::from_string(
            sea_orm::DbBackend::Postgres,
            format!(
                "INSERT INTO projects(name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) \
                 VALUES('Other','','','.','main','dockerfile','other-{}',now(),now()) RETURNING id",
                uuid::Uuid::new_v4().simple()
            ),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();
    let recreated = h
        .mailbox
        .create_address(
            AddressInput {
                inbound_domain_id: h.domain.id,
                project_id: other_project,
                local_part: "support".into(),
                name: None,
                deliver_suspicious: false,
            },
            temps_email::services::DomainAuthority::InstanceAdmin,
        )
        .await
        .unwrap();

    h.ingest.process_receipt(id).await.unwrap();
    assert_eq!(stored_for(&h, "support@in.example.com").await, 0);
    assert!(h.jobs.received().is_empty(), "nothing announced");
    assert!(outbox(&h).await.is_empty(), "no webhook queued");
    let unrouted = email_inbound_unrouted::Entity::find()
        .filter(email_inbound_unrouted::Column::SesMessageId.eq("ses-msg-delayed"))
        .count(h.db.as_ref())
        .await
        .unwrap();
    assert_eq!(unrouted, 1, "logged as unrouted instead");

    // Mail that arrives after the address was created again does reach it.
    let later = h.deliver("ses-msg-later", &["support@in.example.com"]);
    let id = h
        .ingest
        .accept(&h.topic(), "sns-later", &later)
        .await
        .unwrap()
        .unwrap();
    h.ingest.process_receipt(id).await.unwrap();
    let stored = email_inbound_messages::Entity::find()
        .filter(email_inbound_messages::Column::SesMessageId.eq("ses-msg-later"))
        .all(h.db.as_ref())
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].address_id, Some(recreated.id));
    assert_eq!(stored[0].project_id, other_project);
}

/// SNS was late, not Temps: the address was created before the notification
/// came, but well after SES received the mail.
#[tokio::test]
async fn a_late_notification_never_reaches_an_address_created_after_the_mail_came() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.address("support", false).await;
    let time = |at: chrono::DateTime<chrono::Utc>| serde_json::to_string(&at).unwrap();
    let received_at = crate::notification::fixtures::received_at();
    let earlier = |body: &str, minutes: i64| {
        let at = received_at - chrono::Duration::minutes(minutes);
        let changed = body.replace(&time(received_at), &time(at));
        assert_ne!(changed, body);
        changed
    };

    let body = earlier(&h.deliver("ses-late", &["support@in.example.com"]), 30);
    let id = h.ingest.accept(&h.topic(), "sns-late", &body).await;
    let id = id.unwrap().unwrap();
    h.ingest.process_receipt(id).await.unwrap();
    assert_eq!(stored_for(&h, "support@in.example.com").await, 0);
    assert!(outbox(&h).await.is_empty(), "no webhook queued");
    let unrouted = email_inbound_unrouted::Entity::find()
        .count(h.db.as_ref())
        .await
        .unwrap();
    assert_eq!(unrouted, 1, "logged as unrouted instead");

    // A server clock that runs a few minutes ahead must not cost a new
    // address its first mail.
    let body = earlier(&h.deliver("ses-first", &["support@in.example.com"]), 5);
    let id = h.ingest.accept(&h.topic(), "sns-first", &body).await;
    let id = id.unwrap().unwrap();
    h.ingest.process_receipt(id).await.unwrap();
    assert_eq!(stored_for(&h, "support@in.example.com").await, 1);
}

#[tokio::test]
async fn a_database_error_loading_the_provider_is_retried_not_abandoned() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.address("support", false).await;
    let body = h.deliver("ses-msg-db-blip", &["support@in.example.com"]);
    let id = h
        .ingest
        .accept(&h.topic(), "sns-db-blip", &body)
        .await
        .unwrap()
        .unwrap();
    let sql = |q: &str| Statement::from_string(sea_orm::DbBackend::Postgres, q.to_string());

    // The provider lookup fails with a database error, not "no such provider".
    h.db.execute(sql(
        "ALTER TABLE email_providers RENAME TO email_providers_away",
    ))
    .await
    .unwrap();
    let error = h.ingest.process_receipt(id).await.unwrap_err();
    h.db.execute(sql(
        "ALTER TABLE email_providers_away RENAME TO email_providers",
    ))
    .await
    .unwrap();
    assert!(matches!(error, InboundError::Database(_)), "{error}");
    let receipt = email_inbound_receipts::Entity::find_by_id(id)
        .one(h.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.failures, 1, "a transient failure uses one attempt");

    // Once the database answers again, the sweep picks it up and stores it.
    h.db.execute(sql(
        "UPDATE email_inbound_receipts SET updated_at = now() - interval '10 minutes'",
    ))
    .await
    .unwrap();
    assert_eq!(h.ingest.unfinished_receipts().await.unwrap(), vec![id]);
    h.ingest.process_receipt(id).await.unwrap();
    assert_eq!(stored_for(&h, "support@in.example.com").await, 1);
}

#[tokio::test]
async fn a_final_pass_cut_short_by_a_restart_is_picked_up_again() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.address("support", false).await;
    let body = h.deliver("ses-final", &["support@in.example.com"]);
    let id = h
        .ingest
        .accept(&h.topic(), "sns-final", &body)
        .await
        .unwrap()
        .unwrap();
    // Four passes failed; the fifth started and the process stopped
    // before it finished.
    h.db.execute(Statement::from_string(
        sea_orm::DbBackend::Postgres,
        format!(
            "UPDATE email_inbound_receipts SET attempts = {MAX_RECEIPT_ATTEMPTS}, failures = {}, \
             updated_at = now() - interval '10 minutes' WHERE id = {id}",
            MAX_RECEIPT_ATTEMPTS - 1
        ),
    ))
    .await
    .unwrap();
    assert_eq!(h.ingest.unfinished_receipts().await.unwrap(), vec![id]);
    h.ingest.process_receipt(id).await.unwrap();
    assert_eq!(stored_for(&h, "support@in.example.com").await, 1);

    // A receipt whose passes never finish (it takes the process down each
    // time) is still given up on.
    let body = h.deliver("ses-loop", &["support@in.example.com"]);
    let looping = h
        .ingest
        .accept(&h.topic(), "sns-loop", &body)
        .await
        .unwrap()
        .unwrap();
    h.db.execute(Statement::from_string(
        sea_orm::DbBackend::Postgres,
        format!(
            "UPDATE email_inbound_receipts SET attempts = {MAX_RECEIPT_PASSES}, \
             updated_at = now() - interval '10 minutes' WHERE id = {looping}"
        ),
    ))
    .await
    .unwrap();
    assert!(h.ingest.unfinished_receipts().await.unwrap().is_empty());
}

/// Routing compares a receipt's `created_at` with addresses' `created_at`,
/// which this host's clock sets, so acceptance must stamp it from the same
/// clock instead of leaving it to the database's `now()` (a real test
/// database shares the host's clock, so only the statement shows this).
#[tokio::test]
async fn accepting_a_receipt_stamps_it_with_this_hosts_clock() {
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![email_inbound_receipts::Model {
                id: 1,
                topic_arn: "arn:aws:sns:us-east-1:123456789012:t".into(),
                sns_message_id: "sns-1".into(),
                body: "{}".into(),
                attempts: 0,
                failures: 0,
                last_error: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }]])
            .append_exec_results([MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let providers = Arc::new(temps_email::ProviderService::new(
        db.clone(),
        crate::services::test_support::encryption(),
    ));
    let ingest = IngestService::new(
        db.clone(),
        providers,
        Arc::new(FakeFactory(FakeAws::default())),
        Arc::new(RecordingQueue::default()),
    );
    let before = chrono::Utc::now();
    ingest
        .accept("arn:aws:sns:us-east-1:123456789012:t", "sns-1", "{}")
        .await
        .unwrap();
    let after = chrono::Utc::now();
    drop(ingest);

    let log = Arc::try_unwrap(db).ok().unwrap().into_transaction_log();
    let insert = log
        .iter()
        .flat_map(|t| t.statements())
        .find(|s| s.sql.contains("INSERT INTO \"email_inbound_receipts\""))
        .expect("receipt insert");
    assert!(insert.sql.contains("\"created_at\""), "{}", insert.sql);
    let stamped = insert
        .values
        .as_ref()
        .unwrap()
        .0
        .iter()
        .find_map(|v| match v {
            sea_orm::Value::ChronoDateTimeUtc(Some(t)) => Some(**t),
            _ => None,
        })
        .expect("a timestamp value");
    assert!(before <= stamped && stamped <= after, "{stamped}");
}

/// However much the sweep found, the next message that arrives is next.
#[tokio::test]
async fn arriving_mail_goes_ahead_of_missed_messages() {
    let (sender, mut receipts) = mpsc::channel(4);
    let (missed_sender, mut missed) = mpsc::channel(4);
    for id in [1, 2] {
        missed_sender.try_send(id).unwrap();
    }
    let mut next = Vec::new();
    next.push(next_work(&mut receipts, &mut missed).await.unwrap());
    sender.try_send(101).unwrap();
    for _ in 0..2 {
        next.push(next_work(&mut receipts, &mut missed).await.unwrap());
    }
    assert_eq!(next, [Work::Missed(1), Work::Receipt(101), Work::Missed(2)]);

    drop((sender, missed_sender));
    assert_eq!(next_work(&mut receipts, &mut missed).await, None);
}

/// What was given up long ago leaves both queues, and nothing else does.
#[tokio::test]
async fn only_what_was_given_up_long_ago_is_cleaned_up() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let statement = |sql: String| Statement::from_string(sea_orm::DbBackend::Postgres, sql);
    let old = "now() - interval '9 days'";
    h.db.execute(statement(format!(
        "INSERT INTO email_inbound_missed \
             (id, inbound_domain_id, ses_message_id, s3_key, stored_at, failures, updated_at) \
         VALUES (1, {domain}, 'm1', 'mail/m1', now(), 0, {old}), \
             (2, {domain}, 'm2', 'mail/m2', now(), {MAX_RECEIPT_ATTEMPTS}, {old}), \
             (3, {domain}, 'm3', 'mail/m3', now(), {MAX_RECEIPT_ATTEMPTS}, now())",
        domain = h.domain.id
    )))
    .await
    .unwrap();
    h.db.execute(statement(format!(
        "INSERT INTO email_inbound_receipts \
             (id, topic_arn, sns_message_id, body, attempts, failures, created_at, updated_at) \
         VALUES (101, 't', 'sns-1', '{{}}', 0, 0, now(), {old}), \
             (102, 't', 'sns-2', '{{}}', {MAX_RECEIPT_PASSES}, 0, now(), {old})"
    )))
    .await
    .unwrap();

    assert_eq!(h.ingest.unfinished_receipts().await.unwrap(), [101]);
    assert_eq!(h.ingest.unfinished_missed(50).await.unwrap(), [1]);
    let receipts = email_inbound_receipts::Entity::find()
        .count(h.db.as_ref())
        .await;
    assert_eq!(receipts.unwrap(), 1);
    let missed = email_inbound_missed::Entity::find()
        .count(h.db.as_ref())
        .await;
    assert_eq!(missed.unwrap(), 2);
}
