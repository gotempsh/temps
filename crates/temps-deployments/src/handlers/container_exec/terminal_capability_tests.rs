// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET .../terminal/capability`: what each caller is told before connecting.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use temps_auth::{AuthContext, Permission};
use temps_entities::TeamRole;
use temps_host_policy::LocalHostPolicy;

use tower::ServiceExt;

use super::availability_tests::key_with;
use super::terminal_capability::{ContainerTerminalBlocker, ContainerTerminalCapabilityResponse};
use super::terminal_tests::{closed_port, control_plane_denying_exec, ControlPlane, CONTAINER_ID};

/// Ask through the routes the server mounts. A refusal is its status and body.
async fn ask(
    server: &ControlPlane,
    container_id: &str,
    auth: impl Into<Option<AuthContext>>,
) -> Result<ContainerTerminalCapabilityResponse, (StatusCode, serde_json::Value)> {
    let mut request = Request::get(format!(
        "/projects/{}/environments/{}/containers/{container_id}/terminal/capability",
        server.project_id, server.environment_id
    ))
    .body(Body::empty())
    .expect("request");
    if let Some(auth) = auth.into() {
        request.extensions_mut().insert(auth);
    }
    let response = super::routes()
        .with_state(server.state.clone())
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    if status == StatusCode::OK {
        return Ok(serde_json::from_slice(&body).expect("a capability"));
    }
    let content_type = content_type.expect("a content type");
    assert_eq!(content_type, "application/problem+json", "{status}");
    Err((status, serde_json::from_slice(&body).expect("a problem")))
}

/// The status of a refusal, whose body must say what was refused.
fn refusal(
    answer: Result<ContainerTerminalCapabilityResponse, (StatusCode, serde_json::Value)>,
) -> StatusCode {
    let (status, problem) = answer.expect_err("a refusal");
    for field in ["title", "detail"] {
        let text = problem[field].as_str().unwrap_or_default();
        assert!(!text.is_empty(), "no {field}: {problem}");
    }
    assert!(problem.get("available").is_none(), "{problem}");
    status
}

fn operator() -> AuthContext {
    key_with(vec![
        Permission::EnvironmentsRead,
        Permission::ContainersExec,
    ])
}

#[tokio::test]
async fn an_operator_can_open_a_terminal_where_exec_is_on() {
    let Some(server) =
        ControlPlane::start(closed_port().await, LocalHostPolicy::unrestricted(), true).await
    else {
        return;
    };
    let answer = ask(&server, CONTAINER_ID, operator())
        .await
        .expect("answer");
    assert!(answer.available);
    assert_eq!(answer.blocker, None);
    assert_eq!(answer.reason, None);

    // Reading environments shows the blocker, and it is not the setting.
    let reader = key_with(vec![Permission::EnvironmentsRead]);
    let answer = ask(&server, CONTAINER_ID, reader).await.expect("answer");
    assert!(!answer.available);
    assert_eq!(
        answer.blocker,
        Some(ContainerTerminalBlocker::PermissionRequired)
    );
    assert_eq!(answer.setup_path, None);

    // Who may open the terminal may ask, without reading environments too.
    let exec_only = key_with(vec![Permission::ContainersExec]);
    let answer = ask(&server, CONTAINER_ID, exec_only).await.expect("answer");
    assert!(answer.available);
}

#[tokio::test]
async fn refusals_are_problem_details() {
    let Some(server) =
        ControlPlane::start(closed_port().await, LocalHostPolicy::unrestricted(), true).await
    else {
        return;
    };
    assert_eq!(
        refusal(ask(&server, CONTAINER_ID, None).await),
        StatusCode::UNAUTHORIZED
    );
    let stranger = key_with(vec![Permission::ProjectsRead]);
    assert_eq!(
        refusal(ask(&server, CONTAINER_ID, stranger).await),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        refusal(ask(&server, "missing", operator()).await),
        StatusCode::NOT_FOUND
    );
}

/// A shell where the Docker socket is mounted drives the host's engine, so the
/// permission to open terminals is not enough.
#[tokio::test]
async fn a_container_with_the_docker_socket_needs_an_instance_admin() {
    let Some(server) =
        ControlPlane::start(closed_port().await, LocalHostPolicy::unrestricted(), true).await
    else {
        return;
    };
    temps_entities::deployments::Entity::update_many()
        .col_expr(
            temps_entities::deployments::Column::DockerSocketMounted,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(temps_entities::deployments::Column::ProjectId.eq(server.project_id))
        .exec(server.state.db.as_ref())
        .await
        .expect("record the mount");

    let answer = ask(&server, CONTAINER_ID, operator())
        .await
        .expect("answer");
    assert!(!answer.available);
    assert_eq!(
        answer.blocker,
        Some(ContainerTerminalBlocker::InstanceAdminRequired)
    );
    assert_eq!(answer.setup_path, None);
    let reason = answer.reason.expect("a reason");
    assert!(reason.contains("instance admin"), "{reason}");

    let admin = crate::handlers::deployments::tests::create_test_auth_context();
    let answer = ask(&server, CONTAINER_ID, admin).await.expect("answer");
    assert!(answer.available, "{answer:?}");
}

#[tokio::test]
async fn an_environment_with_exec_off_links_to_the_setting() {
    let Some(server) =
        ControlPlane::start(closed_port().await, LocalHostPolicy::unrestricted(), false).await
    else {
        return;
    };
    let answer = ask(&server, CONTAINER_ID, operator())
        .await
        .expect("answer");
    assert!(!answer.available);
    assert_eq!(
        answer.blocker,
        Some(ContainerTerminalBlocker::DisabledForEnvironment)
    );
    assert_eq!(
        answer.setup_path,
        Some(
            "/projects/terminal-project/environments?env=production&view=settings#setting-environment-container-exec"
                .to_string()
        )
    );
}

/// Turning the setting on would change nothing, so it is not suggested.
#[tokio::test]
async fn a_host_policy_denial_is_reported_ahead_of_the_setting() {
    let Some(server) =
        ControlPlane::start(closed_port().await, control_plane_denying_exec(), false).await
    else {
        return;
    };
    let answer = ask(&server, CONTAINER_ID, operator())
        .await
        .expect("answer");
    assert_eq!(
        answer.blocker,
        Some(ContainerTerminalBlocker::DeniedByHostPolicy)
    );
    assert_eq!(answer.setup_path, None);
    let reason = answer.reason.expect("a reason");
    assert!(reason.contains("container_exec"), "{reason}");
}

/// The browser cannot read the worker's refusal of the WebSocket, so what the
/// worker advertised is told before connecting, naming the worker.
#[tokio::test]
async fn a_denial_the_worker_advertised_names_the_worker() {
    let Some(server) =
        ControlPlane::start(closed_port().await, LocalHostPolicy::unrestricted(), true).await
    else {
        return;
    };
    let advertise = |denied: &'static [&'static str]| {
        temps_entities::nodes::ActiveModel {
            id: Set(server.node_id),
            capacity: Set(serde_json::json!({ "host_policy": {
                "denied_capabilities": denied, "pinned_compose_checks": []
            } })),
            ..Default::default()
        }
        .update(server.state.db.as_ref())
    };

    advertise(&["container_exec"]).await.expect("advertise");
    let answer = ask(&server, CONTAINER_ID, operator())
        .await
        .expect("answer");
    assert!(!answer.available);
    assert_eq!(
        answer.blocker,
        Some(ContainerTerminalBlocker::DeniedByHostPolicy)
    );
    assert_eq!(answer.setup_path, None);
    let reason = answer.reason.expect("a reason");
    assert!(reason.contains("worker-row"), "{reason}");
    assert!(reason.contains("container_exec"), "{reason}");

    // Another denial does not concern terminals.
    advertise(&["self_update"]).await.expect("advertise");
    let answer = ask(&server, CONTAINER_ID, operator())
        .await
        .expect("answer");
    assert!(answer.available);
}

/// The tab says that it is the project role, not the instance one, that keeps
/// a member out, since somebody else can change it.
#[tokio::test]
async fn a_project_role_without_exec_is_named_as_what_blocks_the_terminal() {
    let Some(server) =
        ControlPlane::start(closed_port().await, LocalHostPolicy::unrestricted(), true).await
    else {
        return;
    };

    for role in [TeamRole::Viewer, TeamRole::Deployer] {
        server.set_role(Some(Ok(role)));
        let answer = ask(&server, CONTAINER_ID, operator())
            .await
            .expect("answer");
        assert!(!answer.available, "{role:?}");
        assert_eq!(
            answer.blocker,
            Some(ContainerTerminalBlocker::PermissionRequired),
            "{role:?}"
        );
        assert_eq!(answer.setup_path, None);
        let reason = answer.reason.expect("a reason");
        assert!(reason.contains("role on this project"), "{reason}");

        // A key that cannot read environments learns nothing about them.
        let exec_only = key_with(vec![Permission::ContainersExec]);
        assert_eq!(
            refusal(ask(&server, CONTAINER_ID, exec_only).await),
            StatusCode::FORBIDDEN,
            "{role:?}"
        );

        // Team roles do not narrow an instance admin.
        let admin = crate::handlers::deployments::tests::create_test_auth_context();
        let answer = ask(&server, CONTAINER_ID, admin).await.expect("answer");
        assert!(answer.available, "{role:?}: {answer:?}");
    }

    for role in [TeamRole::Admin, TeamRole::Owner] {
        server.set_role(Some(Ok(role)));
        let answer = ask(&server, CONTAINER_ID, operator())
            .await
            .expect("answer");
        assert!(answer.available, "{role:?}: {answer:?}");

        // A project role gives nobody what their key or instance role lacks.
        let reader = key_with(vec![Permission::EnvironmentsRead]);
        let answer = ask(&server, CONTAINER_ID, reader).await.expect("answer");
        assert!(!answer.available, "{role:?}");
        let reason = answer.reason.expect("a reason");
        assert!(reason.contains("instance admin"), "{reason}");
    }

    // Not knowing the role is a failure, not an answer about it.
    server.set_role(Some(Err(())));
    assert_eq!(
        refusal(ask(&server, CONTAINER_ID, operator()).await),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}
