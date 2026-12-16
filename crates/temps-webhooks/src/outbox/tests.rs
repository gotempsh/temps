// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use sea_orm::{ConnectionTrait, Statement};
use temps_test_utils::TestDatabase;

use super::*;

/// Records every attempt and answers from a script per webhook (default:
/// success). Stands in for real endpoints, which the SSRF guard refuses on
/// loopback.
#[derive(Default)]
struct FakeSender {
    sent: Mutex<Vec<(i32, WebhookEvent, Option<i32>)>>,
    outcomes: Mutex<HashMap<i32, VecDeque<bool>>>,
    succeeded: Mutex<Vec<(i32, i32)>>,
    next_delivery: Mutex<i32>,
}

impl FakeSender {
    fn script(&self, webhook_id: i32, outcomes: &[bool]) {
        self.outcomes
            .lock()
            .unwrap()
            .insert(webhook_id, outcomes.iter().copied().collect());
    }

    fn sends_to(&self, webhook_id: i32) -> Vec<(WebhookEvent, Option<i32>)> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _, _)| *id == webhook_id)
            .map(|(_, event, delivery)| (event.clone(), *delivery))
            .collect()
    }
}

#[async_trait]
impl OutboxSender for FakeSender {
    async fn send(
        &self,
        webhook: &webhooks::Model,
        event: &WebhookEvent,
        delivery_id: Option<i32>,
    ) -> Result<SentAttempt, WebhookError> {
        self.sent
            .lock()
            .unwrap()
            .push((webhook.id, event.clone(), delivery_id));
        let success = self
            .outcomes
            .lock()
            .unwrap()
            .get_mut(&webhook.id)
            .and_then(VecDeque::pop_front)
            .unwrap_or(true);
        let delivery_id = delivery_id.unwrap_or_else(|| {
            let mut next = self.next_delivery.lock().unwrap();
            *next += 1;
            *next
        });
        Ok(SentAttempt {
            delivery_id: Some(delivery_id),
            success,
        })
    }

    async fn delivery_succeeded(
        &self,
        webhook_id: i32,
        delivery_id: i32,
    ) -> Result<bool, WebhookError> {
        Ok(self
            .succeeded
            .lock()
            .unwrap()
            .contains(&(webhook_id, delivery_id)))
    }
}

async fn database() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            eprintln!("Docker unavailable, skipping webhook outbox database test: {error:#}");
            None
        }
        Err(error) => panic!("webhook outbox test database setup failed: {error:#}"),
    }
}

async fn project(db: &DatabaseConnection) -> i32 {
    let slug = format!("outbox-{}", uuid::Uuid::new_v4().simple());
    db.query_one(Statement::from_string(
        sea_orm::DbBackend::Postgres,
        format!(
            "INSERT INTO projects(name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) \
             VALUES('Outbox','','','.','main','dockerfile','{slug}',now(),now()) RETURNING id"
        ),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get("", "id")
    .unwrap()
}

async fn webhook(
    db: &DatabaseConnection,
    project_id: i32,
    events: &str,
    created_at: DateTime<Utc>,
) -> webhooks::Model {
    webhooks::ActiveModel {
        project_id: Set(project_id),
        url: Set("https://hooks.example.com/in".into()),
        secret: Set(None),
        events: Set(events.into()),
        enabled: Set(true),
        created_at: Set(created_at),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

fn job(project_id: i32) -> temps_core::EmailReceivedJob {
    temps_core::EmailReceivedJob {
        project_id,
        message_id: uuid::Uuid::new_v4().to_string(),
        inbound_domain_id: 1,
        address_id: Some(1),
        recipient: "support@in.example.com".into(),
        plus_tag: None,
        from_address: "sender@example.org".into(),
        from_name: None,
        to: vec!["support@in.example.com".into()],
        cc: vec![],
        subject: Some("Hello".into()),
        spam_verdict: Some("PASS".into()),
        virus_verdict: Some("PASS".into()),
        spf_verdict: Some("PASS".into()),
        dkim_verdict: Some("PASS".into()),
        dmarc_verdict: Some("PASS".into()),
        attachments: vec![],
        message_path: "/api/email-inbound/messages/x".into(),
        received_at: Utc::now(),
    }
}

async fn event(db: &DatabaseConnection, project_id: i32) -> webhook_outbox::Model {
    webhook_outbox::ActiveModel {
        event_id: Set(uuid::Uuid::new_v4().to_string()),
        event_type: Set("email.received".into()),
        project_id: Set(project_id),
        payload: Set(serde_json::to_value(job(project_id)).unwrap()),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

async fn reload(db: &DatabaseConnection, id: i64) -> webhook_outbox::Model {
    webhook_outbox::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

async fn target(
    db: &DatabaseConnection,
    outbox_id: i64,
    webhook_id: i32,
) -> webhook_outbox_targets::Model {
    webhook_outbox_targets::Entity::find_by_id((outbox_id, webhook_id))
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

/// Make the event due again, as if its backoff had passed.
async fn make_due(db: &DatabaseConnection, id: i64) {
    let mut active = reload(db, id).await.into_active_model();
    active.next_attempt_at = Set(Utc::now() - chrono::Duration::seconds(1));
    active.update(db).await.unwrap();
}

const EMAIL: &str = r#"["email.received"]"#;

#[tokio::test]
async fn each_webhook_is_retried_on_its_own() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let project_id = project(&db).await;
    let earlier = Utc::now() - chrono::Duration::minutes(5);
    let up = webhook(&db, project_id, EMAIL, earlier).await;
    let down = webhook(&db, project_id, EMAIL, earlier).await;
    let other_event = webhook(&db, project_id, r#"["deployment.created"]"#, earlier).await;
    let row = event(&db, project_id).await;

    let sender = Arc::new(FakeSender::default());
    sender.script(down.id, &[false]);
    let dispatcher = OutboxDispatcher::new(db.clone(), sender.clone());

    assert_eq!(dispatcher.dispatch_due().await.unwrap(), 1);
    assert_eq!(sender.sends_to(up.id).len(), 1);
    assert_eq!(sender.sends_to(down.id).len(), 1);
    assert!(sender.sends_to(other_event.id).is_empty());
    assert!(target(&db, row.id, up.id).await.delivered_at.is_some());
    let pending = target(&db, row.id, down.id).await;
    assert!(pending.delivered_at.is_none() && pending.gave_up_at.is_none());
    assert_eq!(pending.attempts, 1);
    let after_first = reload(&db, row.id).await;
    assert!(after_first.settled_at.is_none());
    assert!(
        after_first.next_attempt_at > Utc::now(),
        "backs off before retrying"
    );

    // Not due yet: nothing is sent.
    assert_eq!(dispatcher.dispatch_due().await.unwrap(), 0);

    make_due(&db, row.id).await;
    assert_eq!(dispatcher.dispatch_due().await.unwrap(), 1);
    // The webhook that already has it is not sent it again.
    assert_eq!(sender.sends_to(up.id).len(), 1);
    let retries = sender.sends_to(down.id);
    assert_eq!(retries.len(), 2);
    // The retry is the next attempt of the same delivery, of the same event.
    assert_eq!(retries[1].1, pending.delivery_id);
    assert_eq!(retries[0].0.id, row.event_id);
    assert_eq!(retries[1].0.id, row.event_id);
    assert_eq!(retries[0].0.timestamp, retries[1].0.timestamp);
    assert!(target(&db, row.id, down.id).await.delivered_at.is_some());
    assert!(reload(&db, row.id).await.settled_at.is_some());
}

#[tokio::test]
async fn a_webhook_that_keeps_failing_is_given_up_on() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let project_id = project(&db).await;
    let down = webhook(
        &db,
        project_id,
        EMAIL,
        Utc::now() - chrono::Duration::minutes(5),
    )
    .await;
    let row = event(&db, project_id).await;
    let sender = Arc::new(FakeSender::default());
    sender.script(down.id, &[false; MAX_ATTEMPTS as usize]);
    let dispatcher = OutboxDispatcher::new(db.clone(), sender.clone());

    for _ in 0..MAX_ATTEMPTS {
        make_due(&db, row.id).await;
        assert_eq!(dispatcher.dispatch_due().await.unwrap(), 1);
    }
    assert_eq!(sender.sends_to(down.id).len(), MAX_ATTEMPTS as usize);
    let given_up = target(&db, row.id, down.id).await;
    assert!(given_up.gave_up_at.is_some() && given_up.delivered_at.is_none());
    assert!(reload(&db, row.id).await.settled_at.is_some());

    make_due(&db, row.id).await;
    assert_eq!(
        dispatcher.dispatch_due().await.unwrap(),
        0,
        "settled events are not sent again"
    );
}

#[tokio::test]
async fn a_webhook_added_after_the_event_does_not_receive_it() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let project_id = project(&db).await;
    let row = event(&db, project_id).await;
    let later = webhook(
        &db,
        project_id,
        EMAIL,
        Utc::now() + chrono::Duration::seconds(5),
    )
    .await;
    let sender = Arc::new(FakeSender::default());
    let dispatcher = OutboxDispatcher::new(db.clone(), sender.clone());

    assert_eq!(dispatcher.dispatch_due().await.unwrap(), 1);
    assert!(sender.sends_to(later.id).is_empty());
    assert!(reload(&db, row.id).await.settled_at.is_some());
}

#[tokio::test]
async fn a_claimed_event_waits_for_its_claim_to_lapse() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let project_id = project(&db).await;
    let hook = webhook(
        &db,
        project_id,
        EMAIL,
        Utc::now() - chrono::Duration::minutes(5),
    )
    .await;
    let row = event(&db, project_id).await;
    // Another pass claimed it and has not finished (or the process stopped
    // mid-pass): leave it alone until the claim lapses.
    let mut active = row.clone().into_active_model();
    active.passes = Set(1);
    active.next_attempt_at = Set(Utc::now() + chrono::Duration::seconds(LEASE_SECS));
    active.update(db.as_ref()).await.unwrap();
    let sender = Arc::new(FakeSender::default());
    let dispatcher = OutboxDispatcher::new(db.clone(), sender.clone());

    assert_eq!(dispatcher.dispatch_due().await.unwrap(), 0);
    assert!(sender.sends_to(hook.id).is_empty());

    make_due(&db, row.id).await;
    assert_eq!(dispatcher.dispatch_due().await.unwrap(), 1);
    assert_eq!(sender.sends_to(hook.id).len(), 1);
    assert_eq!(reload(&db, row.id).await.passes, 2);
}

#[tokio::test]
async fn a_retry_from_the_console_counts_as_delivered() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let project_id = project(&db).await;
    let hook = webhook(
        &db,
        project_id,
        EMAIL,
        Utc::now() - chrono::Duration::minutes(5),
    )
    .await;
    let row = event(&db, project_id).await;
    let sender = Arc::new(FakeSender::default());
    sender.script(hook.id, &[false]);
    let dispatcher = OutboxDispatcher::new(db.clone(), sender.clone());
    dispatcher.dispatch_due().await.unwrap();
    let delivery_id = target(&db, row.id, hook.id).await.delivery_id.unwrap();

    sender
        .succeeded
        .lock()
        .unwrap()
        .push((hook.id, delivery_id));
    make_due(&db, row.id).await;
    dispatcher.dispatch_due().await.unwrap();

    assert_eq!(sender.sends_to(hook.id).len(), 1, "not sent a second time");
    assert!(target(&db, row.id, hook.id).await.delivered_at.is_some());
    assert!(reload(&db, row.id).await.settled_at.is_some());
}

#[tokio::test]
async fn a_webhook_disabled_before_its_retry_is_not_sent_it() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let project_id = project(&db).await;
    let hook = webhook(
        &db,
        project_id,
        EMAIL,
        Utc::now() - chrono::Duration::minutes(5),
    )
    .await;
    let row = event(&db, project_id).await;
    let sender = Arc::new(FakeSender::default());
    sender.script(hook.id, &[false]);
    let dispatcher = OutboxDispatcher::new(db.clone(), sender.clone());
    dispatcher.dispatch_due().await.unwrap();

    let mut active = hook.clone().into_active_model();
    active.enabled = Set(false);
    active.update(db.as_ref()).await.unwrap();
    make_due(&db, row.id).await;
    dispatcher.dispatch_due().await.unwrap();

    assert_eq!(sender.sends_to(hook.id).len(), 1);
    assert!(target(&db, row.id, hook.id).await.gave_up_at.is_some());
    assert!(reload(&db, row.id).await.settled_at.is_some());
}

#[tokio::test]
async fn an_event_that_cannot_be_read_is_settled_not_retried() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let project_id = project(&db).await;
    let hook = webhook(
        &db,
        project_id,
        EMAIL,
        Utc::now() - chrono::Duration::minutes(5),
    )
    .await;
    let row = webhook_outbox::ActiveModel {
        event_id: Set(uuid::Uuid::new_v4().to_string()),
        event_type: Set("email.received".into()),
        project_id: Set(project_id),
        payload: Set(serde_json::json!({"not": "a job"})),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let sender = Arc::new(FakeSender::default());
    let dispatcher = OutboxDispatcher::new(db.clone(), sender.clone());

    assert_eq!(dispatcher.dispatch_due().await.unwrap(), 0);
    assert!(sender.sends_to(hook.id).is_empty());
    assert!(reload(&db, row.id).await.settled_at.is_some());
}

#[test]
fn the_event_keeps_its_outbox_id_and_time() {
    let created_at = Utc::now() - chrono::Duration::minutes(3);
    let row = webhook_outbox::Model {
        id: 1,
        event_id: "evt-1".into(),
        event_type: "email.received".into(),
        project_id: 7,
        payload: serde_json::to_value(job(7)).unwrap(),
        passes: 3,
        next_attempt_at: Utc::now(),
        settled_at: None,
        created_at,
    };
    let event = event_for(&row).unwrap();
    assert_eq!(event.id, "evt-1");
    assert_eq!(event.timestamp, created_at);
    assert_eq!(event.event_type, WebhookEventType::EmailReceived);
    assert_eq!(event.project_id, Some(7));

    let unknown = webhook_outbox::Model {
        event_type: "deployment.created".into(),
        ..row
    };
    assert!(matches!(
        event_for(&unknown),
        Err(OutboxError::UnknownEventType { .. })
    ));
}
