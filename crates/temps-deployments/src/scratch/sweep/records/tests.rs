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
        source_dir: None,
    }
}

fn download() -> JobEvidence {
    JobEvidence {
        source_dir: Some(Path::new(DIRECTORY).join("repository")),
        ..job(DOWNLOAD_JOB)
    }
}

fn record(jobs: Vec<JobEvidence>) -> DeploymentRecord {
    DeploymentRecord {
        deployment_id: 12,
        created_at: at(90),
        finished_at: Some(at(400)),
        ended: true,
        jobs,
    }
}

fn account(record: &DeploymentRecord) -> Result<SystemTime, Unaccounted> {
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
    assert_eq!(account(&record), Ok(at(400).into()));
}

/// Whether it started or not, and whatever else the deployment did. Any job
/// this version does not know may give containers the checkout, too.
#[test]
fn a_deployment_that_may_have_run_compose_never_accounts_for_its_directory() {
    for name in ["DeployComposeJob", "DeployFromAPlugin"] {
        let mut failed = download();
        failed.source_dir = None;
        for jobs in [
            vec![download(), job(name)],
            vec![download(), job("BuildImageJob"), job(name)],
            vec![failed, job(name)],
        ] {
            never(&record(jobs), name);
        }
    }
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
            name == "DeployComposeJob" || JOBS_WITHOUT_MOUNTS.contains(&name),
            "{name} is planned but not classified here"
        );
    }
    assert!(seen > 10, "found {seen} planned jobs");
}

#[test]
fn a_deployment_that_has_not_ended_does_not_account_for_anything_yet() {
    let mut running = record(vec![download()]);
    running.ended = false;
    let mut unfinished = running.clone();
    unfinished.finished_at = None;
    for record in [running, unfinished] {
        match account(&record) {
            Err(Unaccounted::Yet(why)) => assert!(why.contains("has not ended"), "{why}"),
            other => panic!("{other:?}"),
        }
    }
}

/// Stopping a deployment does not set `finished_at`: it has ended, but
/// nothing says until when it used the directory.
#[test]
fn a_deployment_that_ended_without_an_end_time_never_accounts_for_its_directory() {
    let mut stopped = record(vec![download()]);
    stopped.finished_at = None;
    never(&stopped, "ended without a recorded end time");
}

/// Another installation sharing `/tmp`, or a database that was set up again,
/// has deployments with the same IDs.
#[test]
fn a_directory_made_at_another_time_belongs_to_another_installation() {
    let record = record(vec![download()]);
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
    // A download that failed or was killed recorded none.
    let mut silent = download();
    silent.source_dir = None;
    never(&record(vec![silent]), "did not use it");
}

#[test]
fn missing_records_account_for_nothing() {
    never(&record(Vec::new()), "no record");
    never(&record(vec![job("BuildImageJob")]), "fetched its source");
    never(&record(vec![download(), download()]), "fetched its source");
}

/// Uploaded source has no deployment in its name, only in the job's record.
#[test]
fn uploaded_source_is_accounted_for_by_its_recorded_path_alone() {
    let directory = Path::new("/tmp/uploaded-source-app-3f2504e0-4f89-41d3-9a0c-0305e82c3301");
    let mut source = download();
    source.job_type = SOURCE_JOB.to_string();
    source.source_dir = Some(directory.to_path_buf());
    let built = record(vec![source.clone(), job("BuildImageJob")]);
    assert_eq!(built.account_for(directory, None), Ok(at(400).into()));
    for recorded in [None, Some(PathBuf::from("/tmp"))] {
        source.source_dir = recorded;
        let record = record(vec![source.clone()]);
        assert!(record.account_for(directory, None).is_err());
    }
}

mod database {
    use super::*;
    use sea_orm::{ActiveModelTrait, Set};
    use temps_entities::types::JobStatus;
    use temps_entities::{environments, preset::Preset, projects, upstream_config::UpstreamList};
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
        deployments::ActiveModel {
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
        .unwrap()
    }

    /// The real queries: JSON paths and states.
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
        for (index, (job_type, outputs)) in [
            (
                SOURCE_JOB,
                Some(serde_json::json!({ "repo_dir": DIRECTORY })),
            ),
            ("DeployComposeJob", None),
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
        assert!(record.ended);
        assert_eq!(record.finished_at, Some(at(400)));
        let source = record
            .jobs
            .iter()
            .find(|job| job.job_type == SOURCE_JOB)
            .unwrap();
        assert_eq!(source.source_dir.as_deref(), Some(Path::new(DIRECTORY)));
        assert_eq!(record.jobs.len(), 2);

        let wanted = [PathBuf::from(DIRECTORY), PathBuf::from("/tmp/other")];
        let uploaded = records.by_uploaded_source(&wanted).await.unwrap();
        assert_eq!(
            uploaded,
            HashMap::from([(PathBuf::from(DIRECTORY), deployment.id)])
        );
    }
}
