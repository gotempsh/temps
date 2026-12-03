// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

const DIRECTORY: &str = "/tmp/temps-deployments/deployment-12-1700000100";

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000 + seconds, 0).unwrap()
}

fn created() -> Option<SystemTime> {
    Some(at(100).into())
}

fn job(job_type: &str) -> JobEvidence {
    JobEvidence {
        job_type: job_type.to_string(),
        succeeded: true,
        started_at: Some(at(200)),
        finished_at: Some(at(300)),
        source_dir: None,
        compose_path: None,
        directory: None,
    }
}

fn download() -> JobEvidence {
    JobEvidence {
        started_at: Some(at(100)),
        finished_at: Some(at(150)),
        source_dir: Some(Path::new(DIRECTORY).join("repository")),
        ..job(DOWNLOAD_JOB)
    }
}

fn compose() -> JobEvidence {
    JobEvidence {
        compose_path: Some("deploy/stack.yml".to_string()),
        directory: Some("./apps/web".to_string()),
        ..job(COMPOSE_JOB)
    }
}

fn record(jobs: Vec<JobEvidence>) -> DeploymentRecord {
    DeploymentRecord {
        deployment_id: 12,
        created_at: at(90),
        finished_at: Some(at(400)),
        ended: true,
        current: false,
        jobs,
    }
}

fn account(record: &DeploymentRecord) -> Result<Accounted, Unaccounted> {
    record.account_for(Path::new(DIRECTORY), created())
}

fn never(record: &DeploymentRecord, expected: &str) {
    match account(record) {
        Err(Unaccounted::Ever(why)) => assert!(why.contains(expected), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_build_accounts_for_everything_until_it_ended() {
    let record = record(vec![
        download(),
        job("BuildImageJob"),
        job("DeployImageJob"),
    ]);
    assert_eq!(
        account(&record),
        Ok(Accounted {
            until: at(400).into(),
            generated: Vec::new(),
        })
    );
}

/// Services may write from then on.
#[test]
fn compose_accounts_for_the_source_and_the_files_temps_writes() {
    let accounted = account(&record(vec![download(), compose()])).unwrap();
    assert_eq!(accounted.until, SystemTime::from(at(150)));
    let base = Path::new(DIRECTORY).join("repository/apps/web");
    for name in [
        ".env.temps",
        "deploy/stack.yml",
        "docker-compose.temps-network.yml",
        "docker-compose.temps-secrets.yml",
    ] {
        assert!(accounted.generated.contains(&base.join(name)), "{name}");
    }
    // Applications keep settings there.
    assert!(!accounted.generated.contains(&base.join(".env")));
}

#[test]
fn a_compose_path_that_leaves_the_checkout_is_not_generated() {
    let mut job = compose();
    job.compose_path = Some("../../data".to_string());
    let accounted = account(&record(vec![download(), job])).unwrap();
    assert!(accounted
        .generated
        .iter()
        .all(|path| path.ends_with(".env.temps")
            || path.to_string_lossy().contains("docker-compose.temps-")));
    let mut job = compose();
    job.directory = Some("/srv".to_string());
    let accounted = account(&record(vec![download(), job])).unwrap();
    assert_eq!(accounted.generated, Vec::<PathBuf>::new());
}

/// Any job this version does not know may give containers the checkout.
#[test]
fn an_unknown_job_counts_as_compose() {
    let record = record(vec![download(), job("DeployFromAPlugin")]);
    assert!(record.may_have_mounted());
    never(&record, "DeployFromAPlugin");
}

#[test]
fn every_job_of_the_planner_is_known() {
    let planner = include_str!("../../../services/workflow_planner.rs");
    let mut seen = 0;
    for line in planner.lines() {
        let Some(rest) = line.trim().strip_prefix("job_type: \"") else {
            continue;
        };
        let Some((name, _)) = rest.split_once('"') else {
            continue;
        };
        seen += 1;
        assert!(
            name == COMPOSE_JOB || JOBS_WITHOUT_MOUNTS.contains(&name),
            "{name} is planned but not classified here"
        );
    }
    assert!(seen > 10, "found {seen} planned jobs");
}

#[test]
fn a_deployment_that_has_not_ended_or_still_serves_is_not_accounted_for_yet() {
    let mut running = record(vec![download()]);
    running.ended = false;
    let mut unfinished = record(vec![download()]);
    unfinished.finished_at = None;
    let mut serving = record(vec![download(), compose()]);
    serving.current = true;
    for record in [running, unfinished, serving] {
        assert!(matches!(account(&record), Err(Unaccounted::Yet(_))));
    }
    // A build's checkout is no part of what serves.
    let mut serving = record(vec![download(), job("DeployImageJob")]);
    serving.current = true;
    assert!(account(&serving).is_ok());
}

/// Another installation sharing `/tmp`, or a database that was set up again,
/// has deployments with the same IDs.
#[test]
fn a_directory_made_at_another_time_belongs_to_another_installation() {
    let mut failed = download();
    failed.succeeded = false;
    failed.source_dir = None;
    let record = record(vec![failed]);
    assert!(account(&record).is_ok());
    for seconds in [80, 410] {
        let created = Some(at(seconds).into());
        assert!(matches!(
            record.account_for(Path::new(DIRECTORY), created),
            Err(Unaccounted::Ever(_))
        ));
    }
}

/// A retried job or another installation: the deployment used this directory
/// only if it says so.
#[test]
fn a_deployment_that_used_another_directory_does_not_account_for_this_one() {
    let mut other = download();
    other.source_dir = Some(PathBuf::from(
        "/tmp/temps-deployments/deployment-12-1700000101/repository",
    ));
    never(&record(vec![other]), "did not use it");
    // It succeeded, so it must have recorded where.
    let mut silent = download();
    silent.source_dir = None;
    never(&record(vec![silent]), "did not use it");
}

#[test]
fn a_failed_download_accounts_for_its_directory_unless_compose_started() {
    let mut failed = download();
    failed.succeeded = false;
    failed.source_dir = None;
    let mut planned = compose();
    planned.started_at = None;
    let accounted = account(&record(vec![failed.clone(), planned])).unwrap();
    assert_eq!(accounted.until, SystemTime::from(at(150)));
    never(&record(vec![failed, compose()]), "may have used it");
}

#[test]
fn missing_records_account_for_nothing() {
    never(&record(Vec::new()), "no record");
    never(&record(vec![job("BuildImageJob")]), "fetched its source");
    never(&record(vec![download(), download()]), "fetched its source");
    let mut unknown_end = download();
    unknown_end.finished_at = None;
    never(&record(vec![unknown_end, compose()]), "not recorded when");
}

/// Uploaded source has no deployment in its name, only in the job's record.
#[test]
fn uploaded_source_is_accounted_for_by_its_recorded_path_alone() {
    let directory = Path::new("/tmp/uploaded-source-app-3f2504e0-4f89-41d3-9a0c-0305e82c3301");
    let mut source = download();
    source.job_type = SOURCE_JOB.to_string();
    source.source_dir = Some(directory.to_path_buf());
    let mut stack = compose();
    stack.compose_path = None;
    stack.directory = None;
    let accounted = record(vec![source.clone(), stack])
        .account_for(directory, None)
        .unwrap();
    assert!(accounted
        .generated
        .contains(&directory.join("docker-compose.yml")));

    source.source_dir = None;
    source.succeeded = false;
    assert!(record(vec![source]).account_for(directory, None).is_err());
}

mod database {
    use super::*;
    use sea_orm::{ActiveModelTrait, Set};
    use temps_entities::{preset::Preset, projects, upstream_config::UpstreamList};
    use temps_test_utils::TestDatabase;

    async fn deployed(db: &DbConnection) -> deployments::Model {
        let project = projects::ActiveModel {
            name: Set("Example".to_string()),
            slug: Set("example".to_string()),
            preset: Set(Preset::DockerCompose),
            directory: Set(".".to_string()),
            main_branch: Set("main".to_string()),
            repo_name: Set("app".to_string()),
            repo_owner: Set("example".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("app.example.com".to_string()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("app.example.com".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("example-1".to_string()),
            state: Set("completed".to_string()),
            metadata: Set(Some(Default::default())),
            finished_at: Set(Some(at(400))),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let mut active: environments::ActiveModel = environment.into();
        active.current_deployment_id = Set(Some(deployment.id));
        active.update(db).await.unwrap();
        deployment
    }

    /// The real queries: JSON paths, states, and who serves what.
    #[tokio::test]
    async fn records_are_read_from_the_database() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            println!("no database available; skipping");
            return;
        }
        let test = TestDatabase::with_migrations().await.unwrap();
        let db = test.connection_arc();
        let deployment = deployed(db.as_ref()).await;
        for (index, (job_type, config, outputs)) in [
            (
                SOURCE_JOB,
                None,
                Some(serde_json::json!({ "repo_dir": DIRECTORY })),
            ),
            (
                COMPOSE_JOB,
                Some(serde_json::json!({ "compose_path": "c.yml", "directory": "./app" })),
                None,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            deployment_jobs::ActiveModel {
                deployment_id: Set(deployment.id),
                job_id: Set(format!("job-{index}")),
                job_type: Set(job_type.to_string()),
                name: Set(job_type.to_string()),
                status: Set(JobStatus::Success),
                log_id: Set(format!("log-{index}")),
                started_at: Set(Some(at(100))),
                finished_at: Set(Some(at(150))),
                job_config: Set(config),
                outputs: Set(outputs),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
        }

        let records = DatabaseRecords::new(db.clone());
        let found = records
            .by_id(&[deployment.id, deployment.id, i32::MAX])
            .await
            .unwrap();
        let [record] = found.as_slice() else {
            panic!("{found:?}");
        };
        assert!(record.ended && record.current);
        assert_eq!(record.finished_at, Some(at(400)));
        let source = record
            .jobs
            .iter()
            .find(|job| job.job_type == SOURCE_JOB)
            .unwrap();
        assert!(source.succeeded);
        assert_eq!(source.source_dir.as_deref(), Some(Path::new(DIRECTORY)));
        assert_eq!(source.finished_at, Some(at(150)));
        let stack = record
            .jobs
            .iter()
            .find(|job| job.job_type == COMPOSE_JOB)
            .unwrap();
        assert_eq!(stack.compose_path.as_deref(), Some("c.yml"));
        assert_eq!(stack.directory.as_deref(), Some("./app"));
        assert!(record.may_have_mounted());

        let wanted = [PathBuf::from(DIRECTORY), PathBuf::from("/tmp/other")];
        let uploaded = records.by_uploaded_source(&wanted).await.unwrap();
        assert_eq!(
            uploaded,
            HashMap::from([(PathBuf::from(DIRECTORY), deployment.id)])
        );
    }
}
