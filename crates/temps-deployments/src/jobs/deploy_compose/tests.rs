// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

mod image_admission;
mod sources;

use super::*;
use std::collections::BTreeMap;

#[test]
fn a_stack_has_no_web_port_only_when_none_of_its_services_has_one() {
    assert!(has_no_web_port(&[0]));
    assert!(has_no_web_port(&[0, 0]));
    assert!(!has_no_web_port(&[0, 3000]));
    assert!(!has_no_web_port(&[8080]));
}

#[test]
fn group_compose_output_keeps_order_and_separates_error_runs() {
    let groups = group_compose_output(vec![
        "#1 [internal] load build definition".to_string(),
        "#2 [build 1/3] FROM alpine".to_string(),
        "#3 ERROR: process did not complete successfully".to_string(),
        "failed to solve: exit code: 1".to_string(),
        "#4 DONE".to_string(),
    ]);
    let shape: Vec<(LogLevel, usize)> = groups
        .iter()
        .map(|(level, lines)| (*level, lines.len()))
        .collect();
    assert_eq!(
        shape,
        vec![
            (LogLevel::Info, 2),
            (LogLevel::Error, 2),
            (LogLevel::Info, 1)
        ]
    );
    assert_eq!(groups[1].1[1], "failed to solve: exit code: 1");
}

#[test]
fn compose_output_level_marks_build_failures_as_errors() {
    for line in [
        "#9 ERROR: process \"/bin/sh -c npm run build\" did not complete successfully",
        "failed to solve: process \"/bin/sh -c npm run build\" did not complete successfully",
        "Error response from daemon: pull access denied",
    ] {
        assert!(
            matches!(compose_output_level(line), LogLevel::Error),
            "{line}"
        );
    }
    assert!(matches!(
        compose_output_level("#4 [build 1/6] FROM docker.io/library/node:22-alpine"),
        LogLevel::Info
    ));
}

fn test_db() -> Arc<DbConnection> {
    Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection())
}

fn test_job_with_db(db: Arc<DbConnection>) -> DeployComposeJob {
    let docker = Arc::new(
        bollard::Docker::connect_with_local_defaults()
            .expect("constructing the Docker client should not contact the daemon"),
    );
    DeployComposeJobBuilder::new()
        .job_id("deploy_compose".to_string())
        .deployment_id(7)
        .project_id(2)
        .environment_id(3)
        .db(db)
        .compose_executor(Arc::new(ComposeExecutor::new(docker, std::env::temp_dir())))
        .public_ports(vec![ComposePublicPort {
            service: "web".to_string(),
            port: 8080,
            published: Some(18080),
            health_check_path: None,
        }])
        .log_service(Arc::new(LogService::new(std::env::temp_dir())))
        .build()
        .expect("complete builder should produce a deployment job")
}

/// A job whose `ComposeExecutor` was built from a `DockerHandle::disabled`
/// -- the control-plane serve profile, which never constructs a Docker
/// client at all. Never touches a real socket or daemon, so unlike
/// `test_job_with_db()` this needs no Docker skip and is deterministic
/// on every machine, CI included.
fn test_job_with_disabled_docker(db: Arc<DbConnection>) -> DeployComposeJob {
    let handle = Arc::new(temps_core::DockerHandle::disabled(
        temps_core::PROFILE_CONTROL_PLANE,
        temps_core::CONTROL_PLANE_DOCKER_REASON,
    ));
    DeployComposeJobBuilder::new()
        .job_id("deploy_compose".to_string())
        .deployment_id(7)
        .project_id(2)
        .environment_id(3)
        .db(db)
        .compose_executor(Arc::new(ComposeExecutor::new_with_handle(
            handle,
            std::env::temp_dir(),
        )))
        .public_ports(vec![ComposePublicPort {
            service: "web".to_string(),
            port: 8080,
            published: Some(18080),
            health_check_path: None,
        }])
        .log_service(Arc::new(LogService::new(std::env::temp_dir())))
        .build()
        .expect("complete builder should produce a deployment job")
}

/// ADR-137: a Compose stack cannot deliver credentials as files, so an
/// environment that asks for it is refused instead of being deployed
/// with them in the containers' environment.
#[tokio::test]
async fn a_stack_is_refused_when_its_environment_delivers_credentials_as_files() {
    use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
    let mut job = test_job_with_disabled_docker(test_db());
    assert_eq!(job.credential_delivery, EnvironmentCredentialDelivery::Env);
    assert_eq!(job.credential_delivery_refusal(), None);

    job.credential_delivery = EnvironmentCredentialDelivery::File;
    let refusal = job.credential_delivery_refusal().expect("refused");
    assert!(refusal.contains("credential_delivery: file"), "{refusal}");
    assert!(refusal.contains("back to env"), "{refusal}");

    // The job stops on it before it reaches Docker or the checkout,
    // which this fixture would refuse with another error.
    let context = crate::test_utils::create_test_context("wf".to_string(), 7, 2, 3);
    let error = job.execute(context).await.unwrap_err();
    assert!(
        matches!(&error, WorkflowError::JobValidationFailed(message) if *message == refusal),
        "{error:?}"
    );
}

/// ADR-055 §14: `legacy` never translates; `shadow` translates and only
/// logs a refusal; `enforce` fails on a refusal, naming the service and
/// field, before anything touches the running stack.
#[tokio::test]
async fn the_compose_translation_gate_follows_the_workload_mode() {
    let translatable = "services:\n  web:\n    image: nginx:1.27\n";
    let refused = "services:\n  web:\n    image: nginx:1.27\n    pid: host\n";
    let labels = HashMap::new();
    let mut job = test_job_with_disabled_docker(test_db());

    // legacy: nothing is translated, even what the plane would refuse.
    job.workload_mode = EnvironmentWorkloadMode::Legacy;
    let result = job
        .plane_translation(
            "temps-2-3",
            "docker-compose.yml",
            refused,
            None,
            None,
            None,
            &labels,
        )
        .await;
    assert!(matches!(result, Ok(None)), "{result:?}");

    // shadow: translated when expressible, a refusal is only logged.
    job.workload_mode = EnvironmentWorkloadMode::Shadow;
    let translated = job
        .plane_translation(
            "temps-2-3",
            "docker-compose.yml",
            translatable,
            None,
            None,
            None,
            &labels,
        )
        .await
        .expect("shadow translates")
        .expect("a translation");
    assert_eq!(translated.service_names(), vec!["web"]);
    let result = job
        .plane_translation(
            "temps-2-3",
            "docker-compose.yml",
            refused,
            None,
            None,
            None,
            &labels,
        )
        .await;
    assert!(matches!(result, Ok(None)), "{result:?}");

    // enforce: a refusal fails the job and names the service and field.
    job.workload_mode = EnvironmentWorkloadMode::Enforce;
    let error = job
        .plane_translation(
            "temps-2-3",
            "docker-compose.yml",
            refused,
            None,
            None,
            None,
            &labels,
        )
        .await
        .expect_err("enforce refuses");
    let message = error.to_string();
    assert!(
        message.contains("'web'") && message.contains("'pid'"),
        "{message}"
    );
    assert!(message.contains("was not touched"), "{message}");
    let admitted = job
        .plane_translation(
            "temps-2-3",
            "docker-compose.yml",
            translatable,
            None,
            None,
            None,
            &labels,
        )
        .await
        .expect("enforce admits what it can express");
    assert!(admitted.is_some());
}

/// The control-plane profile (no Docker client constructed at all) must
/// refuse a Compose deployment with a typed, actionable
/// `LocalWorkloadsDisabled` error *before* reading the repo checkout,
/// resolving the compose file, or touching `ComposeExecutor` for
/// anything beyond the availability check -- reaching
/// `prepare_and_pull()` first would surface a raw
/// `ComposeError::DockerUnavailable` deep inside a deploy attempt
/// instead of an upfront job failure naming the remedy. Mirrors
/// `build_image.rs`'s `control_plane_profile_refuses_before_touching_the_image_builder`.
#[tokio::test]
async fn control_plane_profile_refuses_before_touching_the_compose_executor() {
    let job = test_job_with_disabled_docker(test_db());
    let context = crate::test_utils::create_test_context("wf".to_string(), 7, 2, 3);

    let error = job.execute(context).await.unwrap_err();
    match error {
        WorkflowError::LocalWorkloadsDisabled(message) => {
            assert!(message.contains("Compose"), "{message}");
            assert!(message.contains("full profile"), "{message}");
            assert!(message.contains("Docker"), "{message}");
        }
        other => panic!("expected LocalWorkloadsDisabled, got {other:?}"),
    }
}

#[tokio::test]
async fn failed_compose_containers_are_registered_without_becoming_ready() {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_exec_results([
                sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                },
                sea_orm::MockExecResult {
                    last_insert_id: 2,
                    rows_affected: 1,
                },
            ])
            .into_connection(),
    );
    let job = test_job_with_db(db.clone());
    let services = vec![
        temps_deployer::compose::ComposeServiceResult {
            container_id: "failed-web-id".to_string(),
            container_name: "temps-2-3-web-1".to_string(),
            service_name: "web".to_string(),
            image_name: "example/web:1".to_string(),
            ports: vec![temps_deployer::compose::ComposePortBinding {
                host_port: 18080,
                container_port: 8080,
                protocol: "tcp".to_string(),
            }],
            status: "running".to_string(),
        },
        temps_deployer::compose::ComposeServiceResult {
            container_id: "failed-worker-id".to_string(),
            container_name: "temps-2-3-worker-1".to_string(),
            service_name: "worker".to_string(),
            image_name: "example/worker:1".to_string(),
            ports: Vec::new(),
            status: "exited".to_string(),
        },
    ];

    job.register_retained_containers(&services)
        .await
        .expect("failed candidate should be registered for log access");

    drop(job);
    let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
    let transaction_log = db.into_transaction_log();
    let statements = transaction_log
        .iter()
        .flat_map(|transaction| transaction.statements())
        .filter(|statement| {
            statement
                .sql
                .contains("INSERT INTO \"deployment_containers\"")
        })
        .map(|statement| format!("{statement:?}"))
        .collect::<Vec<_>>();
    let rendered = statements.join("\n");

    assert_eq!(statements.len(), 2, "one insert is required per service");
    assert!(rendered.contains("failed-web-id"));
    assert!(rendered.contains("failed-worker-id"));
    assert_eq!(
        rendered.matches("retained:stopped-after-failure").count(),
        2
    );
    assert!(rendered.contains("18080"));
    assert!(rendered.contains("8080"));
    assert!(
        !rendered.contains("ready_at\", Some"),
        "retained candidates must never be marked ready: {rendered}"
    );
}

#[tokio::test]
async fn retained_container_registration_failure_is_contextual() {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_exec_errors([sea_orm::DbErr::Custom(
                "diagnostic rows unavailable".to_string(),
            )])
            .into_connection(),
    );
    let job = test_job_with_db(db);
    let service = temps_deployer::compose::ComposeServiceResult {
        container_id: "failed-web-id".to_string(),
        container_name: "temps-2-3-web-1".to_string(),
        service_name: "web".to_string(),
        image_name: "example/web:1".to_string(),
        ports: Vec::new(),
        status: "exited".to_string(),
    };

    let error = job
        .register_retained_containers(&[service])
        .await
        .expect_err("database failure must reject untracked retention");
    let message = error.to_string();

    assert!(message.contains("failed-web-id"));
    assert!(message.contains("service 'web'"));
    assert!(message.contains("deployment 7"));
    assert!(message.contains("project 2 environment 3"));
    assert!(
        message.contains("Failed to register retained Compose container"),
        "unexpected error: {message}"
    );
}

#[tokio::test]
async fn next_compose_attempt_retires_previous_retained_rows() {
    let mut deployment_id_row = BTreeMap::new();
    deployment_id_row.insert("id".to_string(), sea_orm::Value::Int(Some(6)));
    let now = chrono::Utc::now();
    let retained = deployment_containers::Model {
        id: 11,
        deployment_id: 6,
        container_id: "old-retained-id".to_string(),
        container_name: "temps-2-3-web-1".to_string(),
        container_port: Some(8080),
        health_state: "unknown".to_string(),
        health_checked_at: None,
        health_detail: None,
        host_port: Some(18080),
        image_name: Some("example/web:old".to_string()),
        status: Some("retained:exited".to_string()),
        service_name: Some("web".to_string()),
        created_at: now,
        deployed_at: now,
        ready_at: None,
        deleted_at: None,
        node_id: None,
        exit_code: None,
        exit_reason: None,
        oom_killed: None,
        error_message: None,
        finished_at: None,
        started_at: None,
        cpu_limit_cores: None,
        port_bindings: None,
    };
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![deployment_id_row]])
            .append_query_results([vec![retained]])
            .append_exec_results([
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
            ])
            .into_connection(),
    );
    let job = test_job_with_db(db.clone());

    let records = job.compose_container_records().await.unwrap();
    job.retire_previous_compose_container_records(&records)
        .await
        .expect("next attempt should fence the retained predecessor");

    drop(job);
    let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
    let transaction_log = db.into_transaction_log();
    let sql = transaction_log
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(|statement| statement.sql.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let rendered = transaction_log
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(|statement| format!("{statement:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        sql.contains("UPDATE \"deployment_containers\""),
        "SQL was: {sql}"
    );
    assert!(rendered.contains("replaced"));
    assert!(rendered.contains("11"));
    assert!(sql.contains("pg_notify('route_table_changes', '')"));
}

#[test]
fn builder_preserves_compose_runtime_and_route_configuration() {
    let docker = Arc::new(
        bollard::Docker::connect_with_local_defaults()
            .expect("constructing the Docker client should not contact the daemon"),
    );
    let job = DeployComposeJobBuilder::new()
        .job_id("deploy_compose".to_string())
        .deployment_id(1)
        .project_id(2)
        .environment_id(3)
        .db(test_db())
        .compose_executor(Arc::new(ComposeExecutor::new(docker, std::env::temp_dir())))
        .unsandboxed_services(vec!["webserver".to_string()])
        .public_ports(vec![ComposePublicPort {
            service: "webserver".to_string(),
            port: 8000,
            published: Some(18005),
            health_check_path: None,
        }])
        .log_service(Arc::new(LogService::new(std::env::temp_dir())))
        .build()
        .expect("complete builder should produce a deployment job");

    assert_eq!(job.unsandboxed_services, ["webserver"]);
    assert_eq!(job.public_ports.len(), 1);
    assert_eq!(job.public_ports[0].service, "webserver");
    assert_eq!(job.public_ports[0].port, 8000);
    assert_eq!(job.public_ports[0].published, Some(18005));

    let replay = DeployComposeJobBuilder::new()
        .job_id("deploy_compose".to_string())
        .deployment_id(1)
        .project_id(2)
        .environment_id(3)
        .db(test_db())
        .compose_executor(job.compose_executor.clone())
        .log_service(job.log_service.clone())
        .build()
        .expect("reconstructed workflow job should build");
    assert_ne!(
        job.secret_generation, replay.secret_generation,
        "a replay of the same durable deployment needs a fresh candidate generation"
    );
}

#[test]
fn route_binding_prefers_configured_target_for_multi_port_service() {
    let bindings = vec![
        temps_deployer::compose::ComposePortBinding {
            host_port: 2224,
            container_port: 22,
            protocol: "tcp".to_string(),
        },
        temps_deployer::compose::ComposePortBinding {
            host_port: 8929,
            container_port: 8929,
            protocol: "tcp".to_string(),
        },
    ];
    let public_ports = vec![ComposePublicPort {
        service: "gitlab".to_string(),
        port: 8929,
        published: Some(8929),
        health_check_path: None,
    }];

    let selected = route_binding_for_service("gitlab", &bindings, &public_ports).unwrap();

    assert_eq!(selected.container_port, 8929);
    assert_eq!(selected.host_port, 8929);
}

#[test]
fn route_binding_keeps_first_binding_without_public_selection() {
    let bindings = vec![temps_deployer::compose::ComposePortBinding {
        host_port: 2224,
        container_port: 22,
        protocol: "tcp".to_string(),
    }];

    let selected = route_binding_for_service("gitlab", &bindings, &[]).unwrap();

    assert_eq!(selected.container_port, 22);
}

#[test]
fn compose_health_path_prefers_explicit_public_route_configuration() {
    let public_ports = vec![ComposePublicPort {
        service: "web".to_string(),
        port: 8080,
        published: None,
        health_check_path: Some("/ready".to_string()),
    }];
    let services = vec![temps_entities::preset::ComposeServiceSnapshot {
        name: "web".to_string(),
        image: None,
        looks_like_database: false,
        detected_service_type: None,
        ports: Vec::new(),
        health_check_path: Some("/detected".to_string()),
    }];

    assert_eq!(
        health_check_path_for_public_route(&public_ports, &services)
            .expect("explicit path should be valid"),
        "/ready"
    );

    let root_route = vec![ComposePublicPort {
        health_check_path: Some("/".to_string()),
        ..public_ports[0].clone()
    }];
    assert_eq!(
        health_check_path_for_public_route(&root_route, &services)
            .expect("root path should be valid"),
        "/"
    );
}

#[test]
fn compose_health_path_uses_detected_path_for_public_service() {
    let public_ports = vec![ComposePublicPort {
        service: "web".to_string(),
        port: 8080,
        published: None,
        health_check_path: None,
    }];
    let services = vec![
        temps_entities::preset::ComposeServiceSnapshot {
            name: "worker".to_string(),
            image: None,
            looks_like_database: false,
            detected_service_type: None,
            ports: Vec::new(),
            health_check_path: Some("/wrong".to_string()),
        },
        temps_entities::preset::ComposeServiceSnapshot {
            name: "web".to_string(),
            image: None,
            looks_like_database: false,
            detected_service_type: None,
            ports: Vec::new(),
            health_check_path: Some("/healthz".to_string()),
        },
    ];

    assert_eq!(
        health_check_path_for_public_route(&public_ports, &services)
            .expect("detected path should be valid"),
        "/healthz"
    );
}

#[test]
fn compose_health_path_defaults_to_root() {
    assert_eq!(
        health_check_path_for_public_route(&[], &[]).expect("missing route should use root"),
        "/"
    );
}

#[test]
fn snapshot_health_paths_never_carry_substituted_secrets() {
    // TOKEN may come from the repository .env or an include's env file,
    // which the project's variables never see; the path is dropped
    // because it is not written in any source.
    let source = "healthcheck: {test: [CMD, curl, 'http://localhost/ready/${TOKEN}']}";
    assert_eq!(
        snapshot_health_check_path(Some("/ready/private-token".to_string()), &[source]),
        None
    );
    // A query is never persisted, whatever it contains or wherever it
    // is written.
    assert_eq!(
        snapshot_health_check_path(
            Some("/ready?token=x".to_string()),
            &["test: curl localhost/ready?token=x"]
        ),
        None
    );
    // A path partly built from a variable is not in the sources either.
    assert_eq!(
        snapshot_health_check_path(
            Some("/v2/health".to_string()),
            &["test: curl localhost/${API_VERSION}/health"]
        ),
        None
    );
    assert_eq!(snapshot_health_check_path(None, &[source]), None);
}

#[test]
fn literal_health_paths_are_kept_from_any_source() {
    let source = "services:\n  web:\n    healthcheck:\n      test: [CMD, curl, -f, 'http://localhost:8080/api/health']\n";
    assert_eq!(
        snapshot_health_check_path(Some("/api/health".to_string()), &[source]),
        Some("/api/health".to_string())
    );
    // The override and referenced files are sources too.
    assert_eq!(
        snapshot_health_check_path(
            Some("/health".to_string()),
            &[
                "services: {}",
                "services: {web: {healthcheck: {test: 'curl localhost/health'}}}"
            ]
        ),
        Some("/health".to_string())
    );
}

#[test]
fn service_snapshots_mask_substituted_images() {
    let resolved = "services:\n  web:\n    image: registry.example.com/private-token/web:1\n  db:\n    image: postgres:16-private-tag\n";
    let redact = |text: &str| {
        text.replace("private-token", "***")
            .replace("private-tag", "***")
    };
    let services = compose_service_snapshots(resolved, None, &[resolved], redact);
    let image = |name: &str| {
        services
            .iter()
            .find(|service| service.name == name)
            .and_then(|service| service.image.clone())
    };
    assert_eq!(
        image("web").as_deref(),
        Some("registry.example.com/***/web:1")
    );
    assert_eq!(image("db").as_deref(), Some("postgres:16-***"));
    // Detection saw the resolved image.
    let db = services.iter().find(|service| service.name == "db");
    assert_eq!(
        db.and_then(|service| service.detected_service_type),
        Some(temps_entities::preset::ComposeServiceFamily::Postgres)
    );
    assert!(compose_service_snapshots("not: [valid", None, &[], redact).is_empty());
}

#[test]
fn compose_health_path_never_persists_query_secrets() {
    let detected = vec![temps_entities::preset::ComposeServiceSnapshot {
        name: "web".to_string(),
        image: None,
        looks_like_database: false,
        detected_service_type: None,
        ports: Vec::new(),
        health_check_path: Some("/ready?token=do-not-persist".to_string()),
    }];
    let public_ports = vec![ComposePublicPort {
        service: "web".to_string(),
        port: 8080,
        published: None,
        health_check_path: None,
    }];
    assert_eq!(
        health_check_path_for_public_route(&public_ports, &detected)
            .expect("unsafe detected path should safely fall back"),
        "/"
    );

    let explicit = vec![ComposePublicPort {
        health_check_path: Some("/ready?token=do-not-persist".to_string()),
        ..public_ports[0].clone()
    }];
    let error = health_check_path_for_public_route(&explicit, &detected)
        .expect_err("unsafe explicit route paths must fail validation")
        .to_string();
    assert!(!error.contains("do-not-persist"));
}

#[test]
fn secret_generation_is_unique_per_job_attempt_and_path_safe() {
    let first = secret_generation_for_attempt(42, "0123456789abcdef");
    let second = secret_generation_for_attempt(42, "fedcba9876543210");
    assert_ne!(first, second);
    assert_eq!(first, "deployment-42-0123456789abcdef");
    assert_eq!(second, "deployment-42-fedcba9876543210");
}

#[tokio::test]
async fn final_cancellation_compensates_stack_secrets_before_returning() {
    let data_dir = tempfile::tempdir().unwrap();
    let logs_dir = tempfile::tempdir().unwrap();
    let project_name = "temps-2-3";
    let secret_path = data_dir
        .path()
        .join("compose-secrets")
        .join(project_name)
        .join("active")
        .join("web")
        .join("TOKEN");
    std::fs::create_dir_all(secret_path.parent().unwrap()).unwrap();
    std::fs::write(&secret_path, "must-be-removed").unwrap();

    let docker = Arc::new(
        bollard::Docker::connect_with_local_defaults()
            .expect("constructing the Docker client should not contact the daemon"),
    );
    let job = DeployComposeJobBuilder::new()
        .job_id("deploy_compose".to_string())
        .deployment_id(1)
        .project_id(2)
        .environment_id(3)
        .db(test_db())
        .compose_executor(Arc::new(ComposeExecutor::new(
            docker,
            data_dir.path().to_path_buf(),
        )))
        .log_service(Arc::new(LogService::new(logs_dir.path().to_path_buf())))
        .build()
        .expect("complete builder should produce a deployment job");
    job.cancellation_requested.store(true, Ordering::Release);

    let result = job
        .compensate_if_cancelled(
            project_name,
            None,
            "docker-compose.yml",
            "during finalization",
        )
        .await;

    assert!(matches!(result, Err(WorkflowError::WorkflowCancelled)));
    assert!(
        !data_dir
            .path()
            .join("compose-secrets")
            .join(project_name)
            .exists(),
        "final cancellation must remove plaintext stack secrets"
    );
}

#[test]
fn test_validate_relative_path_accepts_confined_paths() {
    for ok in [".", "docker-compose.yml", "apps/web", "./compose.yml"] {
        assert!(
            validate_relative_path(ok, "compose_path").is_ok(),
            "expected '{ok}' to be accepted"
        );
    }
}

#[test]
fn test_validate_relative_path_rejects_escape_paths() {
    for bad in [
        "",
        "/tmp/compose.yml",
        "/etc/passwd",
        "../compose.yml",
        "apps/../../compose.yml",
    ] {
        let err = validate_relative_path(bad, "compose_path").unwrap_err();
        assert!(
            matches!(err, WorkflowError::JobValidationFailed(_)),
            "expected '{bad}' to be rejected"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_canonicalize_confined_repo_path_rejects_symlink_escape() {
    use std::os::unix::fs::symlink;

    let repo = tempfile::tempdir().unwrap();
    symlink("/", repo.path().join("app")).unwrap();
    let err =
        canonicalize_confined_repo_path(repo.path(), Path::new("app"), "directory").unwrap_err();
    assert!(matches!(&err, WorkflowError::JobValidationFailed(_)));
    assert!(err.to_string().contains("resolves outside"));
}

#[test]
fn test_canonicalize_confined_repo_path_allows_nested_file() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("apps/web")).unwrap();
    std::fs::write(repo.path().join("apps/web/compose.yml"), "services: {}\n").unwrap();

    let project =
        canonicalize_confined_repo_path(repo.path(), Path::new("apps/web"), "directory").unwrap();
    let compose =
        canonicalize_confined_repo_path(&project, Path::new("compose.yml"), "compose_path")
            .unwrap();
    let canonical_repo = repo.path().canonicalize().unwrap();
    assert!(compose.starts_with(canonical_repo));
}

/// Regression coverage for the settings editor's “effective deployment”
/// promise. The deployment writer removes base ports for services whose
/// override supplies ports before Docker Compose performs its normal merge;
/// model that test-only file preparation, then compare the important
/// semantics from `docker compose config` with the redacted preview.
#[tokio::test]
async fn effective_preview_matches_prepared_compose_deployment_semantics() {
    let probe = tokio::process::Command::new("docker")
        .args(["compose", "version"])
        .output()
        .await;
    if !probe.is_ok_and(|output| output.status.success()) {
        println!("Docker Compose is unavailable; skipping preview parity test");
        return;
    }

    let base = r#"
x-service-defaults: &service-defaults
  restart: unless-stopped
services:
  web:
    <<: *service-defaults
    image: example/web:latest
    command: ["serve", "--port", "3000"]
    entrypoint: ["/old-entrypoint"]
    depends_on:
      - db
    ports:
      - "3000:3000"
  worker:
    <<: *service-defaults
    image: example/worker:latest
    depends_on:
      db:
        condition: service_healthy
      web:
        condition: service_started
  db:
    image: postgres:17
"#;
    let override_yaml = r#"
services:
  web:
    command: ["serve", "--port", "80"]
    entrypoint: ["/new-entrypoint"]
    ports:
      - "15455:80"
  worker:
    depends_on:
      web:
        condition: service_completed_successfully
"#;
    let excluded = vec!["db".to_string()];

    let docker = Arc::new(
        bollard::Docker::connect_with_local_defaults()
            .expect("constructing the Docker client should not contact the daemon"),
    );
    let executor = temps_deployer::compose::ComposeExecutor::new(
        docker,
        tempfile::tempdir().unwrap().path().to_path_buf(),
    );
    let stripped = executor
        .strip_excluded_services(base, &excluded)
        .expect("deployment exclusion rewrite should succeed");

    // `ComposeExecutor::write_compose_files` performs this same rewrite
    // before layering an override that defines `ports`, preventing Compose
    // from retaining both the base and override port mappings.
    let mut prepared: yaml_serde::Value = yaml_serde::from_str(&stripped).unwrap();
    prepared["services"]["web"]
        .as_mapping_mut()
        .expect("web service should be a mapping")
        .remove("ports");
    let prepared = yaml_serde::to_string(&prepared).unwrap();

    let preview =
        temps_presets::render_effective_compose_preview(base, Some(override_yaml), &excluded)
            .expect("preview should render");
    let preview_value: yaml_serde::Value = yaml_serde::from_str(&preview.yaml).unwrap();

    let temp = tempfile::tempdir().unwrap();
    let base_path = temp.path().join("compose.yml");
    let override_path = temp.path().join("compose.override.yml");
    std::fs::write(&base_path, prepared).unwrap();
    std::fs::write(&override_path, override_yaml).unwrap();
    let output = tokio::process::Command::new("docker")
        .args(["compose", "-f"])
        .arg(&base_path)
        .args(["-f"])
        .arg(&override_path)
        .args(["config", "--format", "json"])
        .output()
        .await
        .expect("Docker Compose config command should start");
    assert!(
        output.status.success(),
        "Docker Compose config failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let deployed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("Docker Compose config should return JSON");

    let preview_services = preview_value["services"].as_mapping().unwrap();
    let deployed_services = deployed["services"].as_object().unwrap();
    assert_eq!(preview.enabled_services, ["web", "worker"]);
    assert_eq!(preview.disabled_services, ["db"]);
    assert_eq!(preview_services.len(), deployed_services.len());
    assert!(!deployed_services.contains_key("db"));

    let preview_web = &preview_value["services"]["web"];
    let deployed_web = &deployed["services"]["web"];
    assert_eq!(preview_web["restart"].as_str(), Some("unless-stopped"));
    assert_eq!(deployed_web["restart"].as_str(), Some("unless-stopped"));
    // Commands are deliberately hidden in the browser preview because
    // repositories frequently embed credentials in them. Docker's final
    // config must still prove that the override replaced the base command.
    assert_eq!(preview_web["command"].as_str(), Some("<redacted>"));
    assert_eq!(deployed_web["command"][2].as_str(), Some("80"));
    assert_eq!(preview_web["entrypoint"].as_str(), Some("<redacted>"));
    assert_eq!(
        deployed_web["entrypoint"][0].as_str(),
        Some("/new-entrypoint")
    );
    assert_eq!(preview_web["ports"].as_sequence().unwrap().len(), 1);
    assert_eq!(deployed_web["ports"].as_array().unwrap().len(), 1);
    assert_eq!(deployed_web["ports"][0]["target"].as_u64(), Some(80));
    assert_eq!(
        deployed_web["ports"][0]["published"].as_str(),
        Some("15455")
    );

    let preview_dependencies = preview_value["services"]["worker"]["depends_on"]
        .as_mapping()
        .unwrap();
    let deployed_dependencies = deployed["services"]["worker"]["depends_on"]
        .as_object()
        .unwrap();
    assert_eq!(preview_dependencies.len(), 1);
    assert_eq!(deployed_dependencies.len(), 1);
    assert!(preview_dependencies.contains_key("web"));
    assert!(deployed_dependencies.contains_key("web"));
}

#[test]
fn default_compose_file_follows_docker_compose_precedence() {
    let repo = tempfile::tempdir().unwrap();
    // Nothing present: keep the historical default.
    assert_eq!(
        resolve_compose_file_name(None, Some(repo.path())),
        "docker-compose.yml"
    );
    assert_eq!(resolve_compose_file_name(None, None), "docker-compose.yml");

    std::fs::write(repo.path().join("docker-compose.yml"), "services: {}\n").unwrap();
    assert_eq!(
        resolve_compose_file_name(None, Some(repo.path())),
        "docker-compose.yml"
    );
    std::fs::write(repo.path().join("compose.yml"), "services: {}\n").unwrap();
    assert_eq!(
        resolve_compose_file_name(None, Some(repo.path())),
        "compose.yml"
    );
    std::fs::write(repo.path().join("compose.yaml"), "services: {}\n").unwrap();
    assert_eq!(
        resolve_compose_file_name(None, Some(repo.path())),
        "compose.yaml"
    );
    // A configured path always wins, even when it does not exist yet.
    assert_eq!(
        resolve_compose_file_name(Some("deploy/stack.yml"), Some(repo.path())),
        "deploy/stack.yml"
    );
}

#[cfg(unix)]
#[test]
fn default_compose_file_ignores_directories_and_symlinks() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo.path().join("compose.yaml")).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", repo.path().join("compose.yml")).unwrap();
    std::fs::write(repo.path().join("docker-compose.yaml"), "services: {}\n").unwrap();
    assert_eq!(
        resolve_compose_file_name(None, Some(repo.path())),
        "docker-compose.yaml"
    );
}

use temps_deployer::compose_protocol::{ComposeHostEvent, ComposeHostFailure, RemoteComposeError};
use temps_deployer::remote::RemoteNodeDeployer;

/// A worker agent that answers the Compose routes and records, in order,
/// which ones it was asked for.
struct FakeComposeAgent {
    url: String,
    routes: Arc<std::sync::Mutex<Vec<String>>>,
    /// For each teardown, whether it named the candidate it makes way for.
    guarded_teardowns: Arc<std::sync::Mutex<Vec<bool>>>,
    /// What a discard answers about the stack that had made way.
    previous_stack: Arc<std::sync::Mutex<PreviousStack>>,
}

impl FakeComposeAgent {
    fn with_previous_stack(self, previous: PreviousStack) -> Self {
        *self.previous_stack.lock().unwrap() = previous;
        self
    }

    /// Whether the job asked for anything to be removed, or stopped for
    /// good, after it had the running stack make way.
    fn removed_something(&self) -> bool {
        let routes = self.routes();
        let removals = |route: &&String| *route == TEARDOWN || *route == STOP;
        routes.iter().filter(removals).count() != 1
    }

    fn guarded_teardowns(&self) -> Vec<bool> {
        self.guarded_teardowns.lock().unwrap().clone()
    }

    fn routes(&self) -> Vec<String> {
        self.routes.lock().unwrap().clone()
    }
}

const PREPARE: &str = "/agent/compose/prepare";
const DISCARD: &str = "/agent/compose/discard";
const TEARDOWN: &str = "/agent/compose/teardown";
const DEPLOY: &str = "/agent/compose/deploy";
const STOP: &str = "/agent/compose/stop";
const PRUNE_SECRETS: &str = "/agent/compose/prune-secrets";

/// `prepare_event` is the line the agent streams for a prepare, and
/// `failing_route` answers 500.
async fn fake_compose_agent(
    prepare_event: ComposeHostEvent,
    failing_route: Option<&'static str>,
) -> FakeComposeAgent {
    fake_compose_agent_with_deploy(prepare_event, failing_route, None).await
}

/// Like [`fake_compose_agent`], and the deploy route answers with this event.
async fn fake_compose_agent_with_deploy(
    prepare_event: ComposeHostEvent,
    failing_route: Option<&'static str>,
    deploy_event: Option<ComposeHostEvent>,
) -> FakeComposeAgent {
    let failures = failing_route.map(internal_error).into_iter().collect();
    fake_compose_agent_failing(prepare_event, failures, deploy_event).await
}

type Failure = (&'static str, axum::http::StatusCode, String);

fn internal_error(route: &'static str) -> Failure {
    (
        route,
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        String::new(),
    )
}

/// A worker that will not stop the running stack for this deployment.
async fn fake_compose_agent_refusing_teardown() -> FakeComposeAgent {
    let problem = serde_json::json!({
        "type": "about:blank",
        "title": "Volume data must be copied first",
        "status": 409,
        "detail": "volume './data' holds files",
    });
    fake_compose_agent_failing(
        ComposeHostEvent::Prepared,
        vec![(
            TEARDOWN,
            axum::http::StatusCode::CONFLICT,
            problem.to_string(),
        )],
        None,
    )
    .await
}

async fn fake_compose_agent_failing(
    prepare_event: ComposeHostEvent,
    failures: Vec<Failure>,
    deploy_event: Option<ComposeHostEvent>,
) -> FakeComposeAgent {
    let routes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = routes.clone();
    let guarded_teardowns = Arc::new(std::sync::Mutex::new(Vec::new()));
    let previous_stack = Arc::new(std::sync::Mutex::new(PreviousStack::Replaced));
    let answered = previous_stack.clone();
    let recorded_teardowns = guarded_teardowns.clone();
    let prepare_line = format!("{}\n", serde_json::to_string(&prepare_event).unwrap());
    let deploy_line =
        deploy_event.map(|event| format!("{}\n", serde_json::to_string(&event).unwrap()));
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
        let recorded = recorded.clone();
        let recorded_teardowns = recorded_teardowns.clone();
        let failures = failures.clone();
        let previous_stack = answered.clone();
        let prepare_line = prepare_line.clone();
        let deploy_line = deploy_line.clone();
        async move {
            let path = uri.path().to_string();
            recorded.lock().unwrap().push(path.clone());
            if path == TEARDOWN {
                let request: temps_deployer::compose_protocol::ComposeStackRequest =
                    serde_json::from_slice(&body).unwrap();
                recorded_teardowns
                    .lock()
                    .unwrap()
                    .push(request.generation.is_some());
            }
            if let Some((_, status, body)) = failures.into_iter().find(|(route, ..)| *route == path)
            {
                return (status, body);
            }
            if path.ends_with("/info") {
                let info = temps_deployer::ContainerInfo {
                    ports: vec![temps_deployer::PortMapping {
                        host_port: 40001,
                        container_port: 8080,
                        protocol: temps_deployer::Protocol::Tcp,
                        host_ip: None,
                    }],
                    ..Default::default()
                };
                let answer = serde_json::json!({
                    "success": true, "data": info, "error": null,
                });
                return (axum::http::StatusCode::OK, answer.to_string());
            }
            if path == DISCARD {
                let previous_stack = previous_stack.lock().unwrap().clone();
                let answer = serde_json::json!({
                    "success": true,
                    "data": {"project_name": "temps-2-3", "previous_stack": previous_stack},
                    "error": null,
                });
                return (axum::http::StatusCode::OK, answer.to_string());
            }
            if path == PREPARE {
                return (axum::http::StatusCode::OK, prepare_line);
            }
            if let (DEPLOY, Some(deploy_line)) = (path.as_str(), deploy_line) {
                return (axum::http::StatusCode::OK, deploy_line);
            }
            (
                axum::http::StatusCode::OK,
                r#"{"success":true,"data":{"project_name":"temps-2-3"},"error":null}"#.to_string(),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    FakeComposeAgent {
        url,
        routes,
        guarded_teardowns,
        previous_stack,
    }
}

/// A deployment of an inline stack to that worker, from a control plane
/// with no Docker of its own.
fn job_on_worker(
    db: Arc<DbConnection>,
    agent: &FakeComposeAgent,
    sealing: temps_core::sealed_request::NodeSealing,
) -> DeployComposeJob {
    let deployer = RemoteNodeDeployer::new(
        agent.url.clone(),
        "token".to_string(),
        "worker-a".to_string(),
    )
    .unwrap()
    .with_sealing(sealing);
    let handle = Arc::new(temps_core::DockerHandle::disabled(
        temps_core::PROFILE_CONTROL_PLANE,
        temps_core::CONTROL_PLANE_DOCKER_REASON,
    ));
    DeployComposeJobBuilder::new()
        .job_id("deploy_compose".to_string())
        .deployment_id(7)
        .project_id(2)
        .environment_id(3)
        .db(db)
        .compose_executor(Arc::new(ComposeExecutor::new_with_handle(
            handle,
            std::env::temp_dir(),
        )))
        .host(ComposeStackHost::Worker {
            node_id: 9,
            node_name: "worker-a".to_string(),
            deployer: Arc::new(deployer),
            policy: temps_entities::compose_security::ComposeSecurityPolicy::default(),
        })
        .compose_content(Some(
            "services:\n  web:\n    image: example/web:1\n".to_string(),
        ))
        .log_service(Arc::new(LogService::new(std::env::temp_dir())))
        .build()
        .expect("complete builder should produce a deployment job")
}

fn sealed_to_a_key() -> temps_core::sealed_request::NodeSealing {
    let (_, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
    temps_core::sealed_request::NodeSealing::Key(public)
}

/// The placement a deployment expects on that worker, so it goes on to
/// replace the running stack.
fn db_with_placement_on_worker() -> Arc<DbConnection> {
    let now = chrono::Utc::now();
    Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![temps_entities::compose_placements::Model {
                environment_id: 3,
                node_id: Some(9),
                pinned_at: now,
                vacate_pending: false,
                vacate_node_id: None,
                updated_at: now,
            }]])
            // No earlier deployments whose container records need retiring.
            .append_query_results([Vec::<deployments::Model>::new()])
            .into_connection(),
    )
}

fn context() -> WorkflowContext {
    crate::test_utils::create_test_context("wf".to_string(), 7, 2, 3)
}

/// Run the job to its failure, then do what the workflow engine does next.
async fn fail_and_clean_up(job: &DeployComposeJob) -> WorkflowError {
    let error = match job.execute(context()).await {
        Err(error) => error,
        Ok(_) => panic!("this deployment should fail"),
    };
    // Whether the cleanup itself succeeds depends on the case; the routes
    // it reached are what each test asserts.
    let _ = job.cleanup(&context()).await;
    error
}

#[tokio::test]
async fn a_deployment_refused_for_a_node_with_no_key_leaves_the_running_stack_alone() {
    let agent = fake_compose_agent(ComposeHostEvent::Prepared, None).await;
    let job = job_on_worker(
        test_db(),
        &agent,
        temps_core::sealed_request::NodeSealing::NoKey,
    );

    let error = fail_and_clean_up(&job).await;

    assert!(error.to_string().contains("prepare/pull failed"), "{error}");
    assert_eq!(agent.routes(), [DISCARD]);
}

#[tokio::test]
async fn an_image_that_cannot_be_pulled_leaves_the_running_stack_alone() {
    let agent = fake_compose_agent(
        ComposeHostEvent::Failed(ComposeHostFailure {
            error: RemoteComposeError::from(&ComposeError::CommandFailed {
                project: "temps-2-3".to_string(),
                reason: "docker compose pull failed: image not found".to_string(),
            }),
            containers: Vec::new(),
            cleanup_containers: Vec::new(),
            retention_error: None,
            previous_stack: PreviousStack::Replaced,
        }),
        None,
    )
    .await;
    let job = job_on_worker(test_db(), &agent, sealed_to_a_key());

    let error = fail_and_clean_up(&job).await;

    assert!(error.to_string().contains("prepare/pull failed"), "{error}");
    assert_eq!(agent.routes(), [PREPARE, DISCARD]);
}

/// The worker that merges files this server could not is sent the project's
/// policy without the exceptions this server's pins need checked.
#[tokio::test]
async fn a_worker_that_merges_unread_files_is_not_sent_exceptions_that_could_break_a_pin() {
    use temps_entities::compose_security::{ComposeSecurityCheck as Check, ComposeSecurityPolicy};
    use temps_host_policy::{ComposePins, HostPolicy};

    let agent = fake_compose_agent(ComposeHostEvent::Prepared, None).await;
    let mut job = job_on_worker(test_db(), &agent, sealed_to_a_key());
    let project = ComposeSecurityPolicy {
        disabled_checks: [Check::Include, Check::LifecycleHooks].into(),
    };
    let pins = ComposePins::Checks([Check::Privileged].into());
    job.compose_executor = Arc::new(
        ComposeExecutor::new_with_handle(
            Arc::new(temps_core::DockerHandle::disabled(
                temps_core::PROFILE_CONTROL_PLANE,
                temps_core::CONTROL_PLANE_DOCKER_REASON,
            )),
            std::env::temp_dir(),
        )
        .with_host_policy(
            Arc::new(HostPolicy::from_denials([], pins)),
            "control-plane",
        )
        .with_security_policy(project.clone()),
    );
    let ComposeStackHost::Worker { policy, .. } = &mut job.host else {
        panic!("the job runs on a worker");
    };
    *policy = project.clone();

    let web = "services:\n  web:\n    image: example/web:1\n";
    let sent = |content: String| {
        let job = &job;
        async move {
            let environment = HashMap::new();
            let checked = job
                .compose_executor
                .check_configuration(&ComposeCheckInput {
                    project_name: "temps-2-3",
                    project_dir: None,
                    compose_file: "compose.yaml",
                    content: &content,
                    override_content: None,
                    excluded_services: &[],
                    environment: &environment,
                    repository_env: None,
                    filesystem_checks: false,
                    allow_cli: false,
                    defer_unknown_required: false,
                })
                .await
                .expect("the main file is allowed");
            match job.prepare_host(&checked.resolution).await {
                ComposeStackHost::Worker { policy, .. } => policy,
                ComposeStackHost::ControlPlane => panic!("the host changed"),
            }
        }
    };

    assert_eq!(
        sent(format!("include:\n  - other.yaml\n{web}"))
            .await
            .disabled_checks,
        [Check::Include].into()
    );
    // Read in full here, so nothing is kept back.
    assert_eq!(sent(web.to_string()).await, project);
}

/// Prepared, but the placement could not be confirmed: nothing was stopped.
#[tokio::test]
async fn a_failure_after_prepare_but_before_stopping_leaves_the_running_stack_alone() {
    let agent = fake_compose_agent(ComposeHostEvent::Prepared, None).await;
    let job = job_on_worker(test_db(), &agent, sealed_to_a_key());

    fail_and_clean_up(&job).await;

    let routes = agent.routes();
    assert_eq!(routes.first().map(String::as_str), Some(PREPARE));
    assert!(routes.iter().any(|route| route == DISCARD), "{routes:?}");
    assert!(!routes.iter().any(|route| route == TEARDOWN), "{routes:?}");
}

/// The worker started it again, so nothing may remove it.
#[tokio::test]
async fn a_stack_that_failed_to_stop_is_not_removed() {
    for previous in [
        PreviousStack::StartedAgain,
        // It says the same when the answer to the first request was lost.
        still_stopped(),
        // Nothing is known, as from a worker that could not record it.
        PreviousStack::Replaced,
    ] {
        let agent = fake_compose_agent(ComposeHostEvent::Prepared, Some(TEARDOWN))
            .await
            .with_previous_stack(previous.clone());
        let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

        let error = fail_and_clean_up(&job).await.to_string();

        assert!(error.contains("stop the previous Compose stack"), "{error}");
        if let Some(described) = previous.describe() {
            assert_eq!(error.matches(&described).count(), 1, "{error}");
        }
        assert!(!agent.removed_something(), "{:?}", agent.routes());
        assert_eq!(agent.guarded_teardowns(), [true]);
        assert_eq!(agent.routes().last().map(String::as_str), Some(DISCARD));
    }
}

fn still_stopped() -> PreviousStack {
    PreviousStack::Stopped {
        reason: "starting 'temps-2-3-web-1': no space left".to_string(),
        command: "docker start temps-2-3-web-1".to_string(),
    }
}

fn failed_deploy_that_kept(previous_stack: PreviousStack) -> ComposeHostEvent {
    ComposeHostEvent::Failed(ComposeHostFailure {
        error: RemoteComposeError {
            message: match previous_stack.describe() {
                Some(described) => format!("cannot write volume './data'. {described}"),
                None => "cannot write volume './data'".to_string(),
            },
            class: temps_presets::compose_check::ComposeCheckErrorClass::Internal,
        },
        containers: Vec::new(),
        cleanup_containers: Vec::new(),
        retention_error: None,
        previous_stack,
    })
}

/// It failed before it started anything: what it was to replace is there.
#[tokio::test]
async fn a_failed_start_removes_nothing_of_a_stack_that_was_kept() {
    for previous in [
        PreviousStack::StartedAgain,
        still_stopped(),
        PreviousStack::NotRunning,
    ] {
        let agent = fake_compose_agent_with_deploy(
            ComposeHostEvent::Prepared,
            None,
            Some(failed_deploy_that_kept(previous.clone())),
        )
        .await;
        let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

        let error = fail_and_clean_up(&job).await.to_string();

        assert!(error.contains("cannot write volume './data'"), "{error}");
        if let Some(described) = previous.describe() {
            assert_eq!(error.matches(&described).count(), 1, "{error}");
        }
        assert!(!agent.removed_something(), "{:?}", agent.routes());
        // Its containers use the secrets of its own generation.
        assert!(!agent.routes().contains(&PRUNE_SECRETS.to_string()));
    }
}

/// Whether the worker got as far as starting anything is not known.
#[tokio::test]
async fn a_lost_answer_to_a_start_is_asked_about_before_anything_is_removed() {
    for (previous, discard_fails, expected) in [
        (PreviousStack::StartedAgain, false, "was started again"),
        (still_stopped(), false, "docker start temps-2-3-web-1"),
        (PreviousStack::Replaced, true, "is not known"),
    ] {
        let mut failures = vec![internal_error(DEPLOY)];
        if discard_fails {
            failures.push(internal_error(DISCARD));
        }
        let agent = fake_compose_agent_failing(ComposeHostEvent::Prepared, failures, None)
            .await
            .with_previous_stack(previous);
        let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

        let error = fail_and_clean_up(&job).await.to_string();

        assert!(error.contains(expected), "{error}");
        assert!(!agent.removed_something(), "{:?}", agent.routes());
    }
}

/// Docker gives a container another host port when it is started again.
#[tokio::test]
async fn a_stack_that_was_started_again_is_routed_to_where_it_is_now() {
    let agent = fake_compose_agent_with_deploy(
        ComposeHostEvent::Prepared,
        None,
        Some(failed_deploy_that_kept(PreviousStack::StartedAgain)),
    )
    .await
    .with_previous_stack(PreviousStack::StartedAgain);
    let now = chrono::Utc::now();
    let row = deployment_containers::Model {
        id: 11,
        deployment_id: 6,
        container_id: "previous-web-id".to_string(),
        container_name: "temps-2-3-web-1".to_string(),
        container_port: Some(8080),
        health_state: "unknown".to_string(),
        health_checked_at: None,
        health_detail: None,
        host_port: Some(18080),
        image_name: None,
        status: Some("running".to_string()),
        service_name: Some("web".to_string()),
        created_at: now,
        deployed_at: now,
        ready_at: None,
        deleted_at: None,
        node_id: Some(9),
        exit_code: None,
        exit_reason: None,
        oom_killed: None,
        error_message: None,
        finished_at: None,
        started_at: None,
        cpu_limit_cores: None,
        port_bindings: Some(deployment_containers::ContainerPortBindings(vec![
            deployment_containers::ContainerPortBinding {
                container_port: 8080,
                host_port: 18080,
            },
        ])),
    };
    let deployment = std::collections::BTreeMap::from([("id", sea_orm::Value::Int(Some(6)))]);
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![temps_entities::compose_placements::Model {
                environment_id: 3,
                node_id: Some(9),
                pinned_at: now,
                vacate_pending: false,
                vacate_node_id: None,
                updated_at: now,
            }]])
            .append_query_results([vec![deployment]])
            .append_query_results([vec![row]])
            .append_exec_results(std::iter::repeat_n(
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                4,
            ))
            .into_connection(),
    );
    let job = job_on_worker(db.clone(), &agent, sealed_to_a_key());

    let error = job.execute(context()).await.err().unwrap().to_string();

    assert!(error.contains("was started again"), "{error}");
    drop(job);
    let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
    let statements: Vec<String> = db
        .into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements().to_vec())
        .map(|statement| format!("{statement:?}"))
        .filter(|statement| statement.contains("sql: \"UPDATE") || statement.contains("pg_notify"))
        .collect();
    // Retired while it was stopped, and then back.
    let [retired, _, back, notified] = statements.as_slice() else {
        panic!("{statements:#?}");
    };
    assert!(retired.contains("replaced"), "{retired}");
    assert!(back.contains("40001") && !back.contains("18080"), "{back}");
    assert!(back.contains("running"), "{back}");
    assert!(back.contains("\\\"deleted_at\\\""), "{back}");
    assert!(notified.contains("route_table_changes"), "{notified}");
}

/// The worker found files the new stack would start without, and started
/// the stack again: it must not be removed, and the reason says what to do.
#[tokio::test]
async fn a_stack_the_worker_will_not_stop_is_left_running() {
    let agent = fake_compose_agent_refusing_teardown().await;
    let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

    let error = fail_and_clean_up(&job).await.to_string();

    // What the failure reason is recognised by.
    assert!(
        error.contains(
            "Compose deploy refused: Compose volumes of project 'temps-2-3' must be copied \
                 first: volume './data' holds files"
        ),
        "{error}"
    );
    let routes = agent.routes();
    assert_eq!(agent.guarded_teardowns(), [true], "{routes:?}");
    assert_eq!(routes.last().map(String::as_str), Some(DISCARD));
}

/// A placement on that worker, and room to record the retained containers.
fn db_that_can_record_a_retained_stack() -> Arc<DbConnection> {
    let now = chrono::Utc::now();
    Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![temps_entities::compose_placements::Model {
                environment_id: 3,
                node_id: Some(9),
                pinned_at: now,
                vacate_pending: false,
                vacate_node_id: None,
                updated_at: now,
            }]])
            .append_query_results([Vec::<deployments::Model>::new()])
            // The job writes status updates as well as the container record.
            .append_exec_results(std::iter::repeat_n(
                sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                },
                4,
            ))
            .into_connection(),
    )
}

fn failed_deploy_with_a_container() -> ComposeHostEvent {
    ComposeHostEvent::Failed(ComposeHostFailure {
        error: RemoteComposeError::from(&ComposeError::CommandFailed {
            project: "temps-2-3".to_string(),
            reason: "service web did not become healthy".to_string(),
        }),
        containers: vec![temps_deployer::compose::ComposeServiceResult {
            container_id: "failed-web-id".to_string(),
            container_name: "temps-2-3-web-1".to_string(),
            service_name: "web".to_string(),
            image_name: "example/web:1".to_string(),
            ports: Vec::new(),
            status: "exited".to_string(),
        }],
        cleanup_containers: Vec::new(),
        retention_error: None,
        previous_stack: PreviousStack::Replaced,
    })
}

/// Execute records the stack for log access, so cleanup must not remove it.
#[tokio::test]
async fn a_retained_failed_stack_survives_cleanup_and_loses_its_secret_files() {
    let agent = fake_compose_agent_with_deploy(
        ComposeHostEvent::Prepared,
        None,
        Some(failed_deploy_with_a_container()),
    )
    .await;
    let job = job_on_worker(
        db_that_can_record_a_retained_stack(),
        &agent,
        sealed_to_a_key(),
    );

    fail_and_clean_up(&job).await;

    let routes = agent.routes();
    let deployed = routes
        .iter()
        .position(|route| route == DEPLOY)
        .unwrap_or_else(|| panic!("the stack must start: {routes:?}"));
    let after_deploy = &routes[deployed + 1..];
    assert_eq!(
        after_deploy,
        [PRUNE_SECRETS, STOP, DISCARD],
        "the stack is stopped, its secret files go, and nothing removes it"
    );
    // Until then the previous stack could still have come back with its own.
    assert!(!routes[..deployed].contains(&PRUNE_SECRETS.to_string()));
}

/// A stack that could not be recorded has no log access to keep it for.
#[tokio::test]
async fn a_failed_stack_that_could_not_be_recorded_is_removed() {
    let agent = fake_compose_agent_with_deploy(
        ComposeHostEvent::Prepared,
        None,
        Some(failed_deploy_with_a_container()),
    )
    .await;
    // No exec result, so recording the containers fails.
    let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

    fail_and_clean_up(&job).await;

    let routes = agent.routes();
    assert!(routes.iter().any(|route| route == STOP), "{routes:?}");
    assert_eq!(
        routes.last().map(String::as_str),
        Some(TEARDOWN),
        "{routes:?}"
    );
}

/// Stopping also clears the restart policy. A stack where that failed could
/// come back when Docker restarts, so it must not be kept.
#[tokio::test]
async fn a_failed_stack_that_could_not_be_stopped_is_removed() {
    let agent = fake_compose_agent_with_deploy(
        ComposeHostEvent::Prepared,
        Some(STOP),
        Some(failed_deploy_with_a_container()),
    )
    .await;
    let job = job_on_worker(
        db_that_can_record_a_retained_stack(),
        &agent,
        sealed_to_a_key(),
    );

    fail_and_clean_up(&job).await;

    let routes = agent.routes();
    assert!(routes.iter().any(|route| route == STOP), "{routes:?}");
    assert!(!job.retained_failed_stack.load(Ordering::Acquire));
    assert_eq!(
        routes.last().map(String::as_str),
        Some(TEARDOWN),
        "{routes:?}"
    );
}

/// The old stack is gone by now, and what started in its place failed.
#[tokio::test]
async fn a_deployment_that_fails_after_replacing_the_stack_is_cleaned_up() {
    let agent = fake_compose_agent(ComposeHostEvent::Prepared, Some(DEPLOY)).await;
    let job = job_on_worker(db_with_placement_on_worker(), &agent, sealed_to_a_key());

    fail_and_clean_up(&job).await;

    let routes = agent.routes();
    assert!(routes.iter().any(|route| route == DEPLOY), "{routes:?}");
    assert_eq!(routes.last().map(String::as_str), Some(TEARDOWN));
    // What runs now is this attempt's own.
    let guarded = agent.guarded_teardowns();
    assert!(
        guarded[0] && guarded.len() > 1 && !guarded[1..].contains(&true),
        "{guarded:?}"
    );
}
