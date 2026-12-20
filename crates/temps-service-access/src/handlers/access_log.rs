// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The vault access log (ADR-130 §4): admin-only, like the rest of vault
//! management.

use super::AccessAppState;
use crate::access_log::{AccessLogError, VaultAccessEventList, VaultAccessEventQuery};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use std::sync::Arc;
use temps_authz::{deny_deployment_token, permission_guard, RequireAuth};
use temps_core::problemdetails::{self, Problem};

#[utoipa::path(
    get,
    path = "/vault-access-events",
    tag = "Vault",
    operation_id = "list_vault_access_events",
    summary = "List requests sandboxes made with vault credentials",
    description = "Every request a sandbox on this control plane made through the credential \
        proxy, newest first: what it asked for, whether it was brokered or refused, and what the \
        upstream answered. Headers, bodies, query strings and credentials are never recorded. \
        Requests from sandboxes on worker nodes are not logged yet. Kept for 30 days.",
    params(VaultAccessEventQuery),
    responses(
        (status = 200, description = "Access events, newest first", body = VaultAccessEventList),
        (status = 400, description = "Invalid filter"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Requires an instance administrator"),
        (status = 500, description = "Storage failure")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_vault_access_events(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AccessAppState>>,
    Query(query): Query<VaultAccessEventQuery>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, ProjectsRead);
    if !auth.is_admin() {
        return Err(temps_core::error_builder::forbidden()
            .detail("The vault access log requires an instance administrator")
            .build());
    }
    let response = state.access_log.list(query).await?;
    Ok((StatusCode::OK, Json(response)))
}

impl From<AccessLogError> for Problem {
    fn from(error: AccessLogError) -> Self {
        let (status, title) = match &error {
            AccessLogError::InvalidFilter { .. } => {
                (StatusCode::BAD_REQUEST, "Invalid access log filter")
            }
            AccessLogError::List { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Vault access log could not be read",
            ),
            AccessLogError::ResolveGrants { .. }
            | AccessLogError::SandboxLinks { .. }
            | AccessLogError::Insert { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Vault access log could not be written",
            ),
        };
        // Display names the operation and filter, never the driver's text.
        if status.is_server_error() {
            tracing::error!(error = %error, "Vault access log request failed");
        }
        problemdetails::new(status)
            .with_title(title)
            .with_detail(error.to_string())
    }
}
