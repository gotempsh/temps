// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A CI build's output through the services the server really runs with.
//!
//! The build job and the runner's HTTP requests meet only in the services
//! `DeploymentsPlugin::register_services` creates, so these tests register the
//! plugin, execute the job its workflow service builds, and send the output to
//! the routes it serves. A build that is masked in its own service's tests but
//! executes on another instance fails here.

use super::*;
use crate::services::ci_dispatch::{CiDispatchService, CiExecutorSettings, TrustedIdentityIssuer};
use sea_orm::{ConnectionTrait, Statement};
use sha2::{Digest, Sha256};
use temps_core::plugin::{ServiceRegistrationContext, TempsPlugin};
use tower::ServiceExt;

const SECRET: &str = "synthetic-wiring-secret-0123456789";
const RUNNER_TOKEN_BODY: &str = "a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4";

struct NoAudit;

#[async_trait]
impl temps_core::AuditLogger for NoAudit {
    async fn create_audit_log(
        &self,
        _: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

fn sql(text: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(sea_orm::DatabaseBackend::Postgres, text, values)
}

/// Every service the plugin requires, with no Docker daemon behind them:
/// registering the plugin starts its background schedulers, which must not be
/// able to touch a real one.
async fn registered_context(
    db: Arc<DbConnection>,
    data_dir: &std::path::Path,
) -> Result<ServiceRegistrationContext, Box<dyn std::error::Error>> {
    let encryption = Arc::new(temps_core::EncryptionService::new(TEST_MASTER_KEY)?);
    let mut server_config = temps_config::ServerConfig::new(
        "127.0.0.1:3000".into(),
        "postgres://test:test@localhost/test".into(),
        None,
        None,
    )?;
    server_config.data_dir = data_dir.to_path_buf();
    let config = Arc::new(temps_config::ConfigService::new(
        Arc::new(server_config),
        db.clone(),
    ));
    let (queue, _receiver) = temps_queue::BroadcastQueueService::create_broadcast_channel(16);
    let queue = Arc::new(queue) as Arc<dyn temps_core::JobQueue>;
    let audit = Arc::new(NoAudit) as Arc<dyn temps_core::AuditLogger>;
    let nothing_listens = Arc::new(bollard::Docker::connect_with_http(
        &unreachable_agent().await,
        1,
        bollard::API_DEFAULT_VERSION,
    )?);

    let context = ServiceRegistrationContext::new();
    context.register_service(db.clone());
    context.register_service(encryption.clone());
    context.register_service(config.clone());
    context.register_service(queue.clone());
    context.register_service(Arc::new(temps_registry_logins::RegistryLoginService::new(
        db.clone(),
        encryption.clone(),
        config.clone(),
    )));
    context.register_service(audit.clone());
    context.register_service(Arc::new(temps_core::WorkloadSources::default()));
    context.register_service(Arc::new(temps_core::HandoffGates::standalone()));
    context.register_service(Arc::new(LogService::new(data_dir.join("logs"))));
    context.register_service(disabled_docker_handle());
    context.register_service(Arc::new(temps_host_policy::HostPolicy::unrestricted()));
    context.register_service(Arc::new(temps_deployment_logs::DockerLogService::new(
        disabled_docker_handle(),
    )));
    context.register_service(Arc::new(temps_core::LocalWorkloadPolicy::control_plane(
        false,
    )));
    context.register_service(
        Arc::new(MockContainerDeployer { should_fail: false }) as Arc<dyn ContainerDeployer>
    );
    context.register_service(
        Arc::new(MockImageBuilder { should_fail: false }) as Arc<dyn ImageBuilder>
    );
    context.register_service(Arc::new(MockStaticDeployer) as Arc<dyn StaticDeployer>);
    context.register_service(Arc::new(MockGitProvider) as Arc<dyn GitProviderManagerTrait>);
    context.register_service(Arc::new(temps_git::GitProviderManager::new(
        db.clone(),
        encryption.clone(),
        queue,
        config.clone(),
        audit,
    )));
    context.register_service(Arc::new(ScreenshotService::new(config).await?));
    context.register_service(Arc::new(temps_error_tracking::DSNService::new(db.clone())));
    context.register_service(Arc::new(temps_providers::ExternalServiceManager::new(
        db.clone(),
        encryption,
        nothing_listens,
        Arc::new(temps_providers::DnsRegistry::new(db)),
    )));
    // Startup registers it before any plugin; the token service reads its
    // limits from it.
    context.register_service(Arc::new(temps_core::CredentialLimitsSlot::new()));
    Ok(context)
}

/// A CI build whose job is executing and whose runner holds a valid token.
struct RunningCiBuild {
    _db: TestDatabase,
    _dirs: [tempfile::TempDir; 2],
    db: Arc<DbConnection>,
    routes: axum::Router,
    logs: Arc<LogService>,
    log_id: String,
    deployment_id: i32,
    build_id: uuid::Uuid,
    job:
        tokio::task::JoinHandle<Result<crate::workflow::JobResult, crate::workflow::WorkflowError>>,
}

impl RunningCiBuild {
    /// `None`, with a message, when there is no database to run on.
    async fn start() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            // Only a missing runtime: a failed migration must fail the test.
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping CI build output test: {error}");
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let db = test_db.connection_arc();
        let data_dir = tempfile::tempdir()?;
        let context = registered_context(db.clone(), data_dir.path()).await?;
        let plugin = crate::DeploymentsPlugin::new();
        plugin.register_services(&context).await?;
        let routes = plugin
            .configure_public_routes(&context.create_plugin_context())
            .ok_or("the plugin serves the runner routes")?
            .router;

        // One slot, held by another build, keeps the build under test waiting
        // in the queue: it executes without calling the CI provider.
        let dispatch = context.require_service::<CiDispatchService>();
        dispatch
            .save(CiExecutorSettings {
                owner: "builder-owner".into(),
                repository: "builder-repo".into(),
                organization: false,
                git_ref: "main".into(),
                control_plane_url: "https://console.example.test".into(),
                runner_archive_url: "https://releases.example.test/temps.tar.gz".into(),
                runner_archive_sha256: "a".repeat(64),
                identity: TrustedIdentityIssuer {
                    issuer: "https://issuer.example.test".into(),
                    jwks_url: "https://issuer.example.test/jwks".into(),
                    audience: "temps-build".into(),
                    subject: "operator-subject".into(),
                },
                image_repository: "registry.example.test/builds/app".into(),
                limits: temps_deployer::build_protocol::BuildLimits {
                    queue_wait_seconds: 600,
                    build_timeout_seconds: 600,
                    concurrency: 1,
                },
                dispatch_token: Some("synthetic-api-token".into()),
                registry_credentials: None,
            })
            .await?;
        insert_worker(
            &db,
            "builder",
            &spawn_health_agent("linux/amd64").await,
            "linux/amd64",
        )
        .await?;
        let (project, mut environment, deployment) = create_test_data(&db).await?;
        db.execute(sql(
            "UPDATE deployments SET state = 'running' WHERE id = $1",
            vec![deployment.id.into()],
        ))
        .await?;
        let other = uuid::Uuid::new_v4();
        db.execute(sql(
            "INSERT INTO ci_builds (id, deployment_id, state, spec_encrypted, executor_encrypted, image_repository, expires_at) VALUES ($1, $2, 'running', '', '', '', NOW() + INTERVAL '1 hour')",
            vec![other.into(), deployment.id.into()],
        ))
        .await?;
        give_runner_token(&db, other, "other").await?;

        environment.deployment_config = Some(temps_entities::deployment_config::DeploymentConfig {
            build_location: Some(temps_entities::deployment_config::BuildLocation::Ci),
            ..Default::default()
        });
        let mut planned = planned_job(deployment.id, "build_image", "BuildImageJob");
        planned.job_config = Some(serde_json::json!({
            "build_args": { "API_TOKEN": SECRET, "MODE": "production" },
            crate::services::workflow_planner::WORKER_BUILD_ARG_KEYS_FIELD: ["MODE"],
        }));
        let mut row: deployment_jobs::ActiveModel = planned.into();
        row.id = sea_orm::ActiveValue::NotSet;
        let db_job = row.insert(db.as_ref()).await?;

        let source = tempfile::tempdir()?;
        std::fs::write(source.path().join("Dockerfile"), "FROM scratch\n")?;
        let mut workflow = crate::test_utils::create_test_context(
            "ci-build".into(),
            deployment.id,
            project.id,
            environment.id,
        );
        for (name, value) in [
            ("repo_dir", source.path().to_string_lossy().into_owned()),
            ("checkout_ref", "main".into()),
            ("repo_owner", "test-owner".into()),
            ("repo_name", "test-repo".into()),
        ] {
            workflow.set_output("download_repo", name, value)?;
        }
        let job = context
            .require_service::<WorkflowExecutionService>()
            .create_job_from_record(&project, &environment, &deployment, &db_job)
            .await?;
        let mut job = tokio::spawn(async move { job.execute(workflow).await });

        let build_id = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                if job.is_finished() {
                    return Err(format!("the job ended early: {:?}", (&mut job).await));
                }
                let row = db
                    .query_one(sql(
                        "SELECT id FROM ci_builds WHERE state = 'queued'",
                        vec![],
                    ))
                    .await
                    .map_err(|error| error.to_string())?;
                if let Some(row) = row {
                    return row
                        .try_get::<uuid::Uuid>("", "id")
                        .map_err(|error| error.to_string());
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await??;
        give_runner_token(&db, build_id, RUNNER_TOKEN_BODY).await?;
        db.execute(sql(
            "UPDATE ci_builds SET state = 'running' WHERE id = $1",
            vec![build_id.into()],
        ))
        .await?;

        Ok(Some(Self {
            logs: context.require_service::<LogService>(),
            log_id: db_job.log_id,
            deployment_id: deployment.id,
            _db: test_db,
            _dirs: [data_dir, source],
            db,
            routes,
            build_id,
            job,
        }))
    }

    async fn post(&self, route: &str, body: serde_json::Value) {
        let response = self
            .routes
            .clone()
            .oneshot(
                axum::http::Request::post(format!("/internal/ci-builds/{}/{route}", self.build_id))
                    .header("authorization", format!("Bearer tbr_{RUNNER_TOKEN_BODY}"))
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("response");
        let status = response.status();
        let detail = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("response body");
        assert_eq!(
            status,
            axum::http::StatusCode::NO_CONTENT,
            "{route}: {}",
            String::from_utf8_lossy(&detail)
        );
    }

    async fn send_lines(&self, lines: &[&str]) {
        self.post("logs", serde_json::json!({ "lines": lines }))
            .await;
    }

    async fn failure(&self) -> Result<String, Box<dyn std::error::Error>> {
        Ok(self
            .db
            .query_one(sql(
                "SELECT failure FROM ci_builds WHERE id = $1",
                vec![self.build_id.into()],
            ))
            .await?
            .ok_or("the build row exists")?
            .try_get("", "failure")?)
    }

    async fn messages(&self) -> Vec<String> {
        self.logs
            .get_structured_logs(&self.log_id)
            .await
            .expect("build log")
            .into_iter()
            .map(|entry| entry.message)
            .collect()
    }
}

async fn give_runner_token(
    db: &DbConnection,
    build_id: uuid::Uuid,
    token: &str,
) -> Result<(), sea_orm::DbErr> {
    let hash = hex::encode(Sha256::digest(format!("tbr_{token}").as_bytes()));
    db.execute(sql(
        "WITH token AS (INSERT INTO deployment_tokens (project_id, environment_id, deployment_id, name, token_hash, token_prefix, permissions, is_active, expires_at, created_at, updated_at)
             SELECT d.project_id, d.environment_id, d.id, $2, $3, 'tbr_', '[\"build:execute\"]'::jsonb, TRUE, NOW() + INTERVAL '1 hour', NOW(), NOW()
             FROM deployments d JOIN ci_builds b ON b.deployment_id = d.id WHERE b.id = $1 RETURNING id)
         UPDATE ci_builds SET token_id = (SELECT id FROM token) WHERE id = $1",
        vec![
            build_id.into(),
            format!("ci-build-{build_id}").into(),
            hash.into(),
        ],
    ))
    .await?;
    Ok(())
}

/// What the job registers, the routes mask with: output split between two
/// requests, the runner's failure message, and the error the job reports.
#[tokio::test(flavor = "multi_thread")]
async fn the_runner_routes_mask_what_the_build_job_registered(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(build) = RunningCiBuild::start().await? else {
        return Ok(());
    };
    build
        .send_lines(&[
            &format!("RUN |1 API_TOKEN={SECRET} build"),
            "MODE=production",
        ])
        .await;
    build
        .send_lines(&[&format!("printed {}", &SECRET[..20])])
        .await;
    build
        .send_lines(&[&format!("{} done", &SECRET[20..]), "last line synth"])
        .await;
    build
        .post(
            "failure",
            serde_json::json!({ "message": format!("build failed: API_TOKEN={SECRET}") }),
        )
        .await;
    assert_eq!(build.failure().await?, "build failed: API_TOKEN=***");

    // The job notices that its deployment ended.
    build
        .db
        .execute(sql(
            "UPDATE deployments SET state = 'cancelled' WHERE id = $1",
            vec![build.deployment_id.into()],
        ))
        .await?;
    let messages = {
        let error = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while !build.job.is_finished() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(error.is_ok(), "the job ends with its deployment");
        build.messages().await
    };
    let output: Vec<&str> = messages
        .iter()
        .map(String::as_str)
        .skip_while(|message| !message.starts_with("RUN |1"))
        .take(4)
        .collect();
    assert_eq!(
        output,
        [
            "RUN |1 API_TOKEN=*** build\nMODE=production",
            "printed ",
            "*** done\nlast line ",
            "synth",
        ],
        "{messages:#?}"
    );
    assert!(!messages.concat().contains(SECRET), "{messages:#?}");
    let Err(error) = build.job.await? else {
        return Err("a cancelled build cannot succeed".into());
    };
    assert!(!error.to_string().contains(SECRET), "{error}");
    Ok(())
}

/// Nothing to mask with means nothing is written: the job is gone, as after a
/// restart or a cancellation, while the runner still holds a valid token.
#[tokio::test(flavor = "multi_thread")]
async fn output_after_the_build_job_is_gone_is_withheld() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(build) = RunningCiBuild::start().await? else {
        return Ok(());
    };
    build.send_lines(&["before"]).await;
    build.job.abort();
    while !build.job.is_finished() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    for _ in 0..3 {
        build.send_lines(&[&format!("late {SECRET}")]).await;
    }
    let messages = build.messages().await;
    let after: Vec<&String> = messages
        .iter()
        .skip_while(|message| *message != "before")
        .skip(1)
        .collect();
    assert_eq!(after.len(), 1, "said once: {messages:#?}");
    assert!(
        after[0].contains("withheld") && after[0].contains(&build.build_id.to_string()),
        "{messages:#?}"
    );
    assert!(!messages.concat().contains(SECRET), "{messages:#?}");

    // The failure it reports cannot be masked either.
    build
        .post(
            "failure",
            serde_json::json!({ "message": format!("build failed: {SECRET}") }),
        )
        .await;
    let failure = build.failure().await?;
    assert!(failure.contains("withheld"), "{failure}");
    assert!(!failure.contains(SECRET), "{failure}");
    Ok(())
}
