// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `POST /agent/services/operation`: run one managed-service operation in its
//! container (ADR-135 §5).
//!
//! The control plane names an operation; this agent validates its parameters
//! and builds the command itself, so what runs is always a command this
//! binary ships. That is why the route is not behind the `container_exec` gate
//! as a whole. While this worker's host policy denies `container_exec`, the
//! container must also be one this node recognizes as a managed service from
//! its own Docker: the labels never decide what may run, only where.

use super::*;
use crate::host_policy_gate::{refusal, HostPolicyGate};
use bollard::models::ContainerInspectResponse;
use temps_sandbox_providers::docker::SANDBOX_CONTAINER_LABEL;
use temps_service_protocol::{ServiceOperation, ServiceOperationRefusal, SERVICE_OPERATION_PATH};

/// [`temps_service_protocol::ServiceOperationRequest`] before its operation is
/// read, so one this agent does not know gets an answer that says so.
#[derive(serde::Deserialize)]
pub struct ReceivedOperation {
    container_name: String,
    operation: serde_json::Value,
}

/// Run a managed-service operation in its container.
#[utoipa::path(
    tag = "Services",
    post,
    path = "/agent/services/operation",
    request_body = temps_service_protocol::ServiceOperationRequest,
    responses(
        (status = 200, description = "The operation's command ran; its exit code and output", body = AgentResponse<ServiceExecResponse>),
        (status = 400, description = "A parameter was refused; nothing ran"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "This worker's host policy denies commands in containers, and the container is not one it recognizes as a managed service; nothing ran"),
        (status = 404, description = "Service container not found"),
        (status = 409, description = "Container identity changed before exec start"),
        (status = 429, description = "Exec or capture capacity exhausted; nothing ran"),
        (status = 501, description = "This agent does not know the operation; nothing ran"),
        (status = 504, description = "Exec deadline exceeded"),
        (status = 500, description = "Exec failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn service_operation(
    State(state): State<Arc<AgentState>>,
    Extension(limits): Extension<Arc<AgentResourceLimits>>,
    Extension(exec_gate): Extension<HostPolicyGate>,
    Json(request): Json<ReceivedOperation>,
) -> axum::response::Response {
    let ReceivedOperation {
        container_name,
        operation,
    } = request;
    let built = ServiceOperation::from_wire(operation).and_then(|operation| {
        let command = state
            .service_runtime
            .service_operation_command(&operation)?;
        Ok((operation, command))
    });
    let (operation, built) = match built {
        Ok(built) => built,
        Err(refused) => {
            let status = match refused {
                ServiceOperationRefusal::Unsupported
                | ServiceOperationRefusal::Malformed { .. } => StatusCode::NOT_IMPLEMENTED,
                ServiceOperationRefusal::InvalidParameter { .. } => StatusCode::BAD_REQUEST,
            };
            tracing::warn!(container = %container_name, reason = %refused, "Refused a managed-service operation");
            return error_response(status, refused.to_string()).into_response();
        }
    };
    tracing::info!(
        container = %container_name,
        operation = operation.name(),
        "Running a managed-service operation in its container"
    );

    let Some(docker) = state.docker.as_ref() else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Docker client not available".to_string(),
        )
        .into_response();
    };
    let container_id = match resolve_service_container(docker, &container_name).await {
        Ok(container_id) => container_id,
        Err(response) => return response,
    };
    if let Err(denied) = exec_gate.check() {
        // The resolved ID, which the command then runs in: a container
        // recreated under the same name in between is not the one checked.
        let container = match docker
            .inspect_container(&container_id, None::<InspectContainerOptions>)
            .await
        {
            Ok(container) => container,
            Err(error) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to inspect service container '{container_name}': {error}"),
                )
                .into_response();
            }
        };
        if let Err(reason) = recognized_managed_service(&container) {
            tracing::warn!(
                container = %container_name,
                operation = operation.name(),
                reason,
                "This worker's host policy denies commands in containers, and this one is not \
                 recognized as a managed service"
            );
            return refusal(&denied, SERVICE_OPERATION_PATH);
        }
    }

    run_in_service_container(
        docker,
        &limits,
        container_id,
        ServiceExecRequest {
            container_name,
            command: built.command,
            environment: built.environment.into_iter().collect(),
            user: built.user.map(str::to_string),
            detach: false,
        },
    )
    .await
}

/// Whether this node's Docker says `container` is a managed service's: it
/// carries the labels this agent gives one, naming that very container, and
/// nothing that marks it as another workload. `Err` says what is wrong.
///
/// The control plane asked for the container's labels when it was created,
/// so they prove no permission. They keep a service's maintenance commands,
/// the only ones there are, out of the containers of applications, Compose
/// stacks and sandboxes.
fn recognized_managed_service(container: &ContainerInspectResponse) -> Result<(), &'static str> {
    /// Labels only another kind of workload has. Docker Compose sets its own
    /// on every container it creates.
    const OTHER_WORKLOADS: [&str; 4] = [
        "com.docker.compose.project",
        "sh.temps.project_id",
        "sh.temps.deploy_id",
        SANDBOX_CONTAINER_LABEL,
    ];
    let labels = container
        .config
        .as_ref()
        .and_then(|config| config.labels.as_ref());
    if labels.is_some_and(|labels| OTHER_WORKLOADS.iter().any(|key| labels.contains_key(*key))) {
        return Err("it belongs to an application, a Compose stack or a sandbox");
    }
    let name = container
        .name
        .as_deref()
        .unwrap_or_default()
        .trim_start_matches('/');
    if name.is_empty() || !created_as_managed_service(container, name) {
        return Err("it does not carry this agent's managed-service labels");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
