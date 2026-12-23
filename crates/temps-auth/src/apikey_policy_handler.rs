// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `/api-keys/policy`: how long API keys and project tokens may live, and
//! which live ones are outside that or were not used for a long time.

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Json},
    routing::get,
    Extension, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_config::credential_policy::CredentialPolicy;
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use tracing::{error, warn};
use utoipa::{OpenApi, ToSchema};

use crate::apikey_handler::{ApiKeyState, ListApiKeysQuery};
use crate::apikey_service::{CredentialKind, CredentialPolicyReport, ReportedCredential};
use crate::{permission_guard, RequireAuth};

/// The policy to store, replacing the one there is.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateCredentialPolicyRequest {
    /// The most days a new credential may live, 1 to 3650, or `null` for no
    /// limit. Setting it also requires an expiry.
    #[schema(minimum = 1, maximum = 3650)]
    pub max_lifetime_days: Option<u32>,
    /// Refuse a new credential that would never expire.
    pub require_expiry: bool,
    /// Point out credentials not used for this many days, 1 to 3650, or
    /// `null` for none.
    #[schema(minimum = 1, maximum = 3650)]
    pub unused_warning_days: Option<u32>,
    /// The policy this one was worked out from, as `GET /api-keys/policy`
    /// returned it. When other limits are stored by now, nothing is written
    /// and the answer is 409: a change made from an old read would undo
    /// someone else's. Leave it out to replace whatever is stored, which
    /// also repairs limits that cannot be read.
    #[serde(default)]
    pub replaces: Option<CredentialPolicy>,
}

#[derive(Debug, Clone, Serialize)]
struct CredentialPolicyUpdatedAudit {
    context: AuditContext,
    /// `None` when the stored one could not be read.
    before: Option<CredentialPolicy>,
    after: CredentialPolicy,
}

impl AuditOperation for CredentialPolicyUpdatedAudit {
    fn operation_type(&self) -> String {
        "CREDENTIAL_POLICY_UPDATED".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_credential_policy,
        update_credential_policy,
        get_credential_policy_report
    ),
    components(schemas(
        CredentialPolicy,
        UpdateCredentialPolicyRequest,
        CredentialPolicyReport,
        ReportedCredential,
        CredentialKind
    ))
)]
pub struct CredentialPolicyApiDoc;

pub fn configure_credential_policy_routes() -> Router<Arc<ApiKeyState>> {
    Router::new()
        .route(
            "/api-keys/policy",
            get(get_credential_policy).put(update_credential_policy),
        )
        .route("/api-keys/policy/report", get(get_credential_policy_report))
}

/// The limits a new API key or project token has to meet.
#[utoipa::path(
    tag = "API Keys",
    get,
    path = "/api-keys/policy",
    responses(
        (status = 200, description = "The stored policy; without one, the default that limits nothing", body = CredentialPolicy),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "The policy could not be read")
    ),
    security(("bearer_auth" = []))
)]
async fn get_credential_policy(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysRead);
    let policy = state
        .api_key_service
        .credential_policy()
        .await
        .map_err(|e| e.to_problem())?;
    Ok(Json(policy))
}

/// Set how long new API keys and project tokens may live.
///
/// It applies to the next credential that is created, extended or rotated.
/// Existing ones keep working; `GET /api-keys/policy/report` lists those
/// outside the policy.
#[utoipa::path(
    tag = "API Keys",
    put,
    path = "/api-keys/policy",
    request_body = UpdateCredentialPolicyRequest,
    responses(
        (status = 200, description = "The stored policy", body = CredentialPolicy),
        (status = 400, description = "A number of days outside 1 to 3650"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Only an instance administrator can change it"),
        (status = 409, description = "Other limits were stored since the ones in `replaces` were read; nothing was written"),
        (status = 500, description = "The policy could not be written")
    ),
    security(("bearer_auth" = []))
)]
async fn update_credential_policy(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateCredentialPolicyRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    require_instance_admin(&auth, "change the credential policy")?;
    let after = store_and_audit(
        state.api_key_service.clone(),
        state.audit_service.clone(),
        AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        CredentialPolicy {
            max_lifetime_days: request.max_lifetime_days,
            require_expiry: request.require_expiry,
            unused_warning_days: request.unused_warning_days,
        },
        request.replaces,
    )
    .await?;
    Ok(Json(after))
}

/// Store the policy and audit the change, on a task of their own.
///
/// Axum drops a handler's future when the client disconnects. Awaited in the
/// handler, a disconnect between the commit and the audit would leave a
/// change to a security policy with no record of who made it. On its own
/// task the two always run to the end; dropping the `JoinHandle` detaches the
/// task rather than cancelling it.
async fn store_and_audit(
    api_key_service: Arc<crate::apikey_service::ApiKeyService>,
    audit_service: Arc<dyn temps_core::AuditLogger>,
    context: AuditContext,
    policy: CredentialPolicy,
    replaces: Option<CredentialPolicy>,
) -> Result<CredentialPolicy, Problem> {
    let user_id = context.user_id;
    let task = tokio::spawn(async move {
        let (before, after) = api_key_service
            .replace_credential_policy(policy, replaces.as_ref())
            .await
            .map_err(|error| {
                // Logged here: once the client is gone, nobody else sees why.
                warn!(user_id, %error, "Failed to store the credential policy");
                error.to_problem()
            })?;
        if before.as_ref() != Some(&after) {
            let audit = CredentialPolicyUpdatedAudit {
                context,
                before,
                after: after.clone(),
            };
            if let Err(error) = audit_service.create_audit_log(&audit).await {
                error!(user_id, %error, "Failed to record the credential policy audit log");
            }
        }
        Ok(after)
    });
    match task.await {
        Ok(result) => result,
        Err(join_error) => {
            error!(user_id, %join_error, "The credential policy change did not complete");
            Err(
                temps_core::error_builder::ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .title("Credential Policy Change Did Not Complete")
                    .detail(format!(
                        "The credential policy change by user {user_id} did not complete: \
                         {join_error}. Read the policy to see what is stored, then retry."
                    ))
                    .build(),
            )
        }
    }
}

/// The live API keys and project tokens of the whole server that are outside
/// the policy or were not used for a long time. It never contains a secret.
#[utoipa::path(
    tag = "API Keys",
    get,
    path = "/api-keys/policy/report",
    params(
        ("page" = Option<u64>, Query, description = "Page number (default: 1)"),
        ("page_size" = Option<u64>, Query, description = "Items per page (default: 20, max: 100)")
    ),
    responses(
        (status = 200, description = "What the policy points out", body = CredentialPolicyReport),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Only an instance administrator sees every user's credentials"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn get_credential_policy_report(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ApiKeyState>>,
    Query(query): Query<ListApiKeysQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ApiKeysRead);
    require_instance_admin(&auth, "see every user's credentials")?;
    let page = temps_core::pagination::clamp_page(query.page);
    let page_size = query.page_size.unwrap_or(20).clamp(1, 100);
    let policy = state
        .api_key_service
        .credential_policy()
        .await
        .map_err(|e| e.to_problem())?;
    let report = state
        .api_key_service
        .credential_policy_report(&policy, page, page_size)
        .await
        .map_err(|e| e.to_problem())?;
    Ok(Json(report))
}

fn require_instance_admin(
    auth: &temps_authz::AuthContext,
    action: &'static str,
) -> Result<(), Problem> {
    if auth.is_instance_admin() {
        return Ok(());
    }
    Err(
        temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
            .type_("https://temps.sh/probs/instance-admin-required")
            .title("Instance Admin Required")
            .detail(format!("Only an instance admin can {action}"))
            .build(),
    )
}

#[cfg(test)]
mod tests;
