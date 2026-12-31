// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET .../container-exec` through the router: who may ask whether this
//! server's host policy refuses container exec, and what they are told.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sea_orm::{ActiveModelTrait, Set};
use temps_auth::{AuthContext, Permission};
use temps_entities::{environments, projects};
use temps_host_policy::{ComposePins, HostCapability, HostPolicy, LocalHostPolicy};
use tower::ServiceExt;

use crate::handlers::deployments::tests::create_test_app_state_with_host_policy;

/// An API key holding only `permissions`.
pub(super) fn key_with(permissions: Vec<Permission>) -> AuthContext {
    let now = chrono::Utc::now();
    let user = temps_entities::users::Model {
        id: 1,
        name: "Test User".to_string(),
        email: "test@example.com".to_string(),
        password_hash: None,
        email_verified: true,
        email_verification_token: None,
        email_verification_expires: None,
        password_reset_token: None,
        password_reset_expires: None,
        must_change_password: false,
        deleted_at: None,
        mfa_secret: None,
        mfa_enabled: false,
        mfa_recovery_codes: None,
        oidc_subject: None,
        oidc_provider_id: None,
        created_at: now,
        updated_at: now,
    };
    AuthContext::new_api_key(user, None, Some(permissions), "test-key".to_string(), 7)
}

fn denying_container_exec() -> LocalHostPolicy {
    LocalHostPolicy::control_plane(std::sync::Arc::new(HostPolicy::from_denials(
        [HostCapability::ContainerExec],
        ComposePins::default(),
    )))
}

/// A server with `host_policy` and one environment whose exec setting is on.
struct Server {
    app: axum::Router,
    project_id: i32,
    environment_id: i32,
    _database: temps_test_utils::TestDatabase,
}

impl Server {
    /// `None` when no test database is available.
    async fn start(host_policy: LocalHostPolicy) -> Option<Self> {
        let Ok(database) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Skipping container exec availability test: no test database");
            return None;
        };
        let db = database.connection_arc();
        let project = projects::ActiveModel {
            name: Set("Exec Project".to_string()),
            slug: Set("exec-project".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Dockerfile),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("exec-production".to_string()),
            host: Set("exec-production.localhost".to_string()),
            upstreams: Set(Default::default()),
            deployment_config: Set(Some(temps_entities::deployment_config::DeploymentConfig {
                container_exec_enabled: true,
                ..Default::default()
            })),
            ..Default::default()
        }
        .insert(&*db)
        .await
        .expect("environment");
        let state = create_test_app_state_with_host_policy(
            db,
            std::env::temp_dir().join(format!("exec-availability-{}", uuid::Uuid::new_v4())),
            host_policy,
        )
        .await;
        let app = axum::Router::new()
            .route(
                "/projects/{project_id}/environments/{environment_id}/container-exec",
                axum::routing::get(super::get_container_exec_availability),
            )
            .with_state(state);
        Some(Self {
            app,
            project_id: project.id,
            environment_id: environment.id,
            _database: database,
        })
    }

    async fn ask(
        &self,
        environment_id: i32,
        auth: Option<AuthContext>,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::get(format!(
            "/projects/{}/environments/{environment_id}/container-exec",
            self.project_id
        ))
        .body(Body::empty())
        .expect("request");
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = self.app.clone().oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }
}

#[tokio::test]
async fn asking_needs_a_caller_who_can_read_environments() {
    let Some(server) = Server::start(denying_container_exec()).await else {
        return;
    };
    let (status, body) = server.ask(server.environment_id, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.get("denied_by_host_policy").is_none(), "{body}");

    // Reading projects is not reading their environments.
    let (status, body) = server
        .ask(
            server.environment_id,
            Some(key_with(vec![Permission::ProjectsRead])),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.get("denied_by_host_policy").is_none(), "{body}");
}

/// The answer is for the people who see the environment's setting: it takes
/// neither `settings:read`, which `GET /host-policy` asks for, nor
/// `containers:exec`.
#[tokio::test]
async fn an_environment_reader_is_told_this_servers_host_policy_refuses_exec() {
    let Some(server) = Server::start(denying_container_exec()).await else {
        return;
    };
    let reader = key_with(vec![Permission::EnvironmentsRead]);
    let (status, body) = server
        .ask(server.environment_id, Some(reader.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["denied_by_host_policy"], true);
    let reason = body["reason"].as_str().expect("a reason");
    assert!(reason.contains("container_exec"), "{reason}");
    assert!(reason.contains("control-plane"), "{reason}");
    // How to change it, since it cannot be changed here.
    assert!(reason.contains("host policy file"), "{reason}");
    // Only that: not the policy, and no other machine.
    let fields: Vec<&str> = body
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(fields, ["denied_by_host_policy", "reason"]);

    // An environment of no such project is not answered for.
    let (status, body) = server.ask(server.environment_id + 1000, Some(reader)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.get("denied_by_host_policy").is_none(), "{body}");
}

#[tokio::test]
async fn a_server_without_the_denial_says_exec_is_not_refused() {
    let Some(server) = Server::start(LocalHostPolicy::unrestricted()).await else {
        return;
    };
    let reader = key_with(vec![Permission::EnvironmentsRead]);
    let (status, body) = server.ask(server.environment_id, Some(reader)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["denied_by_host_policy"], false);
    assert_eq!(body["reason"], serde_json::Value::Null);
}
