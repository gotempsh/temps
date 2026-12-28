// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `POST /settings/encryption-key/keep`: an administrator decides that this
//! server's encryption key stays although it does not open every stored secret.
//! `temps encryption-key keep` does the same on the server itself.

use std::sync::Arc;

use axum::{
    extract::State, http::StatusCode, response::IntoResponse, routing::post, Extension, Json,
    Router,
};
use serde::{Deserialize, Serialize};
use temps_auth::{permission_guard, AuthContext, RequireAuth};
use temps_config::data_keys::keep::{KeepKeyError, KeptKey};
use temps_config::data_keys::DataKeys;
use temps_config::{ConfigService, InstallationKeyStatus};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, AuditOperation, RequestMetadata, SensitiveAction};
use tracing::{error, info};
use utoipa::ToSchema;

use super::EncryptionKeyResponse;

pub const ENCRYPTION_KEY_KEPT: &str = "ENCRYPTION_KEY_KEPT";

pub struct KeepEncryptionKeyState {
    pub config_service: Arc<ConfigService>,
    pub encryption_service: Arc<temps_core::EncryptionService>,
    pub data_keys: Arc<DataKeys>,
    pub sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    /// The audit writer itself: the entry is part of the decision.
    pub audit_service: Arc<temps_audit::AuditService>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct KeepEncryptionKeyRequest {
    /// The fingerprint of the key that was shown (`key`). Another one means that
    /// the server's key changed since.
    #[schema(example = "local:0123456789abcdef")]
    pub key: String,
}

#[derive(Debug, Clone, Serialize)]
struct EncryptionKeyKeptAudit {
    #[serde(skip)]
    context: AuditContext,
    key: String,
    secrets_opened: i32,
    secrets_tried: i32,
    unopened: Vec<String>,
    not_judged: Vec<String>,
}

impl AuditOperation for EncryptionKeyKeptAudit {
    fn operation_type(&self) -> String {
        ENCRYPTION_KEY_KEPT.to_string()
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

pub fn configure_keep_encryption_key_routes() -> Router<Arc<KeepEncryptionKeyState>> {
    Router::new().route("/settings/encryption-key/keep", post(keep_encryption_key))
}

/// It is about every secret of the server, so it is for who runs it.
fn require_instance_admin(auth: &AuthContext) -> Result<(), Problem> {
    if auth.is_instance_admin() {
        return Ok(());
    }
    Err(ErrorBuilder::new(StatusCode::FORBIDDEN)
        .type_("https://temps.sh/probs/instance-admin-required")
        .title("Instance Administrator Required")
        .detail("Only an instance administrator can keep an encryption key that does not fit")
        .build())
}

fn problem(error: KeepKeyError) -> Problem {
    let refused = |title: &str| {
        ErrorBuilder::new(StatusCode::CONFLICT)
            .type_("https://temps.sh/probs/encryption-key-not-kept")
            .title(title)
            .detail(error.to_string())
            .build()
    };
    match &error {
        KeepKeyError::AnotherKeySeen { .. } => refused("Encryption Key Changed"),
        KeepKeyError::OnRecord { .. } => refused("Encryption Key On Record"),
        KeepKeyError::NotInDoubt { .. } => refused("Encryption Key Not In Doubt"),
        KeepKeyError::DataKeysDoNotOpen { .. } => refused("Data Keys Do Not Open"),
        KeepKeyError::Audit(_) | KeepKeyError::DataKey(_) => {
            error!(%error, "Failed to keep the encryption key");
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .type_("https://temps.sh/probs/encryption-key-not-kept")
                .title("Encryption Key Not Kept")
                .detail("Nothing was changed. The server's log has the reason")
                .build()
        }
    }
}

/// Keep this server's encryption key although it does not fit.
///
/// For when the original key is lost. The key goes on record as the one of this
/// installation, and the server saves secrets again. No stored value changes:
/// what the key does not open has to be entered again. A server with another key
/// file does not start any more. It never replaces a key that is on record.
///
/// Only for an instance administrator who is signed in to the console and
/// confirmed a second factor a moment ago. The audit entry is part of the
/// decision: without one, nothing changes.
#[utoipa::path(
    tag = "Settings",
    post,
    path = "/settings/encryption-key/keep",
    request_body = KeepEncryptionKeyRequest,
    responses(
        (status = 200, description = "The key is on record", body = EncryptionKeyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an instance administrator, or an API key or token instead of a person"),
        (status = 409, description = "The server runs with another key than the one named, a key is on record already, or this one is not in doubt; nothing was changed"),
        (status = 428, description = "A recent second factor is needed"),
        (status = 500, description = "The key could not be recorded; nothing was changed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn keep_encryption_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<KeepEncryptionKeyState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<KeepEncryptionKeyRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    require_instance_admin(&auth)?;
    temps_auth::require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::KeepEncryptionKey,
    )
    .await?;
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    let origin = state
        .audit_service
        .resolve_origin(ENCRYPTION_KEY_KEPT, context.ip_address.clone())
        .await;
    let audit_service = state.audit_service.clone();
    let recorded = state
        .data_keys
        .keep_key(&request.key, move |kept, transaction| {
            Box::pin(async move {
                let KeptKey {
                    key_ref,
                    secrets_opened,
                    secrets_tried,
                    unopened,
                    not_judged,
                } = kept;
                let audit = EncryptionKeyKeptAudit {
                    context,
                    key: key_ref,
                    secrets_opened,
                    secrets_tried,
                    unopened,
                    not_judged,
                };
                audit_service
                    .insert_audit_log(origin, &audit, transaction)
                    .await
            })
        })
        .await
        .map_err(problem)?;
    state.audit_service.publish(recorded);
    info!(user_id = auth.user_id(), "The encryption key was kept");
    // It is decided, so nothing that can fail may follow.
    Ok(Json(EncryptionKeyResponse::new(
        InstallationKeyStatus::Confirmed,
        super::source(&state.config_service),
        &state.encryption_service,
        None,
    )))
}

#[cfg(test)]
mod tests;
