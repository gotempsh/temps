// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Recording who changed a git provider or a connection to one. The change is
//! already made when it is recorded, so a failed record is logged and the
//! request still succeeds.

use super::audit::{
    audited_base_url, AuditContext, GitConnectionChangedAudit, GitProviderChangedAudit,
};
use super::types::GitAppState;
use crate::services::git_provider::AuthMethod;
use temps_core::RequestMetadata;
use temps_entities::{git_provider_connections, git_providers};

pub(super) fn audit_context(user_id: i32, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id,
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

/// The context of an OAuth callback. The provider redirects the browser here
/// without a session, so the actor is the user the server-issued state was
/// created for.
pub(super) fn callback_context(user_id: i32, metadata: Option<&RequestMetadata>) -> AuditContext {
    match metadata {
        Some(metadata) => audit_context(user_id, metadata),
        None => AuditContext {
            user_id,
            ip_address: None,
            user_agent: String::new(),
        },
    }
}

/// The secrets a provider was created with, by field name.
pub(super) fn credential_fields(auth: &AuthMethod, has_webhook_secret: bool) -> Vec<&'static str> {
    let mut fields = match auth {
        AuthMethod::GitHubApp { .. } => vec!["client_secret", "private_key", "webhook_secret"],
        AuthMethod::GitLabApp { .. } => vec!["app_secret"],
        AuthMethod::OAuth { .. } => vec!["client_secret"],
        AuthMethod::PersonalAccessToken { .. } => vec!["token"],
        AuthMethod::BasicAuth { .. } => vec!["password"],
        AuthMethod::SSHKey { .. } => vec!["private_key"],
    };
    if has_webhook_secret && !fields.contains(&"webhook_secret") {
        fields.push("webhook_secret");
    }
    fields
}

/// The tokens a connection holds, by field name.
pub(super) fn stored_tokens(connection: &git_provider_connections::Model) -> Vec<&'static str> {
    [
        ("access_token", connection.access_token.is_some()),
        ("refresh_token", connection.refresh_token.is_some()),
    ]
    .into_iter()
    .filter_map(|(field, stored)| stored.then_some(field))
    .collect()
}

pub(super) async fn record_provider_change(
    state: &GitAppState,
    context: AuditContext,
    action: &'static str,
    provider: &git_providers::Model,
    deleted_connections: &[git_provider_connections::Model],
) {
    let audit = GitProviderChangedAudit {
        action,
        context,
        provider_id: provider.id,
        provider_name: provider.name.clone(),
        provider_type: provider.provider_type.clone(),
        auth_method: provider.auth_method.clone(),
        base_url: audited_base_url(provider.base_url.as_deref()),
        deleted_connection_ids: deleted_connections
            .iter()
            .map(|connection| connection.id)
            .collect(),
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        tracing::error!(
            provider_id = provider.id,
            action,
            %error,
            "Failed to create audit log for a git provider"
        );
    }
}

pub(super) async fn record_connection_change(
    state: &GitAppState,
    context: AuditContext,
    action: &'static str,
    connection: &git_provider_connections::Model,
    credentials_set: Vec<&'static str>,
) {
    let audit = GitConnectionChangedAudit {
        action,
        context,
        connection_id: connection.id,
        provider_id: connection.provider_id,
        account_name: connection.account_name.clone(),
        account_type: connection.account_type.clone(),
        credentials_set,
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        tracing::error!(
            connection_id = connection.id,
            action,
            %error,
            "Failed to create audit log for a git connection"
        );
    }
}
