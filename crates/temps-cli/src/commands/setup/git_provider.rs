// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The GitHub provider and account connection `temps setup` stores for the
//! administrator, each with its audit record.

use rand::RngExt;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QuerySelect, Set, TransactionTrait,
};
use temps_core::EncryptionService;
use temps_entities::{git_provider_connections, git_providers};
use tracing::debug;

use crate::host_audit::{self, operations as audit};

fn git_connection_audit(
    change: audit::GitConnectionChange,
    connection: &git_provider_connections::Model,
    owner_user_id: i32,
) -> audit::GitConnectionAudit {
    audit::GitConnectionAudit {
        actor: audit::SETUP,
        change,
        connection_id: connection.id,
        provider_id: connection.provider_id,
        account_name: connection.account_name.clone(),
        owner_user_id,
    }
}

/// Store the GitHub token as a provider and the account it belongs to as the
/// administrator's connection. A rerun keeps both, except that the connection
/// moves to `admin_user_id`.
pub(super) async fn create_git_provider(
    conn: &sea_orm::DatabaseConnection,
    encryption_service: &EncryptionService,
    token: &str,
    github_username: &str,
    admin_user_id: i32,
) -> anyhow::Result<git_provider_connections::Model> {
    // Check if GitHub provider already exists
    let existing = git_providers::Entity::find()
        .filter(git_providers::Column::ProviderType.eq("github"))
        .filter(git_providers::Column::AuthMethod.eq("pat"))
        .one(conn)
        .await?;

    let provider = if let Some(provider) = existing {
        debug!("GitHub provider already exists");
        provider
    } else {
        // Encrypt the token in auth_config
        let auth_config = temps_git::services::provider_secrets::seal(
            encryption_service,
            &serde_json::json!({ "token": token }),
        )
        .map_err(|e| anyhow::anyhow!("Failed to encrypt token: {}", e))?;

        // Generate webhook secret
        let mut webhook_secret_bytes = [0u8; 32];
        rand::rng().fill(&mut webhook_secret_bytes);
        let webhook_secret = hex::encode(webhook_secret_bytes);

        // Create provider
        let new_provider = git_providers::ActiveModel {
            name: Set("GitHub".to_string()),
            provider_type: Set("github".to_string()),
            base_url: Set(Some("https://github.com".to_string())),
            api_url: Set(Some("https://api.github.com".to_string())),
            auth_method: Set("pat".to_string()),
            auth_config: Set(auth_config),
            webhook_secret: Set(Some(
                encryption_service
                    .encrypt_string(&webhook_secret)
                    .map_err(|e| anyhow::anyhow!("Failed to encrypt the webhook secret: {}", e))?,
            )),
            is_active: Set(true),
            is_default: Set(true),
            ..Default::default()
        };

        let txn = conn.begin().await?;
        let provider = new_provider.insert(&txn).await?;
        let audited = host_audit::insert(
            &txn,
            &audit::GitProviderCreatedAudit {
                actor: audit::SETUP,
                provider_id: provider.id,
                provider_name: provider.name.clone(),
                provider_type: provider.provider_type.clone(),
                auth_method: provider.auth_method.clone(),
            },
        )
        .await;
        txn.commit().await?;
        audited.report();
        debug!("Created GitHub provider with PAT authentication");
        provider
    };

    // Check if connection for this username already exists. Locked, so that of
    // two setups at once only the one that changes the owner records it.
    let txn = conn.begin().await?;
    let existing_connection = git_provider_connections::Entity::find()
        .filter(git_provider_connections::Column::ProviderId.eq(provider.id))
        .filter(git_provider_connections::Column::AccountName.eq(github_username))
        .lock_exclusive()
        .one(&txn)
        .await?;

    let connection = if let Some(connection) = existing_connection {
        if connection.user_id != Some(admin_user_id) {
            let mut active: git_provider_connections::ActiveModel = connection.into();
            active.user_id = Set(Some(admin_user_id));
            let connection = active.update(&txn).await?;
            let audited = host_audit::insert(
                &txn,
                &git_connection_audit(
                    audit::GitConnectionChange::OwnerChanged,
                    &connection,
                    admin_user_id,
                ),
            )
            .await;
            txn.commit().await?;
            audited.report();
            debug!(
                "Assigned existing GitHub connection for '{}' to admin user {}",
                github_username, admin_user_id
            );
            connection
        } else {
            txn.commit().await?;
            debug!("GitHub connection for '{}' already exists", github_username);
            connection
        }
    } else {
        // Encrypt the PAT token for the connection
        let encrypted_token = encryption_service
            .encrypt_string(token)
            .map_err(|e| anyhow::anyhow!("Failed to encrypt token for connection: {}", e))?;

        // Create connection
        let new_connection = git_provider_connections::ActiveModel {
            provider_id: Set(provider.id),
            user_id: Set(Some(admin_user_id)),
            account_name: Set(github_username.to_string()),
            account_type: Set("User".to_string()),
            access_token: Set(Some(encrypted_token)),
            refresh_token: Set(None),
            token_expires_at: Set(None),
            refresh_token_expires_at: Set(None),
            installation_id: Set(None),
            metadata: Set(None),
            is_active: Set(true),
            is_expired: Set(false),
            syncing: Set(false),
            last_synced_at: Set(None),
            ..Default::default()
        };

        let connection = new_connection.insert(&txn).await?;
        let audited = host_audit::insert(
            &txn,
            &git_connection_audit(
                audit::GitConnectionChange::Created,
                &connection,
                admin_user_id,
            ),
        )
        .await;
        txn.commit().await?;
        audited.report();
        debug!("Created GitHub connection for user '{}'", github_username);
        connection
    };

    Ok(connection)
}
