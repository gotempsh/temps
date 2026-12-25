// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! API Key management command
//!
//! Creates API keys programmatically with a specified role.
//! Useful for automation and CI/CD pipelines.

use std::sync::{Arc, OnceLock};

use clap::Args;
use colored::Colorize;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use temps_auth::{ApiKeyService, CreateApiKeyRequest};
use temps_core::{CredentialLimitsProvider, CredentialLimitsSlot};
use temps_entities::users;
use tracing::debug;

/// Builds the provider of credential limits for this command.
///
/// `temps api-key` opens the database itself and has no plugin lifecycle, so
/// the extension point the server uses to receive a provider does not exist
/// here. An embedding binary that has one hands this in through
/// [`crate::set_host_credential_limits`], and a key made on the host is then
/// held to the same limits as one made through the API. The handle is the
/// command's runtime, for a provider that has to read its store first. An
/// error stops the command: a key is not made under limits that could not be
/// read.
pub type HostCredentialLimitsBuilder = Box<
    dyn Fn(
            Arc<DatabaseConnection>,
            &tokio::runtime::Handle,
        ) -> anyhow::Result<Arc<dyn CredentialLimitsProvider>>
        + Send
        + Sync,
>;

static HOST_CREDENTIAL_LIMITS: OnceLock<HostCredentialLimitsBuilder> = OnceLock::new();

pub(crate) fn set_host_credential_limits(
    builder: HostCredentialLimitsBuilder,
) -> Result<(), &'static str> {
    HOST_CREDENTIAL_LIMITS
        .set(builder)
        .map_err(|_| "host credential limits already set")
}

/// The provider a key made by this command is held to: the one `builder`
/// makes, or the defaults without one.
fn host_credential_limits(
    builder: Option<&HostCredentialLimitsBuilder>,
    db: Arc<DatabaseConnection>,
    handle: &tokio::runtime::Handle,
) -> anyhow::Result<Arc<dyn CredentialLimitsProvider>> {
    match builder {
        Some(build) => build(db, handle),
        None => Ok(Arc::new(CredentialLimitsSlot::new())),
    }
}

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

    /// Expiration in days (default: 90 days)
    #[arg(long)]
    pub expires_in_days: Option<i64>,

    /// Source networks the key may be used from (comma-separated IP
    /// addresses or CIDRs, at most 32). Without it the key works from any
    /// address.
    /// Example: --allowed-cidrs "203.0.113.0/24,2001:db8::/32"
    #[arg(long, value_delimiter = ',')]
    pub allowed_cidrs: Option<Vec<String>>,

    /// Output format: text (human-readable) or json (machine-readable)
    #[arg(long, value_enum, default_value = "text")]
    pub output_format: OutputFormat,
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

        // Create the API key using the service, under the limits in force.
        let limits = host_credential_limits(HOST_CREDENTIAL_LIMITS.get(), db.clone(), rt.handle())
            .map_err(|e| anyhow::anyhow!("Failed to read the credential limits: {e}"))?;
        let api_key_service = ApiKeyService::new(db.clone()).with_credential_limits(limits);

        let request = CreateApiKeyRequest {
            allowed_cidrs: self.allowed_cidrs.clone(),
            project_id: None,
            environment_id: None,
            name: self.name.clone(),
            role_type: self.role.clone(),
            permissions: self.permissions.clone(),
            expires_at,
        };

        let response = rt
            .block_on(api_key_service.create_api_key(user.id, request))
            .map_err(|e| anyhow::anyhow!("Failed to create API key: {}", e))?;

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
                    "allowed_cidrs": response.allowed_cidrs,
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
                if let Some(allowed_cidrs) = &response.allowed_cidrs {
                    println!(
                        "{:>14} {}",
                        "Allowed from:".bright_white().bold(),
                        allowed_cidrs.join(", ").bright_cyan()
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
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_core::{CredentialLimits, CredentialLimitsError};

    struct Capped(u32);

    #[async_trait::async_trait]
    impl CredentialLimitsProvider for Capped {
        async fn limits(&self) -> Result<CredentialLimits, CredentialLimitsError> {
            Ok(CredentialLimits {
                max_lifetime_days: Some(self.0),
                ..CredentialLimits::default()
            })
        }
    }

    fn mock_db() -> Arc<DatabaseConnection> {
        Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection())
    }

    #[test]
    fn a_host_key_follows_the_defaults_when_no_builder_was_handed_in() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let provider = host_credential_limits(None, mock_db(), rt.handle()).unwrap();
        assert_eq!(
            rt.block_on(provider.limits()),
            Ok(CredentialLimits::default())
        );
    }

    #[test]
    fn a_host_key_follows_the_provider_the_builder_makes() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let builder: HostCredentialLimitsBuilder =
            Box::new(|_, _| Ok(Arc::new(Capped(30)) as Arc<dyn CredentialLimitsProvider>));
        let provider = host_credential_limits(Some(&builder), mock_db(), rt.handle()).unwrap();
        assert_eq!(
            rt.block_on(provider.limits()).unwrap().max_lifetime_days,
            Some(30)
        );
    }

    #[test]
    fn a_builder_that_fails_stops_the_command_instead_of_lifting_the_limits() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let builder: HostCredentialLimitsBuilder =
            Box::new(|_, _| Err(anyhow::anyhow!("the limits store is not reachable")));
        let error = host_credential_limits(Some(&builder), mock_db(), rt.handle())
            .err()
            .expect("a failed builder is an error");
        assert!(error.to_string().contains("not reachable"), "{error}");
    }
}
