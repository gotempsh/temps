// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An approved project write that waits for a database lock when its time is
//! over (ADR-136). Its request is recorded as interrupted by then, so it must
//! not be made after all.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::TransactionTrait;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, Statement};
use temps_core::docker_socket_grant::DeployCaller;
use temps_core::{ApprovedChange, Clearance, ClearanceRefused};
use temps_entities::projects;
use temps_entities::source_type::SourceType;
use temps_test_utils::TestDatabase;

use super::tests::{create_request, create_test_services, MockJobQueue};
use super::{CheckedSource, GitSourceGrant, ProjectService, SourceCheck};
use crate::services::types::{Project, ProjectError, SlugClaimCaller, UpdateProjectSettingsParams};

/// Docker starts a database where none is given.
async fn database_available() -> bool {
    temps_test_utils::external_database_configured() || temps_test_utils::docker_available().await
}

/// Takes `lock` in a transaction of its own and runs `write`. Once `write`
/// waits for it, calls `meanwhile` and gives the lock back.
async fn held_up_by<T>(
    db: &DatabaseConnection,
    lock: Statement,
    meanwhile: impl FnOnce(),
    write: impl Future<Output = T>,
) -> T {
    let holder = db.begin().await.unwrap();
    holder.execute(lock).await.unwrap();
    let pid: i32 = holder
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_backend_pid() AS pid",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "pid")
        .unwrap();
    let waiting = Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        [pid.into()],
    );
    let held_up = async {
        while db.query_one(waiting.clone()).await.unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::pin!(write);
    tokio::select! {
        _ = &mut write => panic!("answered before the lock was given back"),
        held = tokio::time::timeout(Duration::from_secs(30), held_up) => {
            held.expect("the write never met the lock");
        }
    }
    meanwhile();
    holder.commit().await.unwrap();
    write.await
}

fn is_too_late<T>(answer: &Result<T, ProjectError>) -> bool {
    matches!(
        answer,
        Err(ProjectError::Clearance(ClearanceRefused::RunEnded {
            request_id: 41,
            ..
        }))
    )
}

type Saving<'a> = Pin<Box<dyn Future<Output = Result<(), ProjectError>> + 'a>>;

fn settings<'a>(
    service: &'a ProjectService,
    project: &Project,
    checked_source: SourceCheck,
    params: UpdateProjectSettingsParams,
) -> Saving<'a> {
    let project_id = project.id;
    Box::pin(async move {
        let params = UpdateProjectSettingsParams {
            checked_source,
            ..params
        };
        let saved = service.update_project_settings(project_id, params).await;
        saved.map(|_| ())
    })
}

/// Every kind of save that waits for the project's row.
#[tokio::test]
async fn an_approved_save_still_waiting_for_the_project_when_its_time_is_over_is_not_made() {
    if !database_available().await {
        println!("No database and no Docker, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let id = service
        .create_project(create_request("shop"))
        .await
        .unwrap()
        .id;
    let stored = || async {
        projects::Entity::find_by_id(id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap()
    };

    type Save = for<'a> fn(&'a ProjectService, &Project, SourceCheck) -> Saving<'a>;
    let saves: [(&str, Save); 7] = [
        ("the directory", |service, project, check| {
            let params = UpdateProjectSettingsParams {
                directory: Some(format!("{}/next", project.directory.trim_end_matches('/'))),
                ..Default::default()
            };
            settings(service, project, check, params)
        }),
        ("the slug", |service, project, check| {
            let params = UpdateProjectSettingsParams {
                slug: Some(format!("{}-next", project.slug)),
                ..Default::default()
            };
            settings(service, project, check, params)
        }),
        ("the name", |service, project, check| {
            let params = UpdateProjectSettingsParams {
                name: Some(format!("{} next", project.name)),
                ..Default::default()
            };
            settings(service, project, check, params)
        }),
        ("the previews", |service, project, check| {
            let params = UpdateProjectSettingsParams {
                enable_preview_environments: Some(!project.enable_preview_environments),
                ..Default::default()
            };
            settings(service, project, check, params)
        }),
        ("the vulnerability scan", |service, project, check| {
            let params = UpdateProjectSettingsParams {
                vulnerability_scanning_enabled: Some(true),
                ..Default::default()
            };
            settings(service, project, check, params)
        }),
        ("the repository", |service, project, check| {
            let (project_id, branch) = (project.id, project.main_branch.clone());
            let directory = project.directory.clone();
            Box::pin(async move {
                let saved = service
                    .update_git_settings_checked(
                        project_id,
                        None,
                        branch,
                        "example-owner".to_string(),
                        "another-repository".to_string(),
                        None,
                        directory,
                        None,
                        None,
                        None,
                        None,
                        DeployCaller::default(),
                        GitSourceGrant::trusted(),
                        &check,
                    )
                    .await;
                saved.map(|_| ())
            })
        }),
        ("the source type", |service, project, check| {
            let project_id = project.id;
            Box::pin(async move {
                let caller = DeployCaller::default();
                let saved = service
                    .set_source_type_checked(project_id, SourceType::DockerImage, caller, &check)
                    .await;
                saved.map(|_| ())
            })
        }),
    ];
    for (what, save) in saves {
        for in_time in [false, true] {
            let before = stored().await;
            let project = ProjectService::map_db_project_to_project(before.clone());
            let approved = ApprovedChange::new(41, "change_project_source");
            let check = SourceCheck::Against(CheckedSource {
                approved: Some(Box::new(Clearance::approved(&approved))),
                ..CheckedSource::of_project(&project)
            });
            let row = Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id FROM projects WHERE id = $1 FOR UPDATE",
                [id.into()],
            );
            let meanwhile = || {
                if !in_time {
                    assert!(approved.run().end(), "{what}: it only waits");
                }
            };
            let answer =
                held_up_by(db.as_ref(), row, meanwhile, save(&service, &project, check)).await;
            if in_time {
                answer.unwrap_or_else(|error| panic!("{what}: {error:?}"));
                assert_ne!(stored().await, before, "{what}");
                assert!(!approved.run().end(), "{what}: it is made already");
            } else {
                assert!(is_too_late(&answer), "{what}: {answer:?}");
                assert_eq!(stored().await, before, "{what}");
            }
        }
    }
}

/// A creation is checked long before it is inserted, and waits for its name in
/// between.
#[tokio::test]
async fn an_approved_creation_still_waiting_for_its_name_when_its_time_is_over_is_not_made() {
    if !database_available().await {
        println!("No database and no Docker, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    for in_time in [false, true] {
        let approved = ApprovedChange::new(41, "create_project");
        let caller = SlugClaimCaller::project_writer().cleared(Clearance::approved(&approved));
        let name = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            ["temps-project-name:shop".into()],
        );
        let meanwhile = || {
            if !in_time {
                assert!(approved.run().end(), "it only waits");
            }
        };
        let creation = service.create_project_as(create_request("shop"), &caller);
        let answer = held_up_by(db.as_ref(), name, meanwhile, creation).await;
        let created = projects::Entity::find().all(db.as_ref()).await.unwrap();
        if in_time {
            answer.expect("approved, and in time");
            assert_eq!(created.len(), 1);
        } else {
            assert!(is_too_late(&answer), "{:?}", answer.err());
            assert!(created.is_empty(), "nothing was created");
        }
    }
}

/// Where a deployment comes from is checked between the comparison and the
/// queue, and so is the Git provider asked. A trigger that had started by then
/// could no longer be stopped.
#[tokio::test]
async fn an_approved_pipeline_whose_time_is_over_while_it_is_checked_is_not_queued() {
    use temps_core::{GateDecision, WorkloadSource, WorkloadSourceScope, WorkloadSources};

    if !database_available().await {
        println!("No database and no Docker, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let project = service
        .create_project(create_request("shop"))
        .await
        .unwrap();
    let environment = temps_entities::environments::Entity::find()
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("a new project has an environment");

    for in_time in [false, true] {
        let queue = Arc::new(MockJobQueue::new());
        let approved = ApprovedChange::new(41, "deploy_to_protected_environment");
        let run = approved.run().clone();
        let service = create_test_services(db.clone(), queue.clone())
            .await
            .with_workload_sources(WorkloadSources::gated_by(Arc::new(
                move |_: WorkloadSourceScope, _: &[WorkloadSource]| {
                    assert!(!run.has_started(), "it is not queued yet");
                    if !in_time {
                        assert!(run.end(), "it can still be stopped");
                    }
                    GateDecision::Allow
                },
            )));
        let answer = service
            .trigger_pipeline_as(
                project.id,
                environment.id,
                None,
                None,
                None,
                DeployCaller::default(),
                None,
                &Clearance::approved(&approved),
            )
            .await;
        let queued = queue.get_jobs().await.len();
        if in_time {
            answer.expect("approved, and in time");
            assert_eq!(queued, 1);
            assert!(!approved.run().end(), "it is queued already");
        } else {
            assert!(
                matches!(
                    answer,
                    Err(ProjectError::Clearance(ClearanceRefused::RunEnded {
                        request_id: 41,
                        ..
                    }))
                ),
                "{answer:?}"
            );
            assert_eq!(queued, 0);
        }
    }
}
