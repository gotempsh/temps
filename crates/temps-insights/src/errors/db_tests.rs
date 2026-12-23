// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Error impact and page speed against a migrated PostgreSQL.

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use temps_analytics_funnels::goals::{AnalyticsGoalInput, AnalyticsGoalKind, AnalyticsGoalService};
use temps_entities::{
    error_events, error_groups, events, ip_geolocations, performance_metrics,
    project_analytics_settings, revenue_integrations, revenue_subscriptions_state,
};

use super::service::ErrorImpactService;
use super::types::{ErrorImpactQuery, PageSpeedQuery};
use crate::persons::db_tests::{create_project, create_visitor, test_db};

async fn group(db: &DatabaseConnection, project_id: i32, title: &str) -> i32 {
    let now = Utc::now();
    error_groups::ActiveModel {
        title: Set(title.into()),
        error_type: Set("Error".into()),
        first_seen: Set(now - Duration::days(1)),
        last_seen: Set(now),
        total_count: Set(1),
        status: Set("unresolved".into()),
        ignore_user_count: Set(0),
        ignore_forever: Set(false),
        resolved_in_next_release: Set(false),
        issue_type: Set("error".into()),
        project_id: Set(project_id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("error group")
    .id
}

async fn error_event(db: &DatabaseConnection, project_id: i32, group: i32, visitor: Option<i32>) {
    let now = Utc::now();
    error_events::ActiveModel {
        error_group_id: Set(group),
        project_id: Set(project_id),
        visitor_id: Set(visitor),
        fingerprint_hash: Set(format!("fp-{group}")),
        source: Set(Some("custom".into())),
        timestamp: Set(now - Duration::hours(2)),
        exception_type: Set("Error".into()),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("error event");
}

async fn event(
    db: &DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    visitor: i32,
    name: &str,
    props: Option<serde_json::Value>,
    minutes_ago: i64,
) {
    events::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(Some(environment_id)),
        session_id: Set(Some(format!("s-{visitor}"))),
        visitor_id: Set(Some(visitor)),
        event_type: Set("custom".into()),
        event_name: Set(Some(name.into())),
        pathname: Set("/".into()),
        page_path: Set("/".into()),
        hostname: Set("site.example".into()),
        href: Set("https://site.example/".into()),
        timestamp: Set(Utc::now() - Duration::minutes(minutes_ago)),
        props: Set(props),
        is_crawler: Set(false),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("event");
}

async fn goal(goals: &AnalyticsGoalService, project_id: i32, name: &str, revenue: bool) -> i32 {
    goals
        .create(
            project_id,
            AnalyticsGoalInput {
                name: name.into(),
                kind: AnalyticsGoalKind::Event,
                event_name: Some(name.to_lowercase()),
                event_filter: vec![],
                page_path: None,
                revenue_property: revenue.then(|| "amount".into()),
                revenue_currency: revenue.then(|| "EUR".into()),
            },
        )
        .await
        .expect("goal")
        .id
}

#[tokio::test]
async fn errors_are_ranked_by_the_paying_customers_they_reach() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "error-impact").await;
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    goal(&goals, project_id, "Purchase", true).await;

    // A loud error hits three anonymous visitors; a quiet one hits one
    // paying customer. The customer ranks first.
    let loud = group(db.as_ref(), project_id, "Loud: image failed to load").await;
    let quiet = group(db.as_ref(), project_id, "Quiet: checkout total is NaN").await;
    for index in 0..3 {
        let visitor = create_visitor(
            db.as_ref(),
            project_id,
            environment_id,
            &format!("anon-{index}"),
            None,
            None,
            1,
        )
        .await;
        error_event(db.as_ref(), project_id, loud, Some(visitor)).await;
        error_event(db.as_ref(), project_id, loud, Some(visitor)).await;
    }
    let customer = create_visitor(
        db.as_ref(),
        project_id,
        environment_id,
        "paying",
        Some("user-1"),
        Some(serde_json::json!({"customer_ref": "cus_test_1"})),
        1,
    )
    .await;
    error_event(db.as_ref(), project_id, quiet, Some(customer)).await;
    error_event(db.as_ref(), project_id, quiet, None).await;
    event(
        db.as_ref(),
        project_id,
        environment_id,
        customer,
        "purchase",
        Some(serde_json::json!({"amount": "49.5"})),
        30,
    )
    .await;

    let now = Utc::now();
    let integration = revenue_integrations::ActiveModel {
        project_id: Set(project_id),
        provider: Set("stripe".into()),
        webhook_path_token: Set("token-error-impact".into()),
        webhook_signing_secret_encrypted: Set("sealed".into()),
        status: Set("active".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("integration");
    for (subscription, status, mrr) in [("sub_a", "active", 2_000), ("sub_b", "canceled", 9_000)] {
        revenue_subscriptions_state::ActiveModel {
            project_id: Set(project_id),
            integration_id: Set(integration.id),
            provider: Set("stripe".into()),
            provider_subscription_id: Set(subscription.into()),
            customer_ref: Set(Some("cus_test_1".into())),
            status: Set(status.into()),
            mrr_minor: Set(mrr),
            currency: Set(Some("eur".into())),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("subscription");
    }

    let service = ErrorImpactService::new(db.clone(), goals.clone());
    let query = ErrorImpactQuery {
        start: None,
        end: None,
        environment_id: None,
        page: None,
        page_size: None,
    };
    let response = service
        .rank_errors(project_id, &query, Utc::now())
        .await
        .expect("error impact");
    assert_eq!(response.total, 2);
    assert_eq!(response.events_without_visitor, 1);
    let first = &response.error_groups[0];
    assert_eq!(first.error_group_id, quiet);
    assert_eq!(
        (
            first.events,
            first.visitors,
            first.persons,
            first.paying_customers
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(first.mrr_at_risk.len(), 1);
    assert_eq!(
        (
            first.mrr_at_risk[0].currency.as_str(),
            first.mrr_at_risk[0].amount_minor
        ),
        ("EUR", 2_000)
    );
    assert_eq!(first.goal_revenue[0].currency, "EUR");
    assert!((first.goal_revenue[0].amount - 49.5).abs() < 1e-9);
    let second = &response.error_groups[1];
    assert_eq!(second.error_group_id, loud);
    assert_eq!(
        (
            second.events,
            second.visitors,
            second.persons,
            second.paying_customers
        ),
        (6, 3, 0, 0)
    );
    assert!(second.mrr_at_risk.is_empty() && second.goal_revenue.is_empty());

    // Pages past the end are empty but keep the total.
    let page = service
        .rank_errors(
            project_id,
            &ErrorImpactQuery {
                page: Some(2),
                page_size: Some(2),
                ..query
            },
            Utc::now(),
        )
        .await
        .expect("second page");
    assert!(page.error_groups.is_empty());
    assert_eq!((page.total, page.total_pages), (2, 1));
}

#[tokio::test]
async fn slow_loads_are_compared_with_fast_ones_on_the_goal() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "page-speed").await;
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let service = ErrorImpactService::new(db.clone(), goals.clone());
    let query = PageSpeedQuery {
        goal_id: None,
        start: None,
        end: None,
        limit: None,
    };
    let error = service
        .page_speed(project_id, &query, Utc::now())
        .await
        .expect_err("no goals");
    assert!(error.to_string().contains("no conversion goals"), "{error}");

    let signup = goal(&goals, project_id, "Signup", false).await;
    // Fast visitors on /pricing all sign up after the load; slow ones never
    // do. One fast visitor signed up before the load, which does not count.
    for index in 0..4 {
        let fast = index < 2;
        let visitor = create_visitor(
            db.as_ref(),
            project_id,
            environment_id,
            &format!("speed-{index}"),
            None,
            None,
            1,
        )
        .await;
        for lcp in [1_200.0, if fast { 1_900.0 } else { 4_100.0 }] {
            performance_metrics::ActiveModel {
                project_id: Set(project_id),
                environment_id: Set(Some(environment_id)),
                lcp: Set(Some(lcp)),
                recorded_at: Set(Utc::now() - Duration::minutes(60)),
                visitor_id: Set(Some(visitor)),
                is_crawler: Set(false),
                pathname: Set(Some("/pricing".into())),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("web vitals");
        }
        if fast {
            let minutes_ago = if index == 0 { 30 } else { 90 };
            event(
                db.as_ref(),
                project_id,
                environment_id,
                visitor,
                "signup",
                None,
                minutes_ago,
            )
            .await;
        }
    }

    let response = service
        .page_speed(project_id, &query, Utc::now())
        .await
        .expect("page speed");
    assert_eq!(response.goal_id, signup);
    let page = &response.pages[0];
    assert_eq!(page.pathname, "/pricing");
    assert_eq!(
        (page.visitors, page.fast_visitors, page.slow_visitors),
        (4, 2, 2)
    );
    assert_eq!(page.fast_conversion_rate, Some(0.5));
    assert_eq!(page.slow_conversion_rate, Some(0.0));
    assert_eq!(page.verdict, "not_enough_data");

    let error = service
        .page_speed(
            project_id,
            &PageSpeedQuery {
                goal_id: Some(signup + 1_000),
                ..query
            },
            Utc::now(),
        )
        .await
        .expect_err("foreign goal");
    assert!(error.to_string().contains("Goal"), "{error}");
}

/// A goal event from a hosting network is excluded at ingest, so its page load
/// must not count either: the visitor would look like one who never converts.
#[tokio::test]
async fn loads_from_excluded_hosting_networks_do_not_lower_the_conversion_rate() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "hosting-speed").await;
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let service = ErrorImpactService::new(db.clone(), goals.clone());
    goal(&goals, project_id, "Signup", false).await;
    let query = PageSpeedQuery {
        goal_id: None,
        start: None,
        end: None,
        limit: None,
    };

    // One visitor at home, one on a hosting network. Both loaded the page
    // fast and signed up; ingest flagged the second one's event.
    for (key, address, hosting) in [
        ("home", "192.0.2.10", false),
        ("hosted", "198.51.100.10", true),
    ] {
        let ip = ip_geolocations::ActiveModel {
            ip_address: Set(address.into()),
            country: Set("Example".into()),
            is_eu: Set(false),
            is_hosting_provider: Set(Some(hosting)),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("ip");
        let visitor =
            create_visitor(db.as_ref(), project_id, environment_id, key, None, None, 1).await;
        performance_metrics::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(Some(environment_id)),
            lcp: Set(Some(1_200.0)),
            recorded_at: Set(Utc::now() - Duration::minutes(60)),
            visitor_id: Set(Some(visitor)),
            ip_address_id: Set(Some(ip.id)),
            is_crawler: Set(false),
            pathname: Set(Some("/pricing".into())),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("web vitals");
        events::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(Some(environment_id)),
            session_id: Set(Some(format!("s-{visitor}"))),
            visitor_id: Set(Some(visitor)),
            event_type: Set("custom".into()),
            event_name: Set(Some("signup".into())),
            pathname: Set("/".into()),
            page_path: Set("/".into()),
            hostname: Set("site.example".into()),
            href: Set("https://site.example/".into()),
            timestamp: Set(Utc::now() - Duration::minutes(30)),
            is_crawler: Set(hosting),
            crawler_name: Set(hosting
                .then(|| temps_analytics_events::services::DATACENTER_CRAWLER_NAME.to_string())),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("event");
    }

    let response = service
        .page_speed(project_id, &query, Utc::now())
        .await
        .expect("page speed");
    let page = &response.pages[0];
    assert_eq!((page.visitors, page.fast_visitors), (1, 1));
    assert_eq!(page.fast_conversion_rate, Some(1.0));

    // A project that counts datacenter traffic sees those loads, as it does
    // in the Speed reports.
    project_analytics_settings::ActiveModel {
        project_id: Set(project_id),
        exclude_datacenter_traffic: Set(false),
        exclude_spam_referrers: Set(true),
        accept_browser_identify: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("settings");
    let response = service
        .page_speed(project_id, &query, Utc::now())
        .await
        .expect("page speed with datacenter traffic");
    assert_eq!(response.pages[0].visitors, 2);
}

#[tokio::test]
async fn an_unknown_project_is_not_found_while_a_quiet_one_is_empty() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, _environment) = create_project(db.as_ref(), "errors-quiet").await;
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let service = ErrorImpactService::new(db.clone(), goals);
    let query = ErrorImpactQuery {
        start: None,
        end: None,
        environment_id: None,
        page: None,
        page_size: None,
    };
    let quiet = service
        .rank_errors(project_id, &query, Utc::now())
        .await
        .expect("a project with no errors");
    assert!(quiet.error_groups.is_empty());
    let unknown = project_id + 10_000;
    let error = service
        .rank_errors(unknown, &query, Utc::now())
        .await
        .expect_err("an unknown project");
    assert!(
        matches!(error, crate::error::InsightsError::ProjectNotFound { project_id } if project_id == unknown),
        "{error}"
    );
}
