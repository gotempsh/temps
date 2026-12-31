// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Setup command for initial Temps configuration
//!
//! This command provisions the necessary components to run Temps:
//! - Admin user with email/password
//! - DNS provider (Cloudflare, Route53, etc.)
//! - Git provider (GitHub) with token
//! - Domain with SSL certificate provisioning

use argon2::{Argon2, PasswordHasher};
use clap::Args;
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use rand::RngExt;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QuerySelect, Set, TransactionTrait,
};
use std::fs;
use std::io::{self, Write};
mod acme_audit;
mod completion;
mod console_access;
mod eager_dns;
mod generated_hostname;
mod git_provider;
use acme_audit::AcmeAudit;
use eager_dns::issuance_contact;
use generated_hostname::{embedded_ipv4_from_zone, generated_domain_for, is_loopback_zone};
use git_provider::create_git_provider;
use std::path::{Path, PathBuf};
use temps_auth::UserService;
use temps_config::{AppSettings, CertificateKeyAlgorithm};
use temps_core::outbound::OutboundCall;
use temps_core::{url_validation::validate_ipv4, EncryptionService};
use temps_dns::providers::credentials::{
    AzureCredentials, CloudflareCredentials, DigitalOceanCredentials, GcpCredentials,
    ProviderCredentials, Route53Credentials,
};
use temps_domains::dns_provider::{
    CloudflareDnsProvider, DnsPropagationChecker, DnsProviderService,
};
use temps_domains::tls::providers::LetsEncryptProvider;
use temps_domains::tls::repository::DefaultCertificateRepository;
use temps_domains::DomainService;
use temps_entities::{dns_providers, domains, roles, settings, user_roles, users};
use tracing::{debug, warn};
use x509_parser::prelude::*;

use crate::host_audit::{self, operations as audit};

/// Supported DNS providers
#[derive(Debug, Clone, clap::ValueEnum)]
pub enum DnsProviderType {
    Cloudflare,
    Route53,
    DigitalOcean,
    Azure,
    Gcp,
}

impl std::fmt::Display for DnsProviderType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DnsProviderType::Cloudflare => write!(f, "cloudflare"),
            DnsProviderType::Route53 => write!(f, "route53"),
            DnsProviderType::DigitalOcean => write!(f, "digitalocean"),
            DnsProviderType::Azure => write!(f, "azure"),
            DnsProviderType::Gcp => write!(f, "gcp"),
        }
    }
}

/// Output format for the setup command
#[derive(Debug, Clone, Default, clap::ValueEnum)]
pub enum OutputFormat {
    /// Human-readable output with colors and formatting
    #[default]
    Text,
    /// JSON output for automation and scripting
    Json,
}

/// Who terminates TLS for this installation. Skipping eager provisioning via
/// `--skip-ssl` remains independent: auto mode can still issue on demand.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum TlsMode {
    #[default]
    Auto,
    External,
}

#[derive(Args)]
pub struct SetupCommand {
    /// Database connection URL. Prefer TEMPS_DATABASE_URL (or TEMPS_DATABASE_URL_FILE / the systemd credential temps_database_url): the flag form puts the password in the process command line
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,

    /// Data directory for storing configuration and runtime files
    #[arg(long, env = "TEMPS_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Admin user email address (required unless --auto is used)
    #[arg(long)]
    pub admin_email: Option<String>,

    /// Default admin and ACME contact for this run. Overrides a saved ACME contact.
    /// --admin-email and --letsencrypt-email override their respective defaults.
    #[arg(long)]
    pub email: Option<String>,

    /// Admin user display name (default: "Admin")
    #[arg(long, default_value = "Admin")]
    pub admin_name: String,

    /// Admin user password (auto-generated if not provided)
    /// For automation, provide a secure password to avoid interactive prompts
    #[arg(long, env = "TEMPS_ADMIN_PASSWORD")]
    pub admin_password: Option<String>,

    /// Read the admin password from a file instead of passing it on the command line
    #[arg(long, conflicts_with = "admin_password")]
    pub admin_password_file: Option<PathBuf>,

    /// Wildcard domain pattern for SSL certificate (e.g., "*.app.example.com")
    /// When omitted, defaults to a sslip.io domain generated from the
    /// detected server IP (e.g. "*.203-0-113-42.sslip.io"), with no DNS
    /// provider required. Public IPs use on-demand Let's Encrypt TLS when a
    /// deliverable admin or --letsencrypt-email contact is available.
    #[arg(long)]
    pub wildcard_domain: Option<String>,

    /// DNS provider type (required for certificate provisioning via Let's Encrypt)
    /// Optional when using --wildcard-domain-cert with --skip-dns-records
    #[arg(long, value_enum)]
    pub dns_provider: Option<DnsProviderType>,

    /// Cloudflare API token (required for Cloudflare DNS provider)
    #[arg(long, env = "CLOUDFLARE_API_TOKEN")]
    pub cloudflare_token: Option<String>,

    /// AWS Access Key ID (for Route53 DNS provider)
    #[arg(long, env = "AWS_ACCESS_KEY_ID")]
    pub aws_access_key_id: Option<String>,

    /// AWS Secret Access Key (for Route53 DNS provider)
    #[arg(long, env = "AWS_SECRET_ACCESS_KEY")]
    pub aws_secret_access_key: Option<String>,

    /// AWS Region (for Route53 DNS provider)
    #[arg(long, env = "AWS_REGION", default_value = "us-east-1")]
    pub aws_region: String,

    /// DigitalOcean API token
    #[arg(long, env = "DIGITALOCEAN_API_TOKEN")]
    pub digitalocean_token: Option<String>,

    /// Azure Tenant ID
    #[arg(long, env = "AZURE_TENANT_ID")]
    pub azure_tenant_id: Option<String>,

    /// Azure Client ID
    #[arg(long, env = "AZURE_CLIENT_ID")]
    pub azure_client_id: Option<String>,

    /// Azure Client Secret
    #[arg(long, env = "AZURE_CLIENT_SECRET")]
    pub azure_client_secret: Option<String>,

    /// Azure Subscription ID
    #[arg(long, env = "AZURE_SUBSCRIPTION_ID")]
    pub azure_subscription_id: Option<String>,

    /// Azure Resource Group
    #[arg(long, env = "AZURE_RESOURCE_GROUP")]
    pub azure_resource_group: Option<String>,

    /// GCP Service Account Email
    #[arg(long, env = "GCP_SERVICE_ACCOUNT_EMAIL")]
    pub gcp_service_account_email: Option<String>,

    /// GCP Private Key (PEM format)
    #[arg(long, env = "GCP_PRIVATE_KEY")]
    pub gcp_private_key: Option<String>,

    /// GCP Project ID
    #[arg(long, env = "GCP_PROJECT_ID")]
    pub gcp_project_id: Option<String>,

    /// GitHub Personal Access Token (optional, for Git provider integration)
    /// Skip with --skip-git to set up Temps without GitHub integration
    #[arg(long, env = "GITHUB_TOKEN")]
    pub github_token: Option<String>,

    /// Skip Git provider setup (allows running Temps without GitHub)
    /// Useful for testing or when only using Docker image/static file deployments
    #[arg(long, default_value = "false")]
    pub skip_git: bool,

    /// Skip interactive prompts and use defaults
    #[arg(long, default_value = "false")]
    pub non_interactive: bool,

    /// Server public IP address for DNS A records (auto-detected if not provided)
    #[arg(long, env = "SERVER_IP")]
    pub server_ip: Option<String>,

    /// Skip SSL certificate provisioning (useful for testing or when using external certificates)
    #[arg(long, default_value = "false")]
    pub skip_ssl: bool,

    /// TLS owner: auto keeps certificate provisioning/on-demand TLS; external
    /// serves HTTP behind a tunnel or reverse proxy and disables on-demand TLS
    #[arg(long, value_enum, default_value = "auto")]
    pub tls_mode: TlsMode,

    /// Skip DNS A record creation (useful when managing DNS externally)
    #[arg(long, default_value = "false")]
    pub skip_dns_records: bool,

    /// Use Let's Encrypt staging environment (for testing, avoids rate limits)
    #[arg(long, default_value = "false", env = "LETSENCRYPT_STAGING")]
    pub letsencrypt_staging: bool,

    /// Contact email for Let's Encrypt / ACME certificate issuance. Stored as
    /// `letsencrypt.email` and used as the ACME account contact for all cert
    /// provisioning (manual, HTTP-01, and on-demand). There is no fallback: if
    /// this is unset, certificate issuance has no contact and will not proceed,
    /// so installers that enable TLS must supply a real address.
    #[arg(long, env = "LETSENCRYPT_EMAIL")]
    pub letsencrypt_email: Option<String>,

    /// DNS propagation wait time in seconds (default: 60)
    #[arg(long, default_value = "60")]
    pub dns_propagation_wait: u32,

    /// Maximum retry attempts for SSL certificate provisioning (default: 3)
    #[arg(long, default_value = "3")]
    pub ssl_max_retries: u32,

    /// Wait time between SSL retry attempts in seconds (default: 30)
    #[arg(long, default_value = "30")]
    pub ssl_retry_wait: u32,

    /// Output format: text (human-readable) or json (machine-readable)
    #[arg(long, value_enum, default_value = "text")]
    pub output_format: OutputFormat,

    /// Path to external wildcard certificate file (PEM format)
    /// When provided, skips Let's Encrypt provisioning and uses this certificate
    #[arg(long)]
    pub wildcard_domain_cert: Option<PathBuf>,

    /// Path to external wildcard certificate private key file (PEM format)
    /// Required when --wildcard-domain-cert is provided
    #[arg(long)]
    pub wildcard_domain_key: Option<PathBuf>,

    /// External URL base for the application (e.g., "https://app.example.com")
    /// Used when running behind a reverse proxy or load balancer
    #[arg(long, env = "TEMPS_EXTERNAL_URL")]
    pub external_url: Option<String>,

    /// Skip downloading GeoLite2-City.mmdb database from GitHub
    /// By default, the database is downloaded automatically if not present
    #[arg(long, default_value = "false")]
    pub skip_geolite2_download: bool,

    /// Fully automatic setup: skip all prompts, generate admin credentials,
    /// and (like the sslip.io domain default above) skip SSL/DNS-provider
    /// setup even if --wildcard-domain is explicitly given. Zero prompts
    /// required. Use this for unattended/scripted installs.
    #[arg(long, visible_alias = "yes", default_value = "false")]
    pub auto: bool,

    /// Restart Docker at the end of setup if that is what applies its new
    /// address pool. Every container on this host stops; those without a
    /// restart policy stay stopped until started again.
    /// Without it, Docker is restarted only when it has no containers, or
    /// after a yes on the terminal
    #[arg(long, conflicts_with = "skip_docker_address_pools")]
    pub restart_docker: bool,

    /// Leave Docker's daemon.json alone. By default setup adds an address
    /// pool (10.204.0.0/14 in /24 networks) when Docker runs on its built-in
    /// pools, which run out after about 31 networks
    #[arg(long)]
    pub skip_docker_address_pools: bool,

    #[command(flatten)]
    pub console_access: console_access::ConsoleAccessArgs,
}

fn generate_secure_password() -> String {
    const CHARSET: &[u8] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*";
    let mut rng = rand::rng();
    (0..16)
        .map(|_| {
            let idx = rng.random_range(0..CHARSET.len());
            CHARSET[idx] as char
        })
        .collect()
}

fn get_data_dir(data_dir: &Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = data_dir {
        Ok(dir.clone())
    } else {
        let home = dirs::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?;
        Ok(home.join(".temps"))
    }
}

/// The installation key, created when it is missing. One is not created when
/// `db` already holds values encrypted with another.
pub(crate) async fn setup_encryption_key(
    data_dir: &Path,
    db: &sea_orm::DatabaseConnection,
) -> anyhow::Result<String> {
    temps_config::refuse_new_key_over_encrypted_values_in(data_dir, db).await?;
    temps_config::resolve_installation_secrets(data_dir)
        .map(|secrets| secrets.encryption_key)
        .map_err(|error| anyhow::anyhow!("Failed to resolve installation secrets: {error}"))
}

/// Ensure the system user (id=0) exists in the database.
/// This user is referenced by webhook-created resources (e.g., GitHub App installations)
/// that don't have an authenticated user context.
async fn ensure_system_user(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    let system_user_exists = users::Entity::find_by_id(0)
        .one(db)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to check system user: {}", e))?
        .is_some();

    if !system_user_exists {
        let now = chrono::Utc::now();
        let system_user = users::ActiveModel {
            id: Set(0),
            name: Set("System".to_string()),
            email: Set("system@localhost".to_string()),
            password_hash: Set(None),
            email_verified: Set(true),
            email_verification_token: Set(None),
            email_verification_expires: Set(None),
            password_reset_token: Set(None),
            password_reset_expires: Set(None),
            must_change_password: Set(false),
            deleted_at: Set(None),
            mfa_enabled: Set(false),
            mfa_secret: Set(None),
            mfa_recovery_codes: Set(None),
            oidc_subject: Set(None),
            oidc_provider_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        };

        system_user
            .insert(db)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to create system user: {}", e))?;
        debug!("Created system user (id=0)");
    }

    Ok(())
}

/// Only a newly created administrator has a credential to return.
pub enum AdminUserResult {
    Created(users::Model, String),
    Existing(users::Model),
}

async fn create_admin_user(
    conn: &sea_orm::DatabaseConnection,
    email: &str,
    name: &str,
    provided_password: Option<&str>,
) -> anyhow::Result<AdminUserResult> {
    let email_lower = email.to_lowercase();

    // Check if user exists
    let existing_user = users::Entity::find()
        .filter(users::Column::Email.eq(&email_lower))
        .one(conn)
        .await?;

    if let Some(existing) = existing_user {
        // Ensure user has admin role
        let admin_role = roles::Entity::find()
            .filter(roles::Column::Name.eq("admin"))
            .one(conn)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                "Admin role not found. Database may not be properly initialized.\n\
                 Try running 'temps setup' again, or check that database migrations completed successfully.\n\
                 You can verify the database connection with: TEMPS_DATABASE_URL=<your-url> temps serve"
            )
            })?;

        // Check if user already has admin role
        let has_admin_role = user_roles::Entity::find()
            .filter(user_roles::Column::UserId.eq(existing.id))
            .filter(user_roles::Column::RoleId.eq(admin_role.id))
            .one(conn)
            .await?;

        if has_admin_role.is_none() {
            anyhow::bail!("Setup found existing user {} without the admin role. Supply the existing administrator's email.", existing.id);
        }
        return Ok(AdminUserResult::Existing(existing));
    }

    // Use provided password or generate a secure one
    let password = provided_password
        .map(|p| p.to_string())
        .unwrap_or_else(generate_secure_password);

    // Hash password with Argon2
    let argon2 = Argon2::default();
    let password_hash = argon2
        .hash_password(password.as_bytes())
        .map_err(|e| anyhow::anyhow!("Password hashing failed: {}", e))?
        .to_string();

    // Create new user
    let new_user = users::ActiveModel {
        email: Set(email_lower.clone()),
        name: Set(name.to_string()),
        password_hash: Set(Some(password_hash)),
        email_verified: Set(true),
        mfa_enabled: Set(false),
        mfa_secret: Set(None),
        mfa_recovery_codes: Set(None),
        deleted_at: Set(None),
        email_verification_token: Set(None),
        email_verification_expires: Set(None),
        password_reset_token: Set(None),
        password_reset_expires: Set(None),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    };

    let txn = conn.begin().await?;
    let user = new_user.insert(&txn).await?;

    // Get admin role
    let admin_role = roles::Entity::find()
        .filter(roles::Column::Name.eq("admin"))
        .one(&txn)
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Admin role not found. Database may not be properly initialized.\n\
                 Try running 'temps setup' again, or check that database migrations completed successfully.\n\
                 You can verify the database connection with: TEMPS_DATABASE_URL=<your-url> temps serve"
            )
        })?;

    // Assign admin role
    let user_role = user_roles::ActiveModel {
        user_id: Set(user.id),
        role_id: Set(admin_role.id),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    };

    user_role.insert(&txn).await?;
    let rules_stored = temps_config::store_new_installation_rules(&txn, user.id)
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Failed to store the sign-in rules of the new installation for {email_lower}: {error}"
            )
        })?;
    let created = host_audit::insert(
        &txn,
        &audit::UserCreatedAudit {
            actor: audit::SETUP,
            target_user_id: user.id,
            username: user.name.clone(),
            assigned_roles: vec![admin_role.name],
        },
    )
    .await;
    let rules = if rules_stored {
        let rules = audit::SettingsUpdatedAudit::new_installation_rules(audit::SETUP);
        Some(host_audit::insert(&txn, &rules).await)
    } else {
        None
    };
    txn.commit().await?;
    created.report();
    if let Some(rules) = rules {
        rules.report();
    }

    debug!("Created admin user: {}", email_lower);
    Ok(AdminUserResult::Created(user, password))
}

async fn create_dns_provider(
    conn: &sea_orm::DatabaseConnection,
    encryption_service: &EncryptionService,
    provider_type: &DnsProviderType,
    credentials: ProviderCredentials,
) -> anyhow::Result<dns_providers::Model> {
    let provider_type_str = provider_type.to_string();

    // Check if provider already exists
    let existing = dns_providers::Entity::find()
        .filter(dns_providers::Column::ProviderType.eq(&provider_type_str))
        .one(conn)
        .await?;

    if let Some(provider) = existing {
        debug!("DNS provider '{}' already exists", provider_type_str);
        return Ok(provider);
    }

    // Serialize and encrypt credentials
    let credentials_json = serde_json::to_string(&credentials)
        .map_err(|e| anyhow::anyhow!("Failed to serialize credentials: {}", e))?;
    let encrypted_credentials = encryption_service
        .encrypt_string(&credentials_json)
        .map_err(|e| anyhow::anyhow!("Failed to encrypt credentials: {}", e))?;

    // Create provider
    let new_provider = dns_providers::ActiveModel {
        name: Set(format!("{} DNS Provider", provider_type_str)),
        provider_type: Set(provider_type_str.clone()),
        credentials: Set(encrypted_credentials),
        is_active: Set(true),
        description: Set(Some(format!(
            "Auto-created by temps setup on {}",
            chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        ))),
        last_used_at: Set(None),
        last_error: Set(None),
        ..Default::default()
    };

    let txn = conn.begin().await?;
    let provider = new_provider.insert(&txn).await?;
    let audited = host_audit::insert(
        &txn,
        &audit::DnsProviderCreatedAudit {
            actor: audit::SETUP,
            provider_id: provider.id,
            provider_name: provider.name.clone(),
            provider_type: provider.provider_type.clone(),
        },
    )
    .await;
    txn.commit().await?;
    audited.report();
    debug!("Created DNS provider: {}", provider_type_str);
    Ok(provider)
}

async fn verify_cloudflare_token(token: &str) -> anyhow::Result<bool> {
    let provider = CloudflareDnsProvider::new(token.to_string())?;
    match provider.test_api_access().await {
        Ok(true) => Ok(true),
        Ok(false) => Err(anyhow::anyhow!(cloudflare_token_rejected_message())),
        Err(e) => Err(anyhow::anyhow!("Failed to verify Cloudflare token: {}", e)),
    }
}

/// What setup says when Cloudflare rejects the DNS token: the permission it
/// needs, the template link, and that the link's zone scope must be
/// narrowed (it opens with every zone selected).
fn cloudflare_token_rejected_message() -> String {
    format!(
        "Cloudflare API token is invalid or does not have required permissions.\n\
         Ensure the token has 'Zone:DNS:Edit' permission for your domain.\n\
         Create one with the permissions already filled in: {}\n\
         Before creating it, set Zone Resources to your domain's zone only: \
         the link starts with all zones selected.",
        temps_ingress::reachability::plan::cloudflare_dns_token_url()
    )
}

/// GitHub user info returned from the API
#[derive(Debug, Clone)]
pub struct GitHubUserInfo {
    pub username: String,
    pub identity_warning: Option<String>,
}

#[derive(Debug, thiserror::Error)]
enum GitHubTokenVerificationError {
    #[error(
        "GitHub rejected the credential as invalid or expired. GitHub said: {provider_message}"
    )]
    InvalidCredential { provider_message: String },
    #[error(
        "GitHub denied permission to {capability}. Grant '{required_permission}' to the token or GitHub App. GitHub said: {provider_message}"
    )]
    PermissionDenied {
        capability: String,
        required_permission: String,
        provider_message: String,
    },
    #[error("GitHub API rate limit exhausted while validating the credential. Retry after the limit resets or use a different credential.")]
    RateLimited,
    #[error("Could not contact GitHub while validating the credential: {reason}")]
    RequestFailed { reason: String },
    #[error("GitHub returned an unexpected response while validating the credential: HTTP {status}. GitHub said: {provider_message}")]
    Upstream {
        status: reqwest::StatusCode,
        provider_message: String,
    },
}

fn github_error_message(body: &serde_json::Value) -> String {
    body.get("message")
        .and_then(|message| message.as_str())
        .unwrap_or("no additional details")
        .to_string()
}

fn validate_github_token_probe(
    status: reqwest::StatusCode,
    rate_limit_remaining: Option<u64>,
    provider_message: String,
) -> Result<(), GitHubTokenVerificationError> {
    match status {
        status if status.is_success() => Ok(()),
        reqwest::StatusCode::UNAUTHORIZED => {
            Err(GitHubTokenVerificationError::InvalidCredential { provider_message })
        }
        reqwest::StatusCode::FORBIDDEN if rate_limit_remaining == Some(0) => {
            Err(GitHubTokenVerificationError::RateLimited)
        }
        reqwest::StatusCode::FORBIDDEN => Err(GitHubTokenVerificationError::PermissionDenied {
            capability: "validate the credential".to_string(),
            required_permission: "Metadata: read".to_string(),
            provider_message,
        }),
        reqwest::StatusCode::TOO_MANY_REQUESTS => Err(GitHubTokenVerificationError::RateLimited),
        status => Err(GitHubTokenVerificationError::Upstream {
            status,
            provider_message,
        }),
    }
}

fn github_identity_from_response(
    status: reqwest::StatusCode,
    body: &serde_json::Value,
    account_hint: Option<&str>,
) -> Result<GitHubUserInfo, GitHubTokenVerificationError> {
    if status.is_success() {
        let username = body
            .get("login")
            .and_then(|value| value.as_str())
            .ok_or_else(|| GitHubTokenVerificationError::Upstream {
                status,
                provider_message: "successful /user response did not contain a login".to_string(),
            })?;
        return Ok(GitHubUserInfo {
            username: username.to_string(),
            identity_warning: None,
        });
    }

    match status {
        reqwest::StatusCode::UNAUTHORIZED => Err(GitHubTokenVerificationError::InvalidCredential {
            provider_message: github_error_message(body),
        }),
        reqwest::StatusCode::FORBIDDEN => {
            // Repository-scoped and GitHub Actions installation tokens are
            // valid credentials but cannot call the user-identity endpoint.
            let username = account_hint
                .filter(|hint| !hint.trim().is_empty())
                .unwrap_or("repository-scoped-token")
                .to_string();
            Ok(GitHubUserInfo {
                username,
                identity_warning: Some(
                    "GitHub user identity is unavailable for this repository-scoped credential. Repository permissions will be checked per operation."
                        .to_string(),
                ),
            })
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => Err(GitHubTokenVerificationError::RateLimited),
        status => Err(GitHubTokenVerificationError::Upstream {
            status,
            provider_message: github_error_message(body),
        }),
    }
}

async fn verify_github_token(token: &str) -> anyhow::Result<GitHubUserInfo> {
    let client = temps_core::http_client::client();
    let probe_response = client
        .get("https://api.github.com/rate_limit")
        .header("Authorization", format!("Bearer {}", token))
        .header("User-Agent", "temps-setup")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| GitHubTokenVerificationError::RequestFailed {
            reason: error.to_string(),
        })?;

    let probe_status = probe_response.status();
    let rate_limit_remaining = probe_response
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok());
    let probe_body = probe_response
        .json::<serde_json::Value>()
        .await
        .unwrap_or_else(|_| serde_json::json!({}));
    validate_github_token_probe(
        probe_status,
        rate_limit_remaining,
        github_error_message(&probe_body),
    )?;

    let identity_response = client
        .get("https://api.github.com/user")
        .header("Authorization", format!("Bearer {}", token))
        .header("User-Agent", "temps-setup")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| GitHubTokenVerificationError::RequestFailed {
            reason: error.to_string(),
        })?;
    let identity_status = identity_response.status();
    let identity_body = identity_response
        .json::<serde_json::Value>()
        .await
        .unwrap_or_else(|_| serde_json::json!({}));
    let account_hint = std::env::var("GITHUB_ACTOR").ok();

    Ok(github_identity_from_response(
        identity_status,
        &identity_body,
        account_hint.as_deref(),
    )?)
}

/// Auto-detect the server's public IP address using external services
async fn detect_public_ip() -> anyhow::Result<String> {
    // Setup puts the address in A records and generated names, which hold
    // IPv4 only; an IPv6 address entered in the settings is of no use here.
    if let Some(address @ std::net::IpAddr::V4(_)) = temps_core::outbound::public_address() {
        return Ok(address.to_string());
    }
    temps_core::outbound::permit(OutboundCall::PublicIpLookup)?;
    let client = temps_core::http_client::client_builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;

    #[derive(serde::Deserialize)]
    struct EchoResponse {
        ip: std::net::IpAddr,
    }

    // A proxy or private
    // exit address is not an origin for the installer to publish in DNS.
    for url in [
        "https://api.ipify.org?format=json",
        "https://ipinfo.io/json",
        "https://api.myip.com",
    ] {
        let response = match client
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
        {
            Ok(response) => response,
            Err(error) => {
                debug!(%url, %error, "Public IP lookup failed");
                continue;
            }
        };
        if let Ok(echo) = response.json::<EchoResponse>().await {
            if is_public_setup_origin(echo.ip) {
                return Ok(echo.ip.to_string());
            }
        }
    }

    Err(anyhow::anyhow!(
        "Unable to auto-detect public IP. Please provide --server-ip manually."
    ))
}

fn is_public_setup_origin(address: std::net::IpAddr) -> bool {
    let public = match address {
        std::net::IpAddr::V4(ip) => validate_ipv4(&ip),
        std::net::IpAddr::V6(ip) => temps_core::url_validation::validate_ipv6(&ip),
    };
    public.is_ok() && temps_core::known_proxies::known_proxy(address).is_none()
}

/// Detect the primary private/LAN IP address as a fallback when public IP detection fails.
fn detect_private_ip() -> Option<String> {
    use std::net::UdpSocket;
    // Connect to a public address (doesn't actually send data) to determine the local IP
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    let addr = socket.local_addr().ok()?;
    Some(addr.ip().to_string())
}

fn print_header() {
    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!(
        "{}",
        "           🚀 Temps Setup Wizard".bright_white().bold()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!();
}

fn print_section(title: &str) {
    println!();
    println!("{}", format!("── {} ──", title).bright_yellow().bold());
    println!();
}

fn print_success(message: &str) {
    println!("{} {}", "✅".bright_green(), message.bright_white());
}

fn print_warning(message: &str) {
    println!("{} {}", "⚠️ ".bright_yellow(), message.bright_yellow());
}

fn print_error(message: &str) {
    println!("{} {}", "❌".bright_red(), message.bright_red());
}

fn print_info(label: &str, value: &str) {
    println!(
        "   {} {}",
        format!("{}:", label).bright_white().bold(),
        value.bright_cyan()
    );
}

fn print_step(step: u32, total: u32, description: &str) {
    println!(
        "   {} {}",
        format!("[{}/{}]", step, total).bright_cyan().bold(),
        description.bright_white()
    );
}

fn print_substep(description: &str) {
    println!("       {} {}", "→".bright_cyan(), description);
}

fn print_spinner_step(description: &str) {
    print!("       {} {}... ", "⏳".bright_yellow(), description);
    std::io::stdout().flush().ok();
}

fn print_spinner_done() {
    println!("{}", "done".bright_green());
}

fn ask_confirmation(prompt: &str) -> anyhow::Result<bool> {
    print!("{} ", prompt.bright_white().bold());
    io::stdout().flush()?;

    let mut response = String::new();
    io::stdin().read_line(&mut response)?;
    let response = response.trim().to_lowercase();

    Ok(response == "y" || response == "yes")
}

/// URL for downloading GeoLite2-City.mmdb from GitHub
const GEOLITE2_DOWNLOAD_URL: &str =
    "https://raw.githubusercontent.com/gotempsh/temps/refs/heads/main/crates/temps-cli/GeoLite2-City.mmdb";

/// Download GeoLite2-City.mmdb from GitHub with progress bar
async fn download_geolite2_database(data_dir: &Path) -> anyhow::Result<()> {
    use futures::StreamExt;

    let geo_db_path = data_dir.join("GeoLite2-City.mmdb");

    println!();
    println!(
        "   {} {}",
        "📥".bright_cyan(),
        "Downloading GeoLite2-City.mmdb (~60 MB)...".bright_white()
    );
    println!(
        "   {} {}",
        "🔗".bright_blue(),
        "GitHub repository".bright_cyan()
    );
    println!(
        "   {} {}",
        "⏳".bright_yellow(),
        "This may take a few minutes depending on your connection...".bright_white()
    );
    println!();

    // Create HTTP client
    let client = temps_core::http_client::client();
    let response = client
        .get(GEOLITE2_DOWNLOAD_URL)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to start download: {}", e))?;

    // Check response status
    if !response.status().is_success() {
        return Err(anyhow::anyhow!(
            "Failed to download GeoLite2 database: HTTP {}",
            response.status()
        ));
    }

    // Get content length for progress bar
    let total_size = response.content_length().unwrap_or(0);

    // Create progress bar with beautiful styling
    let pb = if total_size > 0 {
        let size_mb = total_size as f64 / 1024.0 / 1024.0;
        println!(
            "   {} {} {:.1} MB",
            "📦".bright_blue(),
            "Total size:".bright_white(),
            size_mb
        );
        println!();

        let pb = ProgressBar::new(total_size);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("   {spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}) {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("█▓▒░  "),
        );
        pb.set_message("downloading...");
        // Enable steady tick for smooth updates even when chunks are slow
        pb.enable_steady_tick(std::time::Duration::from_millis(100));
        pb
    } else {
        // Unknown size - use spinner with byte counter
        println!(
            "   {} {}",
            "📦".bright_blue(),
            "Size unknown, downloading...".bright_white()
        );
        println!();

        let pb = ProgressBar::new_spinner();
        pb.set_style(
            ProgressStyle::default_spinner()
                .template("   {spinner:.green} [{elapsed_precise}] {bytes} ({bytes_per_sec}) {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
        );
        pb.set_message("downloading...");
        // Enable steady tick for spinner animation
        pb.enable_steady_tick(std::time::Duration::from_millis(100));
        pb
    };

    // Create temporary file for download
    let temp_path = geo_db_path.with_extension("mmdb.tmp");
    let mut file = fs::File::create(&temp_path)
        .map_err(|e| anyhow::anyhow!("Failed to create temporary file: {}", e))?;

    // Stream the download with progress updates
    let mut stream = response.bytes_stream();
    let mut downloaded: u64 = 0;

    while let Some(chunk_result) = stream.next().await {
        let chunk = chunk_result.map_err(|e| anyhow::anyhow!("Download error: {}", e))?;

        use std::io::Write;
        file.write_all(&chunk)
            .map_err(|e| anyhow::anyhow!("Failed to write to file: {}", e))?;

        downloaded += chunk.len() as u64;
        pb.set_position(downloaded);
    }

    // Finish progress bar
    pb.finish_with_message("complete!");

    // Rename temp file to final destination
    fs::rename(&temp_path, &geo_db_path)
        .map_err(|e| anyhow::anyhow!("Failed to finalize download: {}", e))?;

    println!();
    println!(
        "   {} {} {}",
        "✅".bright_green(),
        "Downloaded to:".bright_white(),
        geo_db_path.display().to_string().bright_cyan()
    );

    // Verify file size is reasonable (> 1MB, typical size is ~60MB)
    let metadata = fs::metadata(&geo_db_path)?;
    let size_mb = metadata.len() as f64 / 1024.0 / 1024.0;
    println!(
        "   {} {} {:.1} MB",
        "📊".bright_blue(),
        "File size:".bright_white(),
        size_mb
    );

    if metadata.len() < 1_000_000 {
        warn!(
            "Downloaded file seems too small ({} bytes), may be corrupted",
            metadata.len()
        );
        println!(
            "   {} {}",
            "⚠️ ".bright_yellow(),
            "Warning: File seems small, may be corrupted".bright_yellow()
        );
    }

    println!();

    Ok(())
}

/// Check if GeoLite2-City.mmdb exists
/// Returns true if database exists, false if it needs to be downloaded
fn check_geolite2_database(data_dir: &Path) -> bool {
    let geo_db_path = data_dir.join("GeoLite2-City.mmdb");
    let current_dir_path = PathBuf::from("./GeoLite2-City.mmdb");

    // Check both locations
    if geo_db_path.exists() || current_dir_path.exists() {
        print_success("GeoLite2 database found");
        return true;
    }

    false
}

/// Show warning when GeoLite2 database is missing and download was skipped
fn show_geolite2_missing_warning(data_dir: &Path) {
    print_warning("GeoLite2 database not found (download skipped)");
    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_yellow()
    );
    println!(
        "   {} {}",
        "📍".bright_yellow(),
        "GeoLite2-City.mmdb is needed for geolocation".bright_white()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_yellow()
    );
    println!();
    println!(
        "   {} {} {}",
        "💡".bright_yellow(),
        "Quick fix:".bright_white().bold(),
        "Run setup without --skip-geolite2-download".bright_cyan()
    );
    println!();
    println!(
        "   {} {}",
        "📥".bright_cyan(),
        "Or download manually:".bright_white().bold()
    );
    println!(
        "   {}",
        "1. Visit: https://www.maxmind.com/en/geolite2/geolite2-free-data-sources".bright_white()
    );
    println!(
        "   {}",
        "2. Create a free MaxMind account (if needed)".bright_white()
    );
    println!(
        "   {}",
        "3. Download 'GeoLite2-City' (GZIP format: .tar.gz)".bright_white()
    );
    println!("   {}", "4. Extract and copy the database:".bright_white());
    println!();
    println!("      {} tar xzf GeoLite2-City_*.tar.gz", "$".bright_cyan());
    println!(
        "      {} cp GeoLite2-City_*/GeoLite2-City.mmdb {}",
        "$".bright_cyan(),
        data_dir.display()
    );
    println!();
    println!(
        "   {} Setup can continue; {} runs without geolocation until this file is provided.",
        "ℹ️ ".bright_blue(),
        "temps serve".bright_cyan()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_yellow()
    );
    println!();
}

/// Validate certificate PEM format and extract expiration time
fn validate_and_parse_certificate(
    cert_pem: &str,
    expected_domain: &str,
) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    use chrono::Utc;

    // Parse PEM certificate
    let (_, pem) = parse_x509_pem(cert_pem.as_bytes())
        .map_err(|e| anyhow::anyhow!("Failed to parse certificate PEM: {:?}", e))?;

    // Parse X509 certificate
    let (_, cert) = X509Certificate::from_der(&pem.contents)
        .map_err(|e| anyhow::anyhow!("Failed to parse X509 certificate: {:?}", e))?;

    // Get expiration time
    let not_after = cert.validity().not_after;
    let expiration_timestamp = not_after.timestamp();
    let expiration_time = chrono::DateTime::from_timestamp(expiration_timestamp, 0)
        .ok_or_else(|| anyhow::anyhow!("Invalid certificate expiration timestamp"))?;

    // Check if certificate is expired
    if expiration_time < Utc::now() {
        return Err(anyhow::anyhow!(
            "Certificate is already expired (expired on {})",
            expiration_time.format("%Y-%m-%d %H:%M:%S UTC")
        ));
    }

    // Check certificate domains (CN and SANs)
    let mut cert_domains: Vec<String> = Vec::new();

    // Get Common Name
    if let Some(cn) = cert.subject().iter_common_name().next() {
        if let Ok(cn_str) = cn.as_str() {
            cert_domains.push(cn_str.to_string());
        }
    }

    // Get Subject Alternative Names
    if let Ok(Some(san_ext)) = cert.subject_alternative_name() {
        for name in &san_ext.value.general_names {
            if let GeneralName::DNSName(dns) = name {
                cert_domains.push(dns.to_string());
            }
        }
    }

    // Check if expected domain matches certificate
    let domain_matches = cert_domains.iter().any(|cert_domain| {
        if cert_domain == expected_domain {
            return true;
        }
        // Check wildcard matching
        if let Some(cert_suffix) = cert_domain.strip_prefix("*.") {
            if let Some(expected_suffix) = expected_domain.strip_prefix("*.") {
                return cert_suffix == expected_suffix;
            }
            // Check if expected is a subdomain of wildcard
            if let Some(expected_suffix) = expected_domain
                .strip_prefix(|c: char| c != '.')
                .and_then(|s| s.strip_prefix('.'))
            {
                return cert_suffix == expected_suffix;
            }
        }
        false
    });

    if !domain_matches {
        println!(
            "   {} Certificate domains: {:?}",
            "⚠".bright_yellow(),
            cert_domains
        );
        println!(
            "   {} Expected domain '{}' does not match certificate. Proceeding anyway...",
            "⚠".bright_yellow(),
            expected_domain
        );
    } else {
        print_substep(&format!(
            "{} Certificate domain validated",
            "✓".bright_green()
        ));
    }

    print_substep(&format!(
        "{} Certificate expires: {}",
        "✓".bright_green(),
        expiration_time.format("%Y-%m-%d %H:%M:%S UTC")
    ));

    Ok(expiration_time)
}

/// Validate private key PEM format
fn validate_private_key(key_pem: &str) -> anyhow::Result<()> {
    // Basic PEM format validation
    if !key_pem.contains("-----BEGIN") || !key_pem.contains("-----END") {
        return Err(anyhow::anyhow!(
            "Invalid private key format. Expected PEM format with BEGIN/END markers."
        ));
    }

    // Check for common private key types
    let valid_types = [
        "-----BEGIN PRIVATE KEY-----",
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----BEGIN EC PRIVATE KEY-----",
        "-----BEGIN ENCRYPTED PRIVATE KEY-----",
    ];

    let has_valid_type = valid_types.iter().any(|t| key_pem.contains(t));
    if !has_valid_type {
        return Err(anyhow::anyhow!(
            "Unsupported private key type. Expected RSA, EC, or PKCS#8 private key in PEM format."
        ));
    }

    print_substep(&format!(
        "{} Private key format validated",
        "✓".bright_green()
    ));
    Ok(())
}

/// Import external certificate into the database
async fn import_external_certificate(
    db: &sea_orm::DatabaseConnection,
    encryption_service: &EncryptionService,
    domain: &str,
    certificate_pem: &str,
    private_key_pem: &str,
    expiration_time: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<domains::Model> {
    let domain = crate::commands::domain::storable_domain_name(domain)?;
    let domain = domain.as_str();

    // Encrypt the private key
    let encrypted_private_key = encryption_service
        .encrypt_string(private_key_pem)
        .map_err(|e| anyhow::anyhow!("Failed to encrypt private key: {}", e))?;

    let (domain, _) = super::certificate_import::store(
        db,
        audit::SETUP,
        super::certificate_import::ImportedCertificate {
            domain,
            certificate_pem,
            encrypted_private_key,
            expiration_time,
        },
        true,
    )
    .await?;
    Ok(domain)
}

/// The key the operator chose for new certificates. Setup can run again on an
/// instance that already has settings.
async fn stored_key_algorithm(
    db: &sea_orm::DatabaseConnection,
) -> Result<CertificateKeyAlgorithm, sea_orm::DbErr> {
    let stored = settings::Entity::find_by_id(1).one(db).await?;
    Ok(stored
        .map(|row| AppSettings::from_json(row.data).letsencrypt.key_algorithm)
        .unwrap_or_default())
}

/// Update application settings with preview domain and external URL
async fn update_app_settings(
    db: &sea_orm::DatabaseConnection,
    preview_domain: &str,
    external_url: Option<&str>,
    letsencrypt_email: Option<&str>,
    tls_mode: TlsMode,
) -> anyhow::Result<()> {
    // Get existing settings or create default. Locked: a change a running
    // server saves meanwhile must be neither lost nor left out of the audit
    // record.
    let txn = db.begin().await?;
    let existing = settings::Entity::find_by_id(1)
        .lock_exclusive()
        .one(&txn)
        .await?;

    let mut app_settings = existing
        .as_ref()
        .map(|r| AppSettings::from_json(r.data.clone()))
        .unwrap_or_default();

    // What the row says before this run, with defaults filled in, so the
    // audit record names what changed and not every setting left alone.
    let settings_before = existing
        .as_ref()
        .map(|r| app_settings.to_json_merged(&r.data))
        .unwrap_or_else(|| app_settings.to_json());

    // Update preview_domain
    app_settings.preview_domain = preview_domain.to_string();

    // Update external_url if provided
    if let Some(url) = external_url {
        app_settings.external_url = Some(url.to_string());
    }

    // Set the Let's Encrypt / ACME contact email when provided. This is the
    // single source of truth for the ACME account contact — `get_acme_email`
    // returns exactly this value with no fallback, so a real address here is
    // what makes certificate issuance work. An empty string is ignored so a
    // re-run without the flag does not wipe a previously-configured address.
    if let Some(email) = letsencrypt_email {
        let email = email.trim();
        if !email.is_empty() {
            app_settings.letsencrypt.email = Some(email.to_string());
        }
    }

    configure_on_demand_tls(&mut app_settings, preview_domain, tls_mode);

    // Mark setup as complete so the web onboarding wizard knows to skip
    // itself — prevents the "Configure Base Domain" wall from appearing
    // on installs already configured via `temps setup`.
    app_settings.setup_complete = true;

    // Merge, don't replace: re-running `temps setup` on a configured install must
    // not drop sub-documents owned by other subsystems (`admin_gate`). See
    // `AppSettings::to_json_merged`.
    let mut settings_json = existing
        .as_ref()
        .map(|r| app_settings.to_json_merged(&r.data))
        .unwrap_or_else(|| app_settings.to_json());
    // Bootstrap-owned metadata is kept outside the mutable AppSettings API.
    // Its merged writes preserve this decision; both proxy entry points load
    // it once at startup, so external TLS adds no request-time settings reads.
    settings_json["external_tls"] = serde_json::json!(tls_mode == TlsMode::External);
    let changed_settings = audit::changed_settings(&settings_before, &settings_json);

    temps_config::settings_guard::store_settings_document(&txn, existing, settings_json).await?;
    let audited = if changed_settings.is_empty() {
        None
    } else {
        Some(
            host_audit::insert(
                &txn,
                &audit::SettingsUpdatedAudit {
                    actor: audit::SETUP,
                    changed_settings,
                },
            )
            .await,
        )
    };
    txn.commit().await?;
    if let Some(audited) = audited {
        audited.report();
    }

    Ok(())
}

fn completed_preview_domain(app_settings: &AppSettings) -> Option<String> {
    let preview_domain = app_settings.preview_domain.trim();
    if preview_domain.is_empty() {
        return None;
    }

    // `setup_complete` was added after preview-domain setup already shipped.
    // A legacy row therefore has `false` from serde(default) even though a
    // non-default domain is active and must not be overwritten implicitly.
    let is_legacy_default =
        !app_settings.setup_complete && preview_domain == AppSettings::default().preview_domain;
    (!is_legacy_default).then(|| preview_domain.to_string())
}

async fn load_existing_app_settings(
    db: &sea_orm::DatabaseConnection,
) -> anyhow::Result<Option<AppSettings>> {
    let Some(existing) = settings::Entity::find_by_id(1).one(db).await? else {
        return Ok(None);
    };
    Ok(Some(AppSettings::from_json(existing.data)))
}

fn normalize_acme_contact_email(email: &str) -> Option<String> {
    let normalized = email.trim().to_ascii_lowercase();
    if normalized.is_empty()
        || normalized.len() > 254
        || normalized.chars().any(char::is_whitespace)
        || normalized.chars().any(char::is_control)
    {
        return None;
    }

    let (local, domain) = normalized.split_once('@')?;
    if local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || domain.is_empty()
        || domain.contains('@')
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
        return None;
    }

    let labels: Vec<_> = domain.split('.').collect();
    if labels.len() < 2
        || labels.iter().any(|label| {
            label.is_empty()
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
        })
    {
        return None;
    }

    Some(normalized)
}

/// Enable on-demand HTTP-01 TLS whenever the preview domain is a public zone.
///
/// Setup turns it on for every install that can be reached by Let's Encrypt and
/// records the zone, so stable environment URLs not covered by a wildcard
/// certificate get HTTPS without a further step. A loopback or private zone is
/// not reachable for the HTTP-01 challenge, so setup clears any stale state when
/// it is re-run in local mode.
///
/// The ACME contact email is deliberately not a precondition: it can be set
/// after setup (`letsencrypt.email`) and is resolved on every issuance, so the
/// feature starts working without a restart. Until then issuance fails with a
/// clear "no ACME contact email configured" error, and the proxy warns at boot.
fn configure_on_demand_tls(
    app_settings: &mut AppSettings,
    preview_domain: &str,
    tls_mode: TlsMode,
) {
    let zone = preview_domain.trim();
    let sslip_ip_is_public = embedded_ipv4_from_zone(zone, "sslip.io")
        .is_none_or(|address| validate_ipv4(&address).is_ok());
    let can_issue = tls_mode == TlsMode::Auto
        && !zone.is_empty()
        && !is_loopback_zone(zone)
        && sslip_ip_is_public;

    app_settings.on_demand_tls.enabled = can_issue;
    app_settings.on_demand_tls.zone = can_issue.then(|| zone.to_ascii_lowercase());
}

/// Extract preview domain (base domain) from wildcard domain
/// e.g., "*.apps.example.com" -> "apps.example.com"
fn extract_preview_domain(wildcard_domain: &str) -> String {
    wildcard_domain.trim_start_matches("*.").to_string()
}

impl SetupCommand {
    fn resolve_installation_inputs(&mut self) -> anyhow::Result<()> {
        if let Some(email) = &self.email {
            self.admin_email.get_or_insert_with(|| email.clone());
            self.letsencrypt_email.get_or_insert_with(|| email.clone());
        }
        if let Some(path) = &self.admin_password_file {
            let password = fs::read_to_string(path).map_err(|error| {
                anyhow::anyhow!(
                    "Cannot read admin password file '{}': {}",
                    path.display(),
                    error
                )
            })?;
            let password = password.trim_end_matches(['\r', '\n']);
            if password.chars().count() < 8 || password.chars().any(char::is_control) {
                anyhow::bail!(
                    "Admin password file must contain one password of at least 8 characters without control characters"
                );
            }
            self.admin_password = Some(password.to_string());
        }
        if self.tls_mode == TlsMode::External {
            if self.wildcard_domain.is_none() || self.external_url.is_none() {
                anyhow::bail!("--tls-mode external requires --wildcard-domain and --external-url; configure the public hostname separately from the HTTP origin");
            }
            if self.wildcard_domain_cert.is_some() || self.wildcard_domain_key.is_some() {
                anyhow::bail!("--tls-mode external cannot import a certificate; TLS is managed by the reverse proxy");
            }
            let domain = self.wildcard_domain.as_deref().unwrap_or_default();
            let domain = domain.strip_prefix("*.").ok_or_else(|| {
                anyhow::anyhow!(
                    "--wildcard-domain must start with *. (for example *.apps.example.com)"
                )
            })?;
            if domain.is_empty()
                || domain.len() > 253
                || !domain.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                })
            {
                anyhow::bail!("--wildcard-domain must be a hostname such as *.apps.example.com");
            }
            let external_url = self.external_url.as_deref().unwrap_or_default();
            let url = url::Url::parse(external_url)
                .map_err(|error| anyhow::anyhow!("Invalid --external-url: {}", error))?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || !matches!(url.path(), "" | "/")
                || url.query().is_some()
                || url.fragment().is_some()
            {
                anyhow::bail!("--external-url must be an HTTP or HTTPS origin URL with a hostname and no credentials, path, query or fragment");
            }
            self.skip_ssl = true;
        }
        Ok(())
    }

    fn apply_auto_defaults(&mut self) {
        self.non_interactive = true;
        self.skip_ssl = true;
        self.skip_dns_records = true;
        self.skip_git = true;

        if self.admin_email.is_none() {
            self.admin_email = Some("admin@localhost".to_string());
        }
    }

    fn apply_sslip_domain_defaults(&mut self, ip: String, sslip_domain: &str) {
        self.wildcard_domain = Some(format!("*.{sslip_domain}"));
        self.server_ip = Some(ip);
        self.skip_ssl = true;
        self.skip_dns_records = true;

        if self.external_url.is_none() {
            self.external_url = Some(format!("http://{sslip_domain}"));
        }
    }

    fn resolve_acme_contact(
        &mut self,
        admin_email: &str,
        existing_email: Option<&str>,
    ) -> anyhow::Result<()> {
        if let Some(explicit_email) = self.letsencrypt_email.as_deref() {
            self.letsencrypt_email = Some(
                normalize_acme_contact_email(explicit_email).ok_or_else(|| {
                    anyhow::anyhow!(
                        "--letsencrypt-email must be a deliverable email address with a public domain"
                    )
                })?,
            );
            return Ok(());
        }

        // Preserve a previously configured contact on reruns. Only infer from
        // the admin identity for a fresh/legacy install that has none.
        self.letsencrypt_email = existing_email
            .and_then(normalize_acme_contact_email)
            .or_else(|| normalize_acme_contact_email(admin_email));
        Ok(())
    }

    pub fn execute(self) -> anyhow::Result<()> {
        self.console_access.validate()?;
        let console_access = console_access::ConsoleAccessStep {
            args: self.console_access.clone(),
            database_url: self.database_url.clone(),
            interactive: !self.non_interactive
                && !self.auto
                && !matches!(self.output_format, OutputFormat::Json)
                && super::docker_pools::stdin_is_terminal(),
            json_output: matches!(self.output_format, OutputFormat::Json),
        };
        let pools = DockerPoolsStep {
            skip: self.skip_docker_address_pools,
            restart_requested: self.restart_docker,
            interactive: !self.non_interactive
                && !self.auto
                && !matches!(self.output_format, OutputFormat::Json),
            json_output: matches!(self.output_format, OutputFormat::Json),
        };
        let completion = self.provision()?;
        // Before Docker may restart, which can take the database with it.
        let access = console_access.run();
        // Reported last, and also when the list was not saved: the generated
        // password is shown nowhere else.
        completion.report(access.as_ref().err())?;
        pools.run();
        access
    }

    fn provision(mut self) -> anyhow::Result<completion::Completion> {
        // Setup provisions the database it is given, never a discovered one.
        let database_url = crate::database_url_source::resolve_database_url(
            self.database_url.as_deref(),
            crate::database_url_source::UrlDiscovery::ThisProcess,
        )?
        .into_url();
        self.resolve_installation_inputs()?;
        print_header();

        debug!("Starting Temps setup");

        // --auto mode: resolve all defaults before proceeding
        if self.auto {
            print_section("Auto Mode");
            print_success("Auto mode enabled - detecting configuration...");

            // Auto implies non-interactive, skip-ssl, skip-dns-records, skip-git
            // regardless of domain — even `--auto --wildcard-domain
            // example.com` should skip the DNS-provider/manual-cert flow, since
            // the whole point of --auto is a zero-prompt install.
            self.apply_auto_defaults();

            println!();
        }

        // Validate the admin identity before making network calls to derive a
        // default domain. The admin email is also setup's established default
        // ACME contact (and is documented as such); persist it explicitly so
        // the on-demand TLS manager has the contact it requires. The generated
        // --auto placeholder is deliberately excluded because it is not a
        // deliverable Let's Encrypt contact.
        let admin_email = self.admin_email.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "--admin-email is required. Use --auto for automatic setup with defaults."
            )
        })?;
        let domain_was_defaulted = self.wildcard_domain.is_none();

        // Get data directory
        let data_dir = get_data_dir(&self.data_dir)?;

        // Create data directory if it doesn't exist
        if !data_dir.exists() {
            fs::create_dir_all(&data_dir)?;
            debug!("Created data directory: {}", data_dir.display());
        }

        print_info("Data directory", &data_dir.display().to_string());

        // Check for GeoLite2 database
        let geolite2_exists = check_geolite2_database(&data_dir);

        // Create tokio runtime for async operations
        let rt = tokio::runtime::Runtime::new()?;

        // Download GeoLite2 database if not present (unless skipped)
        if !geolite2_exists {
            if self.skip_geolite2_download {
                // User explicitly skipped download - show warning
                show_geolite2_missing_warning(&data_dir);
            } else {
                // Download by default
                print_section("GeoLite2 Database Download");
                match rt.block_on(download_geolite2_database(&data_dir)) {
                    Ok(()) => {
                        print_success("GeoLite2 database downloaded successfully");
                    }
                    Err(e) => {
                        print_error(&format!("Failed to download GeoLite2 database: {}", e));
                        println!(
                            "   {} You can manually download the database later.",
                            "ℹ️ ".bright_blue()
                        );
                        println!();
                    }
                }
            }
        }

        // Establish database connection (this also runs migrations)
        print_section("Database Setup");
        print_substep("Checking database connectivity...");

        let db = match rt.block_on(temps_schema::establish_connection(&database_url)) {
            Ok(db) => {
                print_substep(&format!("{} Database reachable", "✓".bright_green()));
                print_substep("Running migrations...");
                print_substep(&format!("{} Migrations applied", "✓".bright_green()));
                // Running setup again on a private server asks no third party
                // for its address.
                rt.block_on(temps_config::private_server::publish_stored(&db))?;
                db
            }
            Err(e) => {
                let error_msg = e.to_string();
                // Provide more helpful error messages based on the error type
                if error_msg.contains("Cannot connect to database")
                    || error_msg.contains("timed out")
                {
                    println!();
                    println!(
                        "{}",
                        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_red()
                    );
                    println!(
                        "   {} {}",
                        "❌".bright_red(),
                        "Database connection failed".bright_red().bold()
                    );
                    println!(
                        "{}",
                        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_red()
                    );
                    println!();
                    println!("   {}", error_msg.bright_white());
                    println!();
                    println!("   {} Please check:", "💡".bright_yellow());
                    println!("      {} The database server is running", "•".bright_cyan());
                    println!(
                        "      {} The host and port in DATABASE_URL are correct",
                        "•".bright_cyan()
                    );
                    println!(
                        "      {} Firewall rules allow the connection",
                        "•".bright_cyan()
                    );
                    println!(
                        "      {} The database URL format: postgres://user:pass@host:port/db",
                        "•".bright_cyan()
                    );
                    println!();
                    return Err(anyhow::anyhow!("Database connection failed: {}", error_msg));
                } else {
                    return Err(anyhow::anyhow!("Database error: {}", error_msg));
                }
            }
        };
        print_success("Database connected and migrations applied");

        let encryption_key = rt.block_on(setup_encryption_key(&data_dir, db.as_ref()))?;
        let encryption_service = std::sync::Arc::new(
            EncryptionService::new(&encryption_key)
                .map_err(|e| anyhow::anyhow!("Failed to create encryption service: {}", e))?,
        );

        rt.block_on(crate::key_providers::store_first_data_key(
            &data_dir,
            db.clone(),
            encryption_service.clone(),
        ))?;
        print_success("Encryption key configured");

        let existing_app_settings = rt.block_on(load_existing_app_settings(db.as_ref()))?;
        self.resolve_acme_contact(
            &admin_email,
            existing_app_settings
                .as_ref()
                .and_then(|settings| settings.letsencrypt.email.as_deref()),
        )?;

        // A missing domain is a convenience for first-time setup, not consent
        // to replace an existing installation's routing. Require the operator
        // to repeat the current domain (or provide a new one) explicitly when
        // setup has already completed.
        if domain_was_defaulted {
            if let Some(existing_domain) = existing_app_settings
                .as_ref()
                .and_then(completed_preview_domain)
            {
                return Err(anyhow::anyhow!(
                    "Setup is already configured with preview domain '{existing_domain}'. \
                     Re-run with --wildcard-domain '*.{existing_domain}' to keep it, or provide \
                     the new wildcard domain explicitly."
                ));
            }
        }

        // sslip.io is the first-install fallback whenever no wildcard domain
        // was given, independent of --auto. It requires neither a DNS provider
        // nor eager wildcard-certificate ordering; public addresses use
        // on-demand HTTP-01, while private addresses remain explicitly local.
        if self.wildcard_domain.is_none() {
            print_section("Domain");
            let ip = if let Some(ip) = self.server_ip.clone() {
                print_success(&format!("Using configured server IP: {}", ip.bright_cyan()));
                ip
            } else {
                match rt.block_on(detect_public_ip()) {
                    Ok(ip) => {
                        print_success(&format!("Detected public IP: {}", ip.bright_cyan()));
                        ip
                    }
                    Err(_) => {
                        // A private fallback is useful for local/LAN installs,
                        // but it is not reachable by public ACME validators.
                        let ip = detect_private_ip().unwrap_or_else(|| "127.0.0.1".to_string());
                        print_success(&format!(
                            "Using IP: {} (public IP detection failed)",
                            ip.bright_cyan()
                        ));
                        ip
                    }
                }
            };
            let suffix = "sslip.io";
            let sslip_domain = generated_domain_for(&ip, suffix)?;
            print_success(&format!(
                "No --wildcard-domain given — using the generated domain {}",
                format!("*.{sslip_domain}").bright_cyan()
            ));
            print_warning(&format!(
                "The generated hostname uses the {suffix} DNS service and is \
                 intended for quick-start use. Configure your own wildcard domain for production."
            ));
            if embedded_ipv4_from_zone(&sslip_domain, suffix)
                .is_some_and(|address| validate_ipv4(&address).is_err())
            {
                print_warning(
                    "The generated domain points to a private or reserved IP. \
                     This is an HTTP-only local/LAN setup; public on-demand TLS is disabled.",
                );
            }
            self.apply_sslip_domain_defaults(ip, &sslip_domain);
            println!();
        }

        let wildcard_domain = temps_domains::normalize_domain_name(
            self.wildcard_domain.as_deref().ok_or_else(|| {
                anyhow::anyhow!(
                    "internal error: wildcard_domain must be set explicitly or defaulted to sslip.io"
                )
            })?,
        );

        // Initialize roles (admin, user)
        print_section("Initializing Roles");
        let user_service = UserService::new(db.clone(), encryption_service.clone());
        rt.block_on(user_service.initialize_roles())
            .map_err(|e| anyhow::anyhow!("Failed to initialize roles: {}", e))?;
        print_success("Default roles initialized (admin, user)");

        // Create system user (id=0) if not exists — needed for webhook-created
        // resources (e.g., GitHub App installations) that reference user_id=0
        rt.block_on(ensure_system_user(db.as_ref()))?;

        // Create the bootstrap administrator on the first run.
        print_section("Admin User Setup");
        let (user, password) = match rt.block_on(create_admin_user(
            db.as_ref(),
            &admin_email,
            &self.admin_name,
            self.admin_password.as_deref(),
        ))? {
            AdminUserResult::Created(user, password) => {
                print_success("Admin user created");
                (user, password)
            }
            AdminUserResult::Existing(user) => {
                print_success("Existing administrator retained");
                (user, String::new())
            }
        };

        // DNS Provider setup (optional when using external certs with --skip-dns-records)
        // Check if DNS provider is needed
        let needs_dns_provider =
            !self.skip_dns_records || (self.wildcard_domain_cert.is_none() && !self.skip_ssl);

        let dns_credentials: Option<ProviderCredentials> = if needs_dns_provider {
            // DNS provider is required
            let dns_provider = self.dns_provider.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "--dns-provider is required for DNS record management or Let's Encrypt certificate provisioning.\n\
                    Use --skip-dns-records with --wildcard-domain-cert/--wildcard-domain-key to skip DNS provider setup."
                )
            })?;

            print_section("DNS Provider Setup");

            let credentials = match dns_provider {
                DnsProviderType::Cloudflare => {
                    let token = self.cloudflare_token.as_ref().ok_or_else(|| {
                        anyhow::anyhow!(
                            "--cloudflare-token is required for Cloudflare DNS provider"
                        )
                    })?;
                    println!("   Verifying Cloudflare API token...");
                    rt.block_on(verify_cloudflare_token(token))?;
                    print_success("Cloudflare token verified");

                    ProviderCredentials::Cloudflare(CloudflareCredentials {
                        api_token: token.clone(),
                        account_id: None,
                    })
                }
                DnsProviderType::Route53 => {
                    let access_key = self.aws_access_key_id.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("--aws-access-key-id is required for Route53 DNS provider")
                    })?;
                    let secret_key = self.aws_secret_access_key.as_ref().ok_or_else(|| {
                        anyhow::anyhow!(
                            "--aws-secret-access-key is required for Route53 DNS provider"
                        )
                    })?;

                    ProviderCredentials::Route53(Route53Credentials {
                        access_key_id: access_key.clone(),
                        secret_access_key: secret_key.clone(),
                        session_token: None,
                        region: Some(self.aws_region.clone()),
                    })
                }
                DnsProviderType::DigitalOcean => {
                    let token = self.digitalocean_token.as_ref().ok_or_else(|| {
                        anyhow::anyhow!(
                            "--digitalocean-token is required for DigitalOcean DNS provider"
                        )
                    })?;

                    ProviderCredentials::DigitalOcean(DigitalOceanCredentials {
                        api_token: token.clone(),
                    })
                }
                DnsProviderType::Azure => {
                    let tenant_id = self.azure_tenant_id.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("--azure-tenant-id is required for Azure DNS provider")
                    })?;
                    let client_id = self.azure_client_id.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("--azure-client-id is required for Azure DNS provider")
                    })?;
                    let client_secret = self.azure_client_secret.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("--azure-client-secret is required for Azure DNS provider")
                    })?;
                    let subscription_id = self.azure_subscription_id.as_ref().ok_or_else(|| {
                        anyhow::anyhow!(
                            "--azure-subscription-id is required for Azure DNS provider"
                        )
                    })?;
                    let resource_group = self.azure_resource_group.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("--azure-resource-group is required for Azure DNS provider")
                    })?;

                    ProviderCredentials::Azure(AzureCredentials {
                        tenant_id: tenant_id.clone(),
                        client_id: client_id.clone(),
                        client_secret: client_secret.clone(),
                        subscription_id: subscription_id.clone(),
                        resource_group: resource_group.clone(),
                    })
                }
                DnsProviderType::Gcp => {
                    let email = self.gcp_service_account_email.as_ref().ok_or_else(|| {
                        anyhow::anyhow!(
                            "--gcp-service-account-email is required for GCP DNS provider"
                        )
                    })?;
                    let private_key = self.gcp_private_key.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("--gcp-private-key is required for GCP DNS provider")
                    })?;
                    let project_id = self.gcp_project_id.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("--gcp-project-id is required for GCP DNS provider")
                    })?;

                    ProviderCredentials::Gcp(GcpCredentials {
                        service_account_email: email.clone(),
                        private_key: private_key.clone(),
                        project_id: project_id.clone(),
                    })
                }
            };

            let _dns_provider = rt.block_on(create_dns_provider(
                db.as_ref(),
                &encryption_service,
                dns_provider,
                credentials.clone(),
            ))?;
            print_success(&format!("{} DNS provider configured", dns_provider));

            Some(credentials)
        } else {
            print_section("DNS Provider Setup");
            print_info(
                "Skipped",
                "DNS provider not required (using external certificate with --skip-dns-records)",
            );
            None
        };

        // Extract Cloudflare token for DNS A record operations (if available)
        let cloudflare_token_for_dns: Option<String> =
            dns_credentials.as_ref().and_then(|creds| match creds {
                ProviderCredentials::Cloudflare(cf) => Some(cf.api_token.clone()),
                _ => None,
            });

        // GitHub Provider setup (optional)
        if self.skip_git {
            print_section("Git Provider Setup");
            print_info("Skipped", "Git provider setup skipped (--skip-git flag)");
            println!(
                "   {} You can deploy using Docker images or static files without Git integration",
                "💡".bright_yellow()
            );
        } else if let Some(ref github_token) = self.github_token {
            print_section("Git Provider Setup");

            println!("   Verifying GitHub token...");
            let github_user = rt.block_on(verify_github_token(github_token))?;
            print_success(&format!("GitHub token verified ({})", github_user.username));
            if let Some(warning) = github_user.identity_warning.as_deref() {
                print_warning(warning);
            }

            let git_connection = rt.block_on(create_git_provider(
                db.as_ref(),
                &encryption_service,
                github_token,
                &github_user.username,
                user.id,
            ))?;
            print_success("GitHub provider configured");
            print_success(&format!(
                "GitHub connection created for '{}'",
                git_connection.account_name
            ));
        } else {
            print_section("Git Provider Setup");
            print_info("Skipped", "No GitHub token provided");
            println!(
                "   {} You can add a Git provider later or deploy using Docker images/static files",
                "💡".bright_yellow()
            );
        }

        // Wildcard Domain setup (required)
        print_section("Wildcard Domain Setup");

        // Validate domain format
        if !wildcard_domain.starts_with("*.") {
            return Err(anyhow::anyhow!(
                "Domain must be a wildcard domain (e.g., *.app.example.com)"
            ));
        }

        // Validate external certificate arguments are provided together
        if self.wildcard_domain_cert.is_some() != self.wildcard_domain_key.is_some() {
            return Err(anyhow::anyhow!(
                "Both --wildcard-domain-cert and --wildcard-domain-key must be provided together"
            ));
        }

        // Check if external certificate is provided
        if let (Some(cert_path), Some(key_path)) =
            (&self.wildcard_domain_cert, &self.wildcard_domain_key)
        {
            print_section("External Certificate Import");
            println!(
                "   {} Importing external certificate for: {}",
                "🔐".bright_yellow(),
                wildcard_domain.bright_cyan().bold()
            );
            println!();

            // Read certificate file
            print_substep(&format!(
                "Reading certificate from: {}",
                cert_path.display()
            ));
            let certificate_pem = fs::read_to_string(cert_path).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to read certificate file '{}': {}",
                    cert_path.display(),
                    e
                )
            })?;

            // Read private key file
            print_substep(&format!("Reading private key from: {}", key_path.display()));
            let private_key_pem = fs::read_to_string(key_path).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to read private key file '{}': {}",
                    key_path.display(),
                    e
                )
            })?;

            // Validate certificate format and extract expiration
            let expiration_time =
                validate_and_parse_certificate(&certificate_pem, &wildcard_domain)?;

            // Validate private key format
            validate_private_key(&private_key_pem)?;

            // Import certificate into database
            print_substep("Importing certificate into database...");
            rt.block_on(import_external_certificate(
                db.as_ref(),
                &encryption_service,
                &wildcard_domain,
                &certificate_pem,
                &private_key_pem,
                expiration_time,
            ))?;
            print_substep(&format!(
                "{} Certificate imported successfully",
                "✓".bright_green()
            ));
            if let Some(warning) = crate::commands::domain::early_distrust_warning(&certificate_pem)
            {
                print_substep(&format!("{} {}", "⚠".bright_yellow(), warning));
            }
            println!();

            // Handle DNS records if not skipped
            if !self.skip_dns_records {
                let server_ip = if let Some(ip) = &self.server_ip {
                    ip.clone()
                } else if self.non_interactive {
                    return Err(anyhow::anyhow!(
                        "Server IP is required for DNS A records. Use --server-ip or --skip-dns-records"
                    ));
                } else {
                    match rt.block_on(detect_public_ip()) {
                        Ok(ip) => ip,
                        Err(e) => {
                            return Err(anyhow::anyhow!(
                                "Failed to detect IP: {}. Use --server-ip or --skip-dns-records",
                                e
                            ));
                        }
                    }
                };

                // Extract base domain from wildcard
                let base_domain = wildcard_domain
                    .trim_start_matches("*.")
                    .split('.')
                    .rev()
                    .take(2)
                    .collect::<Vec<&str>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<&str>>()
                    .join(".");

                let subdomain_prefix = {
                    let without_wildcard = wildcard_domain.trim_start_matches("*.");
                    let parts: Vec<&str> = without_wildcard.split('.').collect();
                    if parts.len() > 2 {
                        parts[..parts.len() - 2].join(".")
                    } else {
                        String::new()
                    }
                };

                let cf_provider = CloudflareDnsProvider::new(cloudflare_token_for_dns.clone().ok_or_else(|| {
                    anyhow::anyhow!("DNS A record creation requires Cloudflare provider. Use --skip-dns-records to skip.")
                })?)?;

                print_section("DNS A Record Setup");
                let wildcard_record_name = if subdomain_prefix.is_empty() {
                    "*".to_string()
                } else {
                    format!("*.{}", subdomain_prefix)
                };
                print_substep(&format!(
                    "Creating A record: {} → {}",
                    format!("{}.{}", wildcard_record_name, base_domain).bright_cyan(),
                    server_ip.bright_yellow()
                ));
                if let Err(e) = rt.block_on(cf_provider.set_a_record(
                    &base_domain,
                    &wildcard_record_name,
                    &server_ip,
                )) {
                    warn!("Failed to create wildcard A record: {}", e);
                } else {
                    print_substep(&format!("{} Wildcard A record created", "✓".bright_green()));
                }

                if !subdomain_prefix.is_empty() {
                    print_substep(&format!(
                        "Creating A record: {} → {}",
                        format!("{}.{}", subdomain_prefix, base_domain).bright_cyan(),
                        server_ip.bright_yellow()
                    ));
                    if let Err(e) = rt.block_on(cf_provider.set_a_record(
                        &base_domain,
                        &subdomain_prefix,
                        &server_ip,
                    )) {
                        warn!("Failed to create subdomain A record: {}", e);
                    } else {
                        print_substep(&format!(
                            "{} Subdomain A record created",
                            "✓".bright_green()
                        ));
                    }
                }
                println!();
            } else {
                print_success("DNS A record creation skipped (--skip-dns-records)");
                println!();
            }

            // Update application settings with preview domain and external URL
            print_section("Application Settings");
            let preview_domain = extract_preview_domain(&wildcard_domain);
            rt.block_on(update_app_settings(
                db.as_ref(),
                &preview_domain,
                self.external_url.as_deref(),
                self.letsencrypt_email.as_deref(),
                self.tls_mode,
            ))?;
            print_success(&format!(
                "Preview domain set to: {}",
                preview_domain.bright_cyan()
            ));
            if let Some(ref url) = self.external_url {
                print_success(&format!("External URL set to: {}", url.bright_cyan()));
            }
            println!();

            return Ok(completion::Completion {
                user,
                password,
                wildcard_domain,
                non_interactive: self.non_interactive,
                password_was_provided: self.admin_password.is_some(),
                output_format: self.output_format,
            });
        }

        // Check if SSL provisioning is skipped
        if self.skip_ssl {
            print_success("SSL certificate provisioning skipped (--skip-ssl)");
            println!();

            // Still need to handle DNS records if not skipped
            if !self.skip_dns_records {
                // We need server IP for DNS records
                let server_ip = if let Some(ip) = &self.server_ip {
                    ip.clone()
                } else if self.non_interactive {
                    return Err(anyhow::anyhow!(
                        "Server IP is required for DNS A records. Use --server-ip or --skip-dns-records"
                    ));
                } else {
                    match rt.block_on(detect_public_ip()) {
                        Ok(ip) => ip,
                        Err(e) => {
                            return Err(anyhow::anyhow!(
                                "Failed to detect IP: {}. Use --server-ip or --skip-dns-records",
                                e
                            ));
                        }
                    }
                };

                // Extract base domain from wildcard
                let base_domain = wildcard_domain
                    .trim_start_matches("*.")
                    .split('.')
                    .rev()
                    .take(2)
                    .collect::<Vec<&str>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<&str>>()
                    .join(".");

                let subdomain_prefix = {
                    let without_wildcard = wildcard_domain.trim_start_matches("*.");
                    let parts: Vec<&str> = without_wildcard.split('.').collect();
                    if parts.len() > 2 {
                        parts[..parts.len() - 2].join(".")
                    } else {
                        String::new()
                    }
                };

                let cf_provider = CloudflareDnsProvider::new(cloudflare_token_for_dns.clone().ok_or_else(|| {
                    anyhow::anyhow!("DNS A record creation requires Cloudflare provider. Use --skip-dns-records to skip.")
                })?)?;

                print_section("DNS A Record Setup");
                let wildcard_record_name = if subdomain_prefix.is_empty() {
                    "*".to_string()
                } else {
                    format!("*.{}", subdomain_prefix)
                };
                print_substep(&format!(
                    "Creating A record: {} → {}",
                    format!("{}.{}", wildcard_record_name, base_domain).bright_cyan(),
                    server_ip.bright_yellow()
                ));
                if let Err(e) = rt.block_on(cf_provider.set_a_record(
                    &base_domain,
                    &wildcard_record_name,
                    &server_ip,
                )) {
                    warn!("Failed to create wildcard A record: {}", e);
                } else {
                    print_substep(&format!("{} Wildcard A record created", "✓".bright_green()));
                }

                if !subdomain_prefix.is_empty() {
                    print_substep(&format!(
                        "Creating A record: {} → {}",
                        format!("{}.{}", subdomain_prefix, base_domain).bright_cyan(),
                        server_ip.bright_yellow()
                    ));
                    if let Err(e) = rt.block_on(cf_provider.set_a_record(
                        &base_domain,
                        &subdomain_prefix,
                        &server_ip,
                    )) {
                        warn!("Failed to create subdomain A record: {}", e);
                    } else {
                        print_substep(&format!(
                            "{} Subdomain A record created",
                            "✓".bright_green()
                        ));
                    }
                }
                println!();
            } else {
                print_success("DNS A record creation skipped (--skip-dns-records)");
                println!();
            }

            // Update application settings with preview domain and external URL
            print_section("Application Settings");
            let preview_domain = extract_preview_domain(&wildcard_domain);
            rt.block_on(update_app_settings(
                db.as_ref(),
                &preview_domain,
                self.external_url.as_deref(),
                self.letsencrypt_email.as_deref(),
                self.tls_mode,
            ))?;
            print_success(&format!(
                "Preview domain set to: {}",
                preview_domain.bright_cyan()
            ));
            if let Some(ref url) = self.external_url {
                print_success(&format!("External URL set to: {}", url.bright_cyan()));
            }
            println!();

            return Ok(completion::Completion {
                user,
                password,
                wildcard_domain,
                non_interactive: self.non_interactive,
                password_was_provided: self.admin_password.is_some(),
                output_format: self.output_format,
            });
        }

        // SSL Certificate Provisioning
        print_section("SSL Certificate Provisioning");
        println!(
            "   {} Provisioning wildcard SSL certificate for: {}",
            "🔐".bright_yellow(),
            wildcard_domain.bright_cyan().bold()
        );
        println!();

        // Initialize TLS crypto provider (required by rustls)
        temps_core::tls_provider::install_default();

        // Step 1: Verify Cloudflare zone and detect server IP
        print_step(1, 8, "Verifying Cloudflare zone and detecting server IP");
        let cf_provider = CloudflareDnsProvider::new(cloudflare_token_for_dns.clone().ok_or_else(|| {
                    anyhow::anyhow!("DNS A record creation requires Cloudflare provider. Use --skip-dns-records to skip.")
                })?)?;

        // Extract base domain from wildcard (e.g., "*.app.example.com" -> "example.com")
        let base_domain = wildcard_domain
            .trim_start_matches("*.")
            .split('.')
            .rev()
            .take(2)
            .collect::<Vec<&str>>()
            .into_iter()
            .rev()
            .collect::<Vec<&str>>()
            .join(".");

        // Extract the subdomain prefix (e.g., "*.app.example.com" -> "app", "*.example.com" -> "")
        let subdomain_prefix = {
            let without_wildcard = wildcard_domain.trim_start_matches("*.");
            let parts: Vec<&str> = without_wildcard.split('.').collect();
            if parts.len() > 2 {
                // Has subdomain prefix: app.example.com -> "app"
                parts[..parts.len() - 2].join(".")
            } else {
                // No subdomain prefix: example.com -> ""
                String::new()
            }
        };

        print_substep(&format!("Checking zone for '{}'", base_domain));
        let zone_exists = rt.block_on(cf_provider.supports_automatic_challenges(&base_domain));
        if !zone_exists {
            println!();
            return Err(anyhow::anyhow!(
                "❌ Cloudflare zone not found for domain '{}'. \n\
                 Please ensure the domain '{}' is added to your Cloudflare account \n\
                 and the API token has DNS Edit permissions for this zone.",
                base_domain,
                base_domain
            ));
        }
        print_substep(&format!("{} Zone verified", "✓".bright_green()));

        // Detect or use provided server IP
        let server_ip = if let Some(ip) = &self.server_ip {
            print_substep(&format!("Using provided server IP: {}", ip.bright_cyan()));
            ip.clone()
        } else {
            print_spinner_step("Auto-detecting public IP");
            match rt.block_on(detect_public_ip()) {
                Ok(detected_ip) => {
                    print_spinner_done();
                    print_substep(&format!(
                        "Detected public IP: {}",
                        detected_ip.bright_cyan()
                    ));

                    // In non-interactive mode, use the detected IP without confirmation
                    if self.non_interactive {
                        detected_ip
                    } else {
                        // Ask for confirmation - IP is critical for DNS setup
                        println!();
                        if !ask_confirmation(&format!(
                            "   Is {} the correct public IP for this server? (y/n):",
                            detected_ip.bright_cyan()
                        ))? {
                            println!();
                            print!("   {} ", "Enter the correct IP address:".bright_white());
                            io::stdout().flush()?;
                            let mut custom_ip = String::new();
                            io::stdin().read_line(&mut custom_ip)?;
                            let custom_ip = custom_ip.trim().to_string();

                            // Validate the IP
                            if custom_ip.parse::<std::net::IpAddr>().is_err() {
                                return Err(anyhow::anyhow!(
                                    "❌ Invalid IP address: {}",
                                    custom_ip
                                ));
                            }
                            custom_ip
                        } else {
                            detected_ip
                        }
                    }
                }
                Err(e) => {
                    println!("failed");
                    println!();
                    return Err(anyhow::anyhow!(
                        "❌ {}\n\
                         Please provide the server's public IP using --server-ip=<IP>",
                        e
                    ));
                }
            }
        };
        println!();

        // Step 2: Initialize certificate services
        print_step(2, 8, "Initializing certificate services");

        // Set Let's Encrypt environment based on --letsencrypt-staging flag
        if self.letsencrypt_staging {
            print_substep(&format!(
                "{} Using Let's Encrypt staging environment",
                "ℹ".bright_blue()
            ));
        }

        let encryption_service_arc = encryption_service.clone();
        let repository: std::sync::Arc<dyn temps_domains::tls::CertificateRepository> =
            std::sync::Arc::new(DefaultCertificateRepository::new(
                db.clone(),
                encryption_service_arc.clone(),
            ));
        let cert_provider: std::sync::Arc<dyn temps_domains::tls::CertificateProvider> =
            std::sync::Arc::new(
                LetsEncryptProvider::new(repository.clone())
                    .with_environment(if self.letsencrypt_staging {
                        "staging"
                    } else {
                        "production"
                    })
                    .with_key_algorithm(rt.block_on(stored_key_algorithm(&db))?),
            );
        let acme_audit = AcmeAudit::new(db.as_ref(), &wildcard_domain);
        let domain_service = acme_audit.watch(DomainService::new(
            db.clone(),
            cert_provider,
            repository,
            encryption_service_arc,
        ));
        print_substep(&format!("{} Services ready", "✓".bright_green()));
        println!();

        // Step 3: Create or get existing domain
        print_step(3, 8, "Creating domain record");
        let domain = match rt.block_on(domain_service.create_domain(&wildcard_domain, "dns-01")) {
            Ok(d) => {
                print_substep(&format!(
                    "{} Domain '{}' registered",
                    "✓".bright_green(),
                    wildcard_domain
                ));
                rt.block_on(acme_audit.record(audit::DomainChange::Created));
                d
            }
            Err(e) => {
                // Domain might already exist
                if e.to_string().contains("already exists") {
                    print_substep(&format!(
                        "{} Domain already exists, using existing record",
                        "ℹ".bright_blue()
                    ));
                    rt.block_on(domains::find_live(db.as_ref(), &wildcard_domain))?
                        .ok_or_else(|| anyhow::anyhow!("Domain not found after creation error"))?
                } else {
                    println!();
                    return Err(anyhow::anyhow!("Failed to create domain: {}", e));
                }
            }
        };
        println!();

        let Some(acme_email) = issuance_contact(
            DomainService::can_reuse_serving_certificate(&domain),
            self.letsencrypt_email.as_deref(),
        )?
        else {
            println!(
                "   {} Domain '{}' already has a valid certificate!",
                "🎉".bright_green(),
                wildcard_domain.bright_cyan()
            );
            println!();

            // Update application settings with preview domain and external URL
            print_section("Application Settings");
            let preview_domain = extract_preview_domain(&wildcard_domain);
            rt.block_on(update_app_settings(
                db.as_ref(),
                &preview_domain,
                self.external_url.as_deref(),
                self.letsencrypt_email.as_deref(),
                self.tls_mode,
            ))?;
            print_success(&format!(
                "Preview domain set to: {}",
                preview_domain.bright_cyan()
            ));
            if let Some(ref url) = self.external_url {
                print_success(&format!("External URL set to: {}", url.bright_cyan()));
            }
            println!();

            return Ok(completion::Completion {
                user,
                password,
                wildcard_domain,
                non_interactive: self.non_interactive,
                password_was_provided: self.admin_password.is_some(),
                output_format: self.output_format,
            });
        };

        // Step 4: Request DNS-01 challenge from Let's Encrypt
        print_step(4, 8, "Requesting Let's Encrypt DNS-01 challenge");
        print_spinner_step("Contacting Let's Encrypt ACME server");
        let challenge_data = rt.block_on(acme_audit.observe(
            audit::DomainChange::Provisioned,
            domain_service.request_challenge(&wildcard_domain, acme_email),
        ))?;
        print_spinner_done();

        if challenge_data.status == "completed" {
            println!(
                "   {} Certificate provisioned immediately!",
                "🎉".bright_green()
            );
            println!();

            // Update application settings with preview domain and external URL
            print_section("Application Settings");
            let preview_domain = extract_preview_domain(&wildcard_domain);
            rt.block_on(update_app_settings(
                db.as_ref(),
                &preview_domain,
                self.external_url.as_deref(),
                self.letsencrypt_email.as_deref(),
                self.tls_mode,
            ))?;
            print_success(&format!(
                "Preview domain set to: {}",
                preview_domain.bright_cyan()
            ));
            if let Some(ref url) = self.external_url {
                print_success(&format!("External URL set to: {}", url.bright_cyan()));
            }
            println!();

            return Ok(completion::Completion {
                user,
                password,
                wildcard_domain,
                non_interactive: self.non_interactive,
                password_was_provided: self.admin_password.is_some(),
                output_format: self.output_format,
            });
        }

        print_substep(&format!(
            "{} Challenge received - {} TXT record(s) required",
            "✓".bright_green(),
            challenge_data.txt_records.len()
        ));
        println!();

        // Step 5: Auto-provision DNS TXT records via Cloudflare
        print_step(5, 8, "Creating DNS TXT records via Cloudflare");

        // First, clean up any existing TXT records from previous challenge attempts
        // This ensures we don't have stale records that could interfere with validation
        let unique_txt_names: std::collections::HashSet<_> = challenge_data
            .txt_records
            .iter()
            .map(|r| r.name.clone())
            .collect();

        for txt_name in &unique_txt_names {
            print_substep(&format!(
                "Cleaning up old TXT records for: {}",
                txt_name.bright_cyan()
            ));
            if let Err(e) = rt.block_on(cf_provider.remove_txt_record(&base_domain, txt_name)) {
                warn!("Failed to clean up old TXT records for {}: {}", txt_name, e);
                // Continue anyway - old records might not exist
            }
        }

        // Now create all the new TXT records for the current challenge
        for (idx, txt_record) in challenge_data.txt_records.iter().enumerate() {
            print_substep(&format!(
                "Adding TXT record {}/{}: {}",
                idx + 1,
                challenge_data.txt_records.len(),
                txt_record.name.bright_cyan()
            ));
            rt.block_on(cf_provider.set_txt_record(
                &base_domain,
                &txt_record.name,
                &txt_record.value,
            ))
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to create DNS TXT record '{}': {}",
                    txt_record.name,
                    e
                )
            })?;
        }
        print_substep(&format!("{} All TXT records created", "✓".bright_green()));
        println!();

        // Step 6: Wait for DNS propagation with active verification using multiple DNS servers
        print_step(6, 8, "Verifying DNS propagation across multiple servers");
        let propagation_checker = DnsPropagationChecker::new();

        // Build the full record name for checking (e.g., _acme-challenge.app.example.com)
        let expected_values: Vec<String> = challenge_data
            .txt_records
            .iter()
            .map(|r| r.value.clone())
            .collect();

        // Get the TXT record name (should be the same for all records in a wildcard challenge)
        let txt_record_name = if let Some(first_txt) = challenge_data.txt_records.first() {
            first_txt.name.clone()
        } else {
            format!("_acme-challenge.{}", wildcard_domain)
        };

        print_substep(&format!(
            "Checking TXT record: {}",
            txt_record_name.bright_cyan()
        ));
        print_substep(&format!(
            "Expected {} value(s), requiring 50% server agreement",
            expected_values.len()
        ));

        // Use active propagation verification with polling
        // Wait up to dns_propagation_wait seconds, polling every 10 seconds
        // Require at least 50% of DNS servers to see all records
        let propagation_result = rt.block_on(propagation_checker.wait_for_propagation(
            &txt_record_name,
            &expected_values,
            50, // min_propagation_percent
            self.dns_propagation_wait,
            10, // poll_interval_seconds
        ));

        match propagation_result {
            Some(result) => {
                // Display per-server results
                println!();
                print_substep("DNS Server Propagation Status:");
                for server_result in &result.server_results {
                    let status_icon = if server_result.found {
                        "✓".bright_green()
                    } else {
                        "✗".bright_red()
                    };
                    let error_info = server_result
                        .error
                        .as_ref()
                        .map(|e| format!(" ({})", e))
                        .unwrap_or_default();
                    print_substep(&format!(
                        "   {} {} ({}): {}{}",
                        status_icon,
                        server_result.server_name,
                        server_result.server_ip.bright_black(),
                        if server_result.found {
                            "Found".bright_green()
                        } else {
                            "Not found".bright_yellow()
                        },
                        error_info.bright_black()
                    ));
                }

                if result.is_propagated {
                    print_substep(&format!(
                        "{} DNS propagation verified: {}% of servers see the records",
                        "✓".bright_green(),
                        result.propagation_percentage
                    ));
                } else {
                    print_substep(&format!(
                        "{} Partial propagation: {}% of servers see the records (proceeding anyway)",
                        "⚠".bright_yellow(),
                        result.propagation_percentage
                    ));
                }
            }
            None => {
                print_substep(&format!(
                    "{} DNS propagation verification timed out (proceeding anyway)",
                    "⚠".bright_yellow()
                ));
            }
        }
        println!();

        // Step 7: Complete challenge and get certificate (with retries)
        print_step(7, 8, "Completing DNS challenge with Let's Encrypt");

        let mut certificate_success = false;
        let max_retries = self.ssl_max_retries;
        let retry_wait_seconds = self.ssl_retry_wait;

        // Store the current challenge data - will be updated on retry if we need a new order
        let mut current_challenge_data = challenge_data.clone();

        for attempt in 1..=max_retries {
            if attempt > 1 {
                print_substep(&format!(
                    "Retry {}/{} - creating new ACME order and waiting {} seconds for DNS propagation...",
                    attempt, max_retries, retry_wait_seconds
                ));

                // CRITICAL: On retry, we need to cancel the old order and create a new one
                // ACME orders move to 'invalid' state after validation failure and cannot be reused
                print_substep("Canceling previous order and requesting fresh challenge...");
                if let Err(e) = rt.block_on(acme_audit.observe(
                    audit::DomainChange::Provisioned,
                    domain_service.cancel_order(&wildcard_domain),
                )) {
                    warn!("Failed to cancel previous order (may not exist): {}", e);
                }

                // Request a new challenge (this creates a new ACME order)
                match rt.block_on(acme_audit.observe(
                    audit::DomainChange::Provisioned,
                    domain_service.request_challenge(&wildcard_domain, acme_email),
                )) {
                    Ok(new_challenge) => {
                        if new_challenge.status == "completed" {
                            // Certificate was issued immediately (unlikely but possible)
                            print_substep(&format!(
                                "{} Certificate provisioned!",
                                "✓".bright_green()
                            ));
                            certificate_success = true;
                            break;
                        }

                        // Update DNS TXT records for the new challenge
                        print_substep("Updating DNS TXT records for new challenge...");

                        // First, clean up old TXT records
                        for txt_record in &current_challenge_data.txt_records {
                            if let Err(e) = rt.block_on(
                                cf_provider.remove_txt_record(&base_domain, &txt_record.name),
                            ) {
                                warn!("Failed to remove old TXT record {}: {}", txt_record.name, e);
                            }
                        }

                        // Add new TXT records
                        for txt_record in &new_challenge.txt_records {
                            if let Err(e) = rt.block_on(cf_provider.set_txt_record(
                                &base_domain,
                                &txt_record.name,
                                &txt_record.value,
                            )) {
                                warn!("Failed to create TXT record {}: {}", txt_record.name, e);
                            }
                        }

                        current_challenge_data = new_challenge;
                        print_substep(&format!("{} New TXT records created", "✓".bright_green()));
                    }
                    Err(e) => {
                        print_substep(&format!(
                            "{} Failed to create new challenge: {}",
                            "⚠".bright_yellow(),
                            e
                        ));
                        // Continue with wait and retry anyway
                    }
                }

                // Wait for DNS propagation with active verification
                print_substep("Verifying DNS propagation for retry...");
                let retry_expected_values: Vec<String> = current_challenge_data
                    .txt_records
                    .iter()
                    .map(|r| r.value.clone())
                    .collect();
                let retry_txt_name = current_challenge_data
                    .txt_records
                    .first()
                    .map(|r| r.name.clone())
                    .unwrap_or_else(|| format!("_acme-challenge.{}", wildcard_domain));

                let retry_result = rt.block_on(propagation_checker.wait_for_propagation(
                    &retry_txt_name,
                    &retry_expected_values,
                    50, // min_propagation_percent
                    retry_wait_seconds,
                    10, // poll_interval_seconds
                ));

                if let Some(result) = retry_result {
                    // Show brief status for retry
                    for server_result in &result.server_results {
                        let status_icon = if server_result.found {
                            "✓".bright_green()
                        } else {
                            "✗".bright_red()
                        };
                        print_substep(&format!(
                            "   {} {}: {}",
                            status_icon,
                            server_result.server_name,
                            if server_result.found {
                                "Found"
                            } else {
                                "Not found"
                            }
                        ));
                    }
                    print_substep(&format!(
                        "Propagation: {}% of servers",
                        result.propagation_percentage
                    ));
                }
            }

            print_spinner_step(&format!(
                "Requesting certificate issuance (attempt {}/{})",
                attempt, max_retries
            ));
            match rt.block_on(acme_audit.observe(
                audit::DomainChange::OrderFinalized,
                domain_service.complete_challenge(&wildcard_domain, acme_email),
            )) {
                Ok(completed_domain) => {
                    print_spinner_done();
                    // Success means a cert is being served. "active_renewal_failed" also
                    // serves a cert, so accept any CERT_SERVING_STATUSES value (consistent
                    // with the pre-check above) rather than a bare == "active".
                    if temps_entities::domains::CERT_SERVING_STATUSES
                        .contains(&completed_domain.status.as_str())
                        && completed_domain.certificate.is_some()
                    {
                        print_substep(&format!(
                            "{} SSL certificate issued successfully!",
                            "✓".bright_green()
                        ));
                        certificate_success = true;
                        println!();

                        // Clean up DNS TXT records
                        print_substep("Cleaning up DNS TXT records...");
                        for txt_record in &current_challenge_data.txt_records {
                            if let Err(e) = rt.block_on(
                                cf_provider.remove_txt_record(&base_domain, &txt_record.name),
                            ) {
                                warn!("Failed to remove TXT record {}: {}", txt_record.name, e);
                            }
                        }
                        print_substep(&format!("{} DNS cleanup completed", "✓".bright_green()));
                        println!();
                        break;
                    } else {
                        print_substep(&format!(
                            "{} Certificate not ready yet (status: {})",
                            "⚠".bright_yellow(),
                            completed_domain.status
                        ));
                        if attempt == max_retries {
                            println!();
                        }
                    }
                }
                Err(e) => {
                    println!("failed");
                    if attempt < max_retries {
                        print_substep(&format!(
                            "{} Attempt {} failed: {}",
                            "⚠".bright_yellow(),
                            attempt,
                            e
                        ));
                    } else {
                        print_substep(&format!(
                            "{} All {} attempts failed. Certificate provisioning will need to be completed manually.",
                            "⚠".bright_yellow(),
                            max_retries
                        ));
                        println!();
                    }
                }
            }
        }

        // Step 8: Create DNS A records for routing traffic
        if self.skip_dns_records {
            print_step(8, 8, "DNS A record creation skipped (--skip-dns-records)");
            print_success("Skipping DNS A record creation as requested");
            println!();
        } else {
            print_step(8, 8, "Creating DNS A records for routing traffic");

            // Create wildcard A record (e.g., "*.app" for *.app.example.com)
            let wildcard_record_name = if subdomain_prefix.is_empty() {
                "*".to_string()
            } else {
                format!("*.{}", subdomain_prefix)
            };
            print_substep(&format!(
                "Creating A record: {} → {}",
                format!("{}.{}", wildcard_record_name, base_domain).bright_cyan(),
                server_ip.bright_yellow()
            ));
            if let Err(e) = rt.block_on(cf_provider.set_a_record(
                &base_domain,
                &wildcard_record_name,
                &server_ip,
            )) {
                warn!("Failed to create wildcard A record: {}", e);
                print_substep(&format!(
                    "{} Failed to create wildcard A record: {}",
                    "⚠".bright_yellow(),
                    e
                ));
            } else {
                print_substep(&format!("{} Wildcard A record created", "✓".bright_green()));
            }

            // Create base subdomain A record (e.g., "app" for app.example.com)
            // This allows direct access to the subdomain without wildcard
            if !subdomain_prefix.is_empty() {
                print_substep(&format!(
                    "Creating A record: {} → {}",
                    format!("{}.{}", subdomain_prefix, base_domain).bright_cyan(),
                    server_ip.bright_yellow()
                ));
                if let Err(e) = rt.block_on(cf_provider.set_a_record(
                    &base_domain,
                    &subdomain_prefix,
                    &server_ip,
                )) {
                    warn!("Failed to create subdomain A record: {}", e);
                    print_substep(&format!(
                        "{} Failed to create subdomain A record: {}",
                        "⚠".bright_yellow(),
                        e
                    ));
                } else {
                    print_substep(&format!(
                        "{} Subdomain A record created",
                        "✓".bright_green()
                    ));
                }
            }
            println!();
        }

        // Show warning if certificate wasn't provisioned but continue with setup
        if !certificate_success {
            println!(
                "{}",
                "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_yellow()
            );
            println!(
                "   {} {}",
                "⚠".bright_yellow(),
                "SSL certificate provisioning was not completed.".bright_yellow()
            );
            println!(
                "   {}",
                "You can complete it later via the admin panel.".bright_white()
            );
            println!(
                "   {}",
                "DNS TXT records have been left in place for retry.".bright_white()
            );
            println!(
                "{}",
                "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_yellow()
            );
            println!();
        }

        // Update application settings with preview domain and external URL
        print_section("Application Settings");
        let preview_domain = extract_preview_domain(&wildcard_domain);
        rt.block_on(update_app_settings(
            db.as_ref(),
            &preview_domain,
            self.external_url.as_deref(),
            self.letsencrypt_email.as_deref(),
            self.tls_mode,
        ))?;
        print_success(&format!(
            "Preview domain set to: {}",
            preview_domain.bright_cyan()
        ));
        if let Some(ref url) = self.external_url {
            print_success(&format!("External URL set to: {}", url.bright_cyan()));
        }
        println!();

        Ok(completion::Completion {
            user,
            password,
            wildcard_domain,
            non_interactive: self.non_interactive,
            password_was_provided: self.admin_password.is_some(),
            output_format: self.output_format,
        })
    }
}

/// Docker's address pool, configured once setup succeeded (the server is
/// not running yet, so a restart interrupts none of its work). Every sandbox
/// and workspace gets a Docker network of its own, and Docker's built-in
/// pools run out after about 31.
struct DockerPoolsStep {
    skip: bool,
    restart_requested: bool,
    interactive: bool,
    /// Keep stdout for the JSON result.
    json_output: bool,
}

impl DockerPoolsStep {
    /// Never fails setup: Temps works on the built-in pools, with fewer
    /// networks, and `temps doctor` reports it.
    fn run(&self) {
        use super::docker_pools::{self, EnsureOptions, Ensured};

        if self.skip || !cfg!(target_os = "linux") {
            return;
        }
        let interactive = self.interactive && docker_pools::stdin_is_terminal();
        let options = EnsureOptions {
            restart_requested: self.restart_requested,
            restart_unasked_when_empty: true,
            interactive,
        };
        let ask = || docker_pools::ask(docker_pools::RESTART_QUESTION);
        let outcome = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime.block_on(docker_pools::ensure(options, &ask)),
            Err(error) => Ok(Ensured::Skipped(format!(
                "could not start the async runtime: {error}"
            ))),
        };
        let line = match outcome {
            Ok(ensured) => ensured.describe(),
            Err(error) => format!(
                "Warning: {error}. Docker keeps its current address pools; `temps doctor \
                 docker-pools` checks them again."
            ),
        };
        if self.json_output {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On a private server the address is the one entered, or unknown: no
    /// lookup service is asked.
    #[tokio::test]
    async fn a_private_server_does_not_look_its_public_address_up() {
        let _private = temps_core::outbound::testing::private_server(true);
        let error = detect_public_ip().await.unwrap_err();
        let blocked = error.downcast_ref::<temps_core::outbound::OutboundBlocked>();
        assert_eq!(
            blocked.map(|blocked| blocked.call),
            Some(OutboundCall::PublicIpLookup),
            "{error}"
        );

        let _entered =
            temps_core::outbound::testing::public_address("203.0.113.7".parse().unwrap());
        assert_eq!(detect_public_ip().await.unwrap(), "203.0.113.7");
    }

    /// Everything setup does with the address needs IPv4, so an entered IPv6
    /// address does not stand in for it: a private server has none then.
    #[tokio::test]
    async fn an_entered_ipv6_address_is_not_used_for_ipv4_names() {
        let _private = temps_core::outbound::testing::private_server(true);
        let _entered =
            temps_core::outbound::testing::public_address("2001:4860:4860::8888".parse().unwrap());
        let error = detect_public_ip().await.unwrap_err();
        assert!(
            error.is::<temps_core::outbound::OutboundBlocked>(),
            "{error}"
        );
    }

    #[test]
    fn a_rejected_cloudflare_token_says_to_limit_it_to_the_domain_zone() {
        let message = cloudflare_token_rejected_message();
        assert!(message.contains("Zone:DNS:Edit"), "{message}");
        assert!(
            message.contains(&temps_ingress::reachability::plan::cloudflare_dns_token_url()),
            "{message}"
        );
        assert!(
            message.contains("set Zone Resources to your domain's zone only"),
            "{message}"
        );
    }
    use crate::host_audit::tests::{host_rows, test_db};
    use clap::Parser;

    #[tokio::test]
    async fn setup_rerun_preserves_admin_password() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.as_ref();
        let encryption = EncryptionService::new_from_password("test");
        UserService::new(test_db.db.clone(), std::sync::Arc::new(encryption))
            .initialize_roles()
            .await
            .unwrap();
        let email = "admin@example.com";
        use sea_orm::ConnectionTrait;
        db.execute_unprepared(
            "ALTER TABLE user_roles ADD CONSTRAINT reject_test_assignment CHECK (FALSE) NOT VALID",
        )
        .await
        .unwrap();
        assert!(create_admin_user(db, email, "Admin", None).await.is_err());
        assert!(users::Entity::find()
            .filter(users::Column::Email.eq(email))
            .one(db)
            .await
            .unwrap()
            .is_none());
        db.execute_unprepared("ALTER TABLE user_roles DROP CONSTRAINT reject_test_assignment")
            .await
            .unwrap();
        let AdminUserResult::Created(first, _) =
            create_admin_user(db, email, "Admin", None).await.unwrap()
        else {
            panic!("expected a fresh administrator")
        };
        // The first account brings the sign-in rules of a new installation.
        let rules = load_existing_app_settings(db).await.unwrap().unwrap();
        assert_eq!(
            rules.session_idle_minutes,
            Some(temps_config::NEW_INSTALLATION_SESSION_IDLE_MINUTES)
        );
        assert!(rules.second_factor_awaits_administrator);
        for supplied in [None, Some("different-password")] {
            let AdminUserResult::Existing(existing) =
                create_admin_user(db, email, "Admin", supplied)
                    .await
                    .unwrap()
            else {
                panic!("expected the original administrator")
            };
            assert_eq!(existing.password_hash, first.password_hash);
            assert_eq!(existing.updated_at, first.updated_at);
        }
        let rows = host_rows(db, "temps setup").await;
        assert_eq!(
            rows.len(),
            2,
            "neither the rolled-back attempt nor a rerun is a new account: {rows:?}"
        );
        assert_eq!(rows[1].0, "SETTINGS_UPDATED");
        assert_eq!(
            rows[1].1["changed_settings"],
            serde_json::json!(["second_factor_awaits_administrator", "session_idle_minutes"])
        );
        assert_eq!(rows[0].0, "USER_CREATED");
        assert_eq!(rows[0].1["target_user_id"], first.id);
        assert_eq!(rows[0].1["username"], "Admin");
        assert_eq!(rows[0].1["assigned_roles"], serde_json::json!(["admin"]));
        let hash = first.password_hash.as_deref().unwrap();
        assert!(!rows[0].1.to_string().contains(hash), "{}", rows[0].1);
    }

    #[tokio::test]
    async fn stored_provider_credentials_are_recorded_without_the_credential() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let encryption = std::sync::Arc::new(EncryptionService::new_from_password("test"));
        UserService::new(test_db.db.clone(), encryption.clone())
            .initialize_roles()
            .await
            .unwrap();
        let mut owners = Vec::new();
        for email in ["first@example.com", "second@example.com"] {
            let AdminUserResult::Created(user, _) =
                create_admin_user(db, email, "Admin", None).await.unwrap()
            else {
                panic!("expected a fresh administrator")
            };
            owners.push(user.id);
        }

        let dns = create_dns_provider(
            db,
            &encryption,
            &DnsProviderType::Cloudflare,
            ProviderCredentials::Cloudflare(CloudflareCredentials {
                api_token: "dns-token-value".to_string(),
                account_id: None,
            }),
        )
        .await
        .unwrap();
        let mut connection = None;
        // The same owner twice, then another one: only changes are recorded.
        for owner in [owners[0], owners[0], owners[1]] {
            connection = Some(
                create_git_provider(db, &encryption, "git-token-value", "octo", owner)
                    .await
                    .unwrap(),
            );
        }
        let connection = connection.unwrap();

        let rows: Vec<_> = host_rows(db, "temps setup")
            .await
            .into_iter()
            .filter(|(name, _)| name != "USER_CREATED" && name != "SETTINGS_UPDATED")
            .collect();
        let operations: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            operations,
            [
                "DNS_PROVIDER_CREATED",
                "GIT_PROVIDER_CREATED",
                "GIT_CONNECTION_CREATED",
                "GIT_CONNECTION_OWNER_CHANGED",
            ]
        );
        assert_eq!(rows[0].1["provider_id"], dns.id);
        assert_eq!(rows[0].1["provider_type"], "cloudflare");
        assert_eq!(rows[1].1["auth_method"], "pat");
        assert_eq!(rows[2].1["account_name"], "octo");
        assert_eq!(rows[2].1["owner_user_id"], owners[0]);
        assert_eq!(rows[3].1["connection_id"], connection.id);
        assert_eq!(rows[3].1["owner_user_id"], owners[1]);
        for (_, data) in &rows {
            let text = data.to_string();
            assert!(!text.contains("token-value"), "{text}");
            assert!(!text.contains(&dns.credentials), "{text}");
        }
    }

    /// Another setup makes the same change while this one waits.
    #[tokio::test]
    async fn an_owner_already_changed_meanwhile_is_not_recorded_again() {
        use sea_orm::TransactionTrait;
        use temps_entities::git_provider_connections;
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let encryption = std::sync::Arc::new(EncryptionService::new_from_password("test"));
        UserService::new(test_db.db.clone(), encryption.clone())
            .initialize_roles()
            .await
            .unwrap();
        let mut owners = Vec::new();
        for email in ["first@example.com", "second@example.com"] {
            let AdminUserResult::Created(user, _) =
                create_admin_user(db, email, "Admin", None).await.unwrap()
            else {
                panic!("expected a fresh administrator")
            };
            owners.push(user.id);
        }
        let setup = |owner| create_git_provider(db, &encryption, "git-token-value", "octo", owner);
        let connection = setup(owners[0]).await.unwrap();

        let other = db.begin().await.unwrap();
        let mut changed: git_provider_connections::ActiveModel = connection.into();
        changed.user_id = Set(Some(owners[1]));
        changed.update(&other).await.unwrap();
        let (connection, ()) = tokio::join!(setup(owners[1]), async {
            crate::host_audit::tests::wait_for_lock_wait(db).await;
            other.commit().await.unwrap();
        });
        assert_eq!(connection.unwrap().user_id, Some(owners[1]));
        let rows = host_rows(db, "temps setup").await;
        assert!(
            rows.iter()
                .all(|(operation, _)| operation != "GIT_CONNECTION_OWNER_CHANGED"),
            "{rows:?}"
        );
    }

    #[tokio::test]
    async fn only_the_settings_setup_changed_are_recorded() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        for _ in 0..2 {
            update_app_settings(
                db,
                "apps.example.com",
                Some("https://manager.example.com"),
                None,
                TlsMode::External,
            )
            .await
            .unwrap();
        }
        let rows = host_rows(db, "temps setup").await;
        assert_eq!(rows.len(), 1, "a rerun that changes nothing: {rows:?}");
        assert_eq!(rows[0].0, "SETTINGS_UPDATED");
        assert_eq!(
            rows[0].1["changed_settings"],
            serde_json::json!([
                "external_tls",
                "external_url",
                "on_demand_tls",
                "preview_domain",
                "setup_complete"
            ])
        );
    }

    /// The token and the webhook secret are encrypted, the way the server reads
    /// them.
    #[tokio::test]
    async fn setup_stores_no_readable_git_credentials() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.as_ref();
        let encryption = EncryptionService::new_from_password("test");
        UserService::new(
            test_db.db.clone(),
            std::sync::Arc::new(EncryptionService::new_from_password("test")),
        )
        .initialize_roles()
        .await
        .unwrap();
        let AdminUserResult::Created(admin, _) =
            create_admin_user(db, "admin@example.com", "Admin", None)
                .await
                .unwrap()
        else {
            panic!("expected a fresh administrator")
        };

        let created = create_git_provider(db, &encryption, "SECRET-token", "octocat", admin.id)
            .await
            .unwrap();
        let stored = temps_entities::git_providers::Entity::find_by_id(created.provider_id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert!(!stored.auth_config.to_string().contains("SECRET"));
        assert_eq!(
            temps_git::services::provider_secrets::open(&encryption, &stored.auth_config).unwrap(),
            serde_json::json!({ "token": "SECRET-token" })
        );
        let webhook_secret = encryption
            .decrypt_string(stored.webhook_secret.as_deref().unwrap())
            .expect("the webhook secret is encrypted");
        assert_eq!(webhook_secret.len(), 64);
    }

    /// Importing a certificate over a domain whose ACME or on-demand attempts
    /// failed leaves no trace of that failure: the console would otherwise
    /// show a stale cause next to a working certificate, and the next
    /// on-demand failure would start high on the backoff ladder.
    #[tokio::test]
    async fn importing_a_certificate_clears_the_previous_failure() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.as_ref();
        let now = chrono::Utc::now();
        domains::ActiveModel {
            domain: Set("imported.example.com".to_string()),
            status: Set("on_demand_failed".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            last_error: Set(Some("connection refused".to_string())),
            last_error_type: Set(Some("challenge_mismatch".to_string())),
            failure_cause: Set(Some("unreachable".to_string())),
            on_demand_backoff_until: Set(Some(now + chrono::Duration::hours(4))),
            on_demand_failure_streak: Set(4),
            on_demand_last_failure_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("failed domain inserted");
        let ordered = temps_entities::domains::find_live(db, "imported.example.com")
            .await
            .expect("lookup")
            .expect("the domain");
        temps_entities::acme_orders::ActiveModel {
            order_url: Set("https://ca.example.test/order/1".to_string()),
            domain_id: Set(ordered.id),
            email: Set("ops@example.com".to_string()),
            status: Set("pending".to_string()),
            identifiers: Set(serde_json::json!([])),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("order inserted");
        let encryption = EncryptionService::new(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .expect("test key");

        let imported = import_external_certificate(
            db,
            &encryption,
            "imported.example.com",
            "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
            "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----\n",
            now + chrono::Duration::days(90),
        )
        .await
        .expect("import succeeds");

        assert_eq!(imported.status, "active");
        assert_eq!(imported.verification_method, "manual");
        assert_eq!(imported.last_error, None);
        assert_eq!(imported.last_error_type, None);
        assert_eq!(imported.failure_cause, None);
        assert_eq!(imported.on_demand_backoff_until, None);
        assert_eq!(imported.on_demand_failure_streak, 0);
        assert_eq!(imported.on_demand_last_failure_at, None);

        let rows = host_rows(db, "temps setup").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "DOMAIN_CERTIFICATE_IMPORTED");
        assert_eq!(rows[0].1["domain"], "imported.example.com");
        assert_eq!(rows[0].1["replaced"], false, "it had none yet");

        // The order placed before it can no longer be finalized over it.
        let order = temps_entities::acme_orders::Entity::find()
            .one(db)
            .await
            .expect("lookup")
            .expect("the order stays");
        assert_eq!(order.status, temps_entities::acme_orders::STATUS_INVALID);
    }

    fn parse_setup(extra_args: &[&str]) -> Box<SetupCommand> {
        let mut args = vec!["temps", "setup", "--database-url", "postgres://example"];
        args.extend_from_slice(extra_args);
        let cli = crate::Cli::try_parse_from(args).expect("setup arguments should parse");
        let crate::Commands::Setup(command) = cli.command else {
            panic!("expected setup command");
        };
        command
    }

    #[test]
    fn console_access_flags_repeat_or_take_commas() {
        let command = parse_setup(&[
            "--console-allowed-ip",
            "203.0.113.0/24,10.0.0.0/8",
            "--console-allowed-ip",
            "192.0.2.1",
            "--console-allowed-host",
            "console.example.com",
        ]);
        assert_eq!(
            command.console_access.console_allowed_ip,
            ["203.0.113.0/24", "10.0.0.0/8", "192.0.2.1"]
        );
        assert!(command.console_access.validate().is_ok());
        assert!(
            parse_setup(&["--console-allowed-host", "https://console.example.com"])
                .console_access
                .validate()
                .is_err()
        );
    }

    #[test]
    fn public_detection_rejects_private_and_reserved_echo_results() {
        for address in [
            "127.0.0.1",
            "192.168.1.1",
            "203.0.113.10",
            "2001:db8::1",
            "::1",
        ] {
            assert!(
                !is_public_setup_origin(address.parse().unwrap()),
                "{address}"
            );
        }
    }

    #[test]
    fn eager_dns_uses_the_resolved_contact_and_explains_a_missing_one() {
        let mut cmd = parse_setup(&[
            "--email",
            "certs@example.com",
            "--admin-email",
            "admin@example.com",
        ]);
        cmd.resolve_installation_inputs().unwrap();
        cmd.resolve_acme_contact("admin@example.com", Some("old@example.com"))
            .unwrap();
        assert_eq!(
            issuance_contact(false, cmd.letsencrypt_email.as_deref()).unwrap(),
            Some("certs@example.com")
        );
        let mut unset = parse_setup(&[]);
        unset.resolve_acme_contact("admin@localhost", None).unwrap();
        assert!(issuance_contact(false, unset.letsencrypt_email.as_deref())
            .unwrap_err()
            .to_string()
            .contains("--letsencrypt-email"));
    }

    #[test]
    fn unattended_email_flags_override_saved_contacts() {
        let mut setup = parse_setup(&["--yes", "--email", "owner@example.com"]);
        assert!(setup.auto);
        setup.resolve_installation_inputs().unwrap();
        setup.apply_auto_defaults();
        assert!(setup.non_interactive);
        let admin = setup.admin_email.clone().unwrap();
        setup
            .resolve_acme_contact(&admin, Some("previous@example.com"))
            .unwrap();
        assert_eq!(admin, "owner@example.com");
        assert_eq!(
            setup.letsencrypt_email.as_deref(),
            Some("owner@example.com")
        );

        let mut separate = parse_setup(&[
            "--email",
            "owner@example.com",
            "--admin-email",
            "admin@example.com",
            "--letsencrypt-email",
            "certs@example.com",
        ]);
        separate.resolve_installation_inputs().unwrap();
        assert_eq!(separate.admin_email.as_deref(), Some("admin@example.com"));
        assert_eq!(
            separate.letsencrypt_email.as_deref(),
            Some("certs@example.com")
        );
    }

    #[test]
    fn repository_scoped_github_token_does_not_require_user_identity() {
        validate_github_token_probe(
            reqwest::StatusCode::OK,
            Some(4_999),
            "no additional details".to_string(),
        )
        .expect("the token-compatible probe should accept the credential");

        let identity = github_identity_from_response(
            reqwest::StatusCode::FORBIDDEN,
            &serde_json::json!({"message": "Resource not accessible by integration"}),
            Some("ci-actor"),
        )
        .expect("missing user identity must not invalidate a repository-scoped token");

        assert_eq!(identity.username, "ci-actor");
        assert!(identity
            .identity_warning
            .as_deref()
            .is_some_and(|warning| warning.contains("Repository permissions will be checked")));
    }

    #[test]
    fn github_token_probe_distinguishes_permission_and_rate_limit_failures() {
        let denied = validate_github_token_probe(
            reqwest::StatusCode::FORBIDDEN,
            Some(4_999),
            "Resource not accessible by integration".to_string(),
        )
        .expect_err("a non-rate-limited 403 must be a permission error");
        assert!(matches!(
            denied,
            GitHubTokenVerificationError::PermissionDenied { .. }
        ));
        assert!(denied.to_string().contains("Metadata: read"));

        let limited = validate_github_token_probe(
            reqwest::StatusCode::FORBIDDEN,
            Some(0),
            "API rate limit exceeded".to_string(),
        )
        .expect_err("an exhausted rate-limit response must stay distinct");
        assert!(matches!(limited, GitHubTokenVerificationError::RateLimited));
    }

    #[test]
    fn github_token_probe_reports_invalid_credentials_without_scope_claims() {
        let error = validate_github_token_probe(
            reqwest::StatusCode::UNAUTHORIZED,
            None,
            "Bad credentials".to_string(),
        )
        .expect_err("401 must reject the credential");

        let message = error.to_string();
        assert!(message.contains("invalid or expired"));
        assert!(message.contains("Bad credentials"));
        assert!(!message.contains("repo' (full access)"));
    }

    #[test]
    fn github_identity_probe_does_not_hide_upstream_or_rate_limit_failures() {
        let upstream = github_identity_from_response(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            &serde_json::json!({"message": "server error"}),
            Some("ci-actor"),
        )
        .expect_err("an upstream failure must not be presented as verified identity metadata");
        assert!(matches!(
            upstream,
            GitHubTokenVerificationError::Upstream { .. }
        ));

        let limited = github_identity_from_response(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &serde_json::json!({"message": "rate limit"}),
            Some("ci-actor"),
        )
        .expect_err("a rate-limit failure must remain actionable");
        assert!(matches!(limited, GitHubTokenVerificationError::RateLimited));
    }

    #[test]
    fn generated_domain_validates_the_dns_suffix() {
        let address = "203.0.113.10";
        assert_eq!(
            generated_domain_for(address, "example.com").unwrap(),
            "203-0-113-10.example.com"
        );
        for suffix in ["", "https://example.com", "*.example.com", "a..example.com"] {
            assert!(generated_domain_for(address, suffix).is_err());
        }
        let mut settings = AppSettings::default();
        configure_on_demand_tls(&mut settings, "192-168-1-1.sslip.io", TlsMode::Auto);
        assert!(!settings.on_demand_tls.enabled);
    }

    /// Pins the dashed spelling. Reverting this to the dotted form still
    /// compiles and passes every other check, while silently making every
    /// generated app hostname on a quick-start install resolve to a third
    /// party — so the behaviour needs an assertion, not just a comment.
    #[test]
    fn sslip_domain_uses_the_dashed_ip_spelling() {
        assert_eq!(
            generated_domain_for("127.0.0.1", "sslip.io").expect("IPv4 should produce a domain"),
            "127-0-0-1.sslip.io"
        );
        assert_eq!(
            generated_domain_for("203.0.113.42", "sslip.io").expect("IPv4 should produce a domain"),
            "203-0-113-42.sslip.io"
        );
        // The generated base must stay loopback-detectable, or `temps setup`
        // would advertise on-demand TLS for a zone Let's Encrypt can't reach.
        assert!(is_loopback_zone(
            &generated_domain_for("127.0.0.1", "sslip.io").expect("IPv4 should produce a domain")
        ));
        assert!(!is_loopback_zone(
            &generated_domain_for("203.0.113.42", "sslip.io")
                .expect("IPv4 should produce a domain")
        ));
        assert!(generated_domain_for("2001:db8::1", "sslip.io")
            .expect_err("IPv6 should require an explicit wildcard domain")
            .to_string()
            .contains("currently require IPv4"));
    }

    #[test]
    fn missing_domain_defaults_to_sslip_without_dns_or_eager_ssl() {
        let mut command = parse_setup(&[
            "--admin-email",
            "admin@example.com",
            "--server-ip",
            "203.0.113.42",
            "--external-url",
            "https://console.example.com",
        ]);

        command.apply_sslip_domain_defaults("203.0.113.42".to_string(), "203-0-113-42.sslip.io");

        assert_eq!(
            command.wildcard_domain.as_deref(),
            Some("*.203-0-113-42.sslip.io")
        );
        assert_eq!(command.server_ip.as_deref(), Some("203.0.113.42"));
        assert!(command.skip_ssl);
        assert!(command.skip_dns_records);
        assert_eq!(
            command.external_url.as_deref(),
            Some("https://console.example.com"),
            "an explicit external URL must not be overwritten"
        );
    }

    #[test]
    fn sslip_defaults_set_the_http_external_url_when_it_is_absent() {
        let mut command = parse_setup(&[
            "--admin-email",
            "admin@example.com",
            "--server-ip",
            "1.1.1.1",
        ]);

        command.apply_sslip_domain_defaults("1.1.1.1".to_string(), "1-1-1-1.sslip.io");

        assert_eq!(command.server_ip.as_deref(), Some("1.1.1.1"));
        assert_eq!(
            command.external_url.as_deref(),
            Some("http://1-1-1-1.sslip.io")
        );
    }

    #[test]
    fn auto_defaults_do_not_replace_an_explicit_domain() {
        let mut command = parse_setup(&[
            "--auto",
            "--wildcard-domain",
            "*.apps.example.com",
            "--admin-email",
            "owner@example.com",
        ]);

        command.apply_auto_defaults();

        assert_eq!(
            command.wildcard_domain.as_deref(),
            Some("*.apps.example.com")
        );
        assert_eq!(command.admin_email.as_deref(), Some("owner@example.com"));
        assert!(command.non_interactive);
        assert!(command.skip_ssl);
        assert!(command.skip_dns_records);
        assert!(command.skip_git);
    }

    #[test]
    fn acme_contact_precedence_is_explicit_then_existing_then_admin() {
        let mut command = parse_setup(&["--admin-email", "owner@example.com"]);
        command
            .resolve_acme_contact("owner@example.com", None)
            .expect("a deliverable admin email should be accepted");
        assert_eq!(
            command.letsencrypt_email.as_deref(),
            Some("owner@example.com")
        );

        command.letsencrypt_email = None;
        command
            .resolve_acme_contact("new-owner@example.com", Some("certs@example.net"))
            .expect("an existing contact should be preserved");
        assert_eq!(
            command.letsencrypt_email.as_deref(),
            Some("certs@example.net")
        );

        command.letsencrypt_email = Some("certs@example.net".to_string());
        command
            .resolve_acme_contact("owner@example.com", Some("old@example.org"))
            .expect("an explicit contact should take precedence");
        assert_eq!(
            command.letsencrypt_email.as_deref(),
            Some("certs@example.net")
        );

        command.letsencrypt_email = None;
        command
            .resolve_acme_contact(" ADMIN@LOCALHOST ", None)
            .expect("a placeholder admin email should leave TLS unconfigured");
        assert_eq!(command.letsencrypt_email, None);

        command.letsencrypt_email = Some("not-an-email".to_string());
        assert!(command
            .resolve_acme_contact("owner@example.com", None)
            .expect_err("an invalid explicit contact must fail setup")
            .to_string()
            .contains("deliverable email"));
    }

    #[test]
    fn on_demand_tls_is_enabled_for_a_public_zone_without_waiting_for_a_contact() {
        let mut settings = AppSettings::default();
        assert!(settings.letsencrypt.email.is_none());

        configure_on_demand_tls(&mut settings, " 1-1-1-1.SSLIP.IO ", TlsMode::Auto);
        assert!(settings.on_demand_tls.enabled);
        assert_eq!(
            settings.on_demand_tls.zone.as_deref(),
            Some("1-1-1-1.sslip.io")
        );

        settings.letsencrypt.email = Some("certs@example.com".to_string());
        configure_on_demand_tls(&mut settings, "apps.example.com", TlsMode::Auto);
        assert!(settings.on_demand_tls.enabled);
        assert_eq!(
            settings.on_demand_tls.zone.as_deref(),
            Some("apps.example.com")
        );

        configure_on_demand_tls(&mut settings, "127-0-0-1.sslip.io", TlsMode::Auto);
        assert!(!settings.on_demand_tls.enabled);
        assert_eq!(settings.on_demand_tls.zone, None);

        configure_on_demand_tls(&mut settings, "192-168-1-10.sslip.io", TlsMode::Auto);
        assert!(!settings.on_demand_tls.enabled);
        assert_eq!(settings.on_demand_tls.zone, None);

        configure_on_demand_tls(&mut settings, "localhost", TlsMode::Auto);
        assert!(!settings.on_demand_tls.enabled);
    }

    #[test]
    fn external_tls_clears_existing_on_demand_issuance() {
        let mut settings = AppSettings {
            console_force_https: Some(true),
            ..Default::default()
        };
        configure_on_demand_tls(&mut settings, "apps.example.com", TlsMode::Auto);
        assert!(settings.on_demand_tls.enabled);
        configure_on_demand_tls(&mut settings, "apps.example.com", TlsMode::External);
        let stored = AppSettings::from_json(settings.to_json());
        assert!(!stored.on_demand_tls.enabled);
        assert_eq!(stored.on_demand_tls.zone, None);
        // The installation-wide origin gate suppresses redirects in external
        // mode without erasing the operator's preference for a later auto run.
        assert_eq!(stored.console_force_https, Some(true));
    }

    #[test]
    fn external_tls_preserves_custom_domain_and_public_https_url() {
        let mut command = parse_setup(&[
            "--tls-mode",
            "external",
            "--wildcard-domain",
            "*.apps.example.com",
            "--external-url",
            "https://manager.example.com",
            "--skip-dns-records",
            "--admin-email",
            "admin@example.com",
        ]);
        command.resolve_installation_inputs().unwrap();
        assert!(command.skip_ssl);
        assert!(command.skip_dns_records);
        assert!(command.server_ip.is_none());
        assert!(command.dns_provider.is_none());
        assert_eq!(
            command.wildcard_domain.as_deref(),
            Some("*.apps.example.com")
        );
        assert_eq!(
            command.external_url.as_deref(),
            Some("https://manager.example.com")
        );
    }

    #[test]
    fn skip_ssl_keeps_on_demand_tls_separate_from_external_mode() {
        let command = parse_setup(&["--skip-ssl"]);
        assert_eq!(command.tls_mode, TlsMode::Auto);
    }

    #[test]
    fn external_tls_rejects_incomplete_configuration_before_setup() {
        let mut command = parse_setup(&["--tls-mode", "external"]);
        assert!(command
            .resolve_installation_inputs()
            .unwrap_err()
            .to_string()
            .contains("requires --wildcard-domain and --external-url"));
    }

    #[test]
    fn admin_password_file_preserves_spaces_and_removes_line_ending() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("admin-password");
        fs::write(&path, " test password with spaces \r\n").unwrap();
        let mut command = parse_setup(&["--admin-password-file", path.to_str().unwrap()]);
        command.resolve_installation_inputs().unwrap();
        assert_eq!(
            command.admin_password.as_deref(),
            Some(" test password with spaces ")
        );
        fs::write(&path, "").unwrap();
        assert!(command.resolve_installation_inputs().is_err());
    }

    #[test]
    fn external_tls_rejects_domains_without_a_wildcard_prefix() {
        for domain in ["apps.example.com", "*apps.example.com", "*."] {
            let mut command = parse_setup(&[
                "--tls-mode",
                "external",
                "--wildcard-domain",
                domain,
                "--external-url",
                "https://manager.example.com",
            ]);
            assert!(command.resolve_installation_inputs().is_err(), "{domain}");
            assert!(!command.skip_ssl);
        }
    }

    #[tokio::test]
    async fn setup_persists_external_tls_and_clears_it_when_returning_to_auto() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        for (mode, enabled) in [(TlsMode::External, true), (TlsMode::Auto, false)] {
            let now = chrono::Utc::now();
            let row = settings::Model {
                id: 1,
                data: serde_json::json!({
                    "external_tls": !enabled,
                    "admin_gate": {"enabled": true},
                }),
                created_at: now,
                updated_at: now,
            };
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[row.clone()], [row]])
                .into_connection();
            update_app_settings(
                &db,
                "apps.example.com",
                Some("https://manager.example.com"),
                None,
                mode,
            )
            .await
            .expect("save TLS settings");
            let writes = db.into_transaction_log();
            let update = writes
                .iter()
                .flat_map(|transaction| transaction.statements())
                .find(|statement| statement.sql.starts_with("UPDATE "))
                .expect("settings update");
            let saved = update
                .values
                .as_ref()
                .expect("bound settings values")
                .0
                .iter()
                .find_map(|value| match value {
                    sea_orm::sea_query::Value::Json(Some(data)) => Some(data.as_ref()),
                    _ => None,
                })
                .expect("bound settings JSON");
            assert_eq!(saved["external_tls"], serde_json::json!(enabled));
            assert_eq!(saved["admin_gate"]["enabled"], serde_json::json!(true));
        }
    }

    #[tokio::test]
    async fn setup_orders_certificates_with_the_key_already_chosen() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let now = chrono::Utc::now();
        let row = |data| settings::Model {
            id: 1,
            data,
            created_at: now,
            updated_at: now,
        };
        for (stored, expected) in [
            (vec![], CertificateKeyAlgorithm::EcdsaP384),
            (
                vec![row(
                    serde_json::json!({"letsencrypt": {"environment": "staging"}}),
                )],
                CertificateKeyAlgorithm::EcdsaP384,
            ),
            (
                vec![row(
                    serde_json::json!({"letsencrypt": {"key_algorithm": "ecdsa-p256"}}),
                )],
                CertificateKeyAlgorithm::EcdsaP256,
            ),
        ] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([stored])
                .into_connection();
            assert_eq!(stored_key_algorithm(&db).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn a_refused_settings_change_fails_setup_and_stores_nothing() {
        use sea_orm::{DatabaseBackend, MockDatabase};

        crate::commands::settings_guard_test::refuse_marked_settings();
        let now = chrono::Utc::now();
        let row = settings::Model {
            id: 1,
            data: crate::commands::settings_guard_test::marked(serde_json::json!({})),
            created_at: now,
            updated_at: now,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[row]])
            .into_connection();
        let error = update_app_settings(&db, "apps.example.com", None, None, TlsMode::External)
            .await
            .expect_err("the settings change is refused");
        assert!(
            error.to_string().contains("Not on this instance."),
            "{error}"
        );
        assert!(!db
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .any(|statement| statement.sql.starts_with("UPDATE ")));
    }

    #[test]
    fn admin_password_file_requires_eight_unicode_characters() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("admin-password");
        for (password, accepted) in [("éééé", false), ("🐙🐙", false), ("éééééééé", true)]
        {
            fs::write(&path, password).unwrap();
            let mut command = parse_setup(&["--admin-password-file", path.to_str().unwrap()]);
            assert_eq!(command.resolve_installation_inputs().is_ok(), accepted);
        }
    }

    #[test]
    fn external_tls_rejects_imported_certs_and_invalid_origins() {
        for extra in [
            vec!["--wildcard-domain-cert", "/unused/cert.pem"],
            vec!["--external-url", "ftp://manager.example.com"],
            vec![
                "--external-url",
                "https://user:password@manager.example.com",
            ],
            vec!["--external-url", "https://manager.example.com/subpath"],
            vec!["--wildcard-domain", "*.invalid..example.com"],
        ] {
            let mut args = vec![
                "--tls-mode",
                "external",
                "--wildcard-domain",
                "*.apps.example.com",
                "--external-url",
                "https://manager.example.com",
            ];
            // Replace rather than repeat a clap argument.
            if let Some(index) = args.iter().position(|arg| *arg == extra[0]) {
                args[index + 1] = extra[1];
            } else {
                args.extend(extra);
            }
            let mut command = parse_setup(&args);
            assert!(command.resolve_installation_inputs().is_err());
        }
    }

    #[test]
    fn password_file_rejects_multiline_and_missing_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("admin-password");
        let mut command = parse_setup(&["--admin-password-file", path.to_str().unwrap()]);
        assert!(command.resolve_installation_inputs().is_err());
        fs::write(&path, "first password\nsecond password").unwrap();
        assert!(command.resolve_installation_inputs().is_err());
    }

    #[test]
    fn completed_setup_domain_requires_explicit_confirmation_on_rerun() {
        let mut settings = AppSettings::default();
        assert_eq!(completed_preview_domain(&settings), None);

        settings.preview_domain = " apps.example.com ".to_string();
        assert_eq!(
            completed_preview_domain(&settings).as_deref(),
            Some("apps.example.com"),
            "legacy settings rows with a custom domain must be protected"
        );

        settings.setup_complete = true;
        assert_eq!(
            completed_preview_domain(&settings).as_deref(),
            Some("apps.example.com")
        );
    }

    #[test]
    fn test_is_loopback_zone() {
        assert!(is_loopback_zone("127.0.0.1.sslip.io"));
        assert!(is_loopback_zone("localhost"));
        assert!(is_loopback_zone("foo.localhost"));
        assert!(is_loopback_zone("127-0-0-1.sslip.io"));
        assert!(!is_loopback_zone("1.2.3.4.sslip.io"));
        assert!(!is_loopback_zone("example.com"));
        assert!(is_loopback_zone("localho.st"));
        assert!(is_loopback_zone("*.localho.st"));
        assert!(is_loopback_zone("app.localho.st"));
        assert!(!is_loopback_zone("localho.st.example.com"));
    }

    #[test]
    fn test_dns_provider_type_display() {
        assert_eq!(DnsProviderType::Cloudflare.to_string(), "cloudflare");
        assert_eq!(DnsProviderType::Route53.to_string(), "route53");
        assert_eq!(DnsProviderType::DigitalOcean.to_string(), "digitalocean");
        assert_eq!(DnsProviderType::Azure.to_string(), "azure");
        assert_eq!(DnsProviderType::Gcp.to_string(), "gcp");
    }

    #[test]
    fn test_generate_secure_password() {
        let password = generate_secure_password();
        assert_eq!(password.len(), 16);

        // Ensure it contains valid characters
        let valid_chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*";
        for c in password.chars() {
            assert!(
                valid_chars.contains(c),
                "Invalid character in password: {}",
                c
            );
        }
    }

    #[test]
    fn test_passwords_are_unique() {
        let password1 = generate_secure_password();
        let password2 = generate_secure_password();
        assert_ne!(password1, password2);
    }
}
