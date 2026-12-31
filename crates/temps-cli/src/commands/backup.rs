// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use clap::{Args, Subcommand};
use colored::Colorize;
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::info;

use super::backup_restore_sql::{self, BackupRowCheck, RestoreTarget};
use super::backup_restore_summary;
use crate::host_audit::{self, operations as audit};

/// `server_config_encryption` written by servers before F-009: AES-256-GCM keyed by
/// an unsalted SHA-256 of the S3 secret. Still accepted so old recovery sets restore.
const SERVER_CONFIG_ENCRYPTION_LEGACY_SHA256: &str = "aes-256-gcm+s3-secret-sha256";
/// Current `server_config_encryption`: AES-256-GCM keyed by Argon2id(S3 secret, random salt).
const SERVER_CONFIG_ENCRYPTION_ARGON2ID: &str = "aes-256-gcm+s3-secret-argon2id";

#[derive(Deserialize, Serialize, Debug)]
struct BackupIndex {
    backups: Vec<BackupEntry>,
    last_updated: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
struct BackupEntry {
    id: i32,
    backup_id: String,
    name: String,
    #[serde(rename = "type")]
    backup_type: String,
    created_at: String,
    size_bytes: i64,
    location: String,
    metadata_location: String,
}

#[derive(Deserialize, Serialize, Debug)]
struct BackupMetadata {
    #[serde(default)]
    recovery_set_version: Option<u32>,
    #[serde(default)]
    complete: Option<bool>,
    backup_id: String,
    name: String,
    #[serde(rename = "type")]
    backup_type: String,
    created_at: String,
    size_bytes: i64,
    #[serde(default)]
    artifact_sha256: Option<String>,
    #[serde(default)]
    server_config: Option<String>,
    #[serde(default)]
    server_config_encrypted: Option<String>,
    #[serde(default)]
    server_config_encryption: Option<String>,
    #[serde(default)]
    manifest_authentication: Option<String>,
    external_service_backups: Vec<ExternalServiceBackup>,
}

#[derive(Deserialize, Serialize, Debug)]
struct ExternalServiceBackup {
    backup_id: i32,
    service_id: i32,
    s3_location: String,
    state: String,
    size_bytes: Option<i64>,
    #[serde(rename = "type")]
    backup_type: String,
    metadata: ExternalServiceMetadata,
}

#[derive(Deserialize, Serialize, Debug)]
struct ExternalServiceMetadata {
    service_type: String,
    service_name: String,
}

struct ExternalServiceRestoreInput<'a> {
    /// The command that runs the restore, for its audit record.
    actor: temps_core::host_actor::HostCommandActor,
    manager: &'a temps_providers::ExternalServiceManager,
    s3_client: &'a aws_sdk_s3::Client,
    s3_credentials: &'a temps_providers::S3Credentials,
    external_backup: &'a ExternalServiceBackup,
    backup_model: &'a temps_entities::backups::Model,
    service_model: &'a temps_entities::external_services::Model,
    database: &'a sea_orm::DatabaseConnection,
    decrypted_config: &'a str,
    records: temps_providers::services::RestoreRecords,
}

#[derive(Args)]
pub struct BackupCommand {
    #[command(subcommand)]
    command: BackupCommands,
}

#[derive(Subcommand)]
enum BackupCommands {
    /// List available backups from S3 bucket
    List(ListBackupsArgs),
    /// Restore a backup from S3 to database
    Restore(RestoreBackupArgs),
    /// Restore a specific external service from a backup
    RestoreService(RestoreServiceArgs),
}

#[derive(Args)]
struct ListBackupsArgs {
    /// S3 access key ID
    #[arg(long, env = "S3_ACCESS_KEY_ID")]
    access_key_id: String,

    /// S3 secret access key
    #[arg(long, env = "S3_SECRET_ACCESS_KEY", hide_env_values = true)]
    secret_access_key: String,

    /// S3 session token, for a temporary (STS-style) credential such as one
    /// vended by Temps Cloud. Omit it for an ordinary long-lived credential.
    #[arg(long, env = "S3_SESSION_TOKEN", hide_env_values = true)]
    session_token: Option<String>,

    /// S3 bucket name
    #[arg(long, env = "S3_BUCKET_NAME")]
    bucket_name: String,

    /// S3 bucket path/prefix (optional)
    #[arg(long, env = "S3_BUCKET_PATH", default_value = "backups")]
    bucket_path: String,

    /// S3 region
    #[arg(long, env = "S3_REGION", default_value = "us-east-1")]
    region: String,

    /// S3 endpoint URL (for MinIO/custom S3)
    #[arg(long, env = "S3_ENDPOINT")]
    endpoint: Option<String>,

    /// Force path style (needed for MinIO)
    #[arg(long, env = "S3_FORCE_PATH_STYLE", default_value = "true")]
    force_path_style: bool,
}

#[derive(Args)]
struct RestoreBackupArgs {
    /// Database connection URL to restore to. Prefer TEMPS_DATABASE_URL (or TEMPS_DATABASE_URL_FILE / the systemd credential temps_database_url): the flag form puts the password in the process command line
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,

    /// Temps data directory whose recovery secrets will be restored
    #[arg(long, env = "TEMPS_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// S3 access key ID
    #[arg(long, env = "S3_ACCESS_KEY_ID")]
    access_key_id: String,

    /// S3 secret access key
    #[arg(long, env = "S3_SECRET_ACCESS_KEY", hide_env_values = true)]
    secret_access_key: String,

    /// S3 session token, for a temporary (STS-style) credential such as one
    /// vended by Temps Cloud. Omit it for an ordinary long-lived credential.
    #[arg(long, env = "S3_SESSION_TOKEN", hide_env_values = true)]
    session_token: Option<String>,

    /// S3 bucket name
    #[arg(long, env = "S3_BUCKET_NAME")]
    bucket_name: String,

    /// S3 bucket path/prefix (optional)
    #[arg(long, env = "S3_BUCKET_PATH", default_value = "backups")]
    bucket_path: String,

    /// Backup ID (UUID) from index.json to restore
    #[arg(long)]
    backup_id: String,

    /// Validate the recovery set and target prerequisites without changing data
    #[arg(long)]
    dry_run: bool,

    /// S3 region
    #[arg(long, env = "S3_REGION", default_value = "us-east-1")]
    region: String,

    /// S3 endpoint URL (for MinIO/custom S3)
    #[arg(long, env = "S3_ENDPOINT")]
    endpoint: Option<String>,

    /// Force path style (needed for MinIO)
    #[arg(long, env = "S3_FORCE_PATH_STYLE", default_value = "true")]
    force_path_style: bool,
}

#[derive(Args)]
struct RestoreServiceArgs {
    /// S3 access key ID
    #[arg(long, env = "S3_ACCESS_KEY_ID")]
    access_key_id: String,

    /// S3 secret access key
    #[arg(long, env = "S3_SECRET_ACCESS_KEY", hide_env_values = true)]
    secret_access_key: String,

    /// S3 session token, for a temporary (STS-style) credential such as one
    /// vended by Temps Cloud. Omit it for an ordinary long-lived credential.
    #[arg(long, env = "S3_SESSION_TOKEN", hide_env_values = true)]
    session_token: Option<String>,

    /// S3 bucket name
    #[arg(long, env = "S3_BUCKET_NAME")]
    bucket_name: String,

    /// S3 bucket path/prefix (optional)
    #[arg(long, env = "S3_BUCKET_PATH", default_value = "backups")]
    bucket_path: String,

    /// Backup ID (UUID) from index.json
    #[arg(long)]
    backup_id: String,

    /// Service name to restore (e.g., "postgres-heex", "s3-0fn9")
    #[arg(long)]
    service_name: String,

    /// Encryption key from the backup (required to decrypt service configs)
    #[arg(long, env = "TEMPS_ENCRYPTION_KEY", hide_env_values = true)]
    encryption_key: String,

    /// Database URL for the temps database (needed to query service config). Prefer TEMPS_DATABASE_URL (or TEMPS_DATABASE_URL_FILE / the systemd credential temps_database_url): the flag form puts the password in the process command line
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,

    /// S3 region
    #[arg(long, env = "S3_REGION", default_value = "us-east-1")]
    region: String,

    /// S3 endpoint URL (for MinIO/custom S3)
    #[arg(long, env = "S3_ENDPOINT")]
    endpoint: Option<String>,

    /// Force path style (needed for MinIO)
    #[arg(long, env = "S3_FORCE_PATH_STYLE", default_value = "true")]
    force_path_style: bool,
}

impl BackupCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        match self.command {
            BackupCommands::List(args) => Self::execute_list(args),
            BackupCommands::Restore(args) => Self::execute_restore(args),
            BackupCommands::RestoreService(args) => Self::execute_restore_service(args),
        }
    }

    fn execute_list(args: ListBackupsArgs) -> anyhow::Result<()> {
        info!("Listing backups from S3");

        // Create tokio runtime for async operations
        let rt = tokio::runtime::Runtime::new()?;

        // Create S3 client
        let s3_client = rt.block_on(Self::create_s3_client(
            &args.access_key_id,
            &args.secret_access_key,
            args.session_token.as_deref(),
            &args.region,
            args.endpoint.as_deref(),
            args.force_path_style,
        ))?;
        let index = rt.block_on(Self::read_backup_index(
            &s3_client,
            &args.bucket_name,
            &args.bucket_path,
        ))?;

        if index.backups.is_empty() {
            println!();
            println!("{}", "No backups found in index.json.".bright_yellow());
            println!();
            return Ok(());
        }

        // Sort backups by created_at in descending order (newest first)
        let mut sorted_backups = index.backups.clone();
        sorted_backups.sort_by(|a, b| b.created_at.cmp(&a.created_at));

        println!();
        println!(
            "{}",
            "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_green()
        );
        println!(
            "{}",
            format!(
                "   📦 Backups in s3://{}/{}",
                args.bucket_name, args.bucket_path
            )
            .bright_white()
            .bold()
        );
        println!(
            "   {} {}",
            "Last Updated:".bright_white(),
            index.last_updated.bright_white()
        );
        println!(
            "{}",
            "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_green()
        );
        println!();

        for backup in &sorted_backups {
            let size_mb = backup.size_bytes as f64 / (1024.0 * 1024.0);

            println!(
                "{} {} (ID: {})",
                "Backup:".bright_white().bold(),
                backup.name.bright_cyan(),
                backup.id.to_string().bright_yellow()
            );
            println!(
                "  {} {}",
                "Backup ID:".bright_white(),
                backup.backup_id.bright_cyan()
            );
            println!(
                "  {} {}",
                "Type:".bright_white(),
                backup.backup_type.bright_white()
            );
            println!(
                "  {} {}",
                "Created:".bright_white(),
                backup.created_at.bright_white()
            );
            println!("  {} {:.2} MB", "Size:".bright_white(), size_mb);
            println!(
                "  {} {}",
                "Location:".bright_white(),
                backup.location.bright_green()
            );
            println!();
        }

        println!(
            "{} {}",
            "Total backups:".bright_white().bold(),
            sorted_backups.len().to_string().bright_cyan()
        );
        println!();

        Ok(())
    }

    fn execute_restore(args: RestoreBackupArgs) -> anyhow::Result<()> {
        // A restore overwrites what it targets, so the target must be this
        // command's own configuration, never a discovered service.
        let database_url = crate::database_url_source::resolve_database_url(
            args.database_url.as_deref(),
            crate::database_url_source::UrlDiscovery::ThisProcess,
        )?
        .into_url();
        info!("Restoring backup from S3: {}", args.backup_id);

        // Create tokio runtime for async operations
        let rt = tokio::runtime::Runtime::new()?;

        // Create S3 client
        let s3_client = rt.block_on(Self::create_s3_client(
            &args.access_key_id,
            &args.secret_access_key,
            args.session_token.as_deref(),
            &args.region,
            args.endpoint.as_deref(),
            args.force_path_style,
        ))?;
        let s3_credentials = Self::restore_s3_credentials(
            &args.access_key_id,
            &args.secret_access_key,
            args.session_token.as_deref(),
            &args.region,
            args.endpoint.as_deref(),
            &args.bucket_name,
            args.force_path_style,
        );

        println!("{}", "Reading backup index...".bright_white());
        let index = rt.block_on(Self::read_backup_index(
            &s3_client,
            &args.bucket_name,
            &args.bucket_path,
        ))?;

        // Find the backup by backup_id
        let backup = index
            .backups
            .iter()
            .find(|b| b.backup_id == args.backup_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Backup with ID '{}' not found in s3://{}/{} ({} backups listed; `temps backup list` shows them)",
                    args.backup_id,
                    args.bucket_name,
                    Self::backup_index_key(&args.bucket_path),
                    index.backups.len()
                )
            })?;

        // Download and parse metadata.json
        println!(
            "{}",
            format!("Reading backup metadata from: {}", backup.metadata_location).bright_white()
        );
        let metadata_key = Self::manifest_key(&backup.metadata_location);
        let metadata_key = metadata_key.as_str();
        let metadata_data = rt.block_on(async {
            let response = s3_client
                .get_object()
                .bucket(&args.bucket_name)
                .key(metadata_key)
                .send()
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to download metadata.json from S3 with key {}: {}",
                        metadata_key,
                        e
                    )
                })?;

            let data = response
                .body
                .collect()
                .await
                .map_err(|e| anyhow::anyhow!("Failed to read metadata.json data: {}", e))?;

            Ok::<Vec<u8>, anyhow::Error>(data.into_bytes().to_vec())
        })?;

        let metadata_value: serde_json::Value =
            serde_json::from_slice(&metadata_data).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to parse metadata.json Path: {} Error: {}",
                    metadata_key,
                    e
                )
            })?;
        Self::verify_manifest_authentication(
            &metadata_value,
            &backup.backup_id,
            &args.secret_access_key,
        )?;
        let metadata: BackupMetadata = serde_json::from_value(metadata_value).map_err(|e| {
            anyhow::anyhow!(
                "Failed to decode recovery metadata from {}: {}",
                metadata_key,
                e
            )
        })?;
        Self::validate_recovery_set(&metadata, &backup.backup_id)?;
        let server_config = Self::resolve_server_config(&metadata, &args.secret_access_key)?;
        let encryption_key = Self::extract_encryption_key(&server_config)?;
        let auth_secret = Self::extract_auth_secret(&server_config)?;
        let data_dir = Self::resolve_data_dir(args.data_dir.as_deref())?;
        let bootstrap_stateless = temps_config::bootstrap_stateless_requested()?;
        if bootstrap_stateless {
            let injected = temps_config::resolve_installation_secrets(&data_dir)?;
            Self::validate_injected_recovery_secrets(
                &injected.encryption_key,
                &injected.auth_secret,
                &encryption_key,
                &auth_secret,
            )?;
        }

        if !database_url.starts_with("postgres://") && !database_url.starts_with("postgresql://") {
            return Err(anyhow::anyhow!(
                "Only PostgreSQL databases are supported. Database URL must start with postgres:// or postgresql://"
            ));
        }

        rt.block_on(Self::validate_restore_dry_run(
            &database_url,
            &s3_client,
            &args.bucket_name,
            backup,
            &metadata,
            &data_dir,
        ))?;

        if args.dry_run {
            println!();
            println!(
                "{}",
                "✓ Dry run passed: recovery set and target prerequisites are valid"
                    .bright_green()
                    .bold()
            );
            println!("{}", "No data was changed.".bright_white());
            println!();
            return Ok(());
        }

        println!(
            "{}",
            format!(
                "✓ Found {} external service backups",
                metadata.external_service_backups.len()
            )
            .bright_green()
        );
        println!();

        // Display backup information and confirmation
        println!();
        println!(
            "{}",
            "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_yellow()
        );
        println!("{}", "   ⚠️  Restore Backup from S3".bright_white().bold());
        println!(
            "{}",
            "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_yellow()
        );
        println!();
        println!(
            "{} {}",
            "Backup ID:".bright_white().bold(),
            backup.backup_id.bright_cyan()
        );
        println!(
            "{} {}",
            "Backup Name:".bright_white(),
            backup.name.bright_white()
        );
        println!(
            "{} {}",
            "Created:".bright_white(),
            backup.created_at.bright_white()
        );
        println!(
            "{} {:.2} MB",
            "Size:".bright_white(),
            backup.size_bytes as f64 / (1024.0 * 1024.0)
        );
        println!(
            "{} {}",
            "Location:".bright_white(),
            backup.location.bright_green()
        );
        println!(
            "{} {}",
            "Target Database:".bright_white(),
            Self::redact_database_url(&database_url).bright_white()
        );
        println!();
        println!(
            "{}",
            "⚠️  WARNING: This will restore the backup to the specified database!"
                .bright_yellow()
                .bold()
        );
        println!(
            "{}",
            "This operation may overwrite existing data.".bright_yellow()
        );
        println!();

        // Ask for confirmation
        print!(
            "{} ",
            "Are you sure you want to continue? (y/n):"
                .bright_white()
                .bold()
        );
        use std::io::{self, Write};
        io::stdout().flush()?;

        let mut response = String::new();
        io::stdin().read_line(&mut response)?;
        let response = response.trim().to_lowercase();

        if response != "y" && response != "yes" {
            println!();
            println!("{}", "Restore cancelled.".bright_yellow());
            println!();
            return Ok(());
        }

        println!();
        println!("{}", "Starting restore...".bright_white());

        // Use the location from index.json (strip leading slash if present)
        let backup_key = backup.location.trim_start_matches('/');

        // Download backup from S3 to temporary location
        println!("{}", "Downloading backup from S3...".bright_white());
        let compressed_backup = tempfile::Builder::new()
            .prefix("temps_restore_")
            .suffix(".backup")
            .tempfile()
            .map_err(|e| anyhow::anyhow!("Failed to create restore temp file: {}", e))?;
        let backup_file_path = compressed_backup.path().to_path_buf();

        rt.block_on(async {
            use tokio::io::AsyncWriteExt;

            let response = s3_client
                .get_object()
                .bucket(&args.bucket_name)
                .key(backup_key)
                .send()
                .await
                .map_err(|e| anyhow::anyhow!("Failed to download backup from S3: {}", e))?;

            let mut reader = response.body.into_async_read();
            let mut output = tokio::fs::File::create(&backup_file_path)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to create backup file: {}", e))?;
            tokio::io::copy(&mut reader, &mut output)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to stream backup data to disk: {}", e))?;
            output
                .flush()
                .await
                .map_err(|e| anyhow::anyhow!("Failed to flush backup file: {}", e))?;

            Ok::<(), anyhow::Error>(())
        })?;

        println!("{}", "✓ Backup downloaded successfully".bright_green());
        Self::verify_control_plane_artifact(&metadata, &backup_file_path)?;
        println!();

        // Check if backup is gzipped and decompress if needed
        let mut decompressed_backup = None;
        let final_backup_path = if backup_key.ends_with(".gz") {
            println!("{}", "Decompressing backup file...".bright_white());
            let mut output = tempfile::Builder::new()
                .prefix("temps_restore_decompressed_")
                .suffix(".backup")
                .tempfile()
                .map_err(|e| anyhow::anyhow!("Failed to create decompressed temp file: {}", e))?;

            let gz_file = std::fs::File::open(&backup_file_path)
                .map_err(|e| anyhow::anyhow!("Failed to open gzipped backup: {}", e))?;
            let mut decoder = GzDecoder::new(BufReader::new(gz_file));
            let mut writer = BufWriter::new(output.as_file_mut());
            let decompressed_size = std::io::copy(&mut decoder, &mut writer)
                .map_err(|e| anyhow::anyhow!("Failed to decompress backup: {}", e))?;
            std::io::Write::flush(&mut writer)
                .map_err(|e| anyhow::anyhow!("Failed to flush decompressed backup: {}", e))?;
            drop(writer);

            println!(
                "{}",
                format!(
                    "✓ Backup decompressed successfully ({:.2} MB)",
                    decompressed_size as f64 / (1024.0 * 1024.0)
                )
                .bright_green()
            );
            let decompressed_path = output.path().to_path_buf();
            decompressed_backup = Some(output);
            decompressed_path
        } else {
            backup_file_path.clone()
        };

        println!("{}", "Restoring PostgreSQL database...".bright_white());
        let is_plain_sql = backup_key.ends_with(".sql.gz") || backup_key.ends_with(".sql");
        // The verified manifest, not the index, says which backup this is.
        let restored_from = audit::ControlPlaneRestoreAudit {
            actor: audit::BACKUP_RESTORE,
            status: audit::RestoreStatus::Started,
            backup_id: metadata.backup_id.clone(),
            backup_created_at: metadata.created_at.clone(),
        };
        Self::restore_postgres(
            &rt,
            &database_url,
            &final_backup_path,
            is_plain_sql,
            restored_from,
        )?;
        drop(decompressed_backup);

        // The PostgreSQL restore is the primary mutation the operator
        // requested. Inspect its durable binding before any ancillary restore
        // or local-secret write so a mode mismatch cannot affect external
        // services or materialize secrets in the wrong storage model.
        let restored_db = rt
            .block_on(sea_orm::Database::connect(temps_database::connect_options(
                &database_url,
            )))
            .map_err(|error| {
                anyhow::anyhow!(
                    "Failed to inspect the restored installation mode: {}",
                    error
                )
            })?;
        let restored_mode = rt.block_on(temps_config::installation_mode(&restored_db))?;
        if restored_mode.is_stateless() && !bootstrap_stateless {
            return Err(anyhow::anyhow!(
                "The restored database belongs to a stateless control plane. Re-run recovery with TEMPS_STATELESS=true and the original injected secrets; no local secret files were written."
            ));
        }

        // Restore external services only after the restored database's durable
        // installation mode has accepted this recovery configuration.
        rt.block_on(Self::restore_external_services(
            &database_url,
            &s3_client,
            &s3_credentials,
            &metadata,
            &encryption_key,
        ))?;
        let secrets = if !restored_mode.is_stateless() && !bootstrap_stateless {
            Self::install_recovery_secrets(&data_dir, &encryption_key, &auth_secret)?;
            backup_restore_summary::SecretsOutcome::InstalledInto(data_dir.clone())
        } else {
            backup_restore_summary::SecretsOutcome::Injected
        };

        let report = rt.block_on(Self::restore_report(
            &restored_db,
            &metadata,
            &data_dir,
            &encryption_key,
            restored_mode.is_stateless(),
            secrets,
        ));
        println!();
        let rendered = report.render();
        if report.is_complete() {
            println!("{}", rendered.bright_green());
        } else {
            println!("{}", rendered.bright_yellow());
        }

        Ok(())
    }

    /// Check what the restore could not bring back and build the closing
    /// summary. Each check degrades to an item asking for a manual check.
    async fn restore_report(
        restored_db: &sea_orm::DatabaseConnection,
        metadata: &BackupMetadata,
        data_dir: &Path,
        encryption_key: &str,
        stateless: bool,
        secrets: backup_restore_summary::SecretsOutcome,
    ) -> backup_restore_summary::RestoreReport {
        use backup_restore_summary::{
            check_addresses, check_apps, check_gateway, reconcile_cloud_link_state,
            services_without_data, AppsCheck, CloudLinkOutcome, GatewayCheck,
        };

        let restored_ids: Vec<i32> = metadata
            .external_service_backups
            .iter()
            .map(|backup| backup.service_id)
            .collect();
        let restored_services = metadata
            .external_service_backups
            .iter()
            .map(|backup| {
                format!(
                    "{} ({})",
                    backup.metadata.service_name, backup.metadata.service_type
                )
            })
            .collect();
        let services_without_data = match services_without_data(restored_db, &restored_ids).await {
            Ok(services) => services,
            Err(error) => vec![format!("(the list could not be read: {error})")],
        };
        let (apps, gateway) = match bollard::Docker::connect_with_local_defaults() {
            Ok(docker) => (
                check_apps(restored_db, &docker).await,
                check_gateway(restored_db, &docker).await,
            ),
            Err(error) => {
                let reason = format!("Docker is not reachable: {error}");
                (
                    AppsCheck::Failed(reason.clone()),
                    GatewayCheck::Failed(reason),
                )
            }
        };
        let cloud_link = if stateless {
            CloudLinkOutcome::InDatabase
        } else {
            reconcile_cloud_link_state(data_dir, encryption_key)
        };
        backup_restore_summary::RestoreReport {
            restored_services,
            services_without_data,
            secrets,
            apps,
            gateway,
            cloud_link,
            addresses: check_addresses(restored_db).await,
        }
    }

    /// The manifest key of an index entry. Entries written by older servers
    /// may name the dump instead: only a final `backup.sql.gz` or
    /// `backup.postgresql.gz` is replaced, never a directory that shares the
    /// name.
    fn manifest_key(metadata_location: &str) -> String {
        let key = metadata_location.trim_start_matches('/');
        let (directory, file) = match key.rsplit_once('/') {
            Some((directory, file)) => (Some(directory), file),
            None => (None, key),
        };
        if !matches!(file, "backup.sql.gz" | "backup.postgresql.gz") {
            return key.to_string();
        }
        match directory {
            Some(directory) => format!("{directory}/metadata.json"),
            None => "metadata.json".to_string(),
        }
    }

    /// The key of the recovery index under `bucket_path`, which is the S3
    /// source's path followed by `backups`.
    fn backup_index_key(bucket_path: &str) -> String {
        let prefix = bucket_path.trim_matches('/');
        if prefix.is_empty() {
            "index.json".to_string()
        } else {
            format!("{prefix}/index.json")
        }
    }

    /// Why the index could not be downloaded, naming the exact object that
    /// was looked for, so a wrong `--bucket-path` is obvious.
    fn backup_index_download_error(
        bucket: &str,
        key: &str,
        code: Option<&str>,
        detail: &str,
    ) -> anyhow::Error {
        let location = format!("s3://{bucket}/{key}");
        match code {
            Some("NoSuchKey") => anyhow::anyhow!(
                "No backup index at {location}. --bucket-path (S3_BUCKET_PATH) must be the S3 source's path followed by /backups: for a source whose path is 'platform-a', use 'platform-a/backups'; for a source with no path, use 'backups'. The index is written when the first control-plane backup completes."
            ),
            Some("NoSuchBucket") => {
                anyhow::anyhow!("Bucket '{bucket}' does not exist (looking for {location})")
            }
            _ => anyhow::anyhow!("Failed to download the backup index {location}: {detail}"),
        }
    }

    /// Download and parse the recovery index under `bucket_path`.
    async fn read_backup_index(
        s3_client: &aws_sdk_s3::Client,
        bucket: &str,
        bucket_path: &str,
    ) -> anyhow::Result<BackupIndex> {
        use aws_sdk_s3::error::ProvideErrorMetadata;

        let key = Self::backup_index_key(bucket_path);
        let response = s3_client
            .get_object()
            .bucket(bucket)
            .key(&key)
            .send()
            .await
            .map_err(|error| {
                let detail = match (error.code(), error.message()) {
                    (Some(code), Some(message)) => format!("{code}: {message}"),
                    (Some(code), None) => code.to_string(),
                    _ => format!("{error:?}"),
                };
                Self::backup_index_download_error(bucket, &key, error.code(), &detail)
            })?;
        let data = response.body.collect().await.map_err(|error| {
            anyhow::anyhow!("Failed to read the backup index s3://{bucket}/{key}: {error}")
        })?;
        serde_json::from_slice(&data.into_bytes()).map_err(|error| {
            anyhow::anyhow!("Backup index s3://{bucket}/{key} could not be parsed: {error}")
        })
    }

    async fn create_s3_client(
        access_key_id: &str,
        secret_access_key: &str,
        session_token: Option<&str>,
        region: &str,
        endpoint: Option<&str>,
        force_path_style: bool,
    ) -> anyhow::Result<aws_sdk_s3::Client> {
        use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
        use aws_sdk_s3::Config;

        let creds = Credentials::new(
            access_key_id,
            secret_access_key,
            // `None` for a long-lived credential, exactly as before. `Some`
            // only for a temporary one, which SigV4 rejects without it.
            session_token
                .filter(|token| !token.is_empty())
                .map(str::to_string),
            None,
            "temps-cli-backup",
        );

        let mut config_builder = Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.to_string()))
            .force_path_style(force_path_style)
            .credentials_provider(creds);

        if let Some(endpoint_url) = endpoint {
            config_builder = config_builder.endpoint_url(endpoint_url);
        }

        Ok(aws_sdk_s3::Client::from_conf(config_builder.build()))
    }

    fn restore_s3_credentials(
        access_key_id: &str,
        secret_access_key: &str,
        session_token: Option<&str>,
        region: &str,
        endpoint: Option<&str>,
        bucket_name: &str,
        force_path_style: bool,
    ) -> temps_providers::S3Credentials {
        temps_providers::S3Credentials {
            access_key_id: access_key_id.to_string(),
            secret_key: secret_access_key.to_string(),
            session_token: session_token
                .map(str::to_owned)
                .filter(|token| !token.is_empty()),
            region: region.to_string(),
            endpoint: endpoint.map(str::to_owned),
            bucket_name: bucket_name.to_string(),
            // Recovery entries already carry their complete object key or
            // WAL-G prefix, so engines must not prepend the index directory.
            bucket_path: String::new(),
            force_path_style,
        }
    }

    async fn validate_restore_dry_run(
        database_url: &str,
        s3_client: &aws_sdk_s3::Client,
        bucket_name: &str,
        backup: &BackupEntry,
        metadata: &BackupMetadata,
        data_dir: &Path,
    ) -> anyhow::Result<()> {
        use sea_orm::{ConnectionTrait, Database, DatabaseBackend, Statement};

        println!("{}", "Validating recovery artifacts...".bright_white());
        Self::validate_s3_artifact(s3_client, bucket_name, &backup.location).await?;
        let control_plane_sha256 =
            Self::sha256_s3_object(s3_client, bucket_name, &backup.location).await?;
        Self::verify_control_plane_digest(metadata, &control_plane_sha256)?;
        for external in &metadata.external_service_backups {
            Self::validate_s3_artifact(s3_client, bucket_name, &external.s3_location).await?;
        }

        println!("{}", "Validating Docker access...".bright_white());
        let docker = bollard::Docker::connect_with_local_defaults()
            .map_err(|error| anyhow::anyhow!("Failed to connect to Docker: {}", error))?;
        docker
            .version()
            .await
            .map_err(|error| anyhow::anyhow!("Docker is not reachable: {}", error))?;

        println!(
            "{}",
            "Validating target TimescaleDB connection...".bright_white()
        );
        let db = Database::connect(temps_database::connect_options(database_url))
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Failed to connect to target control-plane database: {}",
                    error
                )
            })?;
        db.query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT 1".to_string(),
        ))
        .await
        .map_err(|error| {
            anyhow::anyhow!("Target control-plane database is not reachable: {}", error)
        })?;
        let timescale = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'".to_string(),
            ))
            .await
            .map_err(|error| {
                anyhow::anyhow!("Failed to inspect target TimescaleDB extension: {}", error)
            })?;
        if timescale.is_none() {
            return Err(anyhow::anyhow!(
                "Target control-plane database does not have the TimescaleDB extension installed"
            ));
        }

        let secret_parent = Self::recovery_secret_parent(data_dir)?;
        let secret_parent_metadata = std::fs::metadata(secret_parent).map_err(|error| {
            anyhow::anyhow!(
                "Cannot inspect recovery-secret directory '{}': {}",
                secret_parent.display(),
                error
            )
        })?;
        if secret_parent_metadata.permissions().readonly() {
            return Err(anyhow::anyhow!(
                "Recovery-secret directory '{}' is read-only",
                secret_parent.display()
            ));
        }

        Ok(())
    }

    async fn sha256_s3_object(
        s3_client: &aws_sdk_s3::Client,
        bucket_name: &str,
        location: &str,
    ) -> anyhow::Result<String> {
        use sha2::{Digest, Sha256};
        use tokio::io::AsyncReadExt;

        let key = Self::s3_key_from_location(location, bucket_name)?;
        let response = s3_client
            .get_object()
            .bucket(bucket_name)
            .key(&key)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Failed to download control-plane backup for integrity verification: {}",
                    error
                )
            })?;
        let mut reader = response.body.into_async_read();
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            let read = reader.read(&mut buffer).await.map_err(|error| {
                anyhow::anyhow!("Failed to verify control-plane backup: {}", error)
            })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    fn recovery_secret_parent(data_dir: &Path) -> anyhow::Result<&Path> {
        match std::fs::symlink_metadata(data_dir) {
            Ok(metadata) => {
                if !metadata.file_type().is_dir() {
                    return Err(anyhow::anyhow!(
                        "Temps data directory '{}' exists but is not a directory or is a symlink",
                        data_dir.display()
                    ));
                }
                Ok(data_dir)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                data_dir.parent().ok_or_else(|| {
                    anyhow::anyhow!(
                        "Temps data directory '{}' has no parent directory",
                        data_dir.display()
                    )
                })
            }
            Err(error) => Err(anyhow::anyhow!(
                "Cannot inspect Temps data directory '{}': {}",
                data_dir.display(),
                error
            )),
        }
    }

    async fn validate_s3_artifact(
        s3_client: &aws_sdk_s3::Client,
        bucket_name: &str,
        location: &str,
    ) -> anyhow::Result<()> {
        let key = Self::s3_key_from_location(location, bucket_name)?;
        let last_segment = key.rsplit('/').next().unwrap_or_default();
        let looks_like_file = last_segment.contains('.');

        if looks_like_file {
            s3_client
                .head_object()
                .bucket(bucket_name)
                .key(&key)
                .send()
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Required recovery object s3://{}/{} is unavailable: {}",
                        bucket_name,
                        key,
                        error
                    )
                })?;
        } else {
            let prefix = format!("{}/", key.trim_end_matches('/'));
            let response = s3_client
                .list_objects_v2()
                .bucket(bucket_name)
                .prefix(&prefix)
                .max_keys(1)
                .send()
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to inspect recovery prefix s3://{}/{}: {}",
                        bucket_name,
                        prefix,
                        error
                    )
                })?;
            if response.key_count().unwrap_or_default() == 0 {
                return Err(anyhow::anyhow!(
                    "Required recovery prefix s3://{}/{} is empty",
                    bucket_name,
                    prefix
                ));
            }
        }
        Ok(())
    }

    fn s3_key_from_location(location: &str, expected_bucket: &str) -> anyhow::Result<String> {
        let location = location.trim();
        if let Some(value) = location.strip_prefix("s3://") {
            let (bucket, key) = value
                .split_once('/')
                .ok_or_else(|| anyhow::anyhow!("Invalid S3 recovery location '{}'", location))?;
            if bucket != expected_bucket {
                return Err(anyhow::anyhow!(
                    "Recovery location bucket '{}' does not match configured bucket '{}'",
                    bucket,
                    expected_bucket
                ));
            }
            if key.trim_matches('/').is_empty() {
                return Err(anyhow::anyhow!(
                    "Recovery location '{}' has no object key",
                    location
                ));
            }
            return Ok(key.trim_start_matches('/').to_string());
        }
        let key = location.trim_start_matches('/');
        if key.is_empty() {
            return Err(anyhow::anyhow!("Recovery location is empty"));
        }
        Ok(key.to_string())
    }

    fn validate_recovery_set(
        metadata: &BackupMetadata,
        expected_backup_id: &str,
    ) -> anyhow::Result<()> {
        if metadata.backup_id != expected_backup_id {
            return Err(anyhow::anyhow!(
                "Recovery metadata identity mismatch: index selected '{}', metadata contains '{}'",
                expected_backup_id,
                metadata.backup_id
            ));
        }
        match metadata.recovery_set_version.unwrap_or(1) {
            1 => {
                return Err(anyhow::anyhow!(
                    "Recovery set '{}' uses the legacy unauthenticated manifest format; refusing a whole-instance restore",
                    metadata.backup_id
                ));
            }
            2 if metadata.complete == Some(true) => {}
            2 => {
                return Err(anyhow::anyhow!(
                    "Recovery set '{}' is not marked complete; refusing a whole-instance restore",
                    metadata.backup_id
                ));
            }
            version => {
                return Err(anyhow::anyhow!(
                    "Recovery set '{}' uses unsupported manifest version {}",
                    metadata.backup_id,
                    version
                ));
            }
        }

        let incomplete_services = metadata
            .external_service_backups
            .iter()
            .filter(|backup| backup.state != "completed" || backup.s3_location.trim().is_empty())
            .map(|backup| backup.metadata.service_name.as_str())
            .collect::<Vec<_>>();
        if !incomplete_services.is_empty() {
            return Err(anyhow::anyhow!(
                "Recovery set '{}' has incomplete external-service backups: {}",
                metadata.backup_id,
                incomplete_services.join(", ")
            ));
        }
        Ok(())
    }

    fn verify_manifest_authentication(
        metadata: &serde_json::Value,
        expected_backup_id: &str,
        s3_secret_access_key: &str,
    ) -> anyhow::Result<()> {
        let version = metadata
            .get("recovery_set_version")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(1);
        if version == 1 {
            return Ok(());
        }
        if version != 2 {
            return Err(anyhow::anyhow!(
                "Recovery set '{}' uses unsupported manifest version {}",
                expected_backup_id,
                version
            ));
        }

        let authentication = metadata
            .get("manifest_authentication")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Recovery set '{}' has no authenticated manifest",
                    expected_backup_id
                )
            })?;
        let mut unsigned = metadata.clone();
        unsigned
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("Recovery metadata must be a JSON object"))?
            .remove("manifest_authentication");
        let expected_payload = serde_json::to_string(&unsigned)?;
        // Accepts both the Argon2id format and the legacy SHA-256-keyed format.
        let authenticated_payload = temps_core::EncryptionService::decrypt_string_with_password(
            s3_secret_access_key,
            authentication,
        )
        .map_err(|error| {
            anyhow::anyhow!(
                "Recovery manifest authentication failed for '{}': {}",
                expected_backup_id,
                error
            )
        })?;
        if authenticated_payload != expected_payload {
            return Err(anyhow::anyhow!(
                "Recovery manifest authentication failed for '{}': content mismatch",
                expected_backup_id
            ));
        }
        Ok(())
    }

    fn resolve_server_config(
        metadata: &BackupMetadata,
        s3_secret_access_key: &str,
    ) -> anyhow::Result<String> {
        if let Some(ciphertext) = metadata.server_config_encrypted.as_deref() {
            let method = metadata
                .server_config_encryption
                .as_deref()
                .unwrap_or(SERVER_CONFIG_ENCRYPTION_LEGACY_SHA256);
            if method != SERVER_CONFIG_ENCRYPTION_LEGACY_SHA256
                && method != SERVER_CONFIG_ENCRYPTION_ARGON2ID
            {
                return Err(anyhow::anyhow!(
                    "Recovery set '{}' uses unsupported server-config encryption '{}'",
                    metadata.backup_id,
                    method
                ));
            }
            // The ciphertext is self-describing (versioned prefix), so the same call
            // handles recovery sets written before and after the Argon2id switch.
            return temps_core::EncryptionService::decrypt_string_with_password(
                s3_secret_access_key,
                ciphertext,
            )
            .map_err(|error| {
                anyhow::anyhow!(
                    "Failed to decrypt server configuration for recovery set '{}': {}",
                    metadata.backup_id,
                    error
                )
            });
        }

        if metadata.recovery_set_version == Some(2) {
            return Err(anyhow::anyhow!(
                "Recovery set '{}' is version 2 but has no encrypted server configuration",
                metadata.backup_id
            ));
        }

        metadata
            .server_config
            .as_deref()
            .filter(|config| !config.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Recovery set '{}' has no restorable server configuration",
                    metadata.backup_id
                )
            })
    }

    fn redact_database_url(database_url: &str) -> String {
        let Ok(mut url) = url::Url::parse(database_url) else {
            return "<invalid database URL>".to_string();
        };
        if url.password().is_some() {
            let _ = url.set_password(Some("REDACTED"));
        }
        url.set_query(None);
        url.set_fragment(None);
        url.to_string()
    }

    fn verify_control_plane_artifact(
        metadata: &BackupMetadata,
        backup_file: &Path,
    ) -> anyhow::Result<()> {
        use sha2::{Digest, Sha256};
        use std::io::Read;

        let file = std::fs::File::open(backup_file).map_err(|error| {
            anyhow::anyhow!(
                "Failed to open downloaded control-plane backup for verification: {}",
                error
            )
        })?;
        let mut reader = BufReader::new(file);
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            let read = reader.read(&mut buffer).map_err(|error| {
                anyhow::anyhow!("Failed to verify control-plane backup: {}", error)
            })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let actual = hex::encode(hasher.finalize());
        Self::verify_control_plane_digest(metadata, &actual)
    }

    fn verify_control_plane_digest(metadata: &BackupMetadata, actual: &str) -> anyhow::Result<()> {
        let Some(expected) = metadata.artifact_sha256.as_deref() else {
            if metadata.recovery_set_version == Some(2) {
                return Err(anyhow::anyhow!(
                    "Recovery set '{}' has no authenticated control-plane digest",
                    metadata.backup_id
                ));
            }
            return Ok(());
        };
        if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(anyhow::anyhow!(
                "Recovery set '{}' has an invalid control-plane SHA-256 digest",
                metadata.backup_id
            ));
        }

        if !actual.eq_ignore_ascii_case(expected) {
            return Err(anyhow::anyhow!(
                "Control-plane backup integrity verification failed for recovery set '{}'",
                metadata.backup_id
            ));
        }
        Ok(())
    }

    fn restore_postgres(
        rt: &tokio::runtime::Runtime,
        database_url: &str,
        backup_file: &Path,
        is_plain_sql: bool,
        restored_from: audit::ControlPlaneRestoreAudit,
    ) -> anyhow::Result<()> {
        let target = RestoreTarget::from_database_url(database_url)?;
        let server_major = rt.block_on(Self::begin_restoring_mode(database_url))?;

        let restored = Self::replay_backup(rt, &target, backup_file, is_plain_sql, server_major);
        // Whatever happened, the database doesn't stay in restoring mode: its
        // background jobs are stopped there.
        let ended = rt.block_on(Self::end_restoring_mode(database_url));
        let outcome = Self::database_restore_outcome(restored, ended);
        rt.block_on(Self::record_control_plane_restore(
            database_url,
            restored_from,
            outcome.is_ok(),
        ));
        outcome?;

        println!(
            "{}",
            "✓ PostgreSQL database restored successfully".bright_green()
        );
        Ok(())
    }

    /// The database is restored once the backup is replayed and it left
    /// restoring mode, where its background jobs are stopped.
    fn database_restore_outcome(
        replayed: anyhow::Result<()>,
        ended: anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        match (replayed, ended) {
            (Err(error), Err(ended_error)) => {
                Err(anyhow::anyhow!("{}. In addition, {}", error, ended_error))
            }
            (replayed, ended) => replayed.and(ended),
        }
    }

    /// Record a restore that replayed a backup, whatever its outcome: a replay
    /// replaces the database, audit log included, piece by piece, so this is
    /// the first moment a record of it survives. It speaks for the database
    /// only; services restored next have records of their own.
    async fn record_control_plane_restore(
        database_url: &str,
        mut restored_from: audit::ControlPlaneRestoreAudit,
        completed: bool,
    ) {
        restored_from.status = if completed {
            audit::RestoreStatus::Completed
        } else {
            audit::RestoreStatus::Failed
        };
        match sea_orm::Database::connect(temps_database::connect_options(database_url)).await {
            Ok(db) => host_audit::record(&db, &restored_from).await,
            Err(error) => {
                host_audit::not_written(audit::CONTROL_PLANE_RESTORE_RUN, error).report();
            }
        }
    }

    /// Prepare the target and return its major version. The connection is closed
    /// before returning: the setting outlives it, on the database.
    async fn begin_restoring_mode(database_url: &str) -> anyhow::Result<u32> {
        use sea_orm::{ConnectionTrait, Database, DatabaseBackend, Statement};

        let db = Database::connect(temps_database::connect_options(database_url))
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Failed to connect to the database to restore into: {}",
                    error
                )
            })?;
        let major: i32 = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT current_setting('server_version_num')::int / 10000 AS major".to_string(),
            ))
            .await
            .and_then(|row| match row {
                Some(row) => row.try_get("", "major"),
                None => Err(sea_orm::DbErr::RecordNotFound(
                    "server_version_num".to_string(),
                )),
            })
            .map_err(|error| anyhow::anyhow!("Failed to read the target's version: {}", error))?;
        db.execute_unprepared(backup_restore_sql::BEGIN_RESTORING_MODE_SQL)
            .await
            .map_err(|error| {
                anyhow::anyhow!("Failed to put the target in restoring mode: {}", error)
            })?;
        u32::try_from(major)
            .map_err(|error| anyhow::anyhow!("Unexpected server version {}: {}", major, error))
    }

    async fn end_restoring_mode(database_url: &str) -> anyhow::Result<()> {
        use sea_orm::{ConnectionTrait, Database};

        let failed = |error: sea_orm::DbErr| {
            anyhow::anyhow!(
                "the target may still be in TimescaleDB restoring mode, with background jobs \
                 stopped. Run `SELECT timescaledb_post_restore();` on it: {}",
                error
            )
        };
        let db = Database::connect(temps_database::connect_options(database_url))
            .await
            .map_err(failed)?;
        db.execute_unprepared(backup_restore_sql::END_RESTORING_MODE_SQL)
            .await
            .map_err(failed)?;
        Ok(())
    }

    /// Replay the file with the host's client tools if they can read it, and in a
    /// container otherwise: a host that can take a backup only needs Docker.
    fn replay_backup(
        rt: &tokio::runtime::Runtime,
        target: &RestoreTarget,
        backup_file: &Path,
        is_plain_sql: bool,
        server_major: u32,
    ) -> anyhow::Result<()> {
        // Holds the filtered copy until the tool has read it.
        let filtered = is_plain_sql
            .then(|| Self::filter_globals(backup_file, &target.username))
            .transpose()?;
        let input = filtered
            .as_ref()
            .map_or(backup_file, |filtered| filtered.path());

        let input_arg = input.to_string_lossy();
        let (tool, args) = target.tool_command(is_plain_sql, &input_arg);
        if !backup_restore_sql::host_tool_can_restore(tool, server_major) {
            println!(
                "{}",
                format!("Running {tool} in a postgres:{server_major} container...").bright_white()
            );
            return rt.block_on(backup_restore_sql::run_tool_in_container(
                target,
                is_plain_sql,
                input,
                server_major,
            ));
        }

        println!("{}", format!("Running {}...", tool).bright_white());
        let mut cmd = tokio::process::Command::new(tool);
        cmd.args(&args)
            .kill_on_drop(true)
            .envs(target.tls_env.iter().map(|(name, value)| (*name, value)));
        if let Some(password) = &target.password {
            cmd.env("PGPASSWORD", password);
        }
        let output = rt
            .block_on(backup_restore_sql::within_restore_deadline(
                backup_restore_sql::RESTORE_TOOL_TIMEOUT,
                tool,
                cmd.output(),
            ))?
            .map_err(|error| anyhow::anyhow!("Failed to execute {}: {}", tool, error))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow::anyhow!("{} failed: {}", tool, stderr));
        }
        Ok(())
    }

    fn filter_globals(
        backup_file: &Path,
        connecting_role: &str,
    ) -> anyhow::Result<tempfile::NamedTempFile> {
        let input = std::fs::File::open(backup_file).map_err(|error| {
            anyhow::anyhow!("Failed to open backup {}: {}", backup_file.display(), error)
        })?;
        let temporary = tempfile::Builder::new()
            .prefix("temps-restore-")
            .suffix(".sql")
            .tempfile()
            .map_err(|error| {
                anyhow::anyhow!(
                    "Failed to create a temporary file for the restore: {}",
                    error
                )
            })?;
        let mut output = BufWriter::new(temporary.as_file());
        let removed = backup_restore_sql::filter_protected_roles(
            BufReader::new(input),
            &mut output,
            connecting_role,
        )
        .map_err(|error| {
            anyhow::anyhow!(
                "Failed to prepare backup {}: {}",
                backup_file.display(),
                error
            )
        })?;
        output.flush().map_err(|error| {
            anyhow::anyhow!(
                "Failed to prepare backup {}: {}",
                backup_file.display(),
                error
            )
        })?;
        drop(output);
        info!(
            removed,
            "Left the target's own roles out of the restored globals"
        );
        Ok(temporary)
    }

    fn extract_encryption_key(server_config: &str) -> anyhow::Result<String> {
        Self::extract_server_config_secret(server_config, "encryption_key")
    }

    fn extract_auth_secret(server_config: &str) -> anyhow::Result<String> {
        Self::extract_server_config_secret(server_config, "auth_secret")
    }

    fn extract_server_config_secret(server_config: &str, field: &str) -> anyhow::Result<String> {
        let value = yaml_serde::from_str::<yaml_serde::Value>(server_config).map_err(|error| {
            anyhow::anyhow!("Failed to parse recovery server configuration: {}", error)
        })?;
        value
            .get(field)
            .and_then(yaml_serde::Value::as_str)
            .map(str::trim)
            .filter(|secret| !secret.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("{} not found in recovery server configuration", field))
    }

    fn resolve_data_dir(configured: Option<&Path>) -> anyhow::Result<PathBuf> {
        match configured {
            Some(path) => Ok(path.to_path_buf()),
            None => dirs::home_dir()
                .map(|home| home.join(".temps"))
                .ok_or_else(|| anyhow::anyhow!("Could not determine the Temps data directory")),
        }
    }

    fn validate_injected_recovery_secrets(
        injected_key: &str,
        injected_auth: &str,
        recovered_key: &str,
        recovered_auth: &str,
    ) -> anyhow::Result<()> {
        let injected = temps_core::EncryptionService::new(injected_key)?;
        let recovered = temps_core::EncryptionService::new(recovered_key)?;
        if injected.derive_subkey("temps/stateless/recovery-check")
            != recovered.derive_subkey("temps/stateless/recovery-check")
            || injected_auth != recovered_auth
        {
            anyhow::bail!("Stateless recovery requires the original injected encryption and auth secrets. Update the external secret configuration to match the backup before restoring; no database changes have been made.");
        }
        Ok(())
    }

    fn install_recovery_secrets(
        data_dir: &Path,
        encryption_key: &str,
        auth_secret: &str,
    ) -> anyhow::Result<()> {
        Self::validate_recovery_secret_value("encryption_key", encryption_key)?;
        Self::validate_recovery_secret_value("auth_secret", auth_secret)?;
        match std::fs::symlink_metadata(data_dir) {
            Ok(metadata) if !metadata.file_type().is_dir() => {
                return Err(anyhow::anyhow!(
                    "Temps data directory '{}' exists but is not a directory or is a symlink",
                    data_dir.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(data_dir).map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to create Temps data directory '{}': {}",
                        data_dir.display(),
                        error
                    )
                })?;
            }
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "Failed to inspect Temps data directory '{}': {}",
                    data_dir.display(),
                    error
                ));
            }
        }
        Self::restrict_data_dir_permissions(data_dir)?;
        Self::install_recovery_secret(data_dir, "encryption_key", encryption_key)?;
        Self::install_recovery_secret(data_dir, "auth_secret", auth_secret)?;
        println!(
            "{}",
            format!(
                "✓ Restored source instance secrets into {}",
                data_dir.display()
            )
            .bright_green()
        );
        Ok(())
    }

    fn install_recovery_secret(data_dir: &Path, name: &str, secret: &str) -> anyhow::Result<()> {
        let target = data_dir.join(name);
        let normalized = secret.trim();
        Self::validate_recovery_secret_value(name, secret)?;

        match std::fs::symlink_metadata(&target) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err(anyhow::anyhow!(
                        "Recovery secret '{}' exists but is not a regular file",
                        target.display()
                    ));
                }
                let current = std::fs::read_to_string(&target).map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to read existing recovery secret '{}': {}",
                        target.display(),
                        error
                    )
                })?;
                if current.trim() == normalized {
                    Self::restrict_secret_permissions(&target)?;
                    return Ok(());
                }
                let backup = data_dir.join(format!(
                    "{}.pre-restore-{}-{}",
                    name,
                    chrono::Utc::now().format("%Y%m%d%H%M%S"),
                    uuid::Uuid::new_v4()
                ));
                let mut backup_file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&backup)
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "Failed to create recovery-secret rollback file '{}': {}",
                            backup.display(),
                            error
                        )
                    })?;
                Self::restrict_secret_permissions(&backup)?;
                let mut source = std::fs::File::open(&target).map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to open existing recovery secret '{}': {}",
                        target.display(),
                        error
                    )
                })?;
                std::io::copy(&mut source, &mut backup_file).map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to preserve existing recovery secret '{}' at '{}': {}",
                        target.display(),
                        backup.display(),
                        error
                    )
                })?;
                std::io::Write::flush(&mut backup_file).map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to flush recovery-secret rollback file '{}': {}",
                        backup.display(),
                        error
                    )
                })?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "Failed to inspect recovery secret '{}': {}",
                    target.display(),
                    error
                ));
            }
        }

        let mut temporary = tempfile::NamedTempFile::new_in(data_dir).map_err(|error| {
            anyhow::anyhow!(
                "Failed to create temporary recovery secret in '{}': {}",
                data_dir.display(),
                error
            )
        })?;
        std::io::Write::write_all(temporary.as_file_mut(), normalized.as_bytes()).map_err(
            |error| anyhow::anyhow!("Failed to write recovery secret '{}': {}", name, error),
        )?;
        temporary.as_file_mut().sync_all().map_err(|error| {
            anyhow::anyhow!("Failed to sync recovery secret '{}': {}", name, error)
        })?;
        Self::restrict_secret_permissions(temporary.path())?;
        temporary.persist(&target).map_err(|error| {
            anyhow::anyhow!(
                "Failed to atomically install recovery secret '{}': {}",
                target.display(),
                error.error
            )
        })?;
        Self::restrict_secret_permissions(&target)?;
        Ok(())
    }

    fn validate_recovery_secret_value(name: &str, secret: &str) -> anyhow::Result<()> {
        let normalized = secret.trim();
        if normalized.is_empty() || normalized.chars().any(|value| matches!(value, '\r' | '\n')) {
            return Err(anyhow::anyhow!(
                "Recovery secret '{}' is empty or contains a newline",
                name
            ));
        }
        Ok(())
    }

    #[cfg(unix)]
    fn restrict_data_dir_permissions(path: &Path) -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|error| {
            anyhow::anyhow!(
                "Failed to set owner-only permissions on Temps data directory '{}': {}",
                path.display(),
                error
            )
        })
    }

    #[cfg(not(unix))]
    fn restrict_data_dir_permissions(_path: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    #[cfg(unix)]
    fn restrict_secret_permissions(path: &Path) -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|error| {
            anyhow::anyhow!(
                "Failed to set owner-only permissions on '{}': {}",
                path.display(),
                error
            )
        })
    }

    #[cfg(not(unix))]
    fn restrict_secret_permissions(_path: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    async fn restore_external_services(
        database_url: &str,
        s3_client: &aws_sdk_s3::Client,
        s3_credentials: &temps_providers::S3Credentials,
        metadata: &BackupMetadata,
        encryption_key: &str,
    ) -> anyhow::Result<()> {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, Database, EntityTrait};
        use temps_core::EncryptionService;
        use temps_entities::{backups, external_services};

        if metadata.external_service_backups.is_empty() {
            println!("{}", "No external services to restore".bright_white());
            return Ok(());
        }

        println!();
        println!(
            "{}",
            "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
        );
        println!("{}", "   Restoring External Services".bright_white().bold());
        println!(
            "{}",
            "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
        );
        println!();

        // Connect to the restored database
        println!("{}", "Connecting to restored database...".bright_white());
        let db = Arc::new(
            Database::connect(temps_database::connect_options(database_url))
                .await
                .map_err(|e| anyhow::anyhow!("Failed to connect to restored database: {}", e))?,
        );

        // Create encryption service
        let encryption_service = Arc::new(
            EncryptionService::new(encryption_key)
                .map_err(|e| anyhow::anyhow!("Failed to create encryption service: {}", e))?,
        );
        // The backup carries the installation key, which opens its data keys
        // whatever provider the source installation used.
        temps_config::data_keys::open_data_keys(
            db.as_ref(),
            &encryption_service,
            &encryption_service.local_key_provider(),
            // A value whose key is not here fails on its own.
            temps_config::data_keys::Unopened::Report,
        )
        .await?;

        // Create Docker client and ExternalServiceManager
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .map_err(|e| anyhow::anyhow!("Failed to connect to Docker: {}", e))?,
        );

        let manager = temps_providers::ExternalServiceManager::new(
            db.clone(),
            encryption_service.clone(),
            docker,
            std::sync::Arc::new(temps_providers::DnsRegistry::new(db.clone())),
        );

        // Query all external services from the restored database
        let all_services = external_services::Entity::find()
            .all(db.as_ref())
            .await
            .map_err(|e| anyhow::anyhow!("Failed to query external services: {}", e))?;

        // Create a map of service_id -> service for quick lookup
        let services_map: std::collections::HashMap<
            i32,
            &temps_entities::external_services::Model,
        > = all_services.iter().map(|s| (s.id, s)).collect();

        // Process each external service backup
        for ext_backup in &metadata.external_service_backups {
            if ext_backup.state != "completed" {
                println!(
                    "{} {} {}",
                    "Skipping".bright_yellow(),
                    ext_backup.metadata.service_name.bright_white(),
                    format!("(state: {})", ext_backup.state).bright_yellow()
                );
                continue;
            }

            println!(
                "{} {} {}",
                "Restoring".bright_white(),
                ext_backup.metadata.service_name.bright_cyan(),
                format!("({})", ext_backup.metadata.service_type).bright_white()
            );

            // Get service config from database
            let service = services_map.get(&ext_backup.service_id).ok_or_else(|| {
                anyhow::anyhow!(
                    "Service ID {} not found in restored database",
                    ext_backup.service_id
                )
            })?;
            if service.name != ext_backup.metadata.service_name
                || service.service_type != ext_backup.metadata.service_type
            {
                return Err(anyhow::anyhow!(
                    "Recovery manifest service identity mismatch for id {}: manifest is '{}/{}', restored control plane is '{}/{}'",
                    ext_backup.service_id,
                    ext_backup.metadata.service_name,
                    ext_backup.metadata.service_type,
                    service.name,
                    service.service_type,
                ));
            }

            let backup_model = backups::Entity::find_by_id(ext_backup.backup_id)
                .one(db.as_ref())
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to query backup row {} for service '{}': {}",
                        ext_backup.backup_id,
                        ext_backup.metadata.service_name,
                        error
                    )
                })?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Backup row {} for service '{}' is absent from the restored control plane",
                        ext_backup.backup_id,
                        ext_backup.metadata.service_name
                    )
                })?;
            let backup_model = match backup_restore_sql::check_backup_row(
                &backup_model,
                &ext_backup.s3_location,
                &ext_backup.backup_type,
            ) {
                BackupRowCheck::Matches => backup_model,
                BackupRowCheck::TakeFromManifest => {
                    let metadata = backup_restore_sql::metadata_with_walg_selector(
                        &backup_model.metadata,
                        &backup_model.backup_id,
                    )
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "Cannot restore service '{}' from the recovery manifest: {}",
                            ext_backup.metadata.service_name,
                            error
                        )
                    })?;
                    let mut row: backups::ActiveModel = backup_model.into();
                    row.metadata = Set(metadata);
                    row.state = Set(ext_backup.state.clone());
                    row.s3_location = Set(ext_backup.s3_location.clone());
                    row.size_bytes = Set(ext_backup.size_bytes);
                    row.finished_at = Set(Some(chrono::Utc::now()));
                    row.update(db.as_ref()).await.map_err(|error| {
                        anyhow::anyhow!(
                            "Failed to record backup row {} for service '{}' from the recovery \
                             manifest: {}",
                            ext_backup.backup_id,
                            ext_backup.metadata.service_name,
                            error
                        )
                    })?
                }
                BackupRowCheck::Conflict => {
                    return Err(anyhow::anyhow!(
                        "Recovery manifest backup identity mismatch for service '{}' (backup row \
                         {}): the restored row says state '{}' at '{}', the manifest says '{}' at \
                         '{}'",
                        ext_backup.metadata.service_name,
                        ext_backup.backup_id,
                        backup_model.state,
                        backup_model.s3_location,
                        ext_backup.state,
                        ext_backup.s3_location
                    ));
                }
            };

            // A clean disaster-recovery host has the service rows from the
            // restored control plane but no containers yet. `start_service`
            // falls back to `initialize_service` when the container is
            // missing, recreating it from the restored encrypted config before
            // the engine-specific restore writes the backup data.
            manager
                .start_service(ext_backup.service_id)
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to provision target service '{}' (id {}) before restore: {}",
                        ext_backup.metadata.service_name,
                        ext_backup.service_id,
                        error
                    )
                })?;

            // Decrypt service config
            let decrypted_config = if let Some(ref config) = service.config {
                encryption_service
                    .decrypt_string(config)
                    .map_err(|e| anyhow::anyhow!("Failed to decrypt service config: {}", e))?
            } else {
                return Err(anyhow::anyhow!(
                    "Service {} has no config",
                    ext_backup.metadata.service_name
                ));
            };

            // Restore using the ExternalService trait method
            Self::restore_service_from_s3(ExternalServiceRestoreInput {
                actor: audit::BACKUP_RESTORE,
                manager: &manager,
                s3_client,
                s3_credentials,
                external_backup: ext_backup,
                backup_model: &backup_model,
                service_model: service,
                database: db.as_ref(),
                decrypted_config: &decrypted_config,
                records: temps_providers::services::RestoreRecords::FromBackup,
            })
            .await?;
        }

        println!();
        println!("{}", "✓ All external services restored".bright_green());
        Ok(())
    }

    /// Overwrite a service with its backup, recorded before the data is
    /// touched and again with the outcome.
    async fn restore_service_from_s3(input: ExternalServiceRestoreInput<'_>) -> anyhow::Result<()> {
        let database = input.database;
        let mut audited = audit::ServiceRestoreAudit {
            actor: input.actor.clone(),
            status: audit::RestoreStatus::Started,
            source_service_id: input.service_model.id,
            source_service_name: input.service_model.name.clone(),
            service_type: input.service_model.service_type.clone(),
            source_backup_id: input.backup_model.id,
        };
        host_audit::record(database, &audited).await;
        let restored = Self::overwrite_service_from_s3(input).await;
        audited.status = if restored.is_ok() {
            audit::RestoreStatus::Completed
        } else {
            audit::RestoreStatus::Failed
        };
        host_audit::record(database, &audited).await;
        restored
    }

    async fn overwrite_service_from_s3(
        input: ExternalServiceRestoreInput<'_>,
    ) -> anyhow::Result<()> {
        use temps_providers::externalsvc::{RestoreContext, ServiceConfig, ServiceType};

        let ExternalServiceRestoreInput {
            actor: _,
            manager,
            s3_client,
            s3_credentials,
            external_backup: ext_backup,
            backup_model,
            service_model,
            database: db,
            decrypted_config,
            records,
        } = input;

        println!(
            "  {} {}",
            "Restoring:".bright_white(),
            ext_backup.metadata.service_name.bright_cyan()
        );

        // Parse service type
        let svc_type = ServiceType::from_str(&ext_backup.metadata.service_type).map_err(|e| {
            anyhow::anyhow!(
                "Invalid service type {}: {}",
                ext_backup.metadata.service_type,
                e
            )
        })?;

        // Get service instance from manager. Resolving an engine can fail (a
        // container-backed engine needs a Docker daemon that may be absent), so
        // the restore stops here rather than later with a less specific error.
        let service = manager
            .resolve_service_instance(&ext_backup.metadata.service_name, svc_type)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Could not resolve the restore engine for service '{}' (type {}): {}",
                    ext_backup.metadata.service_name,
                    ext_backup.metadata.service_type,
                    e
                )
            })?;

        // Parse the decrypted config into a JSON value
        let parameters: serde_json::Value = serde_json::from_str(decrypted_config)
            .map_err(|e| anyhow::anyhow!("Failed to parse service config: {}", e))?;

        // Create ServiceConfig with the parsed parameters
        let service_config = ServiceConfig {
            name: ext_backup.metadata.service_name.clone(),
            service_type: svc_type,
            version: None, // Version is managed by the service itself
            parameters,
        };

        // Create a temporary s3_source entity for the restore operation
        // This is used by the restore_from_s3 method to know where to fetch the backup
        let s3_source = temps_entities::s3_sources::Model {
            id: 0, // Temporary ID
            name: "CLI Restore Source".to_string(),
            bucket_name: s3_credentials.bucket_name.clone(),
            region: s3_credentials.region.clone(),
            endpoint: s3_credentials.endpoint.clone(),
            bucket_path: s3_credentials.bucket_path.clone(),
            access_key_id: s3_credentials.access_key_id.clone(),
            secret_key: s3_credentials.secret_key.clone(),
            session_token: s3_credentials.session_token.clone(),
            credentials_expire_at: None,
            force_path_style: Some(s3_credentials.force_path_style),
            is_default: false,
            managed_by_cloud: false,
            lifecycle_reconcile_failed_at: None,
            lifecycle_reconcile_generation: 0,
            worker_credentials: "scoped".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            backing_service_id: None,
        };

        // This restore takes no restore run: refuse while one is restoring the
        // service in place, or its replay may still be writing.
        manager
            .refuse_command_line_restore(service_model, records)
            .await
            .map_err(|error| anyhow::anyhow!("Cannot restore the service now: {}", error))?;
        if service_model.topology == "cluster" && service_model.service_type == "postgres" {
            let metadata = serde_json::from_str::<serde_json::Value>(&backup_model.metadata)
                .map_err(|error| anyhow::anyhow!("Invalid cluster backup metadata: {}", error))?;
            let target_user_data = metadata
                .get("walg_target_user_data")
                .map(serde_json::to_string)
                .transpose()
                .map_err(|error| anyhow::anyhow!("Invalid WAL-G snapshot selector: {}", error))?;
            manager
                .restore_postgres_cluster(
                    service_model,
                    &backup_model.s3_location,
                    s3_credentials,
                    target_user_data.as_deref(),
                    &temps_providers::externalsvc::NoopRestoreGate,
                )
                .await
                .map_err(|error| anyhow::anyhow!("Failed to restore cluster: {}", error))?;
        } else {
            let restore_context = RestoreContext {
                s3_client,
                s3_credentials,
                s3_source: &s3_source,
                backup: backup_model,
                backup_location: &backup_model.s3_location,
                source_service: service_model,
                live_target_config: service_config.clone(),
                source_config: service_config,
                pool: db,
                gate: &temps_providers::externalsvc::NoopRestoreGate,
                restored_login: temps_providers::externalsvc::RestoredLogin::AsConfigured,
                container_network: None,
            };
            service
                .restore_in_place(restore_context)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to restore service: {}", e))?;
        }

        println!("  {} Service restored successfully", "✓".bright_green());
        Ok(())
    }

    fn execute_restore_service(args: RestoreServiceArgs) -> anyhow::Result<()> {
        // A restore overwrites what it targets, so the target must be this
        // command's own configuration, never a discovered service.
        let database_url = crate::database_url_source::resolve_database_url(
            args.database_url.as_deref(),
            crate::database_url_source::UrlDiscovery::ThisProcess,
        )?
        .into_url();
        info!(
            "Restoring external service from backup: {}",
            args.service_name
        );

        // Create tokio runtime for async operations
        let rt = tokio::runtime::Runtime::new()?;

        // Create S3 client
        let s3_client = rt.block_on(Self::create_s3_client(
            &args.access_key_id,
            &args.secret_access_key,
            args.session_token.as_deref(),
            &args.region,
            args.endpoint.as_deref(),
            args.force_path_style,
        ))?;
        let s3_credentials = Self::restore_s3_credentials(
            &args.access_key_id,
            &args.secret_access_key,
            args.session_token.as_deref(),
            &args.region,
            args.endpoint.as_deref(),
            &args.bucket_name,
            args.force_path_style,
        );

        println!("{}", "Reading backup index...".bright_white());
        let index = rt.block_on(Self::read_backup_index(
            &s3_client,
            &args.bucket_name,
            &args.bucket_path,
        ))?;

        // Find the backup by backup_id
        let backup = index
            .backups
            .iter()
            .find(|b| b.backup_id == args.backup_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Backup with ID '{}' not found in s3://{}/{} ({} backups listed; `temps backup list` shows them)",
                    args.backup_id,
                    args.bucket_name,
                    Self::backup_index_key(&args.bucket_path),
                    index.backups.len()
                )
            })?;

        // Download and parse metadata.json
        println!("{}", "Reading backup metadata...".bright_white());
        let metadata_key = Self::manifest_key(&backup.metadata_location);
        let metadata_key = metadata_key.as_str();

        let metadata_data = rt.block_on(async {
            let response = s3_client
                .get_object()
                .bucket(&args.bucket_name)
                .key(metadata_key)
                .send()
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to download metadata.json from S3 with key {}: {}",
                        metadata_key,
                        e
                    )
                })?;

            let data = response
                .body
                .collect()
                .await
                .map_err(|e| anyhow::anyhow!("Failed to read metadata.json data: {}", e))?;

            Ok::<Vec<u8>, anyhow::Error>(data.into_bytes().to_vec())
        })?;

        let metadata_value: serde_json::Value = serde_json::from_slice(&metadata_data)
            .map_err(|e| anyhow::anyhow!("Failed to parse metadata.json: {}", e))?;
        Self::verify_manifest_authentication(
            &metadata_value,
            &backup.backup_id,
            &args.secret_access_key,
        )?;
        let metadata: BackupMetadata = serde_json::from_value(metadata_value)
            .map_err(|e| anyhow::anyhow!("Failed to decode recovery metadata: {}", e))?;

        // Find the specific external service backup by service name
        let ext_backup = metadata
            .external_service_backups
            .iter()
            .find(|b| b.metadata.service_name == args.service_name)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Service '{}' not found in backup. Available services: {}",
                    args.service_name,
                    metadata
                        .external_service_backups
                        .iter()
                        .map(|b| b.metadata.service_name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;

        println!(
            "{} {} {}",
            "Found service:".bright_white(),
            ext_backup.metadata.service_name.bright_cyan(),
            format!("({})", ext_backup.metadata.service_type).bright_white()
        );
        println!();

        // Connect to temps database to get service config
        use sea_orm::{Database, EntityTrait};
        use temps_core::EncryptionService;
        use temps_entities::{backups, external_services};

        println!("{}", "Connecting to temps database...".bright_white());
        let db = rt
            .block_on(Database::connect(temps_database::connect_options(
                &database_url,
            )))
            .map_err(|e| anyhow::anyhow!("Failed to connect to temps database: {}", e))?;

        // Query the external service
        use sea_orm::ColumnTrait;
        use sea_orm::QueryFilter;

        let service = rt
            .block_on(async {
                external_services::Entity::find()
                    .filter(external_services::Column::Id.eq(ext_backup.service_id))
                    .one(&db)
                    .await
            })
            .map_err(|e| anyhow::anyhow!("Failed to query external service: {}", e))?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Service ID {} not found in temps database",
                    ext_backup.service_id
                )
            })?;
        let backup_model = rt
            .block_on(backups::Entity::find_by_id(ext_backup.backup_id).one(&db))
            .map_err(|error| {
                anyhow::anyhow!(
                    "Failed to query backup row {}: {}",
                    ext_backup.backup_id,
                    error
                )
            })?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Backup row {} not found in Temps database",
                    ext_backup.backup_id
                )
            })?;
        if backup_model.state != "completed"
            || backup_model.s3_location != ext_backup.s3_location
            || service.name != ext_backup.metadata.service_name
            || service.service_type != ext_backup.metadata.service_type
        {
            return Err(anyhow::anyhow!(
                "Recovery manifest identity does not match backup row {} and service id {}",
                ext_backup.backup_id,
                ext_backup.service_id
            ));
        }

        // Create encryption service and decrypt config
        let encryption_service = Arc::new(
            EncryptionService::new(&args.encryption_key)
                .map_err(|e| anyhow::anyhow!("Failed to create encryption service: {}", e))?,
        );
        rt.block_on(temps_config::data_keys::open_data_keys(
            &db,
            &encryption_service,
            &encryption_service.local_key_provider(),
            // A value whose key is not here fails on its own.
            temps_config::data_keys::Unopened::Report,
        ))?;

        let decrypted_config = if let Some(config) = &service.config {
            encryption_service
                .decrypt_string(config)
                .map_err(|e| anyhow::anyhow!("Failed to decrypt service config: {}", e))?
        } else {
            return Err(anyhow::anyhow!(
                "Service {} has no config",
                ext_backup.metadata.service_name
            ));
        };

        // Create Docker client and ExternalServiceManager
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .map_err(|e| anyhow::anyhow!("Failed to connect to Docker: {}", e))?,
        );

        let db_arc = Arc::new(db);
        let dns_registry = Arc::new(temps_providers::DnsRegistry::new(db_arc.clone()));
        let manager = temps_providers::ExternalServiceManager::new(
            db_arc.clone(),
            encryption_service,
            docker,
            dns_registry,
        );

        // Restore using the ExternalService trait method
        println!();
        println!(
            "{}",
            "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
        );
        println!(
            "{}",
            format!("   Restoring {}", ext_backup.metadata.service_name)
                .bright_white()
                .bold()
        );
        println!(
            "{}",
            "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
        );
        println!();

        rt.block_on(Self::restore_service_from_s3(ExternalServiceRestoreInput {
            actor: audit::BACKUP_RESTORE_SERVICE,
            manager: &manager,
            s3_client: &s3_client,
            s3_credentials: &s3_credentials,
            external_backup: ext_backup,
            backup_model: &backup_model,
            service_model: &service,
            database: db_arc.as_ref(),
            decrypted_config: &decrypted_config,
            records: temps_providers::services::RestoreRecords::Live,
        }))?;

        println!();
        println!(
            "{}",
            "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_green()
        );
        println!(
            "{}",
            format!(
                "   ✅ Service '{}' restored successfully!",
                ext_backup.metadata.service_name
            )
            .bright_green()
            .bold()
        );
        println!(
            "{}",
            "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_green()
        );
        println!();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> BackupMetadata {
        BackupMetadata {
            recovery_set_version: Some(2),
            complete: Some(true),
            backup_id: "recovery-uuid".to_string(),
            name: "Recovery set".to_string(),
            backup_type: "full".to_string(),
            created_at: "2026-09-02T12:00:00Z".to_string(),
            size_bytes: 42,
            artifact_sha256: None,
            server_config: None,
            server_config_encrypted: None,
            server_config_encryption: None,
            manifest_authentication: None,
            external_service_backups: vec![ExternalServiceBackup {
                backup_id: 12,
                service_id: 7,
                s3_location: "external_services/postgres/db/backup.sql.gz".to_string(),
                state: "completed".to_string(),
                size_bytes: Some(42),
                backup_type: "full".to_string(),
                metadata: ExternalServiceMetadata {
                    service_type: "postgres".to_string(),
                    service_name: "postgres-test".to_string(),
                },
            }],
        }
    }

    #[test]
    fn a_database_left_in_restoring_mode_is_not_restored() {
        let outcome = |replayed: bool, ended: bool| {
            let step = |ok: bool, error: &'static str| ok.then_some(()).ok_or(error);
            BackupCommand::database_restore_outcome(
                step(replayed, "replay failed").map_err(anyhow::Error::msg),
                step(ended, "still restoring").map_err(anyhow::Error::msg),
            )
            .map_err(|error| error.to_string())
        };
        assert_eq!(outcome(true, true), Ok(()));
        assert_eq!(outcome(true, false), Err("still restoring".to_string()));
        assert_eq!(outcome(false, true), Err("replay failed".to_string()));
        assert_eq!(
            outcome(false, false),
            Err("replay failed. In addition, still restoring".to_string())
        );
    }

    #[tokio::test]
    async fn a_control_plane_restore_is_recorded_in_the_restored_database() {
        use crate::host_audit::tests::{host_rows, test_db};
        let Some(test_db) = test_db().await else {
            return;
        };
        let restored_from = audit::ControlPlaneRestoreAudit {
            actor: audit::BACKUP_RESTORE,
            status: audit::RestoreStatus::Started,
            backup_id: "backup-uuid".to_string(),
            backup_created_at: "2026-09-02T12:00:00Z".to_string(),
        };
        for replayed in [false, true] {
            BackupCommand::record_control_plane_restore(
                &test_db.database_url,
                restored_from.clone(),
                replayed,
            )
            .await;
        }
        let rows = host_rows(test_db.db.as_ref(), "temps backup restore").await;
        assert_eq!(rows.len(), 2);
        for ((operation, data), status) in rows.iter().zip(["failed", "completed"]) {
            assert_eq!(operation, "CONTROL_PLANE_RESTORE_RUN");
            assert_eq!(data["status"], status);
            assert_eq!(data["backup_id"], "backup-uuid");
            assert_eq!(data["backup_created_at"], "2026-09-02T12:00:00Z");
        }
    }

    /// The restore itself needs S3 and a running service; one that fails
    /// before touching either still leaves both records.
    #[tokio::test]
    async fn a_failed_service_restore_is_recorded_from_start_to_outcome() {
        use crate::host_audit::tests::{host_rows, test_db};
        use sea_orm::{ActiveModelTrait, Set};
        let Some(test_db) = test_db().await else {
            return;
        };
        let now = chrono::Utc::now();
        let service = temps_entities::external_services::ActiveModel {
            name: Set("orders-db".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set("standalone".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        let backup = temps_entities::backups::Model {
            id: 12,
            name: "Backup".to_string(),
            backup_id: "backup-uuid".to_string(),
            schedule_id: None,
            backup_type: "full".to_string(),
            state: "completed".to_string(),
            started_at: now,
            finished_at: None,
            size_bytes: None,
            file_count: None,
            s3_source_id: 1,
            s3_location: "backups/12".to_string(),
            error_message: None,
            metadata: "{}".to_string(),
            checksum: None,
            compression_type: "gzip".to_string(),
            created_by: 1,
            expires_at: None,
            tags: "[]".to_string(),
            schedule_run_id: None,
        };
        let credentials = temps_providers::S3Credentials {
            access_key_id: "access-key-value".to_string(),
            secret_key: "secret-key-value".to_string(),
            session_token: None,
            region: "us-east-1".to_string(),
            endpoint: None,
            bucket_name: "backups".to_string(),
            bucket_path: String::new(),
            force_path_style: true,
        };
        let s3_client = BackupCommand::create_s3_client(
            &credentials.access_key_id,
            &credentials.secret_key,
            None,
            &credentials.region,
            None,
            true,
        )
        .await
        .unwrap();
        let manager = temps_providers::ExternalServiceManager::new(
            test_db.db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password("test")),
            Arc::new(
                bollard::Docker::connect_with_http(
                    "http://127.0.0.1:9",
                    1,
                    bollard::API_DEFAULT_VERSION,
                )
                .unwrap(),
            ),
            Arc::new(temps_providers::DnsRegistry::new(test_db.db.clone())),
        );
        let mut external_backup = metadata().external_service_backups.remove(0);
        external_backup.metadata.service_type = "no-such-engine".to_string();

        let error = BackupCommand::restore_service_from_s3(ExternalServiceRestoreInput {
            actor: audit::BACKUP_RESTORE_SERVICE,
            manager: &manager,
            s3_client: &s3_client,
            s3_credentials: &credentials,
            external_backup: &external_backup,
            backup_model: &backup,
            service_model: &service,
            database: test_db.db.as_ref(),
            decrypted_config: r#"{"password":"service-password-value"}"#,
            records: temps_providers::services::RestoreRecords::Live,
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("no-such-engine"), "{error}");

        let rows = host_rows(test_db.db.as_ref(), "temps backup restore-service").await;
        assert_eq!(rows.len(), 2, "{rows:?}");
        for ((operation, data), status) in rows.iter().zip(["started", "failed"]) {
            assert_eq!(operation, "EXTERNAL_SERVICE_RESTORE_RUN");
            assert_eq!(data["status"], status);
            assert_eq!(data["source_service_id"], service.id);
            assert_eq!(data["source_service_name"], "orders-db");
            assert_eq!(data["source_backup_id"], 12);
            assert!(!data.to_string().contains("-value"), "{data}");
        }
    }

    #[test]
    fn stateless_restore_requires_both_original_secrets_before_writing() {
        let key = "01234567890123456789012345678901";
        assert!(
            BackupCommand::validate_injected_recovery_secrets(key, "auth-a", key, "auth-a").is_ok()
        );
        assert!(
            BackupCommand::validate_injected_recovery_secrets(key, "auth-b", key, "auth-a")
                .is_err()
        );
        assert!(BackupCommand::validate_injected_recovery_secrets(
            "11111111111111111111111111111111",
            "auth-a",
            key,
            "auth-a"
        )
        .is_err());
    }

    #[test]
    fn v2_recovery_set_must_be_complete() {
        let mut value = metadata();
        value.complete = Some(false);

        let error = BackupCommand::validate_recovery_set(&value, "recovery-uuid")
            .expect_err("an incomplete v2 recovery set must be rejected");

        assert!(error.to_string().contains("is not marked complete"));
    }

    #[test]
    fn recovery_set_rejects_incomplete_external_service() {
        let mut value = metadata();
        value.external_service_backups[0].state = "failed".to_string();

        let error = BackupCommand::validate_recovery_set(&value, "recovery-uuid")
            .expect_err("a failed child must make the recovery set unusable");

        assert!(error.to_string().contains("postgres-test"));
    }

    /// A schedule that backs up only the control plane publishes a recovery
    /// set with no external-service backups; that set is complete and
    /// restorable, not an empty or partial one.
    #[test]
    fn recovery_set_with_only_the_control_plane_is_restorable() {
        let mut value = metadata();
        value.external_service_backups.clear();

        BackupCommand::validate_recovery_set(&value, "recovery-uuid")
            .expect("a control-plane-only recovery set is complete");
    }

    #[test]
    fn recovery_set_rejects_metadata_identity_mismatch() {
        let value = metadata();

        let error = BackupCommand::validate_recovery_set(&value, "different-uuid")
            .expect_err("index and metadata identities must match");

        assert!(error.to_string().contains("identity mismatch"));
    }

    #[test]
    fn encrypted_server_config_argon2id_format_round_trips() {
        let secret = "s3-secret-for-test";
        let config = "encryption_key: 01234567890123456789012345678901\n";
        let ciphertext =
            temps_core::EncryptionService::encrypt_string_with_password(secret, config)
                .expect("test config should encrypt");
        let mut value = metadata();
        value.server_config_encrypted = Some(ciphertext);
        value.server_config_encryption = Some(SERVER_CONFIG_ENCRYPTION_ARGON2ID.to_string());

        let restored = BackupCommand::resolve_server_config(&value, secret)
            .expect("matching S3 secret should decrypt the config");

        assert_eq!(restored, config);
        assert!(BackupCommand::resolve_server_config(&value, "wrong-secret").is_err());

        value.server_config_encryption = Some("aes-256-gcm+unknown-kdf".to_string());
        assert!(BackupCommand::resolve_server_config(&value, secret)
            .expect_err("unknown methods must be refused")
            .to_string()
            .contains("unsupported server-config encryption"));
    }

    #[test]
    fn authenticated_manifest_accepts_argon2id_format_and_rejects_tampering() {
        let secret = "manifest-test-secret";
        let mut value = serde_json::to_value(metadata()).expect("metadata should serialize");
        value
            .as_object_mut()
            .expect("metadata should be an object")
            .remove("manifest_authentication");
        let payload = serde_json::to_string(&value).expect("metadata should serialize");
        let authentication =
            temps_core::EncryptionService::encrypt_string_with_password(secret, &payload)
                .expect("manifest should authenticate");
        value["manifest_authentication"] = serde_json::json!(authentication);

        BackupCommand::verify_manifest_authentication(&value, "recovery-uuid", secret)
            .expect("untouched manifest should authenticate");
        assert!(
            BackupCommand::verify_manifest_authentication(&value, "recovery-uuid", "wrong")
                .is_err()
        );
        value["name"] = serde_json::json!("tampered");
        assert!(
            BackupCommand::verify_manifest_authentication(&value, "recovery-uuid", secret).is_err()
        );
    }

    /// Recovery sets written before F-009 (legacy SHA-256 key) must still restore.
    #[test]
    fn encrypted_server_config_uses_s3_secret() {
        let secret = "s3-secret-for-test";
        let config = "encryption_key: 01234567890123456789012345678901\n";
        let ciphertext = temps_core::EncryptionService::new_from_password(secret)
            .encrypt_string(config)
            .expect("test config should encrypt");
        let mut value = metadata();
        value.server_config_encrypted = Some(ciphertext);
        value.server_config_encryption = Some(SERVER_CONFIG_ENCRYPTION_LEGACY_SHA256.to_string());

        let restored = BackupCommand::resolve_server_config(&value, secret)
            .expect("matching S3 secret should decrypt the config");

        assert_eq!(restored, config);
        assert!(BackupCommand::resolve_server_config(&value, "wrong-secret").is_err());
    }

    #[test]
    fn authenticated_manifest_rejects_tampering() {
        let secret = "manifest-test-secret";
        let mut value = serde_json::to_value(metadata()).expect("metadata should serialize");
        value
            .as_object_mut()
            .expect("metadata should be an object")
            .remove("manifest_authentication");
        let payload = serde_json::to_string(&value).expect("metadata should serialize");
        let authentication = temps_core::EncryptionService::new_from_password(secret)
            .encrypt_string(&payload)
            .expect("manifest should authenticate");
        value["manifest_authentication"] = serde_json::json!(authentication);

        BackupCommand::verify_manifest_authentication(&value, "recovery-uuid", secret)
            .expect("untouched manifest should authenticate");
        value["name"] = serde_json::json!("tampered");
        assert!(
            BackupCommand::verify_manifest_authentication(&value, "recovery-uuid", secret).is_err()
        );
    }

    #[test]
    fn v2_manifest_requires_encrypted_server_config() {
        let mut value = metadata();
        value.server_config = Some("auth_secret: plaintext".to_string());

        let error = BackupCommand::resolve_server_config(&value, "unused")
            .expect_err("v2 must not downgrade to plaintext configuration");

        assert!(error
            .to_string()
            .contains("no encrypted server configuration"));
    }

    #[test]
    fn unsupported_manifest_version_is_rejected() {
        let mut value = metadata();
        value.recovery_set_version = Some(3);

        let error = BackupCommand::validate_recovery_set(&value, "recovery-uuid")
            .expect_err("unknown manifest versions must fail closed");

        assert!(error.to_string().contains("unsupported manifest version"));
    }

    #[test]
    fn control_plane_digest_detects_modified_bytes() {
        use sha2::{Digest, Sha256};

        let directory = tempfile::tempdir().expect("test directory should be created");
        let backup = directory.path().join("backup.sql.gz");
        std::fs::write(&backup, b"trusted-backup").expect("backup should be written");
        let mut value = metadata();
        value.artifact_sha256 = Some(hex::encode(Sha256::digest(b"trusted-backup")));

        BackupCommand::verify_control_plane_artifact(&value, &backup)
            .expect("matching artifact should verify");
        std::fs::write(&backup, b"modified-backup").expect("backup should be modified");
        assert!(BackupCommand::verify_control_plane_artifact(&value, &backup).is_err());
    }

    #[test]
    fn legacy_plaintext_server_config_remains_readable() {
        let mut value = metadata();
        value.recovery_set_version = None;
        value.complete = None;
        value.server_config = Some("encryption_key: legacy-key".to_string());

        assert_eq!(
            BackupCommand::resolve_server_config(&value, "unused")
                .expect("legacy config should remain supported"),
            "encryption_key: legacy-key"
        );
    }

    #[test]
    fn server_config_secrets_are_parsed_as_yaml() {
        let config =
            "encryption_key: '01234567890123456789012345678901'\nauth_secret: \"auth-value\"\n";

        assert_eq!(
            BackupCommand::extract_encryption_key(config)
                .expect("quoted encryption key should parse"),
            "01234567890123456789012345678901"
        );
        assert_eq!(
            BackupCommand::extract_auth_secret(config).expect("quoted auth secret should parse"),
            "auth-value"
        );
    }

    #[test]
    fn installing_recovery_secret_preserves_previous_value() {
        let directory = tempfile::tempdir().expect("test directory should be created");
        let target = directory.path().join("encryption_key");
        std::fs::write(&target, "old-value").expect("old value should be written");

        BackupCommand::install_recovery_secret(directory.path(), "encryption_key", "new-value")
            .expect("recovery secret should be installed");

        assert_eq!(
            std::fs::read_to_string(&target).expect("new secret should be readable"),
            "new-value"
        );
        let preserved = std::fs::read_dir(directory.path())
            .expect("test directory should be readable")
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("encryption_key.pre-restore-")
            })
            .expect("previous secret should be preserved");
        assert_eq!(
            std::fs::read_to_string(preserved.path()).expect("preserved secret should be readable"),
            "old-value"
        );
    }

    #[test]
    fn database_url_redaction_hides_password() {
        let redacted = BackupCommand::redact_database_url(
            "postgresql://temps:super-secret@127.0.0.1:5432/temps?sslpassword=query-secret#fragment-secret",
        );

        assert!(!redacted.contains("super-secret"));
        assert!(!redacted.contains("query-secret"));
        assert!(!redacted.contains("fragment-secret"));
        assert!(redacted.contains("REDACTED"));
    }

    #[test]
    fn restore_credentials_use_parsed_cli_values_without_environment_lookup() {
        let credentials = BackupCommand::restore_s3_credentials(
            "flag-access-key",
            "flag-secret-key",
            None,
            "eu-central-1",
            Some("https://objects.example.test"),
            "recovery-bucket",
            true,
        );

        assert_eq!(credentials.access_key_id, "flag-access-key");
        assert_eq!(credentials.secret_key, "flag-secret-key");
        assert_eq!(credentials.region, "eu-central-1");
        assert_eq!(
            credentials.endpoint.as_deref(),
            Some("https://objects.example.test")
        );
        assert_eq!(credentials.bucket_name, "recovery-bucket");
        assert!(credentials.bucket_path.is_empty());
        assert!(credentials.force_path_style);
    }

    #[test]
    fn recovery_secret_parent_rejects_a_file_as_data_directory() {
        let directory = tempfile::tempdir().expect("test directory should be created");
        let file = directory.path().join("not-a-directory");
        std::fs::write(&file, "data").expect("test file should be written");

        let error = BackupCommand::recovery_secret_parent(&file)
            .expect_err("a file cannot be used as the Temps data directory");

        assert!(error.to_string().contains("is not a directory"));
    }

    #[cfg(unix)]
    #[test]
    fn recovery_secret_install_rejects_a_symlinked_data_directory() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("test directory should be created");
        let actual = directory.path().join("actual");
        let linked = directory.path().join("linked");
        std::fs::create_dir(&actual).expect("actual directory should be created");
        symlink(&actual, &linked).expect("directory symlink should be created");

        let preflight_error = BackupCommand::recovery_secret_parent(&linked)
            .expect_err("preflight must reject a symlinked data directory");
        assert!(preflight_error.to_string().contains("symlink"));

        let install_error = BackupCommand::install_recovery_secrets(
            &linked,
            "01234567890123456789012345678901",
            "test-auth-secret",
        )
        .expect_err("secret installation must reject a symlinked data directory");
        assert!(install_error.to_string().contains("symlink"));
        assert_eq!(
            std::fs::read_dir(&actual)
                .expect("actual directory should be readable")
                .count(),
            0
        );
    }

    #[test]
    fn s3_location_parser_accepts_key_and_matching_uri() {
        assert_eq!(
            BackupCommand::s3_key_from_location("/root/backup.sql.gz", "bucket")
                .expect("plain object key should parse"),
            "root/backup.sql.gz"
        );
        assert_eq!(
            BackupCommand::s3_key_from_location(
                "s3://bucket/root/external/postgres/walg",
                "bucket",
            )
            .expect("matching S3 URI should parse"),
            "root/external/postgres/walg"
        );
    }

    #[test]
    fn s3_location_parser_rejects_cross_bucket_uri() {
        let error = BackupCommand::s3_key_from_location("s3://other/root/backup.sql.gz", "bucket")
            .expect_err("cross-bucket artifact references must fail closed");

        assert!(error.to_string().contains("does not match"));
    }

    /// Serve every request with one canned S3 response, the way S3 answers a
    /// GET for a key or bucket that does not exist.
    async fn fake_s3(status: &'static str, code: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake S3");
        let address = listener.local_addr().expect("fake S3 address");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = vec![0_u8; 8192];
                let _ = socket.read(&mut request).await;
                let body = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>not here</Message></Error>"
                );
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        format!("http://{address}")
    }

    async fn read_index_error(endpoint: &str, bucket_path: &str) -> String {
        let client = BackupCommand::create_s3_client(
            "test-access-key",
            "test-secret-key",
            None,
            "us-east-1",
            Some(endpoint),
            true,
        )
        .await
        .expect("client");
        BackupCommand::read_backup_index(&client, "recovery-bucket", bucket_path)
            .await
            .expect_err("the index does not exist")
            .to_string()
    }

    #[test]
    fn manifest_key_replaces_only_a_final_dump_file_name() {
        for (location, key) in [
            (
                "/archive/backups/2026/id/metadata.json",
                "archive/backups/2026/id/metadata.json",
            ),
            (
                "backups/2026/id/backup.sql.gz",
                "backups/2026/id/metadata.json",
            ),
            (
                "backups/2026/id/backup.postgresql.gz",
                "backups/2026/id/metadata.json",
            ),
            (
                "archive/backup.sql.gz/backups/2026/id/metadata.json",
                "archive/backup.sql.gz/backups/2026/id/metadata.json",
            ),
            (
                "archive/backup.sql.gz/backups/2026/id/backup.sql.gz",
                "archive/backup.sql.gz/backups/2026/id/metadata.json",
            ),
            ("backup.sql.gz", "metadata.json"),
        ] {
            assert_eq!(BackupCommand::manifest_key(location), key, "{location}");
        }
    }

    /// `temps backup list` with the wrong bucket path used to say only
    /// "service error". It now names the object it looked for and how the
    /// path is formed.
    #[tokio::test]
    async fn missing_index_names_the_key_that_was_looked_for() {
        let endpoint = fake_s3("404 Not Found", "NoSuchKey").await;

        let message = read_index_error(&endpoint, "/platform-a/").await;
        assert!(
            message.starts_with("No backup index at s3://recovery-bucket/platform-a/index.json."),
            "{message}"
        );
        assert!(message.contains("'platform-a/backups'"), "{message}");
        assert!(!message.contains("service error"), "{message}");

        let message = read_index_error(&endpoint, "").await;
        assert!(
            message.starts_with("No backup index at s3://recovery-bucket/index.json."),
            "{message}"
        );
    }

    #[tokio::test]
    async fn missing_bucket_and_other_failures_name_the_index_location() {
        let endpoint = fake_s3("404 Not Found", "NoSuchBucket").await;
        let message = read_index_error(&endpoint, "backups").await;
        assert_eq!(
            message,
            "Bucket 'recovery-bucket' does not exist (looking for s3://recovery-bucket/backups/index.json)"
        );

        let endpoint = fake_s3("403 Forbidden", "AccessDenied").await;
        let message = read_index_error(&endpoint, "backups").await;
        assert_eq!(
            message,
            "Failed to download the backup index s3://recovery-bucket/backups/index.json: AccessDenied: not here"
        );
    }
}
