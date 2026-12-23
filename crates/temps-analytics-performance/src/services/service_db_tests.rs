// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Speed ingest against a migrated PostgreSQL: which session and visitor a
//! sample links to, and the visitor row it creates.

use std::sync::Arc;

use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    Set,
};
use temps_analytics_events::{VisitorBudget, VisitorCreationCap};
use temps_entities::{
    analytics_identity_mode::AnalyticsIdentityMode, ip_geolocations, performance_metrics, projects,
    request_sessions, visitor,
};
use temps_test_utils::TestDatabase;

use super::{PerformanceService, RecordPerformanceMetricsConfig, UpdatePerformanceMetricsConfig};

async fn test_db() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(e) => {
            println!("Database not available, skipping test: {e}");
            None
        }
    }
}

async fn project(db: &DatabaseConnection, slug: &str) -> i32 {
    projects::ActiveModel {
        analytics_identity_mode: Set(AnalyticsIdentityMode::Persistent),
        name: Set(slug.to_string()),
        repo_name: Set(slug.to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        slug: Set(slug.to_string()),
        source_type: Set(temps_entities::source_type::SourceType::Git),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("project")
    .id
}

async fn visitor_row(db: &DatabaseConnection, project_id: i32, key: &str) -> i32 {
    let now = chrono::Utc::now();
    visitor::ActiveModel {
        visitor_id: Set(key.to_string()),
        project_id: Set(project_id),
        first_seen: Set(now),
        last_seen: Set(now),
        is_crawler: Set(false),
        has_activity: Set(true),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("visitor")
    .id
}

async fn session_row(db: &DatabaseConnection, session_id: &str, visitor: Option<i32>) -> i32 {
    let now = chrono::Utc::now();
    request_sessions::ActiveModel {
        session_id: Set(session_id.to_string()),
        started_at: Set(now),
        last_accessed_at: Set(now),
        data: Set("{}".to_string()),
        visitor_id: Set(visitor),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("session")
    .id
}

fn sample(
    project_id: i32,
    session_id: Option<&str>,
    visitor_id: Option<&str>,
    pathname: &str,
) -> RecordPerformanceMetricsConfig {
    RecordPerformanceMetricsConfig {
        project_id,
        environment_id: None,
        deployment_id: None,
        session_id: session_id.map(str::to_string),
        visitor_id: visitor_id.map(str::to_string),
        ip_address_id: None,
        ttfb: Some(120.0),
        lcp: Some(900.0),
        fid: None,
        fcp: None,
        cls: None,
        inp: None,
        pathname: Some(pathname.to_string()),
        query: None,
        host: None,
        user_agent: None,
        screen_width: None,
        screen_height: None,
        viewport_width: None,
        viewport_height: None,
        language: None,
        excluded: false,
        referrer_checked: true,
        datacenter_excluded: false,
        visitor_budget: VisitorBudget::Client,
    }
}

async fn stored(
    db: &DatabaseConnection,
    project_id: i32,
    pathname: &str,
) -> performance_metrics::Model {
    performance_metrics::Entity::find()
        .filter(performance_metrics::Column::ProjectId.eq(project_id))
        .filter(performance_metrics::Column::Pathname.eq(pathname))
        .one(db)
        .await
        .expect("query")
        .unwrap_or_else(|| panic!("a sample of project {project_id} at {pathname}"))
}

/// A session id is a value another project's page can send too, and
/// `request_sessions` carries no project. A sample links only to a session
/// whose visitor is in the sample's project; another project's session, or
/// one with no visitor yet, is kept only as the sample's own `session_key`,
/// and a late update in either project lands on that project's sample.
#[tokio::test]
async fn a_sample_never_links_to_another_projects_session() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let owner = project(&db, "speed-session-owner").await;
    let other = project(&db, "speed-session-other").await;
    let owner_visitor = visitor_row(&db, owner, "owner-visitor").await;
    let owner_session = session_row(&db, "shared-session", Some(owner_visitor)).await;
    session_row(&db, "orphan-session", None).await;
    let service = PerformanceService::new(db.clone(), Arc::default());

    service
        .record_performance_metrics(sample(owner, Some("shared-session"), None, "/owner"))
        .await
        .expect("owner sample");
    service
        .record_performance_metrics(sample(
            other,
            Some("shared-session"),
            Some("other-visitor"),
            "/other",
        ))
        .await
        .expect("other sample");
    service
        .record_performance_metrics(sample(other, Some("orphan-session"), None, "/orphan"))
        .await
        .expect("orphan sample");

    let own = stored(&db, owner, "/owner").await;
    assert_eq!(
        own.session_id,
        Some(owner_session),
        "its own project's session links"
    );
    let foreign = stored(&db, other, "/other").await;
    assert_eq!(
        foreign.session_id, None,
        "another project's session never links"
    );
    assert_eq!(foreign.session_key.as_deref(), Some("shared-session"));
    let orphan = stored(&db, other, "/orphan").await;
    assert_eq!(
        orphan.session_id, None,
        "a session with no visitor proves no project"
    );

    // The other project's late update finds its own sample, not the owner's.
    service
        .update_performance_metrics(UpdatePerformanceMetricsConfig {
            project_id: other,
            environment_id: None,
            deployment_id: None,
            session_id: Some("shared-session".to_string()),
            visitor_id: Some("other-visitor".to_string()),
            cls: Some(0.4),
            inp: None,
        })
        .await
        .expect("the other project's update");
    assert_eq!(stored(&db, other, "/other").await.cls, Some(0.4));
    assert_eq!(
        stored(&db, owner, "/owner").await.cls,
        None,
        "the owner's sample is untouched"
    );
}

/// A Speed sample that creates a visitor row spends the same per-project
/// budget event ingest does: over it, the sample records with no visitor
/// and no row is created.
#[tokio::test]
async fn speed_visitor_rows_count_against_the_shared_creation_cap() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let p = project(&db, "speed-visitor-cap").await;
    let cap = Arc::new(VisitorCreationCap::new());
    let service = PerformanceService::new(db.clone(), cap.clone());

    service
        .record_performance_metrics(sample(p, None, Some("under-cap"), "/under"))
        .await
        .expect("under the cap");
    assert!(stored(&db, p, "/under").await.visitor_id.is_some());

    // Event ingest (sharing the budget) used up the rest of the minute.
    let events_side = (*cap).clone();
    let mut n = 0;
    while events_side.allow(p, &format!("event-visitor-{n}")).await {
        n += 1;
    }

    service
        .record_performance_metrics(sample(p, None, Some("over-cap"), "/over"))
        .await
        .expect("over the cap the sample still records");
    assert_eq!(stored(&db, p, "/over").await.visitor_id, None);
    let rows = visitor::Entity::find()
        .filter(visitor::Column::ProjectId.eq(p))
        .count(db.as_ref())
        .await
        .expect("count");
    assert_eq!(rows, 1, "no visitor row is created over the cap");
}

/// The page view's ingest can create the visitor between this sample's
/// lookup and the cap refusing it. The sample then links to that row
/// instead of recording with no visitor.
#[tokio::test]
async fn a_refused_sample_links_the_visitor_another_path_created_meanwhile() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let p = project(&db, "speed-visitor-race").await;
    // Event ingest used up the minute's budget (a clone shares it, without
    // the hook, so filling it lands no row).
    let budget = VisitorCreationCap::new();
    let mut n = 0;
    while budget.allow(p, &format!("event-visitor-{n}")).await {
        n += 1;
    }
    let hook_db = db.clone();
    let cap = budget.clone().with_refusal_hook(move |project_id| {
        let db = hook_db.clone();
        async move {
            // The page view's upsert lands in the gap.
            visitor_row(&db, project_id, "raced").await;
        }
    });
    assert!(
        visitor::Entity::find()
            .filter(visitor::Column::VisitorId.eq("raced"))
            .one(db.as_ref())
            .await
            .expect("query")
            .is_none(),
        "the row appears only once the sample's lookup has missed"
    );
    let service = PerformanceService::new(db.clone(), Arc::new(cap));

    service
        .record_performance_metrics(sample(p, None, Some("raced"), "/raced"))
        .await
        .expect("records");

    let raced = visitor::Entity::find()
        .filter(visitor::Column::ProjectId.eq(p))
        .filter(visitor::Column::VisitorId.eq("raced"))
        .one(db.as_ref())
        .await
        .expect("query")
        .expect("the other path's row");
    assert_eq!(stored(&db, p, "/raced").await.visitor_id, Some(raced.id));
}

/// A visitor row a Speed sample creates records the request's location the
/// way event ingest does, and stays without one when there is none (no
/// GeoIP).
#[tokio::test]
async fn a_visitor_created_by_a_speed_sample_has_its_location() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let p = project(&db, "speed-visitor-location").await;
    let location = ip_geolocations::ActiveModel {
        ip_address: Set("203.0.113.9".to_string()),
        country: Set("Testland".to_string()),
        is_eu: Set(false),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("location")
    .id;
    let service = PerformanceService::new(db.clone(), Arc::default());

    let mut located = sample(p, None, Some("located"), "/located");
    located.ip_address_id = Some(location);
    service
        .record_performance_metrics(located)
        .await
        .expect("located sample");
    service
        .record_performance_metrics(sample(p, None, Some("no-geoip"), "/no-geoip"))
        .await
        .expect("sample without GeoIP");

    let row = |key: &'static str| {
        let db = db.clone();
        async move {
            visitor::Entity::find()
                .filter(visitor::Column::ProjectId.eq(p))
                .filter(visitor::Column::VisitorId.eq(key))
                .one(db.as_ref())
                .await
                .expect("query")
                .unwrap_or_else(|| panic!("visitor {key}"))
        }
    };
    assert_eq!(row("located").await.ip_address_id, Some(location));
    assert_eq!(row("no-geoip").await.ip_address_id, None);
}

/// A sample keeps the session id it named only when it is linked to its
/// visitor, so erasing the person (which deletes through that link) reaches
/// it. An excluded sample, or one over the visitor-creation cap, has no
/// visitor and keeps no session id.
#[tokio::test]
async fn only_a_sample_linked_to_its_visitor_keeps_its_session_id() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let p = project(&db, "speed-session-key").await;
    let cap = Arc::new(VisitorCreationCap::new());
    let service = PerformanceService::new(db.clone(), cap.clone());

    service
        .record_performance_metrics(sample(p, Some("linked-session"), Some("linked"), "/linked"))
        .await
        .expect("linked sample");
    let mut excluded = sample(p, Some("excluded-session"), Some("excluded"), "/excluded");
    excluded.excluded = true;
    service
        .record_performance_metrics(excluded)
        .await
        .expect("excluded sample");
    let events_side = (*cap).clone();
    let mut n = 0;
    while events_side.allow(p, &format!("event-visitor-{n}")).await {
        n += 1;
    }
    service
        .record_performance_metrics(sample(p, Some("capped-session"), Some("capped"), "/capped"))
        .await
        .expect("capped sample");

    let linked = stored(&db, p, "/linked").await;
    assert!(linked.visitor_id.is_some());
    assert_eq!(linked.session_key.as_deref(), Some("linked-session"));
    for path in ["/excluded", "/capped"] {
        let unlinked = stored(&db, p, path).await;
        assert_eq!(
            (
                unlinked.visitor_id,
                unlinked.session_id,
                unlinked.session_key
            ),
            (None, None, None),
            "{path}: no visitor, so no session id is kept"
        );
    }
}

/// Datacenter traffic the project excludes is counted out when Speed is
/// read, and creates no visitor row: none that event ingest would have had
/// to flag, and no slot of the shared creation budget spent on it.
#[tokio::test]
async fn excluded_datacenter_traffic_creates_no_visitor_row() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let p = project(&db, "speed-datacenter").await;
    let service = PerformanceService::new(db.clone(), Arc::default());

    let mut datacenter = sample(p, None, Some("from-a-datacenter"), "/datacenter");
    datacenter.datacenter_excluded = true;
    service
        .record_performance_metrics(datacenter)
        .await
        .expect("datacenter sample");

    let sample = stored(&db, p, "/datacenter").await;
    assert_eq!(sample.visitor_id, None);
    assert!(
        !sample.is_crawler,
        "the exclusion stays a read-time check, so turning it off counts the sample"
    );
    let rows = visitor::Entity::find()
        .filter(visitor::Column::ProjectId.eq(p))
        .count(db.as_ref())
        .await
        .expect("count");
    assert_eq!(rows, 0, "no visitor row for excluded datacenter traffic");
}
