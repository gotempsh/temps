// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Temps API a workspace attached to a project reaches: the
//! `TEMPS_API_URL` and `TEMPS_API_TOKEN` every deployed container of the
//! project gets, so an app uses the AI gateway and the project's other
//! token-scoped APIs while it is built, not only once it is published.
//!
//! - The token is the workspace's own deployment token, scoped to the
//!   project and the environment its runtime variables come from, with the
//!   permissions of a deployed container's token when the workspace's
//!   creator could grant them, else the part of them the creator could. It
//!   is revoked when the workspace's row is marked destroyed (a database
//!   trigger; none is minted once it is), and its AI-gateway usage is
//!   attributed to the project and to its token id.
//! - The URL is the one a deployed container gets, except where the sandbox
//!   backend gives its sandboxes a route of their own: a Docker sandbox's
//!   only way out is its egress proxy, which relays the API. The backend is
//!   the one the provider places the sandbox on, not only the one asked for.
//! - Both are part of the container's environment, fixed when it is created,
//!   so every process in it (an `exec`, a terminal, the app's dev server)
//!   sees them. A workspace created before this existed has neither; one
//!   created again gets both.
//! - Nothing here fails a create: a variable that cannot be resolved is
//!   left out, as a deployment does, and a `temps_api_unavailable` event on
//!   the sandbox's timeline says why. The token never appears in an event,
//!   a log line or a response.

use super::*;

/// The variables, named as a deployed container's.
pub(super) const TEMPS_API_URL_VAR: &str = "TEMPS_API_URL";
pub(super) const TEMPS_API_TOKEN_VAR: &str = "TEMPS_API_TOKEN";

/// Timeline events of the token's issuance.
pub(super) const TEMPS_API_ISSUED_EVENT: &str = "temps_api_token_issued";
pub(super) const TEMPS_API_UNAVAILABLE_EVENT: &str = "temps_api_unavailable";

/// What a create needs to know to give a sandbox the Temps API.
pub(super) struct TempsApiRequest<'a> {
    pub row: &'a sandboxes::Model,
    pub user_id: i32,
    pub lifecycle: SandboxLifecycle,
    /// The token's permissions; empty mints none (the HTTP handler decides
    /// from what the caller could grant).
    pub token_permissions: &'a [String],
    /// What the sandbox is created with: its node, and the backend the
    /// provider will place it on, decide the route to the API.
    pub config: &'a SandboxCreateConfig,
}

impl SandboxService {
    /// Wires what mints a workspace's `TEMPS_API_TOKEN`. Set once.
    pub fn set_api_tokens(&self, issuer: Arc<dyn temps_core::SandboxApiTokenIssuer>) {
        let _ = self.api_tokens.set(issuer);
    }

    /// The environment a sandbox attached to `project_id` takes its runtime
    /// variables from: the project's production environment, else its
    /// oldest. `None` when the project has none.
    pub(super) async fn attached_environment(
        &self,
        project_id: i32,
    ) -> Result<Option<environments::Model>, SandboxError> {
        let environments = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .order_by_asc(environments::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;
        let production = environments
            .iter()
            .position(|environment| environment.name.eq_ignore_ascii_case("production"));
        Ok(match production {
            Some(index) => environments.into_iter().nth(index),
            None => environments.into_iter().next(),
        })
    }

    /// `TEMPS_API_URL` and `TEMPS_API_TOKEN` for the sandbox being created,
    /// or nothing when it is not a workspace attached to a project. See the
    /// module docs for what is left out when, and why.
    pub(super) async fn temps_api_environment(
        &self,
        request: TempsApiRequest<'_>,
    ) -> HashMap<String, String> {
        let row = request.row;
        let mut variables = HashMap::new();
        let Some(project_id) = row.project_id else {
            return variables;
        };
        if request.lifecycle != SandboxLifecycle::Workspace {
            return variables;
        }

        let api_url = match self.registry.provider().temps_api_url(request.config) {
            Some(url) => url,
            None => match self.platform_config.workload_api_base_url().await {
                Ok(base_url) => format!("{base_url}/api"),
                Err(error) => {
                    self.temps_api_unavailable(
                        row,
                        project_id,
                        &format!("the Temps API address could not be read: {error}"),
                    )
                    .await;
                    return variables;
                }
            },
        };
        variables.insert(TEMPS_API_URL_VAR.to_string(), api_url.clone());

        if request.token_permissions.is_empty() {
            self.temps_api_unavailable(
                row,
                project_id,
                "the caller that created the sandbox may not create deployment tokens \
                 (permission deployment_tokens:create), so no TEMPS_API_TOKEN was minted",
            )
            .await;
            return variables;
        }
        let Some(issuer) = self.api_tokens.get() else {
            self.temps_api_unavailable(
                row,
                project_id,
                "no deployment token issuer is registered on this server, so no \
                 TEMPS_API_TOKEN was minted",
            )
            .await;
            return variables;
        };
        let environment_id = match self.attached_environment(project_id).await {
            Ok(environment) => environment.map(|environment| environment.id),
            Err(error) => {
                self.temps_api_unavailable(
                    row,
                    project_id,
                    &format!("the project's environments could not be read: {error}"),
                )
                .await;
                return variables;
            }
        };
        let scope = temps_core::SandboxApiTokenScope {
            sandbox_id: row.id,
            sandbox_public_id: row.public_id.clone(),
            project_id,
            environment_id,
            created_by: Some(request.user_id),
            permissions: request.token_permissions.to_vec(),
        };
        match issuer.issue_for_sandbox(&scope).await {
            Ok(issued) => {
                tracing::info!(
                    sandbox_id = %row.public_id,
                    project_id,
                    environment_id = ?environment_id,
                    token_id = issued.token_id,
                    "minted the workspace's Temps API token"
                );
                self.record_event(
                    row.id,
                    TEMPS_API_ISSUED_EVENT,
                    Some(serde_json::json!({
                        "project_id": project_id,
                        "environment_id": environment_id,
                        "token_id": issued.token_id,
                        "api_url": api_url,
                    })),
                )
                .await;
                variables.insert(TEMPS_API_TOKEN_VAR.to_string(), issued.token);
            }
            Err(error) => {
                self.temps_api_unavailable(row, project_id, &error.to_string())
                    .await;
            }
        }
        variables
    }

    async fn temps_api_unavailable(&self, row: &sandboxes::Model, project_id: i32, reason: &str) {
        tracing::warn!(
            sandbox_id = %row.public_id,
            project_id,
            "workspace created without its full Temps API access: {reason}"
        );
        self.record_event(
            row.id,
            TEMPS_API_UNAVAILABLE_EVENT,
            Some(serde_json::json!({
                "project_id": project_id,
                "reason": reason,
            })),
        )
        .await;
    }
}

#[cfg(test)]
mod tests;
