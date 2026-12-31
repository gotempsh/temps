// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One bug is one group in every environment it happens in: the list, bulk
//! actions and alert rules must find it in each of them, against a real
//! database.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

use crate::services::error_alert_service::{AlertDelivery, ErrorAlertService, RuleActions};
use crate::services::error_analytics_service::ErrorAnalyticsService;
use crate::services::error_tracking_service::ErrorTrackingService;
use crate::services::group_workflow::tests::create_project;
use crate::services::group_workflow::{
    BulkGroupAction, BulkGroupFilter, BulkGroupSelector, GroupWorkflowService, IgnoreConditions,
    ReleaseResolution,
};
use crate::services::types::CreateErrorEventData;

/// (rule name, environment the alert names).
type SentAlert = (String, Option<i32>);

/// A project with three environments, and every alert it sent.
struct Fixture {
    _test_db: TestDatabase,
    db: Arc<DatabaseConnection>,
    tracking: ErrorTrackingService,
    project: i32,
    internal: i32,
    staging: i32,
    production: i32,
    /// In sending order.
    sent: Arc<Mutex<Vec<SentAlert>>>,
}

async fn fixture(test: &str) -> Option<Fixture> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping {test}: {error}");
            return None;
        }
        Err(error) => panic!("{test} database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let tracking = ErrorTrackingService::new(db.clone());
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    tracking.set_notification_callback(Arc::new(move |alert| {
        log.lock()
            .expect("alert log")
            .push((alert.rule_name.clone(), alert.environment_id));
        Box::pin(async { AlertDelivery::Sent })
    }));
    Some(Fixture {
        internal: create_environment(db.as_ref(), project, "internal").await,
        staging: create_environment(db.as_ref(), project, "staging").await,
        production: create_environment(db.as_ref(), project, "production").await,
        _test_db: test_db,
        db,
        tracking,
        project,
        sent,
    })
}

async fn create_environment(db: &DatabaseConnection, project: i32, name: &str) -> i32 {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO environments (name, slug, subdomain, host, upstreams, project_id, \
           is_preview, created_at, updated_at) \
         VALUES ($1, $1, $2, $2, '[]'::json, $3, FALSE, NOW(), NOW()) RETURNING id",
        [
            name.into(),
            format!("{name}-{}", uuid::Uuid::new_v4()).into(),
            project.into(),
        ],
    ))
    .await
    .expect("insert environment")
    .expect("row")
    .try_get("", "id")
    .expect("id")
}

/// An error of `kind`; events of one kind share a group.
fn event(project: i32, environment: impl Into<Option<i32>>, kind: &str) -> CreateErrorEventData {
    CreateErrorEventData {
        source: Some("sentry".into()),
        exception_type: Some(kind.into()),
        exception_value: Some("cart total is undefined".into()),
        raw_sentry_event: Some(serde_json::json!({
            "event_id": uuid::Uuid::new_v4().simple().to_string(),
            "level": "error",
        })),
        project_id: project,
        environment_id: environment.into(),
        ..Default::default()
    }
}

type Range = Option<(DateTime<Utc>, DateTime<Utc>)>;

fn last_hour() -> Range {
    let now = Utc::now();
    Some((now - Duration::hours(1), now + Duration::minutes(1)))
}

impl Fixture {
    async fn ingest(&self, environment: impl Into<Option<i32>>, kind: &str) -> i32 {
        self.tracking
            .process_error_event(event(self.project, environment, kind))
            .await
            .expect("ingest")
    }

    async fn ingest_batch(&self, events: &[(i32, &str)]) -> Vec<i32> {
        self.tracking
            .process_error_events_batch(
                events
                    .iter()
                    .map(|(environment, kind)| event(self.project, *environment, kind))
                    .collect(),
            )
            .await
            .expect("batch")
            .into_iter()
            .map(|receipt| receipt.expect("stored").group_id)
            .collect()
    }

    /// The groups the list shows for `environment`, by id.
    async fn listed(&self, environment: impl Into<Option<i32>>, range: Range) -> Vec<i32> {
        let (groups, total) = self
            .tracking
            .list_error_groups(
                self.project,
                None,
                None,
                None,
                environment.into(),
                None,
                None,
                range.map(|(start, _)| start),
                range.map(|(_, end)| end),
                &Default::default(),
            )
            .await
            .expect("list");
        let mut ids: Vec<i32> = groups.into_iter().map(|group| group.id).collect();
        ids.sort_unstable();
        assert_eq!(total, ids.len() as u64, "the total matches the page");
        ids
    }

    /// The groups a bulk `action` by filter changes in `environment`, by id.
    async fn bulk(&self, environment: i32, range: Range, action: BulkGroupAction) -> Vec<i32> {
        let outcome = self
            .tracking
            .bulk_update_error_group_status(
                self.project,
                BulkGroupSelector::Filter(BulkGroupFilter {
                    environment_id: Some(environment),
                    start_date: range.map(|(start, _)| start),
                    end_date: range.map(|(_, end)| end),
                    ..Default::default()
                }),
                action,
                None,
                ReleaseResolution::Plain,
            )
            .await
            .expect("bulk");
        assert_eq!(outcome.remaining, 0);
        let mut ids = outcome.updated_ids;
        ids.sort_unstable();
        ids
    }

    async fn rule(
        &self,
        name: &str,
        trigger: &str,
        config: serde_json::Value,
        environment: impl Into<Option<i32>>,
        actions: RuleActions,
    ) -> i32 {
        ErrorAlertService::new(self.db.clone())
            .create_rule(
                self.project,
                name.into(),
                trigger.into(),
                config,
                environment.into(),
                None,
                "High".into(),
                0,
                true,
                actions,
            )
            .await
            .expect("create rule")
            .id
    }

    async fn new_issue_rule(&self, name: &str, environment: impl Into<Option<i32>>) -> i32 {
        self.rule(
            name,
            "new_issue",
            serde_json::json!({}),
            environment,
            RuleActions::default(),
        )
        .await
    }

    /// The alerts sent since the last call.
    fn alerts(&self) -> Vec<SentAlert> {
        std::mem::take(&mut *self.sent.lock().expect("alert log"))
    }

    /// Split a new error of `kind` out of `group`: the group a rule sees next.
    async fn split_off(&self, group: i32, kind: &str) -> i32 {
        let workflow = GroupWorkflowService::new(self.db.clone());
        let other = self.ingest(self.internal, kind).await;
        let moved = workflow
            .list_group_fingerprints(self.project, other)
            .await
            .expect("fingerprints")
            .remove(0)
            .fingerprint_hash;
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE error_group_fingerprints SET error_group_id = $1 \
                 WHERE project_id = $2 AND fingerprint_hash = $3",
                [group.into(), self.project.into(), moved.clone().into()],
            ))
            .await
            .expect("share the group");
        workflow
            .split_group(self.project, group, vec![moved], None)
            .await
            .expect("split")
            .new_group_id
    }

    async fn minimum_rule(&self, name: &str, environment: i32, events: i32) -> i32 {
        self.rule(
            name,
            "new_issue",
            serde_json::json!({}),
            environment,
            RuleActions {
                min_event_count: Some(events),
                ..Default::default()
            },
        )
        .await
    }

    async fn visitor(&self, name: &str) -> i32 {
        self.db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO visitor (visitor_id, project_id, first_seen, last_seen, \
                                      is_crawler, has_activity) \
                 VALUES ($1, $2, now(), now(), false, true) RETURNING id",
                [name.into(), self.project.into()],
            ))
            .await
            .expect("insert visitor")
            .expect("row")
            .try_get("", "id")
            .expect("id")
    }
}

fn alert(rule: &str, environment: i32) -> SentAlert {
    (rule.to_string(), Some(environment))
}

#[tokio::test]
async fn the_list_finds_a_group_in_every_environment_it_happened_in() {
    let Some(f) = fixture("list by a later environment").await else {
        return;
    };
    let both = f.ingest(f.internal, "TypeError").await;
    assert_eq!(f.ingest(f.staging, "TypeError").await, both, "one group");
    let internal_only = f.ingest(f.internal, "RangeError").await;
    let nowhere = f.ingest(None, "SyntaxError").await;

    for range in [None, last_hour()] {
        assert_eq!(f.listed(f.internal, range).await, [both, internal_only]);
        assert_eq!(f.listed(f.staging, range).await, [both]);
        assert!(f.listed(f.production, range).await.is_empty());
        assert_eq!(f.listed(None, range).await, [both, internal_only, nowhere]);
    }
    let stats = ErrorAnalyticsService::new(f.db.clone())
        .get_error_stats(f.project, Some(f.staging))
        .await
        .expect("stats");
    assert_eq!(stats.total_groups, 1);
}

#[tokio::test]
async fn a_bulk_action_changes_exactly_the_groups_the_list_shows() {
    let Some(f) = fixture("bulk by a later environment").await else {
        return;
    };
    f.ingest(f.internal, "TypeError").await;
    let both = f.ingest(f.production, "TypeError").await;
    let internal_only = f.ingest(f.internal, "RangeError").await;
    let production_only = f.ingest(f.production, "SyntaxError").await;

    for range in [None, last_hour()] {
        let shown = f.listed(f.production, range).await;
        assert_eq!(shown, [both, production_only]);
        assert_eq!(
            f.bulk(f.production, range, BulkGroupAction::Resolve).await,
            shown
        );
        assert_eq!(
            f.bulk(f.production, range, BulkGroupAction::Unresolve)
                .await,
            shown
        );
    }
    // The other group was never touched: resolving it still changes it.
    assert_eq!(
        f.bulk(f.internal, None, BulkGroupAction::Resolve).await,
        [both, internal_only]
    );
}

#[tokio::test]
async fn a_new_issue_rule_fires_once_when_a_known_error_reaches_its_environment() {
    let Some(f) = fixture("new_issue in a later environment").await else {
        return;
    };
    f.new_issue_rule("anywhere", None).await;
    f.new_issue_rule("in production", f.production).await;

    f.ingest(f.internal, "TypeError").await;
    assert_eq!(f.alerts(), [alert("anywhere", f.internal)]);
    f.ingest(f.internal, "TypeError").await;
    f.ingest(f.staging, "TypeError").await;
    f.ingest(None, "TypeError").await;
    assert!(f.alerts().is_empty());

    f.ingest(f.production, "TypeError").await;
    assert_eq!(f.alerts(), [alert("in production", f.production)]);
    f.ingest(f.production, "TypeError").await;
    f.ingest(f.internal, "TypeError").await;
    assert!(f.alerts().is_empty());

    // An error that starts in the rule's environment fires both, once.
    f.ingest(f.production, "RangeError").await;
    let mut started = f.alerts();
    started.sort();
    assert_eq!(
        started,
        [
            alert("anywhere", f.production),
            alert("in production", f.production)
        ]
    );
    f.ingest(f.production, "RangeError").await;
    assert!(f.alerts().is_empty());
}

#[tokio::test]
async fn a_batch_alerts_and_lists_as_its_events_one_at_a_time_would() {
    let Some(f) = fixture("batch across environments").await else {
        return;
    };
    f.new_issue_rule("anywhere", None).await;
    f.new_issue_rule("in staging", f.staging).await;
    f.new_issue_rule("in production", f.production).await;

    let first = f
        .ingest_batch(&[
            (f.internal, "TypeError"),
            (f.internal, "TypeError"),
            (f.staging, "TypeError"),
            (f.staging, "TypeError"),
        ])
        .await;
    assert_eq!(
        f.alerts(),
        [
            alert("anywhere", f.internal),
            alert("in staging", f.staging)
        ]
    );
    f.ingest_batch(&[
        (f.staging, "TypeError"),
        (f.production, "TypeError"),
        (f.internal, "TypeError"),
        (f.production, "TypeError"),
    ])
    .await;
    assert_eq!(f.alerts(), [alert("in production", f.production)]);
    f.ingest_batch(&[(f.production, "TypeError"), (f.staging, "TypeError")])
        .await;
    assert!(f.alerts().is_empty());
    for environment in [f.internal, f.staging, f.production] {
        assert_eq!(f.listed(environment, None).await, [first[0]]);
    }
}

#[tokio::test]
async fn a_filtered_rule_counts_only_the_events_of_its_environment() {
    let Some(f) = fixture("frequency per environment").await else {
        return;
    };
    let twice = serde_json::json!({ "count": 2, "window_minutes": 60 });
    f.rule(
        "often in production",
        "frequency",
        twice,
        f.production,
        RuleActions::default(),
    )
    .await;
    f.rule(
        "two users in production",
        "user_count",
        serde_json::json!({ "count": 2 }),
        f.production,
        RuleActions::default(),
    )
    .await;
    f.rule(
        "user in production",
        "new_user",
        serde_json::json!({}),
        f.production,
        RuleActions::default(),
    )
    .await;
    let (ana, bo) = (f.visitor("ana").await, f.visitor("bo").await);
    let by = |environment, visitor| CreateErrorEventData {
        visitor_id: Some(visitor),
        ..event(f.project, environment, "TypeError")
    };
    // The group starts in production; internal traffic is not production's.
    f.ingest(f.production, "TypeError").await;
    for visitor in [ana, bo] {
        f.tracking
            .process_error_event(by(f.internal, visitor))
            .await
            .expect("ingest");
    }
    assert!(f.alerts().is_empty());

    // In one batch: production's second event and first user, then its
    // second user, with internal events between them.
    f.tracking
        .process_error_events_batch(vec![
            by(f.production, ana),
            by(f.internal, bo),
            by(f.production, bo),
        ])
        .await
        .expect("batch");
    let mut fired = f.alerts();
    fired.sort();
    assert_eq!(
        fired,
        [
            alert("often in production", f.production),
            alert("often in production", f.production),
            alert("two users in production", f.production),
            alert("user in production", f.production),
        ]
    );
}

#[tokio::test]
async fn a_regression_rule_is_judged_on_the_environment_of_the_event() {
    let Some(f) = fixture("regression per environment").await else {
        return;
    };
    for (name, environment) in [("internal", f.internal), ("production", f.production)] {
        f.rule(
            name,
            "regression",
            serde_json::json!({}),
            environment,
            RuleActions::default(),
        )
        .await;
    }
    f.ingest(f.internal, "TypeError").await;
    f.bulk(f.internal, None, BulkGroupAction::Resolve).await;
    f.ingest(f.production, "TypeError").await;
    assert_eq!(f.alerts(), [alert("production", f.production)]);
}

#[tokio::test]
async fn a_status_change_rule_covers_every_environment_of_the_group() {
    let Some(f) = fixture("status change per environment").await else {
        return;
    };
    for (name, environment) in [
        ("internal", f.internal),
        ("staging", f.staging),
        ("production", f.production),
    ] {
        f.rule(
            name,
            "status_change",
            serde_json::json!({ "statuses": ["resolved"] }),
            environment,
            RuleActions::default(),
        )
        .await;
    }
    f.ingest(f.internal, "TypeError").await;
    let group = f.ingest(f.production, "TypeError").await;
    let expected = [
        alert("internal", f.internal),
        alert("production", f.production),
    ];

    f.bulk(f.production, None, BulkGroupAction::Resolve).await;
    let mut bulk = f.alerts();
    bulk.sort();
    assert_eq!(bulk, expected);

    f.tracking
        .update_error_group_status(
            group,
            f.project,
            "resolved".into(),
            None,
            ReleaseResolution::Plain,
        )
        .await
        .expect("resolve one");
    let mut one = f.alerts();
    one.sort();
    assert_eq!(one, expected);
}

#[tokio::test]
async fn a_minimum_count_rule_fires_once_in_a_later_environment() {
    let Some(f) = fixture("minimum count in a later environment").await else {
        return;
    };
    f.rule(
        "three events, in production",
        "new_issue",
        serde_json::json!({}),
        f.production,
        RuleActions {
            min_event_count: Some(3),
            ..Default::default()
        },
    )
    .await;
    f.ingest(f.internal, "TypeError").await;
    f.ingest(f.production, "TypeError").await;
    f.ingest(f.internal, "TypeError").await;
    assert!(f.alerts().is_empty());
    f.ingest(f.production, "TypeError").await;
    assert_eq!(
        f.alerts(),
        [alert("three events, in production", f.production)]
    );
    f.ingest(f.production, "TypeError").await;
    assert!(f.alerts().is_empty());
}

#[tokio::test]
async fn an_ignored_group_stays_silent_when_it_reaches_another_environment() {
    let Some(f) = fixture("ignored group in a later environment").await else {
        return;
    };
    f.new_issue_rule("in production", f.production).await;
    let group = f.ingest(f.internal, "TypeError").await;
    f.tracking
        .update_error_group_status(
            group,
            f.project,
            "ignored".into(),
            Some(IgnoreConditions {
                forever: true,
                ..Default::default()
            }),
            ReleaseResolution::Plain,
        )
        .await
        .expect("ignore");
    f.ingest(f.production, "TypeError").await;
    assert!(f.alerts().is_empty());
    assert_eq!(f.listed(f.production, None).await, [group]);
}

#[tokio::test]
async fn a_merge_adds_the_environments_of_its_groups_and_an_unmerge_takes_them_back() {
    let Some(f) = fixture("merge across environments").await else {
        return;
    };
    let target = f.ingest(f.internal, "TypeError").await;
    let source = f.ingest(f.staging, "RangeError").await;
    let neighbour = f.ingest(f.staging, "SyntaxError").await;
    f.new_issue_rule("in staging", f.staging).await;
    f.new_issue_rule("in production", f.production).await;
    let workflow = GroupWorkflowService::new(f.db.clone());

    workflow
        .merge_groups(f.project, target, vec![source])
        .await
        .expect("merge");
    assert_eq!(f.listed(f.staging, None).await, [target, neighbour]);
    assert_eq!(
        f.bulk(f.staging, None, BulkGroupAction::Resolve).await,
        [target, neighbour]
    );
    f.bulk(f.staging, None, BulkGroupAction::Unresolve).await;

    workflow
        .unmerge_group(f.project, source)
        .await
        .expect("unmerge");
    assert_eq!(f.listed(f.staging, None).await, [source, neighbour]);
    assert_eq!(f.listed(f.internal, None).await, [target]);

    // Merged again, an event of the source is the target's. Staging already
    // knew this issue; production did not.
    workflow
        .merge_groups(f.project, target, vec![source])
        .await
        .expect("merge again");
    assert_eq!(f.ingest(f.staging, "RangeError").await, target);
    assert!(f.alerts().is_empty());
    f.ingest_batch(&[(f.staging, "RangeError"), (f.production, "RangeError")])
        .await;
    assert_eq!(f.alerts(), [alert("in production", f.production)]);

    // Events stored while merged stay with the target, and so do their
    // environments.
    workflow
        .unmerge_group(f.project, source)
        .await
        .expect("unmerge again");
    assert_eq!(f.listed(f.production, None).await, [target]);
    assert_eq!(f.listed(f.staging, None).await, [target, source, neighbour]);
}

#[tokio::test]
async fn a_split_group_keeps_the_environments_without_announcing_them_again() {
    let Some(f) = fixture("split across environments").await else {
        return;
    };
    let group = f.ingest(f.internal, "TypeError").await;
    f.ingest(f.staging, "TypeError").await;
    let other = f.ingest(f.internal, "RangeError").await;
    f.new_issue_rule("in staging", f.staging).await;
    f.new_issue_rule("in production", f.production).await;
    let workflow = GroupWorkflowService::new(f.db.clone());
    // Give the group a second fingerprint of its own, so one can leave.
    let moved = workflow
        .list_group_fingerprints(f.project, other)
        .await
        .expect("fingerprints")
        .remove(0)
        .fingerprint_hash;
    f.db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_group_fingerprints SET error_group_id = $1 \
         WHERE project_id = $2 AND fingerprint_hash = $3",
        [group.into(), f.project.into(), moved.clone().into()],
    ))
    .await
    .expect("share the group");

    let split = workflow
        .split_group(f.project, group, vec![moved], None)
        .await
        .expect("split")
        .new_group_id;
    assert_eq!(f.listed(f.staging, None).await, [group, split]);
    assert!(f.listed(f.production, None).await.is_empty());

    assert_eq!(f.ingest(f.staging, "RangeError").await, split);
    assert!(f.alerts().is_empty());
    assert_eq!(f.ingest(f.production, "RangeError").await, split);
    assert_eq!(f.alerts(), [alert("in production", f.production)]);
}

/// A group seen in production before the upgrade is known there: neither a
/// plain rule nor one with a minimum count, which has never fired for it,
/// announces it with the next event.
#[tokio::test]
async fn a_group_known_before_the_upgrade_is_not_announced_after_it() {
    let Some(f) = fixture("no alerts after the upgrade").await else {
        return;
    };
    let known = f.ingest(f.internal, "TypeError").await;
    f.ingest(f.production, "TypeError").await;
    let other = f.ingest(f.internal, "RangeError").await;
    f.db.execute_unprepared("UPDATE error_group_environments SET backfilled = TRUE")
        .await
        .expect("as the migration leaves it");
    f.new_issue_rule("in production", f.production).await;
    f.rule(
        "two events, in production",
        "new_issue",
        serde_json::json!({}),
        f.production,
        RuleActions {
            min_event_count: Some(2),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(f.ingest(f.production, "TypeError").await, known);
    f.ingest_batch(&[(f.production, "TypeError"), (f.staging, "TypeError")])
        .await;
    assert!(f.alerts().is_empty());

    // One that reaches production after the upgrade is.
    assert_eq!(f.ingest(f.production, "RangeError").await, other);
    let mut reached = f.alerts();
    reached.sort();
    assert_eq!(
        reached,
        [
            alert("in production", f.production),
            alert("two events, in production", f.production)
        ]
    );
}

/// An SDK key can outlive its environment's row; the event is still stored.
#[tokio::test]
async fn an_event_of_a_deleted_environment_is_stored_without_one() {
    let Some(f) = fixture("event of a deleted environment").await else {
        return;
    };
    let group = f.ingest(f.internal, "TypeError").await;
    let recorded = super::record(f.db.as_ref(), [(group, Some(i32::MAX), Utc::now())], &[])
        .await
        .expect("an unknown environment is no error");
    assert!(recorded.is_empty());
    f.db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "DELETE FROM environments WHERE id = $1",
        [f.internal.into()],
    ))
    .await
    .expect("delete the environment");
    assert!(f.listed(f.internal, None).await.is_empty());
    assert_eq!(f.listed(None, None).await, [group]);
}

/// Of several first events in one environment, one announces the group.
#[tokio::test]
async fn concurrent_first_events_in_an_environment_send_one_alert() {
    let Some(f) = fixture("concurrent first events").await else {
        return;
    };
    f.ingest(f.internal, "TypeError").await;
    f.new_issue_rule("in production", f.production).await;
    futures::future::join_all((0..6).map(|_| f.ingest(f.production, "TypeError"))).await;
    assert_eq!(f.alerts(), [alert("in production", f.production)]);
}

/// The groups the list shows for `environment` in the last hour, most events
/// first, with their events and users in that time.
async fn by_events(f: &Fixture, environment: i32) -> Vec<(i32, Option<i64>, Option<i64>)> {
    let (start, end) = last_hour().expect("a range");
    f.tracking
        .list_error_groups(
            f.project,
            None,
            None,
            None,
            Some(environment),
            Some("events_in_range".into()),
            Some("desc".into()),
            Some(start),
            Some(end),
            &Default::default(),
        )
        .await
        .expect("list")
        .0
        .into_iter()
        .map(|group| (group.id, group.events_in_range, group.affected_users))
        .collect()
}

/// The console always asks for a time range: the events of a merged group
/// count for the surviving one there too, and an unmerge gives them back.
#[tokio::test]
async fn a_time_range_finds_and_counts_a_group_by_the_events_merged_into_it() {
    let Some(f) = fixture("merged events in a time range").await else {
        return;
    };
    let target = f.ingest(f.internal, "TypeError").await;
    let ana = f.visitor("ana").await;
    let by_ana = |kind| CreateErrorEventData {
        visitor_id: Some(ana),
        ..event(f.project, f.staging, kind)
    };
    let mut source = 0;
    for _ in 0..3 {
        source = f
            .tracking
            .process_error_event(by_ana("RangeError"))
            .await
            .expect("ingest");
    }
    let neighbour = f.ingest(f.staging, "SyntaxError").await;
    f.ingest(f.staging, "SyntaxError").await;
    let workflow = GroupWorkflowService::new(f.db.clone());
    workflow
        .merge_groups(f.project, target, vec![source])
        .await
        .expect("merge");

    assert_eq!(
        by_events(&f, f.staging).await,
        [(target, Some(3), Some(1)), (neighbour, Some(2), Some(0))]
    );
    let shown = f.listed(f.staging, last_hour()).await;
    assert_eq!(shown, [target, neighbour]);
    assert_eq!(
        f.bulk(f.staging, last_hour(), BulkGroupAction::Resolve)
            .await,
        shown
    );
    let long_ago = Some((
        Utc::now() - Duration::days(3),
        Utc::now() - Duration::days(2),
    ));
    assert!(f.listed(f.staging, long_ago).await.is_empty());
    assert!(f
        .bulk(f.staging, long_ago, BulkGroupAction::Unresolve)
        .await
        .is_empty());

    workflow
        .unmerge_group(f.project, source)
        .await
        .expect("unmerge");
    assert_eq!(
        by_events(&f, f.staging).await,
        [(source, Some(3), Some(1)), (neighbour, Some(2), Some(0))]
    );
}

#[tokio::test]
async fn a_filtered_rule_counts_the_events_merged_into_the_group() {
    let Some(f) = fixture("alerts after a merge").await else {
        return;
    };
    let (ana, bo) = (f.visitor("ana").await, f.visitor("bo").await);
    let by = |visitor, kind| CreateErrorEventData {
        visitor_id: Some(visitor),
        ..event(f.project, f.production, kind)
    };
    let target = f.ingest(f.internal, "TypeError").await;
    let source = f
        .tracking
        .process_error_event(by(ana, "RangeError"))
        .await
        .expect("ingest");
    f.ingest(f.production, "RangeError").await;
    GroupWorkflowService::new(f.db.clone())
        .merge_groups(f.project, target, vec![source])
        .await
        .expect("merge");
    for (name, trigger, config) in [
        (
            "three in production",
            "frequency",
            serde_json::json!({ "count": 3, "window_minutes": 60 }),
        ),
        (
            "two users in production",
            "user_count",
            serde_json::json!({ "count": 2 }),
        ),
        (
            "first user in production",
            "new_user",
            serde_json::json!({}),
        ),
    ] {
        f.rule(name, trigger, config, f.production, RuleActions::default())
            .await;
    }

    f.tracking
        .process_error_event(by(bo, "TypeError"))
        .await
        .expect("ingest");
    let mut fired = f.alerts();
    fired.sort();
    // Not the first user: the merged group had one.
    assert_eq!(
        fired,
        [
            alert("three in production", f.production),
            alert("two users in production", f.production)
        ]
    );
}

/// A server SDK names the user by ID or email and sends no visitor.
#[tokio::test]
async fn a_user_without_a_visitor_is_the_first_one_of_a_later_environment() {
    let Some(f) = fixture("new user without a visitor").await else {
        return;
    };
    f.rule(
        "first user in production",
        "new_user",
        serde_json::json!({}),
        f.production,
        RuleActions::default(),
    )
    .await;
    let by_id = |environment, kind| CreateErrorEventData {
        user_id: Some("ana".into()),
        ..event(f.project, environment, kind)
    };
    let by_email = |environment, kind| CreateErrorEventData {
        user_email: Some("bo@example.com".into()),
        ..event(f.project, environment, kind)
    };
    let ingest = |event| async { f.tracking.process_error_event(event).await.expect("ingest") };

    ingest(by_id(f.internal, "TypeError")).await;
    f.ingest(f.production, "TypeError").await;
    assert!(f.alerts().is_empty());
    ingest(by_id(f.production, "TypeError")).await;
    assert_eq!(
        f.alerts(),
        [alert("first user in production", f.production)]
    );
    ingest(by_email(f.production, "TypeError")).await;
    assert!(f.alerts().is_empty());

    // In one batch, only the first of them.
    f.ingest(f.internal, "RangeError").await;
    f.tracking
        .process_error_events_batch(vec![
            by_email(f.production, "RangeError"),
            by_id(f.production, "RangeError"),
        ])
        .await
        .expect("batch");
    assert_eq!(
        f.alerts(),
        [alert("first user in production", f.production)]
    );
}

/// A split moves the errors on, not the news: a rule with a minimum count
/// that announced the original in an environment, or that must not because it
/// was there before the upgrade, does not announce the new group there.
#[tokio::test]
async fn a_split_group_is_not_announced_where_the_original_was_known() {
    let Some(f) = fixture("minimum count after a split").await else {
        return;
    };
    let two_events = RuleActions {
        min_event_count: Some(2),
        ..Default::default()
    };
    f.rule(
        "two, in staging",
        "new_issue",
        serde_json::json!({}),
        f.staging,
        two_events.clone(),
    )
    .await;
    f.rule(
        "two, in production",
        "new_issue",
        serde_json::json!({}),
        f.production,
        two_events,
    )
    .await;

    // Announced in staging.
    let group = f.ingest(f.internal, "TypeError").await;
    f.ingest(f.staging, "TypeError").await;
    assert_eq!(f.alerts(), [alert("two, in staging", f.staging)]);
    let split = f.split_off(group, "RangeError").await;
    for _ in 0..3 {
        assert_eq!(f.ingest(f.staging, "RangeError").await, split);
    }
    assert!(f.alerts().is_empty());
    // Production is new to it.
    assert_eq!(f.ingest(f.production, "RangeError").await, split);
    assert_eq!(f.alerts(), [alert("two, in production", f.production)]);

    // In production before the upgrade, so never announced there.
    let group = f.ingest(f.internal, "SyntaxError").await;
    super::record(
        f.db.as_ref(),
        [(group, Some(f.production), Utc::now())],
        &[],
    )
    .await
    .expect("record");
    f.db.execute_unprepared("UPDATE error_group_environments SET backfilled = TRUE")
        .await
        .expect("as the migration leaves it");
    let split = f.split_off(group, "ReferenceError").await;
    for _ in 0..3 {
        assert_eq!(f.ingest(f.production, "ReferenceError").await, split);
    }
    assert!(f.alerts().is_empty());
}

/// Between the migration and its own restart, the earlier release stores
/// events without recording their environment.
#[tokio::test]
async fn an_event_stored_during_the_upgrade_counts_as_known_before_it() {
    let Some(f) = fixture("events of the earlier server").await else {
        return;
    };
    let returning = f.ingest(f.internal, "TypeError").await;
    let silent = f.ingest(f.internal, "RangeError").await;
    for kind in ["TypeError", "RangeError"] {
        f.ingest(f.production, kind).await;
    }
    let forget_production = || async {
        f.db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "DELETE FROM error_group_environments WHERE environment_id = $1",
            [f.production.into()],
        ))
        .await
        .expect("as the earlier server leaves it");
    };
    forget_production().await;
    f.new_issue_rule("in production", f.production).await;
    f.rule(
        "three, in production",
        "new_issue",
        serde_json::json!({}),
        f.production,
        RuleActions {
            min_event_count: Some(3),
            ..Default::default()
        },
    )
    .await;

    // The next event finds the pair missing, and that it is not the first.
    f.ingest(f.production, "TypeError").await;
    f.ingest_batch(&[(f.production, "TypeError"), (f.staging, "TypeError")])
        .await;
    assert!(f.alerts().is_empty());
    assert_eq!(f.listed(f.production, None).await, [returning]);

    // An error that never comes back is found all the same.
    let workflow = GroupWorkflowService::new(f.db.clone());
    assert_eq!(workflow.reconcile_environments().await.unwrap(), Some(1));
    assert_eq!(f.listed(f.production, None).await, [returning, silent]);
    assert_eq!(workflow.reconcile_environments().await.unwrap(), Some(0));
    f.ingest(f.production, "RangeError").await;
    assert!(f.alerts().is_empty());

    // A week after the upgrade no such server is left, and nothing is read.
    f.db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE seaql_migrations SET applied_at = applied_at - 8 * 86400 WHERE version = $1",
        [super::RECORDING_BEGAN.into()],
    ))
    .await
    .expect("age the migration");
    assert_eq!(workflow.reconcile_environments().await.unwrap(), None);
    // A new environment is still news.
    let fresh = f.ingest(f.internal, "SyntaxError").await;
    assert_eq!(f.ingest(f.production, "SyntaxError").await, fresh);
    assert_eq!(f.alerts(), [alert("in production", f.production)]);
}

/// The environment a group was first seen in is no exception.
#[tokio::test]
async fn a_split_group_is_announced_in_its_first_environment_only_if_the_original_was_not() {
    let Some(f) = fixture("minimum count in the first environment").await else {
        return;
    };
    f.minimum_rule("three, in internal", f.internal, 3).await;

    // Still waiting, also after an upgrade: the split group may reach it.
    let waiting = f.ingest(f.internal, "TypeError").await;
    f.db.execute_unprepared("UPDATE error_group_environments SET backfilled = TRUE")
        .await
        .expect("as the migration leaves it");
    let split = f.split_off(waiting, "RangeError").await;
    for _ in 0..2 {
        assert_eq!(f.ingest(f.internal, "RangeError").await, split);
    }
    assert!(f.alerts().is_empty());
    f.ingest(f.internal, "RangeError").await;
    assert_eq!(f.alerts(), [alert("three, in internal", f.internal)]);

    // Announced, so neither the split group nor one split from that is.
    for _ in 0..2 {
        f.ingest(f.internal, "TypeError").await;
    }
    assert_eq!(f.alerts(), [alert("three, in internal", f.internal)]);
    let split = f.split_off(waiting, "SyntaxError").await;
    for _ in 0..4 {
        assert_eq!(f.ingest(f.internal, "SyntaxError").await, split);
    }
    let again = f.split_off(split, "ReferenceError").await;
    for _ in 0..4 {
        assert_eq!(f.ingest(f.internal, "ReferenceError").await, again);
    }
    assert!(f.alerts().is_empty());
}

#[tokio::test]
async fn a_merged_group_keeps_its_announcements_and_hands_its_environments_to_a_split() {
    let Some(f) = fixture("announcements of merged groups").await else {
        return;
    };
    f.minimum_rule("two, in production", f.production, 2).await;
    let workflow = GroupWorkflowService::new(f.db.clone());
    let target = f.ingest(f.internal, "TypeError").await;
    let source = f.ingest(f.production, "RangeError").await;
    f.ingest(f.production, "RangeError").await;
    assert_eq!(f.alerts(), [alert("two, in production", f.production)]);

    workflow
        .merge_groups(f.project, target, vec![source])
        .await
        .expect("merge");
    for _ in 0..3 {
        assert_eq!(f.ingest(f.production, "TypeError").await, target);
    }
    assert!(f.alerts().is_empty());

    // Of the merged group alone: the target has no staging event of its own.
    let target = f.ingest(f.internal, "SyntaxError").await;
    let source = f.ingest(f.staging, "URIError").await;
    workflow
        .merge_groups(f.project, target, vec![source])
        .await
        .expect("merge");
    let split = f.split_off(target, "EvalError").await;
    assert_eq!(f.listed(f.staging, None).await, [target, split]);
}

/// An event with a new fingerprint is stored ahead of the batch and can join
/// a group by similarity; the earlier event still counts as the first one.
#[tokio::test]
async fn the_first_event_of_a_batch_reaches_an_environment() {
    let Some(f) = fixture("order within a batch").await else {
        return;
    };
    f.rule(
        "errors, in staging",
        "new_issue",
        serde_json::json!({}),
        f.staging,
        RuleActions {
            min_level: Some("error".into()),
            ..Default::default()
        },
    )
    .await;
    let at = |environment: i32, file: &str, level: &str| CreateErrorEventData {
        // Sentry events are never grouped by similarity.
        source: Some("otel".into()),
        stack_trace: Some(serde_json::json!([
            {"filename": file, "function": "handler", "lineno": 7}
        ])),
        raw_sentry_event: Some(serde_json::json!({ "level": level })),
        ..event(f.project, environment, "TypeError")
    };
    let group = f
        .tracking
        .process_error_event(at(f.internal, "/app/a.js", "error"))
        .await
        .expect("ingest");
    let stored = f
        .tracking
        .process_error_events_batch(vec![
            at(f.staging, "/app/a.js", "error"),
            at(f.staging, "/app/b.js", "info"),
        ])
        .await
        .expect("batch");
    for receipt in stored {
        assert_eq!(receipt.expect("stored").group_id, group);
    }
    assert_eq!(f.alerts(), [alert("errors, in staging", f.staging)]);
}

/// The earlier server can store an event it received days ago, and its group
/// can be merged into another one before the pass that records it.
#[tokio::test]
async fn an_old_or_merged_event_stored_during_the_upgrade_counts_as_known() {
    let Some(f) = fixture("late events of the earlier server").await else {
        return;
    };
    let received_days_ago = |kind: &str| CreateErrorEventData {
        received_at: Some(Utc::now() - Duration::days(6)),
        ..event(f.project, f.production, kind)
    };
    let returning = f.ingest(f.internal, "TypeError").await;
    let silent = f.ingest(f.internal, "RangeError").await;
    for kind in ["TypeError", "RangeError", "SyntaxError"] {
        f.tracking
            .process_error_event(received_days_ago(kind))
            .await
            .expect("ingest");
    }
    let source = f.listed(f.production, None).await;
    let source = *source
        .iter()
        .find(|group| ![returning, silent].contains(group))
        .expect("the third group");
    f.db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "DELETE FROM error_group_environments WHERE environment_id = $1",
        [f.production.into()],
    ))
    .await
    .expect("as the earlier server leaves it");
    f.new_issue_rule("in production", f.production).await;

    f.ingest(f.production, "TypeError").await;
    assert!(f.alerts().is_empty());

    let workflow = GroupWorkflowService::new(f.db.clone());
    let target = f.ingest(f.internal, "ReferenceError").await;
    workflow
        .merge_groups(f.project, target, vec![source])
        .await
        .expect("merge");
    f.ingest(f.production, "ReferenceError").await;
    assert!(f.alerts().is_empty());

    // `silent` and the merged group.
    assert_eq!(workflow.reconcile_environments().await.unwrap(), Some(2));
    assert!(f.listed(f.production, None).await.contains(&silent));
}
