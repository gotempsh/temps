// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET .../terminal/capability`: what each caller is told before connecting.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use sea_orm::{ActiveModelTrait, Set};
use temps_auth::{AuthContext, Permission, RequireAuth};
use temps_host_policy::LocalHostPolicy;

use super::availability_tests::key_with;
use super::terminal_capability::{
    get_container_terminal_capability, ContainerTerminalBlocker,
    ContainerTerminalCapabilityResponse,
};
use super::terminal_tests::{closed_port, control_plane_denying_exec, ControlPlane, CONTAINER_ID};

async fn ask(
    server: &ControlPlane,
    container_id: &str,
    auth: AuthContext,
) -> Result<ContainerTerminalCapabilityResponse, StatusCode> {
    get_container_terminal_capability(
        State(server.state.clone()),
        Path((
            server.project_id,
            server.environment_id,
            container_id.to_string(),
        )),
        RequireAuth(auth),
    )
    .await
    .map(|answer| answer.0)
    .map_err(|problem| problem.into_response().status())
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

    let stranger = key_with(vec![Permission::ProjectsRead]);
    assert_eq!(
        ask(&server, CONTAINER_ID, stranger).await.err(),
        Some(StatusCode::FORBIDDEN)
    );
    assert_eq!(
        ask(&server, "missing", operator()).await.err(),
        Some(StatusCode::NOT_FOUND)
    );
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
        Some(format!(
            "/projects/terminal-project/environments?environment={}&view=settings#setting-environment-container-exec",
            server.environment_id
        ))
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
