// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Short IDs and commit-message resolution against a real database: numbers
//! are allocated once per project even under concurrent inserts, and a push
//! to the main branch resolves exactly the groups its messages name, in the
//! release of the commit.

use super::release_resolution_tests::create_deployment;
use super::short_id::{format_short_id, ResolvedByCommit};
use super::tests::{create_group, create_project, status_of, GroupSpec};
use super::*;
use crate::services::error_ingestion_service::ErrorIngestionService;
use crate::services::types::CreateErrorEventData;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use temps_core::jobs::PushedCommit;
use temps_entities::{error_groups, projects};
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

async fn group(db: &DatabaseConnection, id: i32) -> error_groups::Model {
    error_groups::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("load group")
        .expect("group exists")
}

async fn slug(db: &DatabaseConnection, project_id: i32) -> String {
    projects::Entity::find_by_id(project_id)
        .one(db)
        .await
        .expect("load project")
        .expect("project exists")
        .slug
}

fn commit(sha: &str, message: &str) -> PushedCommit {
    PushedCommit {
        sha: sha.into(),
        message: message.into(),
    }
}

fn event(project_id: i32, message: &str, release: Option<&str>) -> CreateErrorEventData {
    CreateErrorEventData {
        source: Some("sentry".to_string()),
        exception_type: Some("TypeError".to_string()),
        exception_value: Some(message.to_string()),
        release_version: release.map(str::to_string),
        project_id,
        ..Default::default()
    }
}

#[tokio::test]
async fn concurrent_groups_get_distinct_numbers_per_project() {
    let test_db = test_db!("short id allocation");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let other = create_project(db.as_ref()).await;

    let inserts: Vec<_> = (0..16)
        .map(|_| {
            let db = db.clone();
            tokio::spawn(
                async move { create_group(db.as_ref(), project, GroupSpec::default()).await },
            )
        })
        .collect();
    let mut numbers = Vec::new();
    for insert in inserts {
        let id = insert.await.expect("insert task");
        numbers.push(
            group(db.as_ref(), id)
                .await
                .short_id_number
                .expect("numbered"),
        );
    }
    numbers.sort_unstable();
    assert_eq!(numbers, (1..=16).collect::<Vec<i32>>());

    let elsewhere = create_group(db.as_ref(), other, GroupSpec::default()).await;
    assert_eq!(
        group(db.as_ref(), elsewhere).await.short_id_number,
        Some(1),
        "every project counts from 1"
    );

    // A deleted group's number is never handed out again.
    error_groups::Entity::delete_many()
        .filter(error_groups::Column::ProjectId.eq(project))
        .filter(error_groups::Column::ShortIdNumber.eq(16))
        .exec(db.as_ref())
        .await
        .expect("delete newest group");
    let next = create_group(db.as_ref(), project, GroupSpec::default()).await;
    assert_eq!(group(db.as_ref(), next).await.short_id_number, Some(17));
}

#[tokio::test]
async fn a_push_to_the_main_branch_resolves_the_named_groups_in_the_commits_release() {
    let test_db = test_db!("resolve from commits");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let other = create_project(db.as_ref()).await;
    let first = create_group(db.as_ref(), project, GroupSpec::default()).await;
    let second = create_group(db.as_ref(), project, GroupSpec::default()).await;
    let ignored = create_group(
        db.as_ref(),
        project,
        GroupSpec {
            status: "ignored",
            ..GroupSpec::default()
        },
    )
    .await;
    let foreign = create_group(db.as_ref(), other, GroupSpec::default()).await;
    let slug_upper = slug(db.as_ref(), project).await.to_uppercase();
    let other_upper = slug(db.as_ref(), other).await.to_uppercase();
    let service = GroupWorkflowService::new(db.clone());
    let commits = vec![
        commit(
            "aaa111",
            &format!("Handle empty carts\n\nFixes {slug_upper}-1"),
        ),
        commit(
            "bbb222",
            &format!("closes {other_upper}-1 and {slug_upper}-3, fixes {slug_upper}-999"),
        ),
    ];

    let on_branch = service
        .resolve_from_commits(project, Some("feature/carts"), "bbb222", &commits)
        .await
        .expect("push to a branch");
    assert!(on_branch.is_empty(), "a branch push resolves nothing");
    assert_eq!(status_of(db.as_ref(), first).await, "unresolved");

    let mut resolved = service
        .resolve_from_commits(project, Some("main"), "bbb222", &commits)
        .await
        .expect("push to main");
    resolved.sort_by_key(|r| r.group_id);
    assert_eq!(
        resolved,
        vec![
            ResolvedByCommit {
                group_id: first,
                short_id: format_short_id(&slug_upper, 1),
                commit: "aaa111".into(),
                release: "bbb222".into(),
            },
            ResolvedByCommit {
                group_id: ignored,
                short_id: format_short_id(&slug_upper, 3),
                commit: "bbb222".into(),
                release: "bbb222".into(),
            },
        ]
    );
    let first_model = group(db.as_ref(), first).await;
    assert_eq!(first_model.status, "resolved");
    assert!(
        first_model.status_changed_at.is_some(),
        "resolving by commit stamps when the status changed"
    );
    assert_eq!(group(db.as_ref(), second).await.status_changed_at, None);
    assert_eq!(
        first_model.resolved_in_release.as_deref(),
        Some("bbb222"),
        "resolved in the release the push deployed, not the naming commit's"
    );
    assert!(!first_model.resolved_in_next_release);
    let ignored_model = group(db.as_ref(), ignored).await;
    assert_eq!(ignored_model.status, "resolved");
    assert!(!ignored_model.ignore_forever);
    assert_eq!(status_of(db.as_ref(), second).await, "unresolved");
    assert_eq!(
        status_of(db.as_ref(), foreign).await,
        "unresolved",
        "another project's ID in the message is ignored"
    );

    let page = service
        .list_activity(project, first, 1, 20)
        .await
        .expect("activity");
    let entry = &page.entries[0];
    assert_eq!(entry.kind, ActivityKind::ResolvedByCommit);
    assert_eq!(entry.actor_user_id, None);
    assert_eq!(entry.details.commit.as_deref(), Some("aaa111"));
    assert_eq!(entry.details.release.as_deref(), Some("bbb222"));
    assert_eq!(
        entry.details.short_id.as_deref(),
        Some(format_short_id(&slug_upper, 1).as_str())
    );

    let again = service
        .resolve_from_commits(project, Some("main"), "bbb222", &commits)
        .await
        .expect("the same push again");
    assert!(again.is_empty(), "resolved groups are left alone");
}

#[tokio::test]
async fn only_an_event_from_the_fix_release_or_newer_reopens_the_group() {
    let test_db = test_db!("resolved in a commit's release");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    let id = ingestion
        .process_error_event(event(project, "cart total is undefined", Some("old111")))
        .await
        .expect("ingest from the old release");
    let number = group(db.as_ref(), id)
        .await
        .short_id_number
        .expect("numbered");
    let short = format_short_id(&slug(db.as_ref(), project).await, number);
    GroupWorkflowService::new(db.clone())
        .resolve_from_commits(
            project,
            Some("main"),
            "fix222",
            &[commit("fix222", &format!("Fixes {short}"))],
        )
        .await
        .expect("resolve from the push");

    // The fix is not deployed yet: events from the old release, or with no
    // release, keep the group resolved.
    for release in [Some("old111"), None] {
        ingestion
            .process_error_event(event(project, "cart total is undefined", release))
            .await
            .expect("ingest");
        assert_eq!(
            status_of(db.as_ref(), id).await,
            "resolved",
            "an event from {release:?} keeps it resolved"
        );
    }

    // The fix release reports the same error: a regression.
    ingestion
        .process_error_event(event(project, "cart total is undefined", Some("fix222")))
        .await
        .expect("ingest from the fix release");
    let reopened = group(db.as_ref(), id).await;
    assert_eq!(reopened.status, "unresolved");
    assert_eq!(
        reopened.resolved_in_release, None,
        "the condition is cleared"
    );
}

#[tokio::test]
async fn a_short_id_finds_its_group_in_a_bulk_selection() {
    let test_db = test_db!("short id search");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let _first = create_group(db.as_ref(), project, GroupSpec::default()).await;
    let second = create_group(db.as_ref(), project, GroupSpec::default()).await;
    let short = format_short_id(&slug(db.as_ref(), project).await, 2);

    let outcome = GroupWorkflowService::new(db.clone())
        .bulk_update_status(
            project,
            BulkGroupSelector::Filter(BulkGroupFilter {
                search: Some(short),
                ..BulkGroupFilter::default()
            }),
            BulkGroupAction::Resolve,
            None,
            crate::services::group_workflow::ReleaseResolution::Plain,
        )
        .await
        .expect("bulk resolve by short id");
    assert_eq!(outcome.updated_ids, vec![second]);
}

/// Numbers are per project: another project's prefix with this project's
/// number finds nothing, so a bulk change never touches the wrong issue.
#[tokio::test]
async fn a_short_id_with_another_projects_prefix_finds_nothing() {
    let test_db = test_db!("short id search with another prefix");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let _first = create_group(db.as_ref(), project, GroupSpec::default()).await;
    let _second = create_group(db.as_ref(), project, GroupSpec::default()).await;
    let other = format_short_id("zzother", 2);

    let outcome = GroupWorkflowService::new(db.clone())
        .bulk_update_status(
            project,
            BulkGroupSelector::Filter(BulkGroupFilter {
                search: Some(other.clone()),
                ..BulkGroupFilter::default()
            }),
            BulkGroupAction::Resolve,
            None,
            crate::services::group_workflow::ReleaseResolution::Plain,
        )
        .await
        .expect("bulk resolve by another project's short id");
    assert!(outcome.updated_ids.is_empty(), "{:?}", outcome.updated_ids);

    let refine = crate::services::types::GroupListRefinement {
        search: Some(other),
        ..Default::default()
    };
    let (_, total) = crate::services::error_crud_service::ErrorCRUDService::new(db.clone())
        .list_error_groups(
            project, None, None, None, None, None, None, None, None, &refine,
        )
        .await
        .expect("search by another project's short id");
    assert_eq!(total, 0);
}

#[tokio::test]
async fn the_list_and_the_detail_show_the_short_id_and_search_finds_it() {
    let test_db = test_db!("short id in reads");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let first = create_group(db.as_ref(), project, GroupSpec::default()).await;
    let second = create_group(db.as_ref(), project, GroupSpec::default()).await;
    let slug = slug(db.as_ref(), project).await;
    let crud = crate::services::error_crud_service::ErrorCRUDService::new(db.clone());

    let detail = crud.get_error_group(second, project).await.expect("detail");
    assert_eq!(detail.short_id, Some(format_short_id(&slug, 2)));

    let refine = crate::services::types::GroupListRefinement {
        search: Some(format_short_id(&slug, 1).to_lowercase()),
        ..Default::default()
    };
    let (groups, total) = crud
        .list_error_groups(
            project, None, None, None, None, None, None, None, None, &refine,
        )
        .await
        .expect("search by short id");
    assert_eq!(total, 1);
    assert_eq!(groups[0].id, first);
    assert_eq!(groups[0].short_id, Some(format_short_id(&slug, 1)));
}

#[tokio::test]
async fn a_newer_release_reopens_a_group_resolved_by_a_commit_that_never_reported() {
    let test_db = test_db!("resolved by commit, reopened by a newer release");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    let id = ingestion
        .process_error_event(event(project, "cart total is undefined", Some("old111")))
        .await
        .expect("ingest from the old release");
    let number = group(db.as_ref(), id)
        .await
        .short_id_number
        .expect("numbered");
    let short = format_short_id(&slug(db.as_ref(), project).await, number);
    GroupWorkflowService::new(db.clone())
        .resolve_from_commits(
            project,
            Some("main"),
            "fix222",
            &[commit("fix222", &format!("Fixes {short}"))],
        )
        .await
        .expect("resolve from the push");
    // The fix commit is a release now, though no event came from it.
    let registered = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM error_releases WHERE project_id = $1 AND version = 'fix222'",
            [project.into()],
        ))
        .await
        .expect("query")
        .expect("row")
        .try_get::<i64>("", "n")
        .expect("n");
    assert_eq!(registered, 1);

    // An older release keeps it resolved.
    ingestion
        .process_error_event(event(project, "cart total is undefined", Some("old111")))
        .await
        .expect("ingest from the old release");
    assert_eq!(status_of(db.as_ref(), id).await, "resolved");

    // A release after the fix reports the error, while the fix release
    // itself never did: a regression.
    ingestion
        .process_error_event(event(project, "cart total is undefined", Some("new333")))
        .await
        .expect("ingest from a newer release");
    assert_eq!(status_of(db.as_ref(), id).await, "unresolved");
}

#[tokio::test]
async fn a_redelivered_push_does_not_resolve_a_group_that_regressed_since() {
    let test_db = test_db!("redelivered push after a regression");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    let id = ingestion
        .process_error_event(event(project, "cart total is undefined", Some("old111")))
        .await
        .expect("ingest from the old release");
    let number = group(db.as_ref(), id)
        .await
        .short_id_number
        .expect("numbered");
    let short = format_short_id(&slug(db.as_ref(), project).await, number);
    let push = [commit("fix222", &format!("Fixes {short}"))];
    let workflow = GroupWorkflowService::new(db.clone());
    let first = workflow
        .resolve_from_commits(project, Some("main"), "fix222", &push)
        .await
        .expect("resolve from the push");
    assert_eq!(first.len(), 1);

    // The fix release itself reports the error: a regression.
    ingestion
        .process_error_event(event(project, "cart total is undefined", Some("fix222")))
        .await
        .expect("ingest from the fix release");
    assert_eq!(status_of(db.as_ref(), id).await, "unresolved");

    // The provider redelivers the same push.
    let again = workflow
        .resolve_from_commits(project, Some("main"), "fix222", &push)
        .await
        .expect("redelivered push");
    assert!(
        again.is_empty(),
        "the commit was applied already: {again:?}"
    );
    assert_eq!(
        status_of(db.as_ref(), id).await,
        "unresolved",
        "the regression stays open"
    );
    let resolutions = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM error_group_activity \
             WHERE error_group_id = $1 AND kind = 'resolved_by_commit'",
            [id.into()],
        ))
        .await
        .expect("query")
        .expect("row")
        .try_get::<i64>("", "n")
        .expect("n");
    assert_eq!(resolutions, 1, "one resolution per commit");

    // Another commit naming the group still resolves it.
    let later = workflow
        .resolve_from_commits(
            project,
            Some("main"),
            "fix444",
            &[commit("fix444", &format!("Really fixes {short}"))],
        )
        .await
        .expect("a later fix");
    assert_eq!(later.len(), 1);
    assert_eq!(status_of(db.as_ref(), id).await, "resolved");
}

/// In a push of several commits only the newest is deployed, and its
/// deployment is usually created before error tracking reads the push. The
/// fix ships in that deployment, so its events reopen the group.
#[tokio::test]
async fn the_deployment_that_carries_a_fix_named_by_an_earlier_commit_reopens_the_group() {
    let test_db = test_db!("resolved by an earlier commit of a push");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let ingestion = ErrorIngestionService::new(db.clone());
    create_deployment(db.as_ref(), project, "old111", 3600).await;
    let id = ingestion
        .process_error_event(event(project, "cart total is undefined", Some("old111")))
        .await
        .expect("ingest from the old release");
    let number = group(db.as_ref(), id)
        .await
        .short_id_number
        .expect("numbered");
    let short = format_short_id(&slug(db.as_ref(), project).await, number);
    // The push's tip was deployed a minute before the listener ran.
    create_deployment(db.as_ref(), project, "tip333", 60).await;
    let resolved = GroupWorkflowService::new(db.clone())
        .resolve_from_commits(
            project,
            Some("main"),
            "tip333",
            &[
                commit("fix222", &format!("Fixes {short}")),
                commit("tip333", "Update the changelog"),
            ],
        )
        .await
        .expect("resolve from the push");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].commit, "fix222");
    assert_eq!(resolved[0].release, "tip333");

    ingestion
        .process_error_event(event(project, "cart total is undefined", Some("old111")))
        .await
        .expect("ingest from the old release");
    assert_eq!(status_of(db.as_ref(), id).await, "resolved");

    ingestion
        .process_error_event(event(project, "cart total is undefined", Some("tip333")))
        .await
        .expect("ingest from the deployed fix");
    assert_eq!(
        status_of(db.as_ref(), id).await,
        "unresolved",
        "the deployment carrying the fix reports the error: a regression"
    );
}

/// A search for a short ID lists that group first, even when groups whose
/// text mentions the ID were seen more recently.
#[tokio::test]
async fn a_short_id_search_ranks_its_group_first() {
    let test_db = test_db!("short id ranked first");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let slug = slug(db.as_ref(), project).await;
    let short = format_short_id(&slug, 1);
    let exact = create_group(
        db.as_ref(),
        project,
        GroupSpec {
            last_seen_offset_secs: 3600,
            ..GroupSpec::default()
        },
    )
    .await;
    let title = format!("Error: retry of {short} failed");
    for _ in 0..6 {
        create_group(
            db.as_ref(),
            project,
            GroupSpec {
                title: &title,
                ..GroupSpec::default()
            },
        )
        .await;
    }
    let refine = crate::services::types::GroupListRefinement {
        search: Some(short.clone()),
        ..Default::default()
    };
    let (groups, total) = crate::services::error_crud_service::ErrorCRUDService::new(db.clone())
        .list_error_groups(
            project,
            None,
            Some(5),
            None,
            None,
            None,
            None,
            None,
            None,
            &refine,
        )
        .await
        .expect("search by short id");
    assert_eq!(total, 7, "the mentions still match");
    assert_eq!(groups.len(), 5);
    assert_eq!(groups[0].id, exact, "the group with that ID comes first");
    assert_eq!(groups[0].short_id, Some(short));
}

/// A group merged into another is hidden from the list, but its exact short
/// ID still finds it: an old "Fixes SHOP-12" link and `errors unmerge
/// --group-id SHOP-12` name exactly that group.
#[tokio::test]
async fn a_merged_groups_short_id_still_finds_it_and_nothing_else_lists_it() {
    let test_db = test_db!("merged group by short id");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let slug = slug(db.as_ref(), project).await;
    let target = create_group(
        db.as_ref(),
        project,
        GroupSpec {
            title: "PaymentFailed: card declined",
            ..GroupSpec::default()
        },
    )
    .await;
    let source = create_group(
        db.as_ref(),
        project,
        GroupSpec {
            title: "PaymentFailed: card declined",
            ..GroupSpec::default()
        },
    )
    .await;
    GroupWorkflowService::new(db.clone())
        .merge_groups(project, target, vec![source])
        .await
        .expect("merge succeeds");
    let short = group(db.as_ref(), source)
        .await
        .short_id_number
        .map(|number| format_short_id(&slug, number))
        .expect("the merged group has a short id");

    let crud = crate::services::error_crud_service::ErrorCRUDService::new(db.clone());
    let search = |text: &str| crate::services::types::GroupListRefinement {
        search: Some(text.to_string()),
        ..Default::default()
    };
    let list = |refine: crate::services::types::GroupListRefinement| {
        let crud = &crud;
        async move {
            crud.list_error_groups(
                project,
                None,
                Some(5),
                None,
                None,
                None,
                None,
                None,
                None,
                &refine,
            )
            .await
            .expect("list")
            .0
            .into_iter()
            .map(|g| g.id)
            .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        list(search(&short)).await,
        vec![source],
        "its short ID finds it"
    );
    assert_eq!(
        list(search("card declined")).await,
        vec![target],
        "a text search still shows only the surviving group"
    );
    assert_eq!(list(Default::default()).await, vec![target]);
}

#[tokio::test]
async fn activity_and_events_name_groups_by_short_id() {
    let test_db = test_db!("short IDs in activity");
    let db = test_db.connection_arc();
    let project = create_project(db.as_ref()).await;
    let slug = projects::Entity::find_by_id(project)
        .one(db.as_ref())
        .await
        .expect("load project")
        .expect("project")
        .slug;
    let kept = create_group(db.as_ref(), project, GroupSpec::default()).await;
    let merged = create_group(db.as_ref(), project, GroupSpec::default()).await;
    let merged_number = group(db.as_ref(), merged)
        .await
        .short_id_number
        .expect("numbered");
    let service = GroupWorkflowService::new(db.clone());
    service
        .record_activity(
            project,
            &[kept],
            ActivityKind::Merged,
            None,
            ActivityDetails {
                group_ids: vec![merged, i32::MAX],
                fingerprints: Some(2),
                ..Default::default()
            },
        )
        .await
        .expect("merge entry");

    let page = service
        .list_activity(project, kept, 1, 20)
        .await
        .expect("activity");
    let details = &page.entries[0].details;
    assert_eq!(
        details.group_short_ids.get(&merged),
        Some(&format_short_id(&slug, merged_number))
    );
    assert_eq!(
        details.group_short_ids.len(),
        1,
        "a group that no longer exists has none"
    );
    let json = serde_json::to_value(details).expect("json");
    assert_eq!(
        json["group_short_ids"][merged.to_string()],
        format_short_id(&slug, merged_number)
    );

    let tracking = crate::services::error_tracking_service::ErrorTrackingService::new(db.clone());
    assert_eq!(
        tracking
            .group_short_id(project, merged)
            .await
            .expect("short id"),
        Some(format_short_id(&slug, merged_number))
    );
    let other = create_project(db.as_ref()).await;
    assert!(matches!(
        tracking.group_short_id(other, merged).await,
        Err(crate::services::types::ErrorTrackingError::GroupNotInProject { .. })
    ));
}
