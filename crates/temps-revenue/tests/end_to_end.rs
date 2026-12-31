// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! End-to-end integration tests for temps-revenue.
//!
//! These tests hit a real (TimescaleDB) database via `TestDatabase`.
//! When Docker is unavailable, each test returns early so CI without
//! Docker still passes (per the project's "skip gracefully at runtime"
//! rule — no `#[ignore]` annotations).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: panicking is how a test fails"
)]
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use http::HeaderMap;
use sea_orm::{
    ConnectionTrait, Database, DatabaseBackend, EntityTrait, Statement, TransactionTrait,
};
use sha2::Sha256;

use temps_core::EncryptionService;
use temps_entities::revenue_customers_state;
use temps_revenue::{
    CreateIntegrationInput, CreateIntegrationOutcome, IngestOutcome, IntegrationView,
    ProviderRegistry, RevenueAnalyticsService, RevenueError, RevenueImportService,
    RevenueIngestionService, RevenueIntegrationService, STATUS_AWAITING_SECRET,
};
use temps_test_utils::TestDatabase;
use tokio::task::JoinHandle;

type HmacSha256 = Hmac<Sha256>;

fn encryption() -> Arc<EncryptionService> {
    Arc::new(
        EncryptionService::new("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
            .unwrap(),
    )
}

async fn try_test_db() -> Option<TestDatabase> {
    // TestDatabase boots a TimescaleDB container; on machines without
    // Docker, we want to skip — not fail.
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(e) => {
            eprintln!(
                "Docker/TimescaleDB unavailable, skipping revenue integration test: {}",
                e
            );
            None
        }
    }
}

/// Insert a minimal `projects` row via raw SQL — enough for the FK from
/// `revenue_integrations.project_id` to be satisfied.
async fn insert_project(conn: &impl ConnectionTrait, id: i32, slug: &str) {
    let stmt = Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        r#"
        INSERT INTO projects (
            id, name, repo_name, repo_owner, directory, main_branch,
            preset, preset_config, deployment_config, created_at, updated_at,
            slug, is_deleted, deleted_at, last_deployment, is_public_repo,
            git_url, git_provider_connection_id, attack_mode,
            enable_preview_environments, source_type
        )
        VALUES (
            $1, $2, 'repo', 'owner', '.', 'main',
            '"nextjs"'::jsonb, NULL, NULL, NOW(), NOW(),
            $3, FALSE, NULL, NULL, TRUE,
            NULL, NULL, FALSE, FALSE, 'git'
        )
        ON CONFLICT (id) DO NOTHING
        "#,
        [id.into(), format!("proj-{}", id).into(), slug.into()],
    );
    conn.execute(stmt).await.expect("insert project");
}

fn make_stripe_webhook(secret: &str, payload: &str) -> (HeaderMap, Bytes) {
    let ts = Utc::now().timestamp();
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{}.{}", ts, payload).as_bytes());
    let sig = hex::encode(mac.finalize().into_bytes());
    let header = format!("t={},v1={}", ts, sig);
    let mut headers = HeaderMap::new();
    headers.insert("stripe-signature", header.parse().unwrap());
    (headers, Bytes::from(payload.to_string()))
}

/// subscription.created with mrr = 2000 (usd), monthly interval
fn stripe_subscription_created_payload(sub_id: &str, customer: &str, amount: i64) -> String {
    format!(
        r#"{{
            "id": "evt_{sub}_created",
            "type": "customer.subscription.created",
            "created": {now},
            "data": {{
                "object": {{
                    "id": "{sub}",
                    "customer": "{cust}",
                    "status": "active",
                    "currency": "usd",
                    "items": {{
                        "data": [
                            {{"price": {{"unit_amount": {amt}, "recurring": {{"interval": "month", "interval_count": 1}}}}, "quantity": 1}}
                        ]
                    }}
                }}
            }}
        }}"#,
        sub = sub_id,
        cust = customer,
        amt = amount,
        now = Utc::now().timestamp(),
    )
}

/// A subscription webhook with an explicit event type, status and
/// `created` time, for ordering tests.
fn stripe_subscription_event_payload(
    event_id: &str,
    event_type: &str,
    sub_id: &str,
    status: &str,
    created: i64,
) -> String {
    format!(
        r#"{{
            "id": "{event_id}",
            "type": "{event_type}",
            "created": {created},
            "data": {{
                "object": {{
                    "id": "{sub_id}",
                    "customer": "cus_order",
                    "status": "{status}",
                    "currency": "usd",
                    "items": {{
                        "data": [
                            {{"price": {{"unit_amount": 2000, "recurring": {{"interval": "month", "interval_count": 1}}}}, "quantity": 1}}
                        ]
                    }}
                }}
            }}
        }}"#
    )
}

/// Providers do not guarantee delivery order. An "active" update that
/// happened before the cancellation but arrives after it must not revive the
/// subscription.
#[tokio::test]
async fn out_of_order_event_does_not_revive_a_canceled_subscription() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    insert_project(conn.as_ref(), 1004, "ordering").await;

    let enc = encryption();
    let integrations = Arc::new(RevenueIntegrationService::new(
        conn.clone(),
        enc.clone(),
        ProviderRegistry::default_registry(),
    ));
    let ingestion = Arc::new(RevenueIngestionService::new(
        conn.clone(),
        integrations.clone(),
        ProviderRegistry::default_registry(),
    ));
    let analytics = RevenueAnalyticsService::new(conn.clone());

    let signing_secret = "whsec_test_secret_ordering_0123456789";
    let integration = integrations
        .create(CreateIntegrationInput {
            project_id: 1004,
            provider: "stripe".into(),
            signing_secret: Some(signing_secret.into()),
        })
        .await
        .expect("create integration")
        .into_integration();

    let now = Utc::now().timestamp();
    let deliveries = [
        stripe_subscription_event_payload(
            "evt_order_created",
            "customer.subscription.created",
            "sub_order",
            "active",
            now - 120,
        ),
        stripe_subscription_event_payload(
            "evt_order_deleted",
            "customer.subscription.deleted",
            "sub_order",
            "canceled",
            now,
        ),
        // Older than the cancellation, delivered last.
        stripe_subscription_event_payload(
            "evt_order_updated",
            "customer.subscription.updated",
            "sub_order",
            "active",
            now - 60,
        ),
    ];
    for payload in deliveries {
        let (headers, body) = make_stripe_webhook(signing_secret, &payload);
        let outcome = ingestion
            .ingest("stripe", &integration.webhook_path_token, headers, body)
            .await
            .expect("ingest");
        assert!(
            matches!(outcome, IngestOutcome::Ingested(1)),
            "every event is still logged, got {outcome:?}"
        );
    }

    let summary = analytics.summary(1004, "usd").await.expect("summary");
    assert_eq!(summary.active_subscriptions, 0);
    assert_eq!(summary.current_mrr_minor, 0);
    assert_eq!(summary.churned_last_30d, 1);
}

/// Webhook of one subscription: event kind, subscription, status, unix time.
type SubscriptionWebhook = (&'static str, &'static str, &'static str, i64);

/// One customer's Stripe integration in a database of its own.
struct ChurnFixture {
    db: TestDatabase,
    ingestion: Arc<RevenueIngestionService>,
    path_token: String,
}

impl ChurnFixture {
    const SIGNING_SECRET: &'static str = "whsec_test_secret_churn_0123456789";

    /// `None` when Docker is unavailable.
    async fn new() -> Option<Self> {
        let db = try_test_db().await?;
        let conn = db.connection_arc();
        insert_project(conn.as_ref(), 1006, "churn").await;

        let integrations = Arc::new(RevenueIntegrationService::new(
            conn.clone(),
            encryption(),
            ProviderRegistry::default_registry(),
        ));
        let ingestion = Arc::new(RevenueIngestionService::new(
            conn,
            integrations.clone(),
            ProviderRegistry::default_registry(),
        ));
        let integration = integrations
            .create(CreateIntegrationInput {
                project_id: 1006,
                provider: "stripe".into(),
                signing_secret: Some(Self::SIGNING_SECRET.into()),
            })
            .await
            .expect("create integration")
            .into_integration();
        Some(Self {
            db,
            ingestion,
            path_token: integration.webhook_path_token,
        })
    }

    /// Start ingesting `webhook`.
    fn deliver(&self, (kind, sub, status, created): SubscriptionWebhook) -> JoinHandle<()> {
        let payload = stripe_subscription_event_payload(
            &format!("evt_{kind}_{sub}"),
            &format!("customer.subscription.{kind}"),
            sub,
            status,
            created,
        );
        let (headers, body) = make_stripe_webhook(Self::SIGNING_SECRET, &payload);
        let (ingestion, token) = (self.ingestion.clone(), self.path_token.clone());
        tokio::spawn(async move {
            let outcome = ingestion.ingest("stripe", &token, headers, body).await;
            assert!(matches!(outcome, Ok(IngestOutcome::Ingested(1))));
        })
    }

    /// The customer's active and churned counts, and the stored churn time
    /// (unix seconds).
    async fn churn(&self) -> (i64, i64, Option<i64>) {
        let conn = self.db.connection_arc();
        let summary = RevenueAnalyticsService::new(conn.clone())
            .summary(1006, "usd")
            .await
            .expect("summary");
        let customers = revenue_customers_state::Entity::find()
            .all(conn.as_ref())
            .await
            .expect("customers");
        assert_eq!(customers.len(), 1);
        (
            summary.active_customers,
            summary.churned_last_30d,
            customers[0].churned_at.map(|at| at.timestamp()),
        )
    }
}

/// The churn after ingesting `webhooks` one by one. `None` when Docker is
/// unavailable.
async fn churn_after(webhooks: &[SubscriptionWebhook]) -> Option<(i64, i64, Option<i64>)> {
    let fixture = ChurnFixture::new().await?;
    for webhook in webhooks {
        fixture.deliver(*webhook).await.expect("ingest");
    }
    Some(fixture.churn().await)
}

#[tokio::test]
async fn a_customer_churns_when_their_last_subscription_is_canceled() {
    let now = Utc::now().timestamp();
    let created_a = ("created", "sub_a", "active", now - 100);
    let created_b = ("created", "sub_b", "active", now - 100);
    let a_canceled = ("deleted", "sub_a", "canceled", now - 60);
    let b_canceled = ("deleted", "sub_b", "canceled", now - 30);
    let churned = (0, 1, Some(now - 30));
    let cases = [
        (vec![a_canceled], (1, 0, None)),
        (vec![a_canceled, b_canceled], churned),
        // Delivered in the wrong order: still dated at the later one.
        (vec![b_canceled, a_canceled], churned),
    ];
    for (cancellations, expected) in cases {
        let webhooks = [vec![created_a, created_b], cancellations].concat();
        let Some(result) = churn_after(&webhooks).await else {
            return;
        };
        assert_eq!(result, expected, "{webhooks:?}");
    }
}

/// Deleting a customer cancels all of their subscriptions at once.
#[tokio::test]
async fn cancellations_in_flight_together_do_not_hide_the_churn() {
    let Some(fixture) = ChurnFixture::new().await else {
        return;
    };
    let now = Utc::now().timestamp();
    for sub in ["sub_a", "sub_b"] {
        let created = ("created", sub, "active", now - 100);
        fixture.deliver(created).await.expect("ingest");
    }

    // The other webhook has canceled sub_b and has yet to commit.
    let conn = fixture.db.connection_arc();
    let other = conn.begin().await.expect("begin");
    for sql in [
        "SELECT id FROM revenue_customers_state FOR UPDATE",
        "UPDATE revenue_subscriptions_state SET status = 'canceled', canceled_at = NOW() \
         WHERE provider_subscription_id = 'sub_b'",
    ] {
        other.execute_unprepared(sql).await.expect("other webhook");
    }
    let delivery = fixture.deliver(("deleted", "sub_a", "canceled", now - 60));
    tokio::time::sleep(Duration::from_secs(1)).await;
    other.commit().await.expect("commit");
    delivery.await.expect("ingest");

    let (active, churned, _) = fixture.churn().await;
    assert_eq!((active, churned), (0, 1));
}

#[tokio::test]
async fn a_customer_with_a_live_subscription_is_not_churned() {
    let now = Utc::now().timestamp();
    let created = ("created", "sub_a", "active", now - 100);
    let canceled = ("deleted", "sub_a", "canceled", now - 60);
    let cases = [
        // Comes back with a new subscription.
        [created, canceled, ("created", "sub_b", "trialing", now)],
        // Keeps another one, whose last payment failed.
        [
            created,
            ("created", "sub_b", "past_due", now - 90),
            canceled,
        ],
        // An update newer than the cancellation was already applied.
        [created, ("updated", "sub_a", "past_due", now), canceled],
    ];
    for webhooks in cases {
        let Some(result) = churn_after(&webhooks).await else {
            return;
        };
        assert_eq!(result, (1, 0, None), "{webhooks:?}");
    }
}

/// Only a cancellation is churn: an unpaid subscription can still recover.
/// The order in which the two subscriptions' webhooks arrive does not matter.
#[tokio::test]
async fn a_customer_with_an_unpaid_subscription_is_not_churned() {
    let now = Utc::now().timestamp();
    let created_a = ("created", "sub_a", "active", now - 100);
    let created_b = ("created", "sub_b", "active", now - 100);
    let a_canceled = ("deleted", "sub_a", "canceled", now - 60);
    let b_unpaid = ("updated", "sub_b", "unpaid", now - 30);
    let b_canceled = ("deleted", "sub_b", "canceled", now);
    let cases = [
        (vec![b_unpaid], (1, 0, None)),
        (vec![a_canceled, b_unpaid], (1, 0, None)),
        (vec![b_unpaid, a_canceled], (1, 0, None)),
        (vec![b_unpaid, a_canceled, b_canceled], (0, 1, Some(now))),
    ];
    for (updates, expected) in cases {
        let webhooks = [vec![created_a, created_b], updates].concat();
        let Some(result) = churn_after(&webhooks).await else {
            return;
        };
        assert_eq!(result, expected, "{webhooks:?}");
    }
}

/// A subscription whose first payment never went through does not keep the
/// customer active.
#[tokio::test]
async fn an_incomplete_subscription_does_not_hide_the_churn() {
    let now = Utc::now().timestamp();
    let created = ("created", "sub_a", "active", now - 100);
    let canceled = ("deleted", "sub_a", "canceled", now - 60);
    let incomplete = ("created", "sub_b", "incomplete", now - 30);
    for webhooks in [
        [created, canceled, incomplete],
        [created, incomplete, canceled],
    ] {
        let Some(result) = churn_after(&webhooks).await else {
            return;
        };
        assert_eq!(result, (0, 1, Some(now - 60)), "{webhooks:?}");
    }
}

/// Churn is dated at the cancellation, not at a later update. A cancellation
/// that arrives after a newer update is not projected; the update's time then
/// stands in for it.
#[tokio::test]
async fn an_update_after_the_cancellation_does_not_hide_the_churn() {
    let now = Utc::now().timestamp();
    let created = ("created", "sub_a", "active", now - 100);
    let canceled = ("deleted", "sub_a", "canceled", now - 60);
    let updated = ("updated", "sub_a", "canceled", now - 30);
    let cases = [
        ([created, canceled, updated], now - 60),
        ([created, updated, canceled], now - 30),
    ];
    for (webhooks, churned_at) in cases {
        let Some(result) = churn_after(&webhooks).await else {
            return;
        };
        assert_eq!(result, (0, 1, Some(churned_at)), "{webhooks:?}");
    }
}

/// `invoice.paid` for `sub_id` with one monthly line of `amount` minor units
/// whose billing period starts at `period_start`.
fn stripe_invoice_paid_payload(
    event_id: &str,
    sub_id: &str,
    amount: i64,
    period_start: i64,
    created: i64,
) -> String {
    let period_end = period_start + 30 * 86_400;
    format!(
        r#"{{
            "id": "{event_id}",
            "type": "invoice.paid",
            "created": {created},
            "data": {{
                "object": {{
                    "id": "in_{event_id}",
                    "customer": "cus_order",
                    "subscription": "{sub_id}",
                    "amount_paid": {amount},
                    "currency": "usd",
                    "lines": {{
                        "data": [
                            {{
                                "amount": {amount},
                                "subscription": "{sub_id}",
                                "period": {{"start": {period_start}, "end": {period_end}}}
                            }}
                        ]
                    }}
                }}
            }}
        }}"#
    )
}

/// An invoice's realized-MRR line is dated at its billing period start,
/// which precedes the subscription event that opened that period. The
/// lifecycle ordering fence must not discard it.
#[tokio::test]
async fn invoice_realized_mrr_is_projected_after_a_later_lifecycle_event() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    insert_project(conn.as_ref(), 1005, "invoice-mrr").await;

    let enc = encryption();
    let integrations = Arc::new(RevenueIntegrationService::new(
        conn.clone(),
        enc.clone(),
        ProviderRegistry::default_registry(),
    ));
    let ingestion = Arc::new(RevenueIngestionService::new(
        conn.clone(),
        integrations.clone(),
        ProviderRegistry::default_registry(),
    ));
    let analytics = RevenueAnalyticsService::new(conn.clone());

    let signing_secret = "whsec_test_secret_invoice_mrr_0123456789";
    let integration = integrations
        .create(CreateIntegrationInput {
            project_id: 1005,
            provider: "stripe".into(),
            signing_secret: Some(signing_secret.into()),
        })
        .await
        .expect("create integration")
        .into_integration();

    let now = Utc::now().timestamp();
    let deliveries = [
        stripe_subscription_event_payload(
            "evt_inv_created",
            "customer.subscription.created",
            "sub_invoice",
            "active",
            now - 60,
        ),
        // Paid now, for a period that started before the subscription event.
        stripe_invoice_paid_payload("evt_inv_paid", "sub_invoice", 3000, now - 3600, now),
    ];
    for payload in deliveries {
        let (headers, body) = make_stripe_webhook(signing_secret, &payload);
        ingestion
            .ingest("stripe", &integration.webhook_path_token, headers, body)
            .await
            .expect("ingest");
    }

    let summary = analytics.summary(1005, "usd").await.expect("summary");
    assert_eq!(summary.active_subscriptions, 1);
    assert_eq!(
        summary.current_mrr_minor, 3000,
        "the invoice's realized MRR replaces the subscription's list price"
    );
}

#[tokio::test]
async fn ingest_then_summary_projects_correctly() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    insert_project(conn.as_ref(), 1001, "acme").await;

    let enc = encryption();
    let integrations = Arc::new(RevenueIntegrationService::new(
        conn.clone(),
        enc.clone(),
        ProviderRegistry::default_registry(),
    ));
    let ingestion = Arc::new(RevenueIngestionService::new(
        conn.clone(),
        integrations.clone(),
        ProviderRegistry::default_registry(),
    ));
    let analytics = RevenueAnalyticsService::new(conn.clone());

    let signing_secret = "whsec_test_secret_0123456789abcdef";
    let integration = integrations
        .create(CreateIntegrationInput {
            project_id: 1001,
            provider: "stripe".into(),
            signing_secret: Some(signing_secret.into()),
        })
        .await
        .expect("create integration")
        .into_integration();

    // Send a subscription.created webhook with a correctly-signed body.
    let payload = stripe_subscription_created_payload("sub_123", "cus_abc", 2000);
    let (headers, body) = make_stripe_webhook(signing_secret, &payload);

    let outcome = ingestion
        .ingest(
            "stripe",
            &integration.webhook_path_token,
            headers.clone(),
            body.clone(),
        )
        .await
        .expect("ingest");

    assert!(
        matches!(outcome, IngestOutcome::Ingested(1)),
        "first call must ingest exactly one event, got {:?}",
        outcome
    );

    // Second call with identical payload must be an idempotent dedupe.
    let outcome2 = ingestion
        .ingest("stripe", &integration.webhook_path_token, headers, body)
        .await
        .expect("ingest dup");
    assert!(
        matches!(outcome2, IngestOutcome::Duplicate),
        "duplicate event must be deduped, got {:?}",
        outcome2
    );

    let summary = analytics.summary(1001, "usd").await.expect("summary");
    assert_eq!(summary.current_mrr_minor, 2000);
    assert_eq!(summary.current_arr_minor, 24000);
    assert_eq!(summary.active_subscriptions, 1);
    assert!(summary.active_customers >= 1);
}

#[tokio::test]
async fn invalid_signature_is_rejected() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    insert_project(conn.as_ref(), 1002, "sigtest").await;

    let integrations = Arc::new(RevenueIntegrationService::new(
        conn.clone(),
        encryption(),
        ProviderRegistry::default_registry(),
    ));
    let ingestion = RevenueIngestionService::new(
        conn.clone(),
        integrations.clone(),
        ProviderRegistry::default_registry(),
    );

    let integration = integrations
        .create(CreateIntegrationInput {
            project_id: 1002,
            provider: "stripe".into(),
            signing_secret: Some("whsec_real_secret".into()),
        })
        .await
        .unwrap()
        .into_integration();

    // Sign with the WRONG secret.
    let payload = stripe_subscription_created_payload("sub_bad", "cus_bad", 500);
    let (headers, body) = make_stripe_webhook("whsec_WRONG_secret", &payload);

    let err = ingestion
        .ingest("stripe", &integration.webhook_path_token, headers, body)
        .await
        .unwrap_err();
    assert!(
        format!("{}", err).contains("Provider error") || format!("{:?}", err).contains("Provider"),
        "expected provider error, got {:?}",
        err
    );
}

#[tokio::test]
async fn tenant_isolation_in_summary() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    insert_project(conn.as_ref(), 2001, "alpha").await;
    insert_project(conn.as_ref(), 2002, "beta").await;

    let integrations = Arc::new(RevenueIntegrationService::new(
        conn.clone(),
        encryption(),
        ProviderRegistry::default_registry(),
    ));
    let ingestion = RevenueIngestionService::new(
        conn.clone(),
        integrations.clone(),
        ProviderRegistry::default_registry(),
    );
    let analytics = RevenueAnalyticsService::new(conn.clone());

    // Project alpha: one $10/mo sub.
    let alpha_secret = "whsec_alpha";
    let alpha = integrations
        .create(CreateIntegrationInput {
            project_id: 2001,
            provider: "stripe".into(),
            signing_secret: Some(alpha_secret.into()),
        })
        .await
        .unwrap()
        .into_integration();
    let payload_a = stripe_subscription_created_payload("sub_alpha", "cus_alpha", 1000);
    let (headers_a, body_a) = make_stripe_webhook(alpha_secret, &payload_a);
    ingestion
        .ingest("stripe", &alpha.webhook_path_token, headers_a, body_a)
        .await
        .unwrap();

    // Project beta: one $50/mo sub.
    let beta_secret = "whsec_beta";
    let beta = integrations
        .create(CreateIntegrationInput {
            project_id: 2002,
            provider: "stripe".into(),
            signing_secret: Some(beta_secret.into()),
        })
        .await
        .unwrap()
        .into_integration();
    let payload_b = stripe_subscription_created_payload("sub_beta", "cus_beta", 5000);
    let (hb, bb) = make_stripe_webhook(beta_secret, &payload_b);
    ingestion
        .ingest("stripe", &beta.webhook_path_token, hb, bb)
        .await
        .unwrap();

    // Each project must see ONLY its own revenue.
    let a = analytics.summary(2001, "usd").await.unwrap();
    let b = analytics.summary(2002, "usd").await.unwrap();

    assert_eq!(
        a.current_mrr_minor, 1000,
        "alpha leaked another tenant's data"
    );
    assert_eq!(
        b.current_mrr_minor, 5000,
        "beta leaked another tenant's data"
    );
}

#[tokio::test]
async fn provider_mismatch_in_url_path() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    insert_project(conn.as_ref(), 3001, "mismatch").await;

    let integrations = Arc::new(RevenueIntegrationService::new(
        conn.clone(),
        encryption(),
        ProviderRegistry::default_registry(),
    ));
    let ingestion = RevenueIngestionService::new(
        conn.clone(),
        integrations.clone(),
        ProviderRegistry::default_registry(),
    );

    let integration = integrations
        .create(CreateIntegrationInput {
            project_id: 3001,
            provider: "stripe".into(),
            signing_secret: Some("whsec_x".into()),
        })
        .await
        .unwrap()
        .into_integration();

    // URL claims "paddle" but the integration was created as "stripe".
    let err = ingestion
        .ingest(
            "paddle",
            &integration.webhook_path_token,
            HeaderMap::new(),
            Bytes::new(),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{:?}", err).contains("ProviderMismatch"),
        "expected ProviderMismatch, got {:?}",
        err
    );
}

async fn count_rows(conn: &impl ConnectionTrait, table: &str, project_id: i32) -> i64 {
    conn.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        format!("SELECT COUNT(*) AS n FROM {table} WHERE project_id = $1"),
        [project_id.into()],
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get("", "n")
    .expect("n")
}

/// The whole two-step setup: the URL first, the secret later. Nothing sent
/// before the secret is accepted, whatever it is signed with.
#[tokio::test]
async fn an_integration_without_a_secret_refuses_everything_until_it_has_one() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    insert_project(conn.as_ref(), 4001, "two-step").await;

    let integrations = Arc::new(RevenueIntegrationService::new(
        conn.clone(),
        encryption(),
        ProviderRegistry::default_registry(),
    ));
    let ingestion = RevenueIngestionService::new(
        conn.clone(),
        integrations.clone(),
        ProviderRegistry::default_registry(),
    );
    let input = |signing_secret: Option<&str>| CreateIntegrationInput {
        project_id: 4001,
        provider: "stripe".into(),
        signing_secret: signing_secret.map(Into::into),
    };

    let created = integrations.create(input(None)).await.expect("create");
    assert!(matches!(created, CreateIntegrationOutcome::Created(_)));
    let integration = created.into_integration();

    // Closing half-way and starting again finds the same integration and URL.
    let resumed = integrations.create(input(None)).await.expect("resume");
    assert!(
        matches!(&resumed, CreateIntegrationOutcome::Resumed(m)
            if m.id == integration.id && m.webhook_path_token == integration.webhook_path_token),
        "got {resumed:?}"
    );

    let signing_secret = "whsec_test_secret_two_step_0123456789";
    let payload = stripe_subscription_created_payload("sub_two_step", "cus_two_step", 2000);
    for key in ["", " ", signing_secret] {
        let (headers, body) = make_stripe_webhook(key, &payload);
        let err = ingestion
            .ingest("stripe", &integration.webhook_path_token, headers, body)
            .await
            .unwrap_err();
        assert!(
            matches!(err, RevenueError::SigningSecretMissing { .. }),
            "key {key:?}: got {err:?}"
        );
    }
    for table in [
        "revenue_events",
        "revenue_customers_state",
        "revenue_subscriptions_state",
    ] {
        assert_eq!(count_rows(conn.as_ref(), table, 4001).await, 0, "{table}");
    }
    let still_waiting = integrations.get(4001, integration.id).await.expect("get");
    assert_eq!(still_waiting.status, "pending");
    assert!(still_waiting.last_event_at.is_none());
    assert_eq!(
        IntegrationView::from(&still_waiting).status,
        STATUS_AWAITING_SECRET
    );

    // Rotating the URL and configuring filters while waiting both keep it
    // waiting, and the old URL stops existing.
    let rotated = integrations
        .rotate_path_token(4001, integration.id)
        .await
        .expect("rotate");
    let configured = integrations
        .update_config(4001, integration.id, None)
        .await
        .expect("config");
    assert!(!IntegrationView::from(&configured).has_secret);
    let (headers, body) = make_stripe_webhook("", &payload);
    assert!(matches!(
        ingestion
            .ingest("stripe", &integration.webhook_path_token, headers, body)
            .await
            .unwrap_err(),
        RevenueError::IntegrationNotFoundByToken
    ));

    // Importing history needs no webhook, so it works while waiting, and
    // does not make the integration look connected.
    let import = RevenueImportService::new(conn.clone(), integrations.clone());
    import
        .import_subscriptions_csv(
            4001,
            integration.id,
            b"id,customer,status,currency,plan.amount,plan.interval\nsub_csv,cus_csv,active,usd,1000,month\n",
        )
        .await
        .expect("import");
    let after_import = integrations.get(4001, integration.id).await.expect("get");
    assert_eq!(
        IntegrationView::from(&after_import).status,
        STATUS_AWAITING_SECRET
    );

    // The secret, pasted with a stray newline.
    let update = integrations
        .update_signing_secret(4001, integration.id, &format!(" {signing_secret}\n"))
        .await
        .expect("set secret");
    assert!(update.was_awaiting_secret);
    assert_eq!(IntegrationView::from(&update.integration).status, "pending");

    // The provider retries what was refused: now it is recorded.
    let (headers, body) = make_stripe_webhook(signing_secret, &payload);
    let outcome = ingestion
        .ingest("stripe", &rotated.webhook_path_token, headers, body)
        .await
        .expect("ingest");
    assert_eq!(outcome, IngestOutcome::Ingested(1));
    assert_eq!(
        integrations
            .get(4001, integration.id)
            .await
            .expect("get")
            .status,
        "active"
    );
    // A signature made with the empty key is now simply a wrong one.
    let (headers, body) = make_stripe_webhook("", &payload);
    assert!(matches!(
        ingestion
            .ingest("stripe", &rotated.webhook_path_token, headers, body)
            .await
            .unwrap_err(),
        RevenueError::Provider { .. }
    ));
    // And a create without a secret no longer resumes anything.
    assert!(matches!(
        integrations.create(input(None)).await.unwrap_err(),
        RevenueError::DuplicateIntegration { .. }
    ));
}

/// A create that passes its own check and then meets another create's row in
/// the partial unique index. The rival's insert stays uncommitted until ours is
/// blocked on it, so the order is fixed instead of left to the scheduler.
#[tokio::test]
async fn a_create_that_loses_the_insert_race_answers_like_the_row_was_there() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    let integrations = Arc::new(RevenueIntegrationService::new(
        conn.clone(),
        encryption(),
        ProviderRegistry::default_registry(),
    ));
    // Its own connection: the test pool may hold only one.
    let rival = Database::connect(test_db.database_url.as_str())
        .await
        .expect("rival connection");

    for (project_id, secret) in [(4003, None), (4004, Some("whsec_loser"))] {
        insert_project(conn.as_ref(), project_id, &format!("race-{project_id}")).await;
        let txn = rival.begin().await.expect("begin");
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO revenue_integrations \
             (project_id, provider, webhook_path_token, webhook_signing_secret_encrypted, status) \
             VALUES ($1, 'stripe', $2, '', 'pending')",
            [project_id.into(), format!("rival-{project_id}").into()],
        ))
        .await
        .expect("rival insert");

        let service = integrations.clone();
        let create = tokio::spawn(async move {
            service
                .create(CreateIntegrationInput {
                    project_id,
                    provider: "stripe".into(),
                    signing_secret: secret.map(Into::into),
                })
                .await
        });
        let blocked = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                let waiting = txn
                    .query_one(Statement::from_string(
                        DatabaseBackend::Postgres,
                        "SELECT 1 FROM pg_locks WHERE NOT granted \
                         AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
                    ))
                    .await
                    .expect("read locks");
                if waiting.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(blocked.is_ok(), "create never reached the unique index");
        txn.commit().await.expect("commit rival");

        let outcome = create.await.expect("join");
        match secret {
            None => assert!(
                matches!(&outcome, Ok(CreateIntegrationOutcome::Resumed(row))
                    if row.webhook_path_token == format!("rival-{project_id}")),
                "{outcome:?}"
            ),
            Some(_) => assert!(
                matches!(outcome, Err(RevenueError::IntegrationAwaitingSecret { .. })),
                "{outcome:?}"
            ),
        }
        assert_eq!(
            count_rows(conn.as_ref(), "revenue_integrations", project_id).await,
            1
        );
    }
}

/// The winner of the insert race can be gone before the loser looks for it.
/// A trigger refuses the first insert the way the index would.
#[tokio::test]
async fn a_create_whose_rival_is_already_gone_inserts() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    insert_project(conn.as_ref(), 4005, "vanished-rival").await;
    conn.execute_unprepared(
        "CREATE SEQUENCE revenue_test_inserts;
         CREATE FUNCTION revenue_test_refuse_first() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.project_id = 4005 AND nextval('revenue_test_inserts') = 1 THEN
             RAISE unique_violation;
           END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER revenue_test_refuse_first BEFORE INSERT ON revenue_integrations
         FOR EACH ROW EXECUTE FUNCTION revenue_test_refuse_first();",
    )
    .await
    .expect("trigger");

    let outcome = RevenueIntegrationService::new(
        conn.clone(),
        encryption(),
        ProviderRegistry::default_registry(),
    )
    .create(CreateIntegrationInput {
        project_id: 4005,
        provider: "stripe".into(),
        signing_secret: None,
    })
    .await;
    assert!(
        matches!(outcome, Ok(CreateIntegrationOutcome::Created(_))),
        "{outcome:?}"
    );
}

/// Two first secrets at once: the one that writes second replaced a secret and
/// must not be reported as the first.
#[tokio::test]
async fn only_one_of_two_concurrent_secrets_is_the_first() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    insert_project(conn.as_ref(), 4006, "two-secrets").await;
    // One connection per update, so neither waits for the other's.
    let mut services = Vec::new();
    for _ in 0..2 {
        services.push(RevenueIntegrationService::new(
            Arc::new(
                Database::connect(test_db.database_url.as_str())
                    .await
                    .expect("connection"),
            ),
            encryption(),
            ProviderRegistry::default_registry(),
        ));
    }
    let id = services[0]
        .create(CreateIntegrationInput {
            project_id: 4006,
            provider: "stripe".into(),
            signing_secret: None,
        })
        .await
        .expect("create")
        .into_integration()
        .id;

    // Hold the row until both updates are waiting for it.
    let holder = Database::connect(test_db.database_url.as_str())
        .await
        .expect("holder connection");
    let txn = holder.begin().await.expect("begin");
    txn.execute_unprepared(&format!(
        "SELECT 1 FROM revenue_integrations WHERE id = {id} FOR UPDATE"
    ))
    .await
    .expect("lock row");
    let updates: Vec<_> = services
        .into_iter()
        .enumerate()
        .map(|(n, service)| {
            tokio::spawn(async move {
                service
                    .update_signing_secret(4006, id, &format!("whsec_{n}"))
                    .await
            })
        })
        .collect();
    let waiting = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let row = conn
                .query_one(Statement::from_string(
                    DatabaseBackend::Postgres,
                    "SELECT COUNT(*) AS n FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock' \
                     AND query LIKE '%revenue_integrations%'",
                ))
                .await
                .expect("read activity")
                .expect("row");
            if row.try_get::<i64>("", "n").expect("n") >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(waiting.is_ok(), "the updates never met at the row");
    txn.commit().await.expect("release row");

    let mut first = Vec::new();
    for update in updates {
        first.push(
            update
                .await
                .expect("join")
                .expect("update")
                .was_awaiting_secret,
        );
    }
    first.sort_unstable();
    assert_eq!(first, [false, true]);
}

/// Two creates at once: the partial unique index lets one insert through, and
/// the other answers with the same integration instead of a database error.
#[tokio::test]
async fn concurrent_creates_without_a_secret_end_with_one_integration() {
    let Some(test_db) = try_test_db().await else {
        return;
    };
    let conn = test_db.connection_arc();
    insert_project(conn.as_ref(), 4002, "concurrent").await;
    let integrations = Arc::new(RevenueIntegrationService::new(
        conn.clone(),
        encryption(),
        ProviderRegistry::default_registry(),
    ));
    let create = || {
        integrations.create(CreateIntegrationInput {
            project_id: 4002,
            provider: "stripe".into(),
            signing_secret: None,
        })
    };
    let (a, b, c, d) = tokio::join!(create(), create(), create(), create());
    let ids: Vec<i32> = [a, b, c, d]
        .into_iter()
        .map(|outcome| outcome.expect("create").into_integration().id)
        .collect();
    assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
    assert_eq!(
        count_rows(conn.as_ref(), "revenue_integrations", 4002).await,
        1
    );

    // Deleting while waiting leaves a clean start.
    integrations.delete(4002, ids[0]).await.expect("delete");
    assert!(matches!(
        integrations
            .update_signing_secret(4002, ids[0], "whsec_late")
            .await
            .unwrap_err(),
        RevenueError::IntegrationNotFound { .. }
    ));
    assert!(matches!(
        create().await.expect("create again"),
        CreateIntegrationOutcome::Created(_)
    ));
}
