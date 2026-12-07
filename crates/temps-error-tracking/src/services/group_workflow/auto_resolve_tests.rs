// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Auto-resolve against a real database: only an opted-in project's
//! unresolved groups older than its window are resolved, a group reopened
//! by hand is left alone, and a new event reopens an auto-resolved group
//! through the regression path.

use super::tests::{create_group, create_project, status_of, GroupSpec};
use super::*;
use crate::services::error_tracking_service::ErrorTrackingService;
use crate::services::types::CreateErrorEventData;
use sea_orm::{EntityTrait, Statement};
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

/// A group last seen `hours` ago.
async fn group_idle_for(db: &DatabaseConnection, project_id: i32, hours: i64) -> i32 {
    create_group(
        db,
        project_id,
        GroupSpec {
            last_seen_offset_secs: hours * 3600,
            ..GroupSpec::default()
        },
    )
    .await
}

async fn activity_kinds(
    service: &GroupWorkflowService,
    project_id: i32,
    id: i32,
) -> Vec<ActivityKind> {
    service
        .list_activity(project_id, id, 1, 20)
        .await
        .expect("activity")
        .entries
        .into_iter()
        .map(|entry| entry.kind)
        .collect()
}

#[tokio::test]
async fn only_groups_idle_past_the_window_of_an_opted_in_project_are_resolved() {
    let test_db = test_db!("auto-resolve window");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let not_opted_in = create_project(db.as_ref()).await;
    let idle = group_idle_for(db.as_ref(), project, 30).await;
    let recent = group_idle_for(db.as_ref(), project, 2).await;
    let ignored = create_group(
        db.as_ref(),
        project,
        GroupSpec {
            status: "ignored",
            last_seen_offset_secs: 30 * 3600,
            ..GroupSpec::default()
        },
    )
    .await;
    let elsewhere = group_idle_for(db.as_ref(), not_opted_in, 30).await;
    let service = GroupWorkflowService::new(db.clone());

    let off = service
        .run_auto_resolve()
        .await
        .expect("pass with nothing on");
    assert_eq!(off.projects, 0, "auto-resolve is off by default");
    assert_eq!(status_of(db.as_ref(), idle).await, "unresolved");

    let setting = service
        .set_auto_resolve(project, Some(24))
        .await
        .expect("turn on");
    assert_eq!(setting.after_hours, Some(24));
    assert_eq!(setting.would_resolve, 1, "only the idle unresolved group");
    let preview = service
        .auto_resolve_setting(project, Some(1))
        .await
        .expect("preview a shorter window");
    assert_eq!(preview.would_resolve, 2);
    assert_eq!(preview.preview_hours, Some(1));

    let run = service.run_auto_resolve().await.expect("pass");
    assert_eq!(run.projects, 1);
    assert_eq!(run.resolved, vec![(project, idle)]);
    assert_eq!(status_of(db.as_ref(), idle).await, "resolved");
    let changed_at = temps_entities::error_groups::Entity::find_by_id(idle)
        .one(db.as_ref())
        .await
        .expect("load")
        .expect("exists")
        .status_changed_at
        .expect("auto-resolve stamps when the status changed");
    assert!(
        (chrono::Utc::now() - changed_at).num_seconds().abs() < 60,
        "{changed_at}"
    );
    assert_eq!(
        temps_entities::error_groups::Entity::find_by_id(recent)
            .one(db.as_ref())
            .await
            .expect("load")
            .expect("exists")
            .status_changed_at,
        None,
        "a group left alone keeps its stamp"
    );
    assert_eq!(
        status_of(db.as_ref(), recent).await,
        "unresolved",
        "window not reached"
    );
    assert_eq!(status_of(db.as_ref(), ignored).await, "ignored");
    assert_eq!(status_of(db.as_ref(), elsewhere).await, "unresolved");

    let entry = &service
        .list_activity(project, idle, 1, 20)
        .await
        .expect("activity")
        .entries[0];
    assert_eq!(entry.kind, ActivityKind::AutoResolved);
    assert_eq!(entry.actor_user_id, None);
    assert_eq!(entry.details.inactive_hours, Some(24));

    // Read back, the group says it resolved itself; resolved by hand
    // afterwards, it no longer does.
    let crud = crate::services::error_crud_service::ErrorCRUDService::new(db.clone());
    let read = crud.get_error_group(idle, project).await.expect("group");
    assert_eq!(
        read.resolution.and_then(|r| r.auto_resolved_after_hours),
        Some(24)
    );
    assert!(
        crud.get_error_group(recent, project)
            .await
            .expect("group")
            .resolution
            .is_none(),
        "an unresolved group has none"
    );
    service
        .record_activity(
            project,
            &[idle],
            ActivityKind::StatusChanged,
            None,
            ActivityDetails {
                status: Some("resolved".into()),
                ..ActivityDetails::default()
            },
        )
        .await
        .expect("resolved by hand");
    let by_hand = crud.get_error_group(idle, project).await.expect("group");
    assert_eq!(by_hand.resolution, None, "the newest status entry decides");

    let again = service.run_auto_resolve().await.expect("second pass");
    assert!(again.resolved.is_empty(), "nothing left to resolve");

    service
        .set_auto_resolve(project, None)
        .await
        .expect("turn off");
    let off_again = service
        .auto_resolve_setting(project, None)
        .await
        .expect("read");
    assert_eq!(off_again.after_hours, None);
    assert_eq!(off_again.would_resolve, 0);
}

#[tokio::test]
async fn a_group_reopened_by_hand_within_the_window_is_skipped() {
    let test_db = test_db!("auto-resolve manual reopen");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let user = crate::handlers::group_workflow_handler::tests::create_user(db.as_ref()).await;
    let reopened = group_idle_for(db.as_ref(), project, 48).await;
    let service = GroupWorkflowService::new(db.clone());
    service
        .record_activity(
            project,
            &[reopened],
            ActivityKind::StatusChanged,
            Some(user),
            ActivityDetails {
                status: Some("unresolved".into()),
                ..ActivityDetails::default()
            },
        )
        .await
        .expect("record the manual reopen");
    service
        .set_auto_resolve(project, Some(24))
        .await
        .expect("turn on");

    let run = service.run_auto_resolve().await.expect("pass");
    assert!(run.resolved.is_empty());
    assert_eq!(status_of(db.as_ref(), reopened).await, "unresolved");

    // Once the reopen is older than the window, the group is idle again.
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_group_activity SET created_at = NOW() - interval '25 hours' \
         WHERE error_group_id = $1",
        [reopened.into()],
    ))
    .await
    .expect("age the reopen");
    let run = service.run_auto_resolve().await.expect("later pass");
    assert_eq!(run.resolved, vec![(project, reopened)]);
}

/// A reopen by hand guards the group from the moment its status changes,
/// with no activity entry needed: a pass between the status write and the
/// entry, or after an entry that failed to write, leaves it open. Both the
/// single and the bulk write set the guard.
#[tokio::test]
async fn a_reopen_guards_the_group_before_its_activity_entry_is_written() {
    let test_db = test_db!("auto-resolve reopen guard");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let single = group_idle_for(db.as_ref(), project, 48).await;
    let bulk = group_idle_for(db.as_ref(), project, 48).await;
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_groups SET status = 'resolved' WHERE id = ANY($1)",
        [vec![single, bulk].into()],
    ))
    .await
    .expect("resolve both");
    crate::services::error_crud_service::ErrorCRUDService::new(db.clone())
        .update_error_group_status(
            single,
            project,
            "unresolved".into(),
            None,
            ReleaseResolution::default(),
        )
        .await
        .expect("reopen one");
    let service = GroupWorkflowService::new(db.clone());
    service
        .bulk_update_status(
            project,
            BulkGroupSelector::Ids(vec![bulk]),
            BulkGroupAction::Unresolve,
            None,
            ReleaseResolution::default(),
        )
        .await
        .expect("reopen the other");
    service
        .set_auto_resolve(project, Some(24))
        .await
        .expect("turn on");

    // No activity entry was written for either reopen.
    let run = service.run_auto_resolve().await.expect("pass");
    assert!(run.resolved.is_empty(), "{run:?}");
    assert_eq!(status_of(db.as_ref(), single).await, "unresolved");
    assert_eq!(status_of(db.as_ref(), bulk).await, "unresolved");

    // Once the reopen is older than the window, both are idle again.
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_groups SET status_changed_at = NOW() - interval '25 hours' \
         WHERE id = ANY($1)",
        [vec![single, bulk].into()],
    ))
    .await
    .expect("age the reopens");
    let mut resolved = service
        .run_auto_resolve()
        .await
        .expect("later pass")
        .resolved;
    resolved.sort();
    assert_eq!(resolved, vec![(project, single), (project, bulk)]);
}

/// The sweep lists every project's window before it starts. A project whose
/// setting was turned off or lengthened since is not resolved under the
/// window the sweep listed.
#[tokio::test]
async fn a_sweep_uses_the_setting_in_force_when_it_reaches_the_project() {
    let test_db = test_db!("auto-resolve setting changed mid-sweep");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let idle = group_idle_for(db.as_ref(), project, 48).await;
    let service = GroupWorkflowService::new(db.clone());
    service
        .set_auto_resolve(project, Some(24))
        .await
        .expect("turn on");

    // The sweep listed 24 hours; the window was lengthened, then turned off.
    service
        .set_auto_resolve(project, Some(72))
        .await
        .expect("lengthen");
    assert!(service
        .auto_resolve_project(project, 24)
        .await
        .expect("pass")
        .is_empty());
    service.set_auto_resolve(project, None).await.expect("off");
    assert!(service
        .auto_resolve_project(project, 24)
        .await
        .expect("pass")
        .is_empty());
    assert_eq!(status_of(db.as_ref(), idle).await, "unresolved");

    // Under the setting in force, the group is resolved.
    service
        .set_auto_resolve(project, Some(24))
        .await
        .expect("on again");
    assert_eq!(
        service
            .auto_resolve_project(project, 24)
            .await
            .expect("pass"),
        vec![idle]
    );
}

#[tokio::test]
async fn a_new_event_reopens_an_auto_resolved_group_as_a_regression() {
    let test_db = test_db!("auto-resolve regression");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let tracking = ErrorTrackingService::new(db.clone());
    let event = || CreateErrorEventData {
        source: Some("sentry".to_string()),
        exception_type: Some("TypeError".to_string()),
        exception_value: Some("cart total is undefined".to_string()),
        project_id: project,
        ..Default::default()
    };
    let id = tracking.process_error_event(event()).await.expect("ingest");
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_groups SET last_seen = NOW() - interval '3 hours' WHERE id = $1",
        [id.into()],
    ))
    .await
    .expect("age the group");
    let service = GroupWorkflowService::new(db.clone());
    service
        .set_auto_resolve(project, Some(1))
        .await
        .expect("turn on");
    assert_eq!(
        service.run_auto_resolve().await.expect("pass").resolved,
        vec![(project, id)]
    );

    let again = tracking
        .process_error_event(event())
        .await
        .expect("ingest again");
    assert_eq!(again, id, "the same issue");
    assert_eq!(status_of(db.as_ref(), id).await, "unresolved");
    let kinds = activity_kinds(&service, project, id).await;
    assert_eq!(
        kinds[..2],
        [ActivityKind::Regressed, ActivityKind::AutoResolved],
        "{kinds:?}"
    );
}

#[tokio::test]
async fn the_setting_needs_an_existing_project_and_a_valid_window() {
    let test_db = test_db!("auto-resolve setting");
    let db = test_db.connection_arc();
    let service = GroupWorkflowService::new(db.clone());
    let missing = service
        .set_auto_resolve(999_999, Some(24))
        .await
        .expect_err("no such project");
    assert!(
        matches!(
            missing,
            ErrorTrackingError::ProjectNotFound {
                project_id: 999_999
            }
        ),
        "{missing:?}"
    );
    let project = create_project(db.as_ref()).await;
    let invalid = service
        .set_auto_resolve(project, Some(721))
        .await
        .expect_err("over 30 days");
    assert!(matches!(invalid, ErrorTrackingError::Validation(_)));
}
