// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! API Key management command
//!
//! Creates API keys programmatically with a specified role.
//! Useful for automation and CI/CD pipelines.

use clap::Args;
use colored::Colorize;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};
use temps_auth::{ApiKeyService, CreateApiKeyRequest, CreateApiKeyResponse};
use temps_entities::users;
use tracing::debug;

use crate::host_audit::{self, operations as audit};

/// Output format for the API key command
#[derive(Debug, Clone, Default, clap::ValueEnum)]
pub enum OutputFormat {
    /// Human-readable output with colors and formatting
    #[default]
    Text,
    /// JSON output for automation and scripting
    Json,
}

#[derive(Args)]
pub struct ApiKeyCommand {
    /// Database connection URL. Prefer TEMPS_DATABASE_URL (or TEMPS_DATABASE_URL_FILE / the systemd credential temps_database_url): the flag form puts the password in the process command line
    /// When unset, the installed `temps serve` service's URL is used.
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,

    /// Name for the API key (for identification)
    #[arg(long)]
    pub name: String,

    /// Role type for the API key
    /// Valid roles: admin, user, reader, mcp, api_reader, demo, custom
    #[arg(long, default_value = "admin")]
    pub role: String,

    /// User email to associate the API key with
    /// If not provided, uses the first admin user
    #[arg(long)]
    pub user_email: Option<String>,

    /// Custom permissions (comma-separated, only used with --role=custom)
    /// Example: --permissions "projects:read,deployments:read,environments:read"
    #[arg(long, value_delimiter = ',')]
    pub permissions: Option<Vec<String>>,

    /// Expiration in days (default: 365 days / 1 year)
    #[arg(long)]
    pub expires_in_days: Option<i64>,

    /// Output format: text (human-readable) or json (machine-readable)
    #[arg(long, value_enum, default_value = "text")]
    pub output_format: OutputFormat,
}

/// Issue the key and its audit record in one transaction.
async fn create_audited_key(
    db: &std::sync::Arc<sea_orm::DatabaseConnection>,
    owner_user_id: i32,
    request: CreateApiKeyRequest,
) -> anyhow::Result<(CreateApiKeyResponse, host_audit::AuditOutcome)> {
    let txn = db.begin().await?;
    let created = ApiKeyService::new(db.clone())
        .create_api_key_in(&txn, owner_user_id, request)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to create API key: {}", e))?;
    let audited = host_audit::insert(
        &txn,
        &audit::ApiKeyCreatedAudit {
            actor: audit::API_KEY,
            owner_user_id,
            api_key_id: created.id,
            api_key_name: created.name.clone(),
            project_id: created.project_id,
            environment_id: created.environment_id,
            role_type: created.role_type.clone(),
            permissions: created.permissions.clone(),
            expires_at: created.expires_at,
        },
    )
    .await;
    txn.commit().await?;
    Ok((created, audited))
}

impl ApiKeyCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        debug!("Creating API key with role: {}", self.role);

        let database = crate::database_url_source::resolve_database_url(
            self.database_url.as_deref(),
            crate::database_url_source::UrlDiscovery::InstalledService,
        )?;
        database.announce_discovery();

        // Create tokio runtime for database connection
        let rt = tokio::runtime::Runtime::new()?;
        let db = rt.block_on(temps_schema::establish_connection(database.url()))?;

        // Find the user to associate the API key with
        let user = rt.block_on(async {
            if let Some(email) = &self.user_email {
                // Find user by email
                users::Entity::find()
                    .filter(users::Column::Email.eq(email.to_lowercase()))
                    .filter(users::Column::DeletedAt.is_null())
                    .one(db.as_ref())
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("User with email '{}' not found", email))
            } else {
                // Find the first admin user
                let admin_role = temps_entities::roles::Entity::find()
                    .filter(temps_entities::roles::Column::Name.eq("admin"))
                    .one(db.as_ref())
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Admin role not found"))?;

                let admin_user_role = temps_entities::user_roles::Entity::find()
                    .filter(temps_entities::user_roles::Column::RoleId.eq(admin_role.id))
                    .one(db.as_ref())
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("No admin user found"))?;

                users::Entity::find_by_id(admin_user_role.user_id)
                    .filter(users::Column::DeletedAt.is_null())
                    .one(db.as_ref())
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Admin user not found"))
            }
        })?;

        debug!(
            "Creating API key for user: {} (id: {})",
            user.email, user.id
        );

        // Calculate expiration
        let expires_at = self
            .expires_in_days
            .map(|days| chrono::Utc::now() + chrono::Duration::days(days));

        let request = CreateApiKeyRequest {
            project_id: None,
            environment_id: None,
            name: self.name.clone(),
            role_type: self.role.clone(),
            permissions: self.permissions.clone(),
            expires_at,
        };

        let (response, audited) = rt.block_on(create_audited_key(&db, user.id, request))?;
        match self.output_format {
            // Scripts parse stdout, where the log goes too.
            OutputFormat::Json => audited.report_on_stderr(),
            OutputFormat::Text => audited.report(),
        }

        // Output the result
        match self.output_format {
            OutputFormat::Json => {
                let output = serde_json::json!({
                    "id": response.id,
                    "name": response.name,
                    "api_key": response.api_key,
                    "key_prefix": response.key_prefix,
                    "role_type": response.role_type,
                    "permissions": response.permissions,
                    "user_id": user.id,
                    "user_email": user.email,
                    "expires_at": response.expires_at,
                    "created_at": response.created_at,
                });
                println!("{}", serde_json::to_string_pretty(&output)?);
            }
            OutputFormat::Text => {
                println!();
                println!(
                    "{}",
                    "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_green()
                );
                println!(
                    "{}",
                    "   🔑 API Key created successfully!".bright_white().bold()
                );
                println!(
                    "{}",
                    "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_green()
                );
                println!();
                println!(
                    "{:>14} {}",
                    "Name:".bright_white().bold(),
                    response.name.bright_cyan()
                );
                println!(
                    "{:>14} {}",
                    "Role:".bright_white().bold(),
                    response.role_type.bright_cyan()
                );
                println!(
                    "{:>14} {}",
                    "User:".bright_white().bold(),
                    user.email.bright_cyan()
                );
                println!(
                    "{:>14} {}",
                    "Key Prefix:".bright_white().bold(),
                    response.key_prefix.bright_cyan()
                );
                if let Some(expires) = response.expires_at {
                    println!(
                        "{:>14} {}",
                        "Expires:".bright_white().bold(),
                        expires
                            .format("%Y-%m-%d %H:%M:%S UTC")
                            .to_string()
                            .bright_cyan()
                    );
                }
                println!();
                println!(
                    "{:>14} {}",
                    "API Key:".bright_white().bold(),
                    response.api_key.bright_yellow().bold()
                );
                println!();
                println!(
                    "{}",
                    "⚠️  IMPORTANT: Save this API key now!"
                        .bright_yellow()
                        .bold()
                );
                println!(
                    "{}",
                    "This is the only time it will be displayed.".bright_white()
                );
                println!(
                    "{}",
                    "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_green()
                );
                println!();
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_audit::tests::{drop_audit_table, host_rows, test_db};
    use sea_orm::{ActiveModelTrait, Set};

    async fn owner(db: &sea_orm::DatabaseConnection) -> users::Model {
        let now = chrono::Utc::now();
        users::ActiveModel {
            name: Set("Operator".to_string()),
            email: Set("operator@example.com".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    fn request(name: &str) -> CreateApiKeyRequest {
        CreateApiKeyRequest {
            project_id: None,
            environment_id: None,
            name: name.to_string(),
            role_type: "admin".to_string(),
            permissions: None,
            expires_at: None,
        }
    }

    #[tokio::test]
    async fn issuing_a_key_is_recorded_without_the_key() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let owner = owner(test_db.db.as_ref()).await;

        let (created, audited) = create_audited_key(&test_db.db, owner.id, request("ci"))
            .await
            .unwrap();
        audited.report_on_stderr();

        let rows = host_rows(test_db.db.as_ref(), "temps api-key").await;
        assert_eq!(rows.len(), 1);
        let (operation, data) = &rows[0];
        assert_eq!(operation, "API_KEY_CREATED");
        assert_eq!(data["api_key_id"], created.id);
        assert_eq!(data["owner_user_id"], owner.id);
        assert_eq!(data["api_key_name"], "ci");
        assert_eq!(data["role_type"], "admin");
        let text = data.to_string();
        assert!(!text.contains(&created.api_key), "{text}");
        assert!(!text.contains(&created.key_prefix), "{text}");

        // A refused key leaves no record of having been issued.
        assert!(
            create_audited_key(&test_db.db, owner.id, request("ci"))
                .await
                .is_err(),
            "the name is taken"
        );
        assert_eq!(
            host_rows(test_db.db.as_ref(), "temps api-key").await.len(),
            1
        );
    }

    #[tokio::test]
    async fn a_key_is_issued_without_an_audit_table() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let owner = owner(test_db.db.as_ref()).await;
        drop_audit_table(test_db.db.as_ref()).await;

        let (created, _) = create_audited_key(&test_db.db, owner.id, request("ci"))
            .await
            .unwrap();
        assert!(temps_entities::api_keys::Entity::find_by_id(created.id)
            .one(test_db.db.as_ref())
            .await
            .unwrap()
            .is_some());
    }
}
