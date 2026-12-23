// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The person queries against a migrated PostgreSQL: they are raw SQL, so
//! only a real database proves they run and join what they claim to.

use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, Set, Statement,
};
use temps_analytics_funnels::goals::{AnalyticsGoalInput, AnalyticsGoalKind, AnalyticsGoalService};
use temps_entities::{environments, events, projects, upstream_config::UpstreamList, visitor};
use temps_test_utils::TestDatabase;

use super::deletion::PersonDeletionService;
use super::service::{PersonKey, PersonService};
use super::types::*;

pub(crate) async fn test_db() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(e) => {
            println!("Test database unavailable ({e}), skipping");
            None
        }
    }
}

pub(crate) async fn create_project(db: &DatabaseConnection, slug: &str) -> (i32, i32) {
    let project = projects::ActiveModel {
        name: Set(slug.to_string()),
        slug: Set(slug.to_string()),
        repo_owner: Set("owner".to_string()),
        repo_name: Set(slug.to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        directory: Set("/".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        main_branch: Set("main".to_string()),
        is_deleted: Set(false),
        is_public_repo: Set(false),
        // Persons and experiments need stored visitor ids; a new project
        // would otherwise start cookieless.
        analytics_identity_mode: Set(
            temps_entities::analytics_identity_mode::AnalyticsIdentityMode::Persistent,
        ),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("project");
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("production".to_string()),
        slug: Set(format!("{slug}-production")),
        subdomain: Set(format!("{slug}.temps.localhost")),
        host: Set("localhost".to_string()),
        upstreams: Set(UpstreamList::default()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("environment");
    (project.id, environment.id)
}

pub(crate) async fn create_visitor(
    db: &DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    key: &str,
    user_id: Option<&str>,
    traits: Option<serde_json::Value>,
    days_ago: i64,
) -> i32 {
    visitor::ActiveModel {
        visitor_id: Set(key.to_string()),
        project_id: Set(project_id),
        environment_id: Set(Some(environment_id)),
        first_seen: Set(Utc::now() - Duration::days(days_ago)),
        last_seen: Set(Utc::now() - Duration::hours(1)),
        is_crawler: Set(false),
        has_activity: Set(true),
        first_channel: Set(Some("Organic Search".to_string())),
        first_referrer_hostname: Set(Some("search.example".to_string())),
        user_id: Set(user_id.map(str::to_string)),
        custom_data: Set(traits),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("visitor")
    .id
}

#[allow(
    clippy::too_many_arguments,
    reason = "test fixture: one argument per event column the scenarios vary"
)]
pub(crate) async fn create_event(
    db: &DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    visitor_id: i32,
    event_type: &str,
    event_name: Option<&str>,
    pathname: &str,
    browser: &str,
    hours_ago: i64,
) {
    events::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(Some(environment_id)),
        session_id: Set(Some(format!("s-{visitor_id}"))),
        visitor_id: Set(Some(visitor_id)),
        event_type: Set(event_type.to_string()),
        event_name: Set(event_name.map(str::to_string)),
        pathname: Set(pathname.to_string()),
        page_path: Set(pathname.to_string()),
        hostname: Set("site.example".to_string()),
        href: Set(format!("https://site.example{pathname}")),
        timestamp: Set(Utc::now() - Duration::hours(hours_ago)),
        browser: Set(Some(browser.to_string())),
        operating_system: Set(Some("Linux".to_string())),
        device_type: Set(Some("desktop".to_string())),
        is_crawler: Set(false),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("event");
}

struct Scenario {
    _test_db: TestDatabase,
    db: Arc<DatabaseConnection>,
    project_id: i32,
    laptop: i32,
    phone: i32,
    stranger: i32,
    persons: PersonService,
}

/// One user on two devices (a laptop and a phone), one anonymous visitor, a
/// signup goal the user converted on from the phone.
async fn scenario(slug: &str) -> Option<Scenario> {
    let test_db = test_db().await?;
    let db = test_db.db.clone();
    let (project_id, env) = create_project(db.as_ref(), slug).await;
    let traits = serde_json::json!({
        "email": "Ada@Example.com",
        "name": "Ada Lovelace",
        "plan": "pro",
        "customer_ref": "cus_test_1"
    });
    let laptop = create_visitor(
        db.as_ref(),
        project_id,
        env,
        "v-laptop",
        Some("u-1"),
        Some(traits.clone()),
        10,
    )
    .await;
    let phone = create_visitor(
        db.as_ref(),
        project_id,
        env,
        "v-phone",
        Some("u-1"),
        Some(traits),
        2,
    )
    .await;
    let stranger = create_visitor(db.as_ref(), project_id, env, "v-anon", None, None, 1).await;
    create_event(
        db.as_ref(),
        project_id,
        env,
        laptop,
        "page_view",
        None,
        "/",
        "Firefox",
        48,
    )
    .await;
    create_event(
        db.as_ref(),
        project_id,
        env,
        laptop,
        "page_view",
        None,
        "/pricing",
        "Firefox",
        47,
    )
    .await;
    create_event(
        db.as_ref(),
        project_id,
        env,
        phone,
        "page_view",
        None,
        "/signup",
        "Safari",
        5,
    )
    .await;
    create_event(
        db.as_ref(),
        project_id,
        env,
        phone,
        "custom",
        Some("signup"),
        "/signup",
        "Safari",
        4,
    )
    .await;
    create_event(
        db.as_ref(),
        project_id,
        env,
        stranger,
        "page_view",
        None,
        "/",
        "Chrome",
        3,
    )
    .await;
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    goals
        .create(
            project_id,
            AnalyticsGoalInput {
                name: "Signup".into(),
                kind: AnalyticsGoalKind::Event,
                event_name: Some("signup".into()),
                event_filter: vec![],
                page_path: None,
                revenue_property: None,
                revenue_currency: None,
            },
        )
        .await
        .expect("goal");
    let persons = PersonService::new(db.clone(), goals);
    Some(Scenario {
        _test_db: test_db,
        db,
        project_id,
        laptop,
        phone,
        stranger,
        persons,
    })
}

fn search(q: &str, field: Option<PersonSearchField>) -> PersonSearchQuery {
    PersonSearchQuery {
        q: q.into(),
        field,
        page: None,
        page_size: None,
    }
}

fn timeline(user_id: &str, cursor: Option<String>, limit: u64) -> TimelineQuery {
    TimelineQuery {
        user_id: Some(user_id.into()),
        visitor_id: None,
        start: None,
        end: None,
        cursor,
        limit: Some(limit),
    }
}

#[tokio::test]
async fn visitors_sharing_a_user_id_are_found_as_one_person() {
    let Some(s) = scenario("persons-search").await else {
        return;
    };
    let by_email = s
        .persons
        .search(
            s.project_id,
            &search("ada@example.com", Some(PersonSearchField::Email)),
        )
        .await
        .expect("search by email");
    assert_eq!(by_email.total, 1);
    assert_eq!(by_email.persons[0].user_id.as_deref(), Some("u-1"));
    assert_eq!(by_email.persons[0].visitor_count, 2);
    assert_eq!(by_email.persons[0].plan.as_deref(), Some("pro"));

    let by_name = s
        .persons
        .search(
            s.project_id,
            &search("lovelace", Some(PersonSearchField::Name)),
        )
        .await
        .expect("search by name");
    assert_eq!(by_name.total, 1);

    let by_prefix = s
        .persons
        .search(s.project_id, &search("u-", None))
        .await
        .expect("search any");
    assert_eq!(by_prefix.total, 1, "{by_prefix:?}");

    let nobody = s
        .persons
        .search(
            s.project_id,
            &search("grace@example.com", Some(PersonSearchField::Email)),
        )
        .await
        .expect("search with no hit");
    assert_eq!(nobody.total, 0);
    assert!(!by_email.truncated && !nobody.truncated);
}

#[tokio::test]
async fn a_search_over_5000_visitors_reads_the_most_recent_and_says_so() {
    let Some(s) = scenario("persons-search-cap").await else {
        return;
    };
    // 5,001 anonymous visitors sharing a trait; visitor k was last seen k
    // minutes ago, so the least recent one is the one left out. They are
    // inserted least recent first, so a cut in table order would keep it.
    s.db.execute_unprepared(&format!(
        "INSERT INTO visitor (visitor_id, project_id, environment_id, first_seen, last_seen, \
                              is_crawler, has_activity, custom_data) \
         SELECT 'cap-' || k, {project}, (SELECT environment_id FROM visitor WHERE id = {laptop}), \
                now() - interval '30 days', \
                now() - k * interval '1 minute', false, true, \
                jsonb_build_object('customer_ref', 'cus_shared') \
         FROM generate_series(5001, 1, -1) k",
        project = s.project_id,
        laptop = s.laptop,
    ))
    .await
    .expect("visitors");
    let page = |page: u64| {
        let persons = &s.persons;
        let project_id = s.project_id;
        async move {
            persons
                .search(
                    project_id,
                    &PersonSearchQuery {
                        page: Some(page),
                        page_size: Some(100),
                        ..search("cus_shared", Some(PersonSearchField::CustomerRef))
                    },
                )
                .await
                .expect("search")
        }
    };
    let first = page(1).await;
    assert!(first.truncated, "5,001 visitors matched");
    assert_eq!(first.total, 5_000);
    let last = page(50).await;
    let oldest_kept: i32 =
        sea_orm::FromQueryResult::find_by_statement(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT id FROM visitor WHERE project_id = {} AND visitor_id = 'cap-5000'",
                s.project_id
            ),
        ))
        .one(s.db.as_ref())
        .await
        .expect("lookup")
        .map(|row: IdRow| row.id)
        .expect("cap-5000");
    assert_eq!(
        last.persons.last().and_then(|p| p.visitor_id),
        Some(oldest_kept),
        "the cut is by recency, not by whatever order the table returns"
    );
    // A page past the end is empty but still counts what matched.
    let beyond = page(51).await;
    assert!(beyond.persons.is_empty());
    assert_eq!(beyond.total, 5_000);
    assert_eq!(beyond.total_pages, 50);
    assert!(beyond.truncated);
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct IdRow {
    id: i32,
}

#[tokio::test]
async fn a_profile_lists_every_device_and_the_first_touch() {
    let Some(s) = scenario("persons-profile").await else {
        return;
    };
    let profile = s
        .persons
        .profile(s.project_id, &PersonKey::User("u-1".into()))
        .await
        .expect("profile");
    assert_eq!(profile.devices.len(), 2);
    let ids: Vec<i32> = profile.devices.iter().map(|d| d.visitor_id).collect();
    assert!(ids.contains(&s.laptop) && ids.contains(&s.phone));
    assert_eq!(profile.first_touch.visitor_id, s.laptop);
    assert_eq!(
        profile.first_touch.channel.as_deref(),
        Some("Organic Search")
    );
    let conversion = profile
        .first_touch
        .first_conversion
        .expect("first conversion");
    assert_eq!(conversion.goal_name, "Signup");
    // Known traits are on the summary; `traits` holds the rest.
    assert_eq!(profile.person.email.as_deref(), Some("Ada@Example.com"));
    assert!(!profile.traits.contains_key("email"));

    let missing = s
        .persons
        .profile(s.project_id, &PersonKey::User("ghost".into()))
        .await
        .unwrap_err();
    assert_eq!(
        missing.to_string(),
        format!("No person with user_id 'ghost' in project {}", s.project_id)
    );
}

#[tokio::test]
async fn the_timeline_merges_devices_and_pages_without_gaps_or_repeats() {
    let Some(s) = scenario("persons-timeline").await else {
        return;
    };
    let full = s
        .persons
        .timeline(
            s.project_id,
            &timeline("u-1", None, 100),
            TimelineReader::Api,
            TimelineAccess::ALL,
        )
        .await
        .expect("timeline");
    let kinds: Vec<TimelineKind> = full.items.iter().map(|i| i.kind).collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|k| **k == TimelineKind::PageView)
            .count(),
        3,
        "{kinds:?}"
    );
    assert!(kinds.contains(&TimelineKind::CustomEvent));
    assert!(kinds.contains(&TimelineKind::Conversion));
    assert!(
        full.items.windows(2).all(|w| w[0].at >= w[1].at),
        "newest first"
    );
    assert!(full.items.iter().all(|i| i.device.is_some()));
    // The stranger's page view is not part of this person.
    assert!(full
        .items
        .iter()
        .all(|i| i.device.as_ref().map(|d| d.visitor_id) != Some(s.stranger)));

    let mut paged = Vec::new();
    let mut cursor = None;
    for _ in 0..10 {
        let page = s
            .persons
            .timeline(
                s.project_id,
                &timeline("u-1", cursor.clone(), 2),
                TimelineReader::Api,
                TimelineAccess::ALL,
            )
            .await
            .expect("page");
        assert!(page.items.len() <= 2);
        paged.extend(page.items.into_iter().map(|i| (i.kind, i.at)));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let expected: Vec<_> = full.items.iter().map(|i| (i.kind, i.at)).collect();
    assert_eq!(paged, expected);
}

#[tokio::test]
async fn unlinking_a_visitor_takes_it_out_of_the_person() {
    let Some(s) = scenario("persons-unlink").await else {
        return;
    };
    let unlinked = s
        .persons
        .unlink_visitor(s.project_id, s.phone)
        .await
        .expect("unlink");
    assert_eq!(unlinked.previous_user_id.as_deref(), Some("u-1"));
    let profile = s
        .persons
        .profile(s.project_id, &PersonKey::User("u-1".into()))
        .await
        .expect("profile");
    assert_eq!(profile.devices.len(), 1);
    assert_eq!(profile.devices[0].visitor_id, s.laptop);
}

#[tokio::test]
async fn deleting_a_person_removes_every_visitor_and_event_and_nothing_else() {
    let Some(s) = scenario("persons-delete").await else {
        return;
    };
    let deletions = PersonDeletionService::new(s.db.clone(), None);
    let queued = deletions
        .request(s.project_id, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    assert_eq!(queued.visitors_requested, 2);
    assert!(deletions.run_once().await.expect("run"));
    let done = deletions
        .get(s.project_id, queued.id)
        .await
        .expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    assert_eq!(done.visitors_deleted, 2);
    assert_eq!(done.events_deleted, 4);

    let remaining =
        s.db.query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT (SELECT COUNT(*) FROM visitor WHERE project_id = $1)::bigint AS visitors, \
                    (SELECT COUNT(*) FROM events WHERE project_id = $1)::bigint AS events",
            [s.project_id.into()],
        ))
        .await
        .expect("count")
        .expect("row");
    assert_eq!(remaining.try_get::<i64>("", "visitors").unwrap(), 1);
    assert_eq!(remaining.try_get::<i64>("", "events").unwrap(), 1);
    assert!(
        !deletions.run_once().await.expect("idle"),
        "nothing left to do"
    );

    let listed = deletions
        .list(s.project_id, None, None)
        .await
        .expect("list");
    assert_eq!(listed.total, 1);
}

/// A replay entry names the replay's record id, which the console's replay
/// page takes, as well as the recorder's session id.
#[tokio::test]
async fn a_replay_entry_carries_the_record_id_of_its_replay() {
    let Some(s) = scenario("persons-timeline-replay").await else {
        return;
    };
    let row = s
        .db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO session_replay_sessions (session_replay_id, visitor_id, project_id, created_at, \
                                                  url, duration, is_active) \
             VALUES ('rec-7f3a', $1, $2, now() - interval '1 hour', '/checkout', 42000, false) \
             RETURNING id",
            vec![s.phone.into(), s.project_id.into()],
        ))
        .await
        .expect("insert replay")
        .expect("row");
    let record: i32 = row.try_get("", "id").expect("id");
    let page = s
        .persons
        .timeline(
            s.project_id,
            &timeline("u-1", None, 100),
            TimelineReader::Api,
            TimelineAccess::ALL,
        )
        .await
        .expect("timeline");
    let replay = page
        .items
        .iter()
        .find_map(|item| match &item.detail {
            TimelineDetail::Replay { id, replay_id, .. } => Some((*id, replay_id.clone())),
            _ => None,
        })
        .expect("a replay entry");
    assert_eq!(replay, (record, "rec-7f3a".to_string()));
}

#[tokio::test]
async fn an_assistant_reads_the_timeline_without_the_persons_payments() {
    let Some(s) = scenario("persons-timeline-payments").await else {
        return;
    };
    let integration: i32 = s
        .db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO revenue_integrations (project_id, provider, webhook_path_token, \
                                               webhook_signing_secret_encrypted, status, created_at, updated_at) \
             VALUES ($1, 'stripe', 'tok-timeline', 'enc', 'active', now(), now()) RETURNING id",
            [s.project_id.into()],
        ))
        .await
        .expect("integration")
        .expect("row")
        .try_get("", "id")
        .expect("id");
    s.db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "INSERT INTO revenue_events (project_id, integration_id, provider, provider_event_id, event_type, \
                                     customer_ref, amount_minor, currency, occurred_at, payload, created_at) \
         VALUES ($1, $2, 'stripe', 'evt_timeline', 'payment_succeeded', 'cus_test_1', 1500, 'EUR', \
                 now() - interval '1 hour', '{}'::jsonb, now())",
        [s.project_id.into(), integration.into()],
    ))
    .await
    .expect("payment");

    let kinds = |items: &[TimelineItem]| items.iter().map(|i| i.kind).collect::<Vec<_>>();
    let direct = s
        .persons
        .timeline(
            s.project_id,
            &timeline("u-1", None, 100),
            TimelineReader::Api,
            TimelineAccess::ALL,
        )
        .await
        .expect("direct");
    assert!(kinds(&direct.items).contains(&TimelineKind::Revenue));
    assert!(direct
        .unavailable_sources
        .iter()
        .all(|u| u.kind != TimelineKind::Revenue));

    let assistant = s
        .persons
        .timeline(
            s.project_id,
            &timeline("u-1", None, 100),
            TimelineReader::Assistant,
            TimelineAccess::ALL,
        )
        .await
        .expect("assistant");
    assert!(!kinds(&assistant.items).contains(&TimelineKind::Revenue));
    assert!(
        assistant
            .unavailable_sources
            .iter()
            .any(|u| u.kind == TimelineKind::Revenue && u.reason.contains("assistant")),
        "{:?}",
        assistant.unavailable_sources
    );
    // Everything else is the same.
    assert_eq!(assistant.items.len(), direct.items.len() - 1);

    // Through the router, the assistant marker is what decides.
    use crate::handlers::test_support::{admin, send, state_on};
    let uri = format!(
        "/projects/{}/analytics/persons/timeline?user_id=u-1&limit=100",
        s.project_id
    );
    let has_payment = |body: &serde_json::Value| {
        body["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|i| i["kind"] == "revenue")
    };
    let (status, body) = send(
        state_on(s.db.clone()),
        "GET",
        &uri,
        Some(admin()),
        None,
        false,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert!(has_payment(&body), "{body}");
    let (status, body) = send(
        state_on(s.db.clone()),
        "GET",
        &uri,
        Some(admin()),
        None,
        true,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert!(!has_payment(&body), "{body}");
}

#[tokio::test]
async fn an_email_the_person_was_copied_on_is_in_their_timeline() {
    let Some(s) = scenario("persons-timeline-cc").await else {
        return;
    };
    for (cc, bcc, subject) in [
        (
            serde_json::json!(["Ada <ADA@example.com>"]),
            serde_json::Value::Null,
            "Copied",
        ),
        (
            serde_json::Value::Null,
            serde_json::json!(["ada@example.com"]),
            "Blind copied",
        ),
    ] {
        let id = s
            .db
            .query_one(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO emails (id, project_id, from_address, to_addresses, cc_addresses, bcc_addresses, \
                                     subject, status, created_at, track_opens, track_clicks, open_count, click_count) \
                 VALUES (gen_random_uuid(), $1, 'hello@site.example', '[\"bob@example.com\"]'::jsonb, \
                         $2, $3, $4, 'sent', now() - interval '2 hours', true, true, 0, 0) \
                 RETURNING id::text AS id",
                [
                    s.project_id.into(),
                    Some(cc).filter(|v| !v.is_null()).into(),
                    Some(bcc).filter(|v| !v.is_null()).into(),
                    subject.into(),
                ],
            ))
            .await
            .expect("email")
            .expect("row")
            .try_get::<String>("", "id")
            .expect("id");
        s.db.execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO email_events (email_id, event_type, recipient, link_url, created_at) \
             VALUES ($1::uuid, 'opened', 'ada@example.com', NULL, now() - interval '1 hour')",
            [id.into()],
        ))
        .await
        .expect("email event");
    }
    let page = s
        .persons
        .timeline(
            s.project_id,
            &timeline("u-1", None, 100),
            TimelineReader::Api,
            TimelineAccess::ALL,
        )
        .await
        .expect("timeline");
    let mut emails: Vec<(TimelineKind, String)> = page
        .items
        .iter()
        .filter_map(|i| match &i.detail {
            TimelineDetail::Email { subject, .. } => Some((i.kind, subject.clone())),
            _ => None,
        })
        .collect();
    emails.sort_by_key(|(kind, subject)| (kind.rank(), subject.clone()));
    let mut expected = vec![
        (TimelineKind::EmailSent, "Blind copied".to_string()),
        (TimelineKind::EmailSent, "Copied".to_string()),
        (TimelineKind::EmailOpened, "Blind copied".to_string()),
        (TimelineKind::EmailOpened, "Copied".to_string()),
    ];
    expected.sort_by_key(|(kind, subject)| (kind.rank(), subject.clone()));
    assert_eq!(emails, expected);
}

#[tokio::test]
async fn a_shared_emails_activity_shows_only_the_persons_own_opens_and_clicks() {
    let Some(s) = scenario("persons-timeline-shared-email").await else {
        return;
    };
    let email = |to: serde_json::Value, subject: &str| {
        let db = s.db.clone();
        let project_id = s.project_id;
        let subject = subject.to_string();
        async move {
            db.query_one(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO emails (id, project_id, from_address, to_addresses, subject, status, created_at, \
                                     track_opens, track_clicks, open_count, click_count) \
                 VALUES (gen_random_uuid(), $1, 'hello@site.example', $2, $3, 'sent', now() - interval '2 hours', \
                         true, true, 0, 0) RETURNING id::text AS id",
                [project_id.into(), to.into(), subject.into()],
            ))
            .await
            .expect("email")
            .expect("row")
            .try_get::<String>("", "id")
            .expect("id")
        }
    };
    let event = |email_id: String, kind: &'static str, recipient: Option<&'static str>| {
        let db = s.db.clone();
        async move {
            db.execute(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO email_events (email_id, event_type, recipient, link_url, created_at) \
                 VALUES ($1::uuid, $2, $3, 'https://site.example/', now() - interval '1 hour')",
                [email_id.into(), kind.into(), recipient.into()],
            ))
            .await
            .expect("email event");
        }
    };
    // Sent only to the person: a pixel open without a recipient is theirs.
    let own = email(serde_json::json!(["Ada <ada@example.com>"]), "Just Ada").await;
    event(own.clone(), "opened", None).await;
    event(own, "clicked", Some("ada@example.com")).await;
    // Shared with someone else: only what carries the person's address.
    let shared = email(
        serde_json::json!(["ada@example.com", "bob@example.com"]),
        "Shared",
    )
    .await;
    event(shared.clone(), "opened", Some("bob@example.com")).await;
    event(shared.clone(), "opened", None).await;
    event(shared, "clicked", Some("Ada@Example.com")).await;

    let page = s
        .persons
        .timeline(
            s.project_id,
            &timeline("u-1", None, 100),
            TimelineReader::Api,
            TimelineAccess::ALL,
        )
        .await
        .expect("timeline");
    let mut activity: Vec<(TimelineKind, String)> = page
        .items
        .iter()
        .filter(|i| {
            matches!(
                i.kind,
                TimelineKind::EmailOpened | TimelineKind::EmailClicked
            )
        })
        .map(|i| match &i.detail {
            TimelineDetail::Email { subject, .. } => (i.kind, subject.clone()),
            other => panic!("not an email: {other:?}"),
        })
        .collect();
    activity.sort_by_key(|(kind, subject)| (kind.rank(), subject.clone()));
    assert_eq!(
        activity,
        vec![
            (TimelineKind::EmailOpened, "Just Ada".to_string()),
            (TimelineKind::EmailClicked, "Just Ada".to_string()),
            (TimelineKind::EmailClicked, "Shared".to_string()),
        ]
    );
}

/// `ApiReader` holds `analytics:read` but neither `emails:read` nor
/// `error_tracking:read`: the timeline must not carry subjects, clicked links
/// or exception messages to it.
#[tokio::test]
async fn what_changed_leaves_out_error_groups_without_error_tracking_read() {
    use crate::handlers::test_support::{admin, send, state_on, test_user};
    let Some(s) = scenario("what-changed-error-permissions").await else {
        return;
    };
    let group: i32 = s
        .db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_groups (title, error_type, first_seen, last_seen, total_count, status, ignore_user_count, \
                                       ignore_forever, resolved_in_next_release, issue_type, project_id, created_at, updated_at) \
             VALUES ('secret exception text', 'E', now() - interval '1 hour', now(), 3, 'unresolved', 0, false, false, 'error', $1, now(), now()) RETURNING id",
            [s.project_id.into()],
        ))
        .await
        .expect("group")
        .expect("row")
        .try_get("", "id")
        .expect("id");
    for _ in 0..3 {
        s.db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_events (error_group_id, project_id, visitor_id, exception_type, exception_value, \
                                       fingerprint_hash, timestamp, source, created_at) \
             VALUES ($1, $2, $3, 'E', 'secret exception text', 'f', now() - interval '1 hour', 'custom', now())",
            [group.into(), s.project_id.into(), s.phone.into()],
        ))
        .await
        .expect("error event");
    }
    let uri = format!(
        "/projects/{}/insights/what-changed?metric=error_rate&limit=20",
        s.project_id
    );
    let error_causes = |body: &serde_json::Value| {
        body["causes"]
            .as_array()
            .expect("causes")
            .iter()
            .filter(|c| c["kind"] == "error_group")
            .count()
    };

    let (status, body) = send(
        state_on(s.db.clone()),
        "GET",
        &uri,
        Some(admin()),
        None,
        false,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(error_causes(&body), 1, "{body}");

    let api_reader =
        temps_authz::AuthContext::new_session(test_user(), temps_authz::Role::ApiReader);
    let (status, body) = send(
        state_on(s.db.clone()),
        "GET",
        &uri,
        Some(api_reader),
        None,
        false,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(error_causes(&body), 0, "{body}");
    assert!(!body.to_string().contains("secret"), "{body}");
    assert!(
        body["unavailable"]
            .as_array()
            .expect("unavailable")
            .iter()
            .any(|u| u["section"] == "error_groups"
                && u["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("error_tracking:read")),
        "the response says why error groups are missing: {body}"
    );
}

#[tokio::test]
async fn a_caller_without_email_and_error_permissions_gets_neither() {
    use crate::handlers::test_support::{admin, send, state_on, test_user};
    let Some(s) = scenario("persons-timeline-permissions").await else {
        return;
    };
    let group: i32 = s
        .db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_groups (title, error_type, first_seen, last_seen, total_count, status, ignore_user_count, \
                                       ignore_forever, resolved_in_next_release, issue_type, project_id, created_at, updated_at) \
             VALUES ('E', 'E', now(), now(), 1, 'unresolved', 0, false, false, 'error', $1, now(), now()) RETURNING id",
            [s.project_id.into()],
        ))
        .await
        .expect("group")
        .expect("row")
        .try_get("", "id")
        .expect("id");
    s.db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO error_events (error_group_id, project_id, visitor_id, exception_type, exception_value, \
                                   fingerprint_hash, timestamp, source, created_at) \
         VALUES ($1, $2, $3, 'E', 'secret exception text', 'f', now() - interval '1 hour', 'custom', now())",
        [group.into(), s.project_id.into(), s.phone.into()],
    ))
    .await
    .expect("error event");
    s.db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO emails (id, project_id, from_address, to_addresses, subject, status, created_at, \
                             track_opens, track_clicks, open_count, click_count) \
         VALUES (gen_random_uuid(), $1, 'app@example.com', '[\"ada@example.com\"]'::jsonb, \
                 'secret subject', 'sent', now() - interval '1 hour', true, true, 0, 0)",
        [s.project_id.into()],
    ))
    .await
    .expect("email");

    let uri = format!(
        "/projects/{}/analytics/persons/timeline?user_id=u-1&limit=100",
        s.project_id
    );
    let kinds = |body: &serde_json::Value, key: &str| -> Vec<String> {
        body[key]
            .as_array()
            .expect(key)
            .iter()
            .map(|i| i["kind"].as_str().expect("kind").to_string())
            .collect()
    };
    let (status, body) = send(
        state_on(s.db.clone()),
        "GET",
        &uri,
        Some(admin()),
        None,
        false,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    let seen = kinds(&body, "items");
    assert!(seen.contains(&"error".to_string()), "{body}");
    assert!(seen.contains(&"email_sent".to_string()), "{body}");

    let api_reader =
        temps_authz::AuthContext::new_session(test_user(), temps_authz::Role::ApiReader);
    let (status, body) = send(
        state_on(s.db.clone()),
        "GET",
        &uri,
        Some(api_reader),
        None,
        false,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    let seen = kinds(&body, "items");
    assert!(seen.contains(&"page_view".to_string()), "{body}");
    assert!(
        !seen.iter().any(|k| k == "error" || k.starts_with("email")),
        "{body}"
    );
    assert!(!body.to_string().contains("secret"), "{body}");
    let left_out = kinds(&body, "unavailable_sources");
    for kind in ["error", "email_sent", "email_opened", "email_clicked"] {
        assert!(left_out.contains(&kind.to_string()), "{kind}: {body}");
    }
}
