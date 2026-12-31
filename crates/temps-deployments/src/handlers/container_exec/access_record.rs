// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Filling in the audit record of a command or terminal in a container.

use axum::http::StatusCode;
use temps_auth::context::AuthSource;
use temps_auth::AuthContext;
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, AuditLogger, RequestMetadata};
use tracing::error;

use crate::handlers::audit::{ContainerAccessAudit, ContainerAccessKind, ContainerAccessOutcome};

/// How much of an id that matched no container is kept. A Docker id has 64
/// characters; the path a caller sends can be far longer.
const MAX_REQUESTED_ID_CHARS: usize = 64;

impl ContainerAccessAudit {
    /// The record of a request that has not been decided yet.
    pub(super) fn requested(
        kind: ContainerAccessKind,
        auth: &AuthContext,
        metadata: &RequestMetadata,
        project_id: i32,
        environment_id: i32,
        container_id: &str,
    ) -> Self {
        let (auth_source, credential_id) = match &auth.source {
            AuthSource::Session { .. } => ("session", None),
            AuthSource::CliToken { .. } => ("cli_token", None),
            AuthSource::ApiKey { key_id, .. } => ("api_key", Some(*key_id)),
            AuthSource::DeploymentToken { token_id, .. } => ("deployment_token", Some(*token_id)),
        };
        Self {
            kind,
            context: AuditContext {
                user_id: auth.user_id(),
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            auth_source,
            credential_id,
            project_id,
            environment_id,
            container_id: container_id.chars().take(MAX_REQUESTED_ID_CHARS).collect(),
            deployment_id: None,
            node_id: None,
            outcome: ContainerAccessOutcome::Failed,
            reached_container: false,
            reason: None,
            exit_code: None,
        }
    }

    /// Name the container the request was found to be about.
    pub(super) fn found(&mut self, container: &temps_entities::deployment_containers::Model) {
        self.container_id = container.container_id.clone();
        self.deployment_id = Some(container.deployment_id);
        self.node_id = container.node_id;
    }

    /// Write down how the request ended: with `problem`, or as it was asked.
    /// A record that cannot be written is logged and changes nothing for the
    /// caller.
    pub(super) async fn write(mut self, logger: &dyn AuditLogger, problem: Option<&Problem>) {
        self.outcome = match problem {
            None => ContainerAccessOutcome::Allowed,
            // Once the runtime has the request, only a 403 says that nothing
            // ran: the node's own host policy refused it.
            Some(problem) if self.reached_container => match problem.status_code {
                StatusCode::FORBIDDEN => ContainerAccessOutcome::Refused,
                _ => ContainerAccessOutcome::Failed,
            },
            Some(problem) if problem.status_code.is_client_error() => {
                ContainerAccessOutcome::Refused
            }
            Some(_) => ContainerAccessOutcome::Failed,
        };
        self.reason = problem.map(|problem| {
            problem
                .body
                .get("title")
                .and_then(|title| title.as_str())
                .unwrap_or_else(|| {
                    problem
                        .status_code
                        .canonical_reason()
                        .unwrap_or("Unknown error")
                })
                .to_string()
        });
        if let Err(error) = logger.create_audit_log(&self).await {
            error!(
                kind = ?self.kind,
                user_id = self.context.user_id,
                project_id = self.project_id,
                environment_id = self.environment_id,
                container_id = %self.container_id,
                node_id = ?self.node_id,
                outcome = ?self.outcome,
                %error,
                "Failed to write the audit record of a container command or terminal"
            );
        }
    }
}
