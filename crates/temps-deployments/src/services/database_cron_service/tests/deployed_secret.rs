// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A cron call carries the `CRON_SECRET` its app was deployed with, whatever
//! token a deployment would get now.

use super::*;
use crate::services::deployment_token_service::CreateDeploymentTokenRequest;
use std::collections::HashMap;
use std::sync::Mutex;

/// An app that checks its crons as the documentation shows: it answers 200 to
/// `Authorization: Bearer <secret>` and 401 to anything else.
struct App {
    port: u16,
    /// The `Authorization` header of each call, in order.
    calls: Arc<Mutex<Vec<Option<String>>>>,
}

impl App {
    async fn started_with(secret: &str) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test app");
        let port = listener.local_addr().expect("local addr").port();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (recorded, accepted) = (calls.clone(), bearer(secret));
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0u8; 2048];
                while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(read) if read > 0 => request.extend_from_slice(&buffer[..read]),
                        _ => break,
                    }
                }
                let header = String::from_utf8_lossy(&request)
                    .lines()
                    .filter_map(|line| line.split_once(": "))
                    .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                    .map(|(_, value)| value.to_string());
                let status = if header.as_ref() == Some(&accepted) {
                    "200 OK"
                } else {
                    "401 Unauthorized"
                };
                recorded.lock().expect("calls lock").push(header);
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        Self { port, calls }
    }

    fn calls(&self) -> Vec<Option<String>> {
        self.calls.lock().expect("calls lock").clone()
    }
}

/// A migrated test database, or `None` (with the reason printed) when no
/// container runtime is available. Any other setup failure fails the test.
async fn database() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            None
        }
        Err(error) => panic!("failed to prepare test database: {error}"),
    }
}

fn bearer(secret: &str) -> String {
    format!("Bearer {secret}")
}

/// A deploy job's config, its variables sealed as the planner seals them.
fn sealed(field: &str, cron_secret: &str) -> serde_json::Value {
    let mut config = serde_json::Map::new();
    crate::services::sensitive_envelope::write_sealed(
        &mut config,
        &test_encryption_service(),
        field,
        &HashMap::from([
            ("PORT".to_string(), "3000".to_string()),
            (CRON_SECRET_VARIABLE.to_string(), cron_secret.to_string()),
        ]),
    )
    .expect("seal");
    serde_json::Value::Object(config)
}

/// Deploy `app` to `environment`, with `config` on the job that started it.
/// The deployment is planned and running, but does not serve yet.
async fn deploy(
    db: &DatabaseConnection,
    environment: &environments::Model,
    app: &App,
    job_type: &str,
    config: Option<serde_json::Value>,
) -> i32 {
    let deployment = deployments::ActiveModel {
        project_id: Set(environment.project_id),
        environment_id: Set(environment.id),
        slug: Set(format!("app-{}", app.port)),
        state: Set("deployed".to_string()),
        metadata: Set(Some(deployments::DeploymentMetadata::default())),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("deployment insert");
    deployment_containers::ActiveModel {
        deployment_id: Set(deployment.id),
        container_id: Set(format!("app-{}", app.port)),
        container_name: Set("127.0.0.1".to_string()),
        container_port: Set(Some(i32::from(app.port))),
        host_port: Set(Some(i32::from(app.port))),
        deployed_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("container insert");
    // The job that holds the variables is not the deployment's only one.
    for (job_type, config) in [
        (
            "BuildImageJob",
            Some(serde_json::json!({ "dockerfile": "Dockerfile" })),
        ),
        (job_type, config),
        (
            "MarkDeploymentCompleteJob",
            Some(serde_json::json!({ "deployment_id": deployment.id })),
        ),
    ] {
        deployment_jobs::ActiveModel {
            deployment_id: Set(deployment.id),
            job_id: Set(job_type.to_string()),
            job_type: Set(job_type.to_string()),
            name: Set(job_type.to_string()),
            status: Set(temps_entities::types::JobStatus::Success),
            log_id: Set(format!("{}-{job_type}", deployment.id)),
            job_config: Set(config),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("job insert");
    }
    deployment.id
}

/// Make `deployment_id` the one `environment` serves.
async fn serve(db: &DatabaseConnection, environment: &environments::Model, deployment_id: i32) {
    environments::Entity::update_many()
        .col_expr(
            environments::Column::CurrentDeploymentId,
            Expr::value(Some(deployment_id)),
        )
        .filter(environments::Column::Id.eq(environment.id))
        .exec(db)
        .await
        .expect("mark current");
}

/// A token of `environment` that the deploy pipeline injects from now on,
/// in place of the one it injected before.
async fn create_token(
    db: &Arc<DatabaseConnection>,
    environment: &environments::Model,
    name: &str,
    permissions: &[&str],
) -> String {
    let created = create_test_deployment_token_service(db.clone())
        .create_token(
            environment.project_id,
            None,
            CreateDeploymentTokenRequest {
                name: name.to_string(),
                environment_id: Some(environment.id),
                deployment_id: None,
                permissions: Some(permissions.iter().map(|name| name.to_string()).collect()),
                expires_at: None,
            },
        )
        .await
        .expect("token insert");
    // One injected token per scope: the earlier one stops being it (it
    // keeps working for the app started with it).
    temps_entities::deployment_tokens::Entity::update_many()
        .col_expr(
            temps_entities::deployment_tokens::Column::AutoInjected,
            Expr::value(false),
        )
        .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(environment.project_id))
        .filter(temps_entities::deployment_tokens::Column::EnvironmentId.eq(environment.id))
        .exec(db.as_ref())
        .await
        .expect("unmark the earlier token");
    temps_entities::deployment_tokens::Entity::update_many()
        .col_expr(
            temps_entities::deployment_tokens::Column::AutoInjected,
            Expr::value(true),
        )
        .filter(temps_entities::deployment_tokens::Column::Id.eq(created.id))
        .exec(db.as_ref())
        .await
        .expect("mark injected");
    created.token
}

/// The token a deployment of `environment` would get now.
async fn current_token(db: &Arc<DatabaseConnection>, environment: &environments::Model) -> String {
    create_test_deployment_token_service(db.clone())
        .get_or_create_deployment_token(environment.project_id, Some(environment.id), None)
        .await
        .expect("token")
        .into_token()
        .expect("the deployment is issued a token")
}

/// Run a due cron of `environment` once, as the scheduler does.
async fn run_cron(
    db: &Arc<DatabaseConnection>,
    environment: &environments::Model,
) -> Result<(), CronServiceError> {
    let cron = insert_cron(
        db.as_ref(),
        environment.project_id,
        environment.id,
        "*/5 * * * *",
        Some(Utc::now() - chrono::Duration::minutes(1)),
    )
    .await;
    cron_service(db).process_cron(&cron, Utc::now()).await
}

/// The reported failure: a newer token the pipeline would inject now,
/// created after the deploy, won over the one the app was started with, and
/// the app refused every cron until it was redeployed.
#[tokio::test]
async fn a_newer_permanent_token_does_not_change_what_a_cron_sends() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_project, environment) = create_test_project_and_environment(db.as_ref())
        .await
        .expect("fixtures");
    let deployed = current_token(&db, &environment).await;
    let app = App::started_with(&deployed).await;
    let config = sealed("environment_variables", &deployed);
    let id = deploy(
        db.as_ref(),
        &environment,
        &app,
        "DeployImageJob",
        Some(config),
    )
    .await;
    serve(db.as_ref(), &environment, id).await;

    let newer = create_token(&db, &environment, "operator token", &["*"]).await;
    assert_eq!(
        current_token(&db, &environment).await,
        newer,
        "a deployment would get the newer token now"
    );

    run_cron(&db, &environment)
        .await
        .expect("the app accepts it");
    assert_eq!(app.calls(), vec![Some(bearer(&deployed))]);

    // Revoking the deployed token changes nothing for the app's own check.
    temps_entities::deployment_tokens::Entity::delete_many()
        .filter(temps_entities::deployment_tokens::Column::EnvironmentId.eq(environment.id))
        .exec(db.as_ref())
        .await
        .expect("revoke");
    run_cron(&db, &environment)
        .await
        .expect("the app still accepts it");
    assert_eq!(app.calls().len(), 2);

    let executions = cron_executions::Entity::find()
        .all(db.as_ref())
        .await
        .expect("executions");
    assert_eq!(executions.len(), 2);
    assert!(
        !format!("{executions:?}").contains(&deployed),
        "the secret is not in the execution history"
    );
}

/// An app deployed with a restricted token keeps getting that one, though
/// another, unrestricted token is eligible now.
#[tokio::test]
async fn a_restricted_deployed_token_is_still_what_a_cron_sends() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_project, environment) = create_test_project_and_environment(db.as_ref())
        .await
        .expect("fixtures");
    let restricted = create_token(&db, &environment, "mail only", &["emails:send"]).await;
    let app = App::started_with(&restricted).await;
    let config = sealed("environment_variables", &restricted);
    let id = deploy(
        db.as_ref(),
        &environment,
        &app,
        "DeployImageJob",
        Some(config),
    )
    .await;
    serve(db.as_ref(), &environment, id).await;
    let unrestricted = create_token(&db, &environment, "full access", &["*"]).await;
    assert_eq!(current_token(&db, &environment).await, unrestricted);

    run_cron(&db, &environment)
        .await
        .expect("the app accepts it");
    assert_eq!(app.calls(), vec![Some(bearer(&restricted))]);
}

/// A deployment made by a version that recorded no variables for its
/// containers (a rollback or promotion made by an older version) got the
/// environment's injected token, so its crons are sent that one.
#[tokio::test]
async fn without_recorded_variables_a_cron_sends_the_injected_token() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_project, environment) = create_test_project_and_environment(db.as_ref())
        .await
        .expect("fixtures");
    let token = current_token(&db, &environment).await;
    for config in [None, Some(serde_json::json!({ "image": "app:1" }))] {
        let app = App::started_with(&token).await;
        let id = deploy(
            db.as_ref(),
            &environment,
            &app,
            "DeployImageJob",
            config.clone(),
        )
        .await;
        serve(db.as_ref(), &environment, id).await;
        run_cron(&db, &environment)
            .await
            .unwrap_or_else(|error| panic!("{config:?}: {error}"));
        assert_eq!(app.calls(), vec![Some(bearer(&token))], "{config:?}");
    }
}

/// #2585: recorded variables without a `CRON_SECRET`, or an envelope this
/// instance cannot open, send nothing: never the environment's token, which
/// the app may not have been started with.
#[tokio::test]
async fn recorded_variables_without_a_readable_secret_send_no_token() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_project, environment) = create_test_project_and_environment(db.as_ref())
        .await
        .expect("fixtures");
    let token = current_token(&db, &environment).await;
    for config in [
        serde_json::json!({ "environment_variables": { "PORT": "3000" } }),
        serde_json::json!({ "environment_variables_encrypted": "not an envelope" }),
    ] {
        let app = App::started_with(&token).await;
        let id = deploy(
            db.as_ref(),
            &environment,
            &app,
            "DeployImageJob",
            Some(config.clone()),
        )
        .await;
        serve(db.as_ref(), &environment, id).await;
        assert!(
            run_cron(&db, &environment).await.is_err(),
            "{config:?}: the app refuses a call without its secret"
        );
        assert_eq!(app.calls(), vec![None], "{config:?}");
    }
}

/// The variables a deployment made while its token was withheld recorded:
/// no `TEMPS_API_TOKEN` and, from a version that took `CRON_SECRET` from the
/// token, no `CRON_SECRET` either.
fn sealed_without_secret() -> serde_json::Value {
    let mut config = serde_json::Map::new();
    crate::services::sensitive_envelope::write_sealed(
        &mut config,
        &test_encryption_service(),
        "environment_variables",
        &HashMap::from([("PORT".to_string(), "3000".to_string())]),
    )
    .expect("seal");
    serde_json::Value::Object(config)
}

async fn token_count(db: &DatabaseConnection, project_id: i32) -> u64 {
    temps_entities::deployment_tokens::Entity::find()
        .filter(temps_entities::deployment_tokens::Column::ProjectId.eq(project_id))
        .count(db)
        .await
        .expect("count tokens")
}

/// #2585: a cron never mints a token. An app deployed while its token was
/// deactivated, whose token was then deleted, is not sent a new full-access
/// one; reactivating a deactivated token does not start sending it to an app
/// that was started without it; and an app with its own recorded secret gets
/// that, whatever happened to the token.
#[tokio::test]
async fn a_cron_never_mints_a_token_or_sends_one_the_app_was_not_started_with() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project, environment) = create_test_project_and_environment(db.as_ref())
        .await
        .expect("fixtures");
    let tokens = create_test_deployment_token_service(db.clone());
    let set_active = |token_id: i32, is_active: bool| {
        let tokens = &tokens;
        async move {
            tokens
                .update_token(
                    project.id,
                    token_id,
                    crate::services::deployment_token_service::UpdateDeploymentTokenRequest {
                        is_active: Some(is_active),
                        ..Default::default()
                    },
                )
                .await
                .expect("update token");
        }
    };
    let DeploymentTokenForDeploy::Issued(issued) = tokens
        .get_or_create_deployment_token(project.id, Some(environment.id), None)
        .await
        .expect("token")
    else {
        panic!("a new token is issued");
    };
    set_active(issued.token_id, false).await;

    // Deployed while the token was withheld.
    let app = App::started_with("the app's own secret").await;
    let id = deploy(
        db.as_ref(),
        &environment,
        &app,
        "DeployImageJob",
        Some(sealed_without_secret()),
    )
    .await;
    serve(db.as_ref(), &environment, id).await;

    // Reactivated: still not sent to an app started without it.
    set_active(issued.token_id, true).await;
    assert!(run_cron(&db, &environment).await.is_err());
    assert_eq!(app.calls(), vec![None]);

    // Deactivated and deleted: nothing is minted, nothing is sent.
    set_active(issued.token_id, false).await;
    tokens
        .delete_token(project.id, issued.token_id)
        .await
        .expect("delete token");
    assert_eq!(token_count(db.as_ref(), project.id).await, 0);
    assert!(run_cron(&db, &environment).await.is_err());
    assert_eq!(app.calls(), vec![None, None]);
    assert_eq!(
        token_count(db.as_ref(), project.id).await,
        0,
        "the cron minted no token"
    );

    // Nor for a deployment that recorded nothing.
    let legacy = App::started_with("whatever it was started with").await;
    let id = deploy(db.as_ref(), &environment, &legacy, "DeployImageJob", None).await;
    serve(db.as_ref(), &environment, id).await;
    assert!(run_cron(&db, &environment).await.is_err());
    assert_eq!(legacy.calls(), vec![None]);
    assert_eq!(token_count(db.as_ref(), project.id).await, 0);

    // A deployment with its own secret is sent that one.
    let current = App::started_with("the redeploy's own secret").await;
    let id = deploy(
        db.as_ref(),
        &environment,
        &current,
        "DeployImageJob",
        Some(sealed("environment_variables", "the redeploy's own secret")),
    )
    .await;
    serve(db.as_ref(), &environment, id).await;
    run_cron(&db, &environment)
        .await
        .expect("the app accepts it");
    assert_eq!(
        current.calls(),
        vec![Some(bearer("the redeploy's own secret"))]
    );
    assert_eq!(token_count(db.as_ref(), project.id).await, 0);
}

/// Two environments of one project each get their own value, though a newer
/// token would be injected into one of them now. One is a Compose stack and
/// one a job stored before variables were sealed, so both other shapes of a
/// deploy job's config are read too.
#[tokio::test]
async fn each_environment_gets_the_secret_it_was_deployed_with() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project, production) = create_test_project_and_environment(db.as_ref())
        .await
        .expect("fixtures");
    let staging = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("staging".to_string()),
        slug: Set("staging".to_string()),
        subdomain: Set("staging".to_string()),
        host: Set("staging.local".to_string()),
        upstreams: Set(UpstreamList::default()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("environment insert");

    let production_secret = current_token(&db, &production).await;
    let production_app = App::started_with(&production_secret).await;
    let id = deploy(
        db.as_ref(),
        &production,
        &production_app,
        "DeployComposeJob",
        Some(sealed("environment_vars", &production_secret)),
    )
    .await;
    serve(db.as_ref(), &production, id).await;

    let staging_secret = current_token(&db, &staging).await;
    let staging_app = App::started_with(&staging_secret).await;
    let id = deploy(
        db.as_ref(),
        &staging,
        &staging_app,
        "DeployImageJob",
        Some(serde_json::json!({
            "environment_variables": { "PORT": "3000", "CRON_SECRET": staging_secret.clone() }
        })),
    )
    .await;
    serve(db.as_ref(), &staging, id).await;

    assert_ne!(production_secret, staging_secret);
    create_token(&db, &production, "operator token", &["*"]).await;

    run_cron(&db, &production).await.expect("production");
    run_cron(&db, &staging).await.expect("staging");
    assert_eq!(
        production_app.calls(),
        vec![Some(bearer(&production_secret))]
    );
    assert_eq!(staging_app.calls(), vec![Some(bearer(&staging_secret))]);
}

/// A redeploy switches crons to the new value when it starts serving, not
/// when it is planned. A value the user set themselves, which a container
/// gets only when Temps could not provide one, is sent like any other.
#[tokio::test]
async fn a_redeploy_switches_crons_to_its_own_secret() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (_project, environment) = create_test_project_and_environment(db.as_ref())
        .await
        .expect("fixtures");
    let before = App::started_with("secret-of-the-first-deploy").await;
    let id = deploy(
        db.as_ref(),
        &environment,
        &before,
        "DeployImageJob",
        Some(sealed(
            "environment_variables",
            "secret-of-the-first-deploy",
        )),
    )
    .await;
    serve(db.as_ref(), &environment, id).await;

    let after = App::started_with("secret-of-the-redeploy").await;
    let id = deploy(
        db.as_ref(),
        &environment,
        &after,
        "DeployImageJob",
        Some(sealed("environment_variables", "secret-of-the-redeploy")),
    )
    .await;
    run_cron(&db, &environment)
        .await
        .expect("before the switch");
    assert_eq!(
        before.calls(),
        vec![Some(bearer("secret-of-the-first-deploy"))]
    );
    assert!(after.calls().is_empty(), "the redeploy does not serve yet");

    serve(db.as_ref(), &environment, id).await;
    run_cron(&db, &environment).await.expect("after the switch");
    assert_eq!(after.calls(), vec![Some(bearer("secret-of-the-redeploy"))]);
    assert_eq!(before.calls().len(), 1, "the old one is not called again");
}
