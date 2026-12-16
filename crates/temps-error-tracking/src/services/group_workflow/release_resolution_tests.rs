// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "Resolve in the current release" and "resolve in release X" against a
//! real database: an event from the fix release or a newer one reopens the
//! group, an older release or no release does not, and releases compare by
//! deployment time, else semantic version, else first seen.

use super::tests::{create_project, status_of};
use super::*;
use crate::services::error_ingestion_service::ErrorIngestionService;
use crate::services::types::CreateErrorEventData;
use sea_orm::{EntityTrait, Statement};
use temps_entities::error_groups;
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

macro_rules! test_db {
    ($what:literal) => {
        match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!(concat!("Skipping ", $what, ": {}"), error);
                return;
            }
            Err(error) => panic!(concat!($what, " database setup failed: {}"), error),
        }
    };
}

fn event(project_id: i32, release: Option<&str>) -> CreateErrorEventData {
    CreateErrorEventData {
        source: Some("sentry".to_string()),
        exception_type: Some("TypeError".to_string()),
        exception_value: Some("cart total is undefined".to_string()),
        release_version: release.map(str::to_string),
        project_id,
        ..Default::default()
    }
}

async fn resolve(
    db: &Arc<DatabaseConnection>,
    project: i32,
    id: i32,
    resolution: ReleaseResolution,
) -> Result<BulkGroupOutcome, ErrorTrackingError> {
    GroupWorkflowService::new(db.clone())
        .bulk_update_status(
            project,
            BulkGroupSelector::Ids(vec![id]),
            BulkGroupAction::Resolve,
            None,
            resolution,
        )
        .await
}

/// Send one event per release and assert the group's status after each.
async fn expect_after_each(
    ingestion: &ErrorIngestionService,
    db: &DatabaseConnection,
    project: i32,
    id: i32,
    steps: &[(Option<&str>, &str)],
) {
    for (release, status) in steps {
        ingestion
            .process_error_event(event(project, *release))
            .await
            .expect("ingest");
        assert_eq!(
            status_of(db, id).await,
            *status,
            "after an event from {release:?}"
        );
    }
}

/// A ready deployment of `project` carrying `commit_sha`, created `age_secs` ago.
pub(super) async fn create_deployment(
    db: &DatabaseConnection,
    project: i32,
    commit_sha: &str,
    age_secs: i64,
) {
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO environments (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         SELECT 'production', 'production', 'prod-' || $1::text, 'prod.example.test', '[]', NOW(), NOW(), $1 \
         WHERE NOT EXISTS (SELECT 1 FROM environments WHERE project_id = $1)",
        [project.into()],
    ))
    .await
    .expect("insert environment");
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO deployments (project_id, environment_id, created_at, updated_at, ready_at, \
                                  slug, state, metadata, commit_sha) \
         SELECT $1, e.id, NOW() - make_interval(secs => $3), NOW(), NOW(), \
                'deploy-' || $2, 'completed', '{}'::json, $2 \
         FROM environments e WHERE e.project_id = $1 LIMIT 1",
        [project.into(), commit_sha.into(), (age_secs as f64).into()],
    ))
    .await
    .expect("insert deployment");
}

#[test]
fn a_request_sets_at_most_one_release_option_and_only_to_resolve() {
    assert_eq!(
        ReleaseResolution::from_request(false, false, None).expect("plain"),
        ReleaseResolution::Plain
    );
    assert_eq!(
        ReleaseResolution::from_request(false, true, None).expect("current"),
        ReleaseResolution::CurrentRelease
    );
    assert_eq!(
        ReleaseResolution::from_request(false, false, Some(" 2.0.0 ".into())).expect("named"),
        ReleaseResolution::InRelease("2.0.0".into())
    );
    for (next, current, named) in [
        (true, true, None),
        (true, false, Some("1.0.0".to_string())),
        (false, true, Some("1.0.0".to_string())),
    ] {
        let error =
            ReleaseResolution::from_request(next, current, named).expect_err("two options at once");
        assert!(error.to_string().contains("at most one"), "{error}");
    }
    for named in ["", "   ", &"x".repeat(MAX_RELEASE_CHARS + 1)] {
        let error = ReleaseResolution::from_request(false, false, Some(named.to_string()))
            .expect_err("not a release");
        assert!(error.to_string().contains("in_release"), "{error}");
    }
    let error = ReleaseResolution::InRelease("2.0.0".into())
        .check_for_status("ignored")
        .expect_err("only resolved");
    assert!(error.to_string().contains("'ignored'"), "{error}");
    ReleaseResolution::Plain
        .check_for_status("ignored")
        .expect("a plain write goes with any status");
}

#[tokio::test]
async fn resolved_in_the_current_release_reopens_for_it_or_a_newer_one_only() {
    let test_db = test_db!("current release");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    ingestion
        .process_error_event(event(project, Some("1.0.0")))
        .await
        .expect("ingest 1.0.0");
    let id = ingestion
        .process_error_event(event(project, Some("1.1.0")))
        .await
        .expect("ingest 1.1.0");

    let outcome = resolve(&db, project, id, ReleaseResolution::CurrentRelease)
        .await
        .expect("resolve in the current release");
    assert_eq!(outcome.updated_ids, vec![id]);
    assert_eq!(outcome.resolved_in_release.as_deref(), Some("1.1.0"));
    let resolved = error_groups::Entity::find_by_id(id)
        .one(db.as_ref())
        .await
        .expect("load")
        .expect("exists");
    assert_eq!(resolved.resolved_in_release.as_deref(), Some("1.1.0"));
    assert!(!resolved.resolved_in_next_release);

    let again = resolve(&db, project, id, ReleaseResolution::CurrentRelease)
        .await
        .expect("re-resolve");
    assert!(again.updated_ids.is_empty(), "nothing would change");

    expect_after_each(
        &ingestion,
        db.as_ref(),
        project,
        id,
        &[
            (Some("1.0.0"), "resolved"),
            (None, "resolved"),
            (Some("1.1.0"), "unresolved"),
        ],
    )
    .await;
    let reopened = error_groups::Entity::find_by_id(id)
        .one(db.as_ref())
        .await
        .expect("load")
        .expect("exists");
    assert_eq!(
        reopened.resolved_in_release, None,
        "the condition is cleared"
    );
}

/// The current release is the newest by the release order, not the last
/// one seen: after `2.0.0` an older `1.9.7` reports, and resolving in the
/// current release still means `2.0.0`, so a `1.9.7` event keeps the group
/// resolved.
#[tokio::test]
async fn the_current_release_is_the_newest_by_version_not_the_last_seen() {
    let test_db = test_db!("current release order");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    let id = ingestion
        .process_error_event(event(project, Some("2.0.0")))
        .await
        .expect("ingest 2.0.0");
    ingestion
        .process_error_event(event(project, Some("1.9.7")))
        .await
        .expect("ingest 1.9.7");

    let outcome = resolve(&db, project, id, ReleaseResolution::CurrentRelease)
        .await
        .expect("resolve in the current release");
    assert_eq!(outcome.resolved_in_release.as_deref(), Some("2.0.0"));
    expect_after_each(
        &ingestion,
        db.as_ref(),
        project,
        id,
        &[(Some("1.9.7"), "resolved"), (Some("2.0.0"), "unresolved")],
    )
    .await;
}

#[tokio::test]
async fn resolved_in_a_named_release_waits_for_it_and_orders_by_semver() {
    let test_db = test_db!("named release");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    let id = ingestion
        .process_error_event(event(project, Some("2.0.0")))
        .await
        .expect("ingest 2.0.0");

    // The fix ships in 2.1.0, which nobody has seen yet.
    let outcome = resolve(
        &db,
        project,
        id,
        ReleaseResolution::InRelease("2.1.0".into()),
    )
    .await
    .expect("resolve in 2.1.0");
    assert_eq!(outcome.resolved_in_release.as_deref(), Some("2.1.0"));

    // First seen after 2.0.0, but older by version: a hotfix of the 1.x line
    // and a release candidate of the fix do not carry it.
    expect_after_each(
        &ingestion,
        db.as_ref(),
        project,
        id,
        &[
            (Some("2.0.0"), "resolved"),
            (Some("1.9.7"), "resolved"),
            (Some("2.1.0-rc.1"), "resolved"),
            (Some("2.1.1"), "unresolved"),
        ],
    )
    .await;

    // Resolved in 2.1.0 again: 2.1.0 itself reopens it.
    resolve(
        &db,
        project,
        id,
        ReleaseResolution::InRelease("2.1.0".into()),
    )
    .await
    .expect("resolve in 2.1.0 again");
    expect_after_each(
        &ingestion,
        db.as_ref(),
        project,
        id,
        &[(Some("2.0.0"), "resolved"), (Some("2.1.0"), "unresolved")],
    )
    .await;
}

#[tokio::test]
async fn a_package_prefix_and_v_are_understood_and_other_packages_fall_back_to_first_seen() {
    let test_db = test_db!("release packages");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    let id = ingestion
        .process_error_event(event(project, Some("web@v3.0.0")))
        .await
        .expect("ingest");
    resolve(
        &db,
        project,
        id,
        ReleaseResolution::InRelease("web@3.2.0".into()),
    )
    .await
    .expect("resolve");
    expect_after_each(
        &ingestion,
        db.as_ref(),
        project,
        id,
        &[
            (Some("web@v3.1.9"), "resolved"),
            (Some("web@3.10.0"), "unresolved"),
        ],
    )
    .await;

    // Another package cannot be compared by version: it is newer when it
    // was first seen after the fix release.
    resolve(
        &db,
        project,
        id,
        ReleaseResolution::InRelease("web@3.10.0".into()),
    )
    .await
    .expect("resolve again");
    expect_after_each(
        &ingestion,
        db.as_ref(),
        project,
        id,
        &[(Some("api@1.0.0"), "unresolved")],
    )
    .await;
}

#[tokio::test]
async fn deployment_time_orders_commit_releases_whatever_order_they_were_seen_in() {
    let test_db = test_db!("deployment order");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    create_deployment(db.as_ref(), project, "aaa111", 7200).await;
    create_deployment(db.as_ref(), project, "bbb222", 3600).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    // The newer deployment reports first.
    let id = ingestion
        .process_error_event(event(project, Some("bbb222")))
        .await
        .expect("ingest bbb222");
    resolve(&db, project, id, ReleaseResolution::CurrentRelease)
        .await
        .expect("resolve in the current release");
    let ordered: bool = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT ordered_by_deployment FROM error_releases \
             WHERE project_id = $1 AND version = 'bbb222'",
            [project.into()],
        ))
        .await
        .expect("read release")
        .expect("release exists")
        .try_get("", "ordered_by_deployment")
        .expect("column");
    assert!(ordered, "a deployed commit is ordered by its deployment");

    // The older deployment's first event comes later; it does not carry the fix.
    expect_after_each(
        &ingestion,
        db.as_ref(),
        project,
        id,
        &[(Some("aaa111"), "resolved"), (Some("bbb222"), "unresolved")],
    )
    .await;
}

#[tokio::test]
async fn a_release_named_before_it_shipped_is_ordered_by_its_deployment() {
    let test_db = test_db!("named before deployed");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    let id = ingestion
        .process_error_event(event(project, None))
        .await
        .expect("ingest");
    // The fix is named while its commit has not shipped yet.
    resolve(
        &db,
        project,
        id,
        ReleaseResolution::InRelease("bbb222".into()),
    )
    .await
    .expect("resolve in the upcoming commit");
    // Then another commit is deployed, and the fix after it.
    create_deployment(db.as_ref(), project, "aaa111", -60).await;
    create_deployment(db.as_ref(), project, "bbb222", -120).await;

    // Events from the deployment before the fix do not reopen it; the fix does.
    expect_after_each(
        &ingestion,
        db.as_ref(),
        project,
        id,
        &[
            (Some("aaa111"), "resolved"),
            (Some("aaa111"), "resolved"),
            (Some("bbb222"), "unresolved"),
        ],
    )
    .await;
}

#[tokio::test]
async fn the_current_release_is_the_last_deployed_even_when_it_was_named_before_it_shipped() {
    let test_db = test_db!("current release named before deployed");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    let named = ingestion
        .process_error_event(event(project, None))
        .await
        .expect("ingest");
    // The upcoming commit is named as a fix before it ships...
    resolve(
        &db,
        project,
        named,
        ReleaseResolution::InRelease("bbb222".into()),
    )
    .await
    .expect("resolve in the upcoming commit");
    // ...then another commit is deployed, and the named one after it.
    create_deployment(db.as_ref(), project, "aaa111", -60).await;
    create_deployment(db.as_ref(), project, "bbb222", -120).await;

    let mut other = event(project, None);
    other.exception_type = Some("RangeError".to_string());
    let id = ingestion
        .process_error_event(other)
        .await
        .expect("ingest another issue");
    let outcome = resolve(&db, project, id, ReleaseResolution::CurrentRelease)
        .await
        .expect("resolve in the current release");
    assert_eq!(
        outcome.resolved_in_release.as_deref(),
        Some("bbb222"),
        "the commit deployed last is current, not the one deployed before it"
    );
}

#[tokio::test]
async fn registering_a_known_release_takes_no_lock_on_its_row() {
    let test_db = test_db!("release registration lock");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    create_deployment(db.as_ref(), project, "ddd444", 300).await;
    super::next_release::register_release(db.as_ref(), project, "ddd444", None)
        .await
        .expect("register");

    // A push resolving groups registers its releases after locking them, and a
    // console resolve syncs deployments before locking groups: neither may
    // hold a known release's row, or the two can deadlock.
    let tx = db.begin().await.expect("begin");
    super::next_release::register_releases(&tx, project, &["ddd444".to_string()])
        .await
        .expect("register again");
    super::next_release::current_release(&tx, project)
        .await
        .expect("current release");
    let other = db.begin().await.expect("begin other");
    other
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id FROM error_releases WHERE project_id = $1 AND version = 'ddd444' \
             FOR UPDATE NOWAIT",
            [project.into()],
        ))
        .await
        .expect("the release row is not locked by the registration");
    other.rollback().await.expect("rollback other");
    tx.rollback().await.expect("rollback");
}
