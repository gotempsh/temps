// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! AI cost per customer against a migrated PostgreSQL.

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use temps_entities::{ai_usage_logs, revenue_integrations, revenue_subscriptions_state};

use super::service::AiCostService;
use super::types::AiCostQuery;
use crate::persons::db_tests::{create_project, create_visitor, test_db};

async fn usage(
    db: &DatabaseConnection,
    project_id: i32,
    tags: &[&str],
    microcents: i64,
    priced: bool,
) {
    ai_usage_logs::ActiveModel {
        timestamp: Set(Utc::now() - Duration::hours(1)),
        provider: Set("openai".into()),
        model: Set("gpt-test".into()),
        input_tokens: Set(100),
        output_tokens: Set(50),
        cache_read_tokens: Set(0),
        cache_write_tokens: Set(0),
        latency_ms: Set(10),
        estimated_cost_microcents: Set(microcents),
        status: Set(200),
        is_streaming: Set(false),
        is_byok: Set(false),
        tags: Set(tags.iter().map(|t| t.to_string()).collect()),
        project_id: Set(Some(project_id)),
        price_known: Set(Some(priced)),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("usage");
}

fn query() -> AiCostQuery {
    AiCostQuery {
        start: None,
        end: None,
        plan_trait: None,
        plan: None,
        page: None,
        page_size: None,
    }
}

#[tokio::test]
async fn cost_is_attributed_only_to_tagged_known_persons() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "ai-cost").await;
    create_visitor(
        db.as_ref(),
        project_id,
        environment_id,
        "pro-visitor",
        Some("u-pro"),
        Some(serde_json::json!({"plan": "pro", "customer_ref": "cus_ai_1"})),
        1,
    )
    .await;
    create_visitor(
        db.as_ref(),
        project_id,
        environment_id,
        "free-visitor",
        Some("u-free"),
        Some(serde_json::json!({"plan": "free"})),
        1,
    )
    .await;
    // $2 and $0.50 attributed; $1 untagged, $3 for an unknown person, and a
    // request without a known price.
    usage(
        db.as_ref(),
        project_id,
        &["user:u-pro", "env:prod"],
        200_000_000,
        true,
    )
    .await;
    usage(db.as_ref(), project_id, &["user:u-free"], 50_000_000, true).await;
    usage(db.as_ref(), project_id, &["user:u-free"], 0, false).await;
    usage(db.as_ref(), project_id, &[], 100_000_000, true).await;
    usage(db.as_ref(), project_id, &["user:nobody"], 300_000_000, true).await;

    let now = Utc::now();
    let integration = revenue_integrations::ActiveModel {
        project_id: Set(project_id),
        provider: Set("stripe".into()),
        webhook_path_token: Set("token-ai-cost".into()),
        webhook_signing_secret_encrypted: Set("sealed".into()),
        status: Set("active".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("integration");
    revenue_subscriptions_state::ActiveModel {
        project_id: Set(project_id),
        integration_id: Set(integration.id),
        provider: Set("stripe".into()),
        provider_subscription_id: Set("sub_ai".into()),
        customer_ref: Set(Some("cus_ai_1".into())),
        status: Set("active".into()),
        mrr_minor: Set(2_000),
        currency: Set(Some("usd".into())),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("subscription");

    let service = AiCostService::new(db.clone());
    let response = service
        .by_customer(project_id, &query(), Utc::now())
        .await
        .expect("ai cost");
    assert_eq!(response.total, 2);
    assert!((response.attributed_cost_usd - 2.5).abs() < 1e-9);
    assert!((response.unattributed_cost_usd - 4.0).abs() < 1e-9);
    assert_eq!(response.unattributed_requests, 2);
    assert_eq!(response.paying_customers, 1);
    assert_eq!(response.cost_per_paying_customer_usd, Some(2.0));
    let pro = &response.customers[0];
    assert_eq!(
        (pro.user_id.as_str(), pro.plan.as_deref()),
        ("u-pro", Some("pro"))
    );
    assert_eq!(pro.mrr[0].amount_minor, 2_000);
    assert!(pro.cost_share_of_mrr.is_some());
    let free = &response.customers[1];
    assert_eq!((free.requests, free.requests_without_price), (2, 1));
    assert!((free.cost_usd - 0.5).abs() < 1e-9);
    assert_eq!(response.plans[0].plan.as_deref(), Some("pro"));
    assert!(response.not_included[0].contains("Compute"));

    let only_free = service
        .by_customer(
            project_id,
            &AiCostQuery {
                plan: Some("free".into()),
                ..query()
            },
            Utc::now(),
        )
        .await
        .expect("filtered");
    assert_eq!(only_free.customers.len(), 1);
    assert_eq!(only_free.customers[0].user_id, "u-free");

    // A page past the end is empty but still counts the people, filter
    // included.
    let beyond = service
        .by_customer(
            project_id,
            &AiCostQuery {
                plan: Some("free".into()),
                page: Some(3),
                page_size: Some(1),
                ..query()
            },
            Utc::now(),
        )
        .await
        .expect("past the end");
    assert!(beyond.customers.is_empty());
    assert_eq!((beyond.total, beyond.total_pages), (1, 1));

    let error = service
        .by_customer(
            project_id,
            &AiCostQuery {
                plan_trait: Some("plan'; --".into()),
                ..query()
            },
            Utc::now(),
        )
        .await
        .expect_err("bad trait");
    assert!(error.to_string().contains("plan_trait"), "{error}");
}

#[tokio::test]
async fn people_sharing_a_billing_customer_each_see_its_revenue() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "ai-cost-shared").await;
    for (key, user) in [("owner", "u-owner"), ("teammate", "u-teammate")] {
        create_visitor(
            db.as_ref(),
            project_id,
            environment_id,
            key,
            Some(user),
            Some(serde_json::json!({"plan": "team", "customer_ref": "cus_shared"})),
            1,
        )
        .await;
        usage(
            db.as_ref(),
            project_id,
            &[&format!("user:{user}")],
            100_000_000,
            true,
        )
        .await;
    }
    let now = Utc::now();
    let integration = revenue_integrations::ActiveModel {
        project_id: Set(project_id),
        provider: Set("stripe".into()),
        webhook_path_token: Set("token-ai-cost-shared".into()),
        webhook_signing_secret_encrypted: Set("sealed".into()),
        status: Set("active".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("integration");
    revenue_subscriptions_state::ActiveModel {
        project_id: Set(project_id),
        integration_id: Set(integration.id),
        provider: Set("stripe".into()),
        provider_subscription_id: Set("sub_shared".into()),
        customer_ref: Set(Some("cus_shared".into())),
        status: Set("active".into()),
        mrr_minor: Set(5_000),
        currency: Set(Some("usd".into())),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("subscription");

    let response = AiCostService::new(db.clone())
        .by_customer(project_id, &query(), Utc::now())
        .await
        .expect("ai cost");
    assert_eq!(response.customers.len(), 2);
    for customer in &response.customers {
        assert_eq!(
            customer.mrr.first().map(|m| m.amount_minor),
            Some(5_000),
            "{} lost the shared customer's revenue",
            customer.user_id
        );
        assert!(customer.cost_share_of_mrr.is_some(), "{}", customer.user_id);
    }
}

#[tokio::test]
async fn an_unknown_project_has_no_ai_cost_to_report() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, _environment) = create_project(db.as_ref(), "ai-cost-quiet").await;
    let service = AiCostService::new(db.clone());
    let quiet = service
        .by_customer(project_id, &query(), Utc::now())
        .await
        .expect("a project with no AI usage");
    assert_eq!(quiet.total, 0);
    let unknown = project_id + 10_000;
    let error = service
        .by_customer(unknown, &query(), Utc::now())
        .await
        .expect_err("an unknown project");
    assert!(
        matches!(error, crate::error::InsightsError::ProjectNotFound { project_id } if project_id == unknown),
        "{error}"
    );
}
