// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! WAL-G backup of PostgreSQL clusters. The in-place restore is in
//! `cluster_restore`.

use crate::externalsvc::postgres::shell_escape;
use crate::externalsvc::walg_env_key::lock_walg_env_script;
use crate::services::*;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, Set};
use temps_entities::{external_service_backups, external_services};
use tracing::{info, warn};

use crate::remote_service_client::WorkerS3Destination;
use temps_service_protocol::ServiceOperation;

/// The repository a cluster seed fetches from and how it picks the backup: the
/// exact snapshot a discovered stop-sentinel key names, else the user data, else
/// the latest.
pub(super) fn cluster_fetch_target<'a>(
    location: &'a str,
    target_user_data: Option<&'a str>,
) -> (&'a str, crate::externalsvc::postgres::WalgFetchSelector<'a>) {
    let (repository, snapshot) = match crate::externalsvc::postgres::walg_snapshot(location) {
        Some((root, name)) => (root, Some(name)),
        None => (location, None),
    };
    (
        repository,
        crate::externalsvc::postgres::WalgFetchSelector::new(snapshot, target_user_data),
    )
}

/// Build the env-file lines that WAL-G needs for both `backup-push`
/// and `wal-push`. Same shape used by the standalone postgres path —
/// kept here so the cluster path produces an identical file (any
/// post-failover archiver that sources it works the same way).
pub(super) fn build_walg_env(
    creds: &crate::S3Credentials,
    walg_s3_prefix: &str,
    resolved_endpoint: Option<&str>,
) -> Result<Vec<String>, String> {
    fn export(name: &str, value: &str) -> Result<String, String> {
        if value.contains(['\r', '\n']) {
            return Err(format!("{name} must not contain CR or LF characters"));
        }
        Ok(format!("export {name}={}", shell_escape(value)))
    }

    let mut env = vec![
        export("WALG_S3_PREFIX", walg_s3_prefix)?,
        export("AWS_ACCESS_KEY_ID", &creds.access_key_id)?,
        export("AWS_SECRET_ACCESS_KEY", &creds.secret_key)?,
        export("AWS_REGION", &creds.region)?,
        // Pin the WAL segment compression to lz4 — fast, low CPU,
        // matches the standalone path. Operators who want zstd can
        // override via service parameters in a follow-up.
        "export WALG_COMPRESSION_METHOD='lz4'".to_string(),
    ];
    // Only for a temporary (STS-style) credential. A long-lived
    // operator-configured credential emits no AWS_SESSION_TOKEN at all —
    // exporting an empty one would be signed and rejected. The empty-string
    // filter is what makes that true for `Some("")` as well, matching
    // `aws_session_token_env` and `mc_host_credential`.
    if let Some(session_token) = creds
        .session_token
        .as_deref()
        .filter(|token| !token.is_empty())
    {
        env.push(export("AWS_SESSION_TOKEN", session_token)?);
    }
    if let Some(endpoint) = resolved_endpoint {
        env.push(export("AWS_ENDPOINT", endpoint)?);
    }
    if creds.uses_path_style() {
        env.push("export AWS_S3_FORCE_PATH_STYLE='true'".to_string());
    }
    Ok(env)
}

/// The variable that carries the contents of `walg.env` to the script writing
/// it, which keeps the credentials off the command line any process in the
/// container can read.
pub(super) const WALG_ENV_VAR: &str = "TEMPS_WALG_ENV";

/// Shell that replaces the `walg.env` at `path` with [`WALG_ENV_VAR`], readable
/// only by its owner. It holds the lock a renewal of the key takes too, and
/// renames a complete file over the old one, which stays as it was if anything
/// fails: `archive_command` reads it at any moment.
pub(super) fn write_walg_env_script(path: &str) -> String {
    let env = shell_escape(path);
    let tmp = shell_escape(&format!("{path}.tmp"));
    let lock = lock_walg_env_script(path);
    format!(
        "umask 077; {lock}rm -f {tmp}; \
         if printf '%s\\n' \"${WALG_ENV_VAR}\" > {tmp} && chmod 600 {tmp} && mv -f {tmp} {env}; \
         then exit 0; fi; rm -f {tmp}; exit 1"
    )
}

/// WAL-G's settings as plain `NAME=value` entries, for a container's
/// environment (no shell in between): the same variables [`build_walg_env`]
/// exports.
pub(super) fn walg_env_entries(
    creds: &crate::S3Credentials,
    walg_s3_prefix: &str,
    resolved_endpoint: Option<&str>,
) -> Result<Vec<String>, String> {
    fn entry(name: &str, value: &str) -> Result<String, String> {
        if value.contains(['\r', '\n', '\0']) {
            return Err(format!("{name} must not contain CR, LF or NUL characters"));
        }
        Ok(format!("{name}={value}"))
    }
    let mut env = vec![
        entry("WALG_S3_PREFIX", walg_s3_prefix)?,
        entry("AWS_ACCESS_KEY_ID", &creds.access_key_id)?,
        entry("AWS_SECRET_ACCESS_KEY", &creds.secret_key)?,
        entry("AWS_REGION", &creds.region)?,
        "WALG_COMPRESSION_METHOD=lz4".to_string(),
    ];
    if let Some(session_token) = creds
        .session_token
        .as_deref()
        .filter(|token| !token.is_empty())
    {
        env.push(entry("AWS_SESSION_TOKEN", session_token)?);
    }
    if let Some(endpoint) = resolved_endpoint {
        env.push(entry("AWS_ENDPOINT", endpoint)?);
    }
    if creds.uses_path_style() {
        env.push("AWS_S3_FORCE_PATH_STYLE=true".to_string());
    }
    Ok(env)
}

// ---------------------------------------------------------------------------
// Runtime + stats DTOs (response shapes for the runtime/stats endpoints).
//
// These surface raw container state so the UI can warn about restarts and
// OOM kills, plus live CPU/memory usage. Cluster services return a list
// of members; standalone services return a single entry with role="standalone".
// ---------------------------------------------------------------------------

/// The worker node data member `member` of cluster `service_id` runs on,
/// refusing one on the control plane: its backup takes this server's Docker.
fn cluster_member_node(
    service_id: i32,
    member: &ServiceMemberInfo,
) -> Result<i32, ExternalServiceError> {
    member
        .node_id
        .ok_or_else(|| ExternalServiceError::ParameterValidationFailed {
            service_id,
            reason: format!(
                "member '{}' (ordinal {}) of cluster service {service_id} runs on the control \
                 plane; its backup uses this server's Docker, not a worker's",
                member.container_name, member.ordinal
            ),
        })
}

/// How often the WAL-G settings are written on a cluster's primary when its
/// node gives no answer.
const PRIMARY_SETTINGS_RETRY: temps_core::retry::RetryConfig = temps_core::retry::RetryConfig {
    max_attempts: 3,
    base_delay: std::time::Duration::from_millis(200),
    max_delay: std::time::Duration::from_secs(2),
    backoff_factor: 2,
};

/// `error` of an operation in `member`, naming the member and its node. A
/// refusal keeps its type, which the API answers by.
fn member_operation_error(
    member: &ServiceMemberInfo,
    error: ExternalServiceError,
) -> ExternalServiceError {
    match member.node_id {
        Some(node_id) if !error.refused_service_operation() => {
            ExternalServiceError::InternalError {
                reason: format!(
                    "Remote exec failed on member '{}' (node {}): {}",
                    member.container_name, node_id, error
                ),
            }
        }
        _ => error,
    }
}

/// Whether the script that writes `walg.env` on `member` ended well.
fn walg_env_written(
    member: &ServiceMemberInfo,
    exit_code: i64,
    stderr: &str,
) -> Result<(), ExternalServiceError> {
    if exit_code == 0 {
        return Ok(());
    }
    Err(ExternalServiceError::InternalError {
        reason: format!(
            "Failed to write walg.env on '{}' (exit {}): {}",
            member.container_name,
            exit_code,
            stderr.trim()
        ),
    })
}

impl ExternalServiceManager {
    /// Write the WAL-G settings on `primary`, then on every other running
    /// data member of `members`, then push the base backup from `primary`.
    ///
    /// The push takes its destination from the settings file on the primary,
    /// so without a confirmed write it could go to the place an older file
    /// names and be recorded at the new one: a write that failed fails the
    /// backup. It comes before the standbys' so that a primary that takes no
    /// settings leaves every member on the ones it had, and before the push so
    /// that a push that fails leaves every member it reached on the same ones:
    /// whichever is promoted then archives where the primary did.
    ///
    /// When it did not happen, `record` is marked failed with the reason
    /// before the error is returned: a refusal (the node's host policy, an
    /// older agent) or an unreachable agent must not leave it `running`.
    async fn push_cluster_base_backup(
        &self,
        members: &[ServiceMemberInfo],
        primary: &ServiceMemberInfo,
        walg_settings: &ServiceOperation,
        record: external_service_backups::Model,
    ) -> Result<external_service_backups::Model, ExternalServiceError> {
        let service_id = record.service_id;
        let push = async {
            // A worker's lost answer leaves it open which settings the primary
            // has. Writing them again is harmless and settles it. A refusal or
            // a rejected request is an answer already, and so is this server's
            // own Docker saying it cannot run the write.
            let (exit_code, _stdout, stderr) = PRIMARY_SETTINGS_RETRY
                .retry_if(
                    || {
                        self.run_service_operation(
                            primary.node_id,
                            &primary.container_name,
                            walg_settings,
                        )
                    },
                    |error| primary.node_id.is_some() && !error.answered_without_running(),
                )
                .await
                .map_err(|error| member_operation_error(primary, error))?;
            walg_env_written(primary, exit_code, &stderr)?;
            for m in members.iter().filter(|m| {
                !is_role_monitor(&m.role) && m.status == "running" && m.id != primary.id
            }) {
                if let Err(e) = self.write_walg_env_file(m, walg_settings).await {
                    // Don't fail the backup over an env file on a non-primary.
                    // Failover would lose archiving on this node, but the next
                    // backup will re-write it.
                    warn!(
                        service_id,
                        member_id = m.id,
                        node_id = ?m.node_id,
                        error = %e,
                        "Failed to write walg.env to cluster member; continuing"
                    );
                }
            }
            let push = ServiceOperation::PushClusterBaseBackup {};
            let (exit_code, stdout, stderr) = self.run_operation_in_member(primary, &push).await?;
            if exit_code == 0 {
                return Ok(());
            }
            Err(ExternalServiceError::InternalError {
                reason: format!(
                    "wal-g backup-push failed on '{}' (exit {}): {}",
                    primary.container_name,
                    exit_code,
                    if stderr.is_empty() { stdout } else { stderr }.trim()
                ),
            })
        };
        let Err(error) = push.await else {
            return Ok(record);
        };
        let mut update: external_service_backups::ActiveModel = record.into();
        update.state = Set("failed".to_string());
        update.error_message = Set(Some(error.to_string()));
        update.finished_at = Set(Some(Utc::now()));
        if let Err(update_error) = update.update(self.db.as_ref()).await {
            warn!(
                service_id,
                error = %update_error,
                "Failed to mark the cluster backup as failed"
            );
        }
        Err(error)
    }

    /// Run a WAL-G basebackup against a Postgres HA cluster.
    ///
    /// Routes the backup to the **current primary** (resolved from
    /// `service_members` — kept fresh by the role reconciler). Writes
    /// the WAL-G env file to **every running data member** so failover
    /// doesn't break continuous WAL archiving — the new primary picks
    /// up the same env file and `archive_command` (which lives in
    /// `postgresql.auto.conf`, replicated through streaming).
    ///
    /// Writes an `external_service_backups` row tied to `backup_id`,
    /// transitioning it through `running` → `completed`/`failed` so
    /// the standard backup listing/restore flow works for clusters
    /// without further special-casing.
    ///
    /// Returns the WAL-G S3 prefix on success — same shape as the
    /// standalone postgres path so the rest of `temps-backup` doesn't
    /// have to special-case clusters.
    ///
    /// Designed to be called from `BackupService::backup_external_service`
    /// when `service.topology == "cluster"`.
    pub async fn backup_postgres_cluster(
        &self,
        service: &external_services::Model,
        s3_credentials: &crate::S3Credentials,
        subpath_root: &str,
        backup_id: i32,
    ) -> Result<crate::externalsvc::BackupOutcome, ExternalServiceError> {
        info!(
            service_id = service.id,
            service_name = %service.name,
            "Starting WAL-G basebackup for cluster"
        );

        if service.topology != "cluster" || service.service_type != "postgres" {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id: service.id,
                reason: format!(
                    "backup_postgres_cluster requires topology='cluster' and service_type='postgres' (got {}/{})",
                    service.topology, service.service_type,
                ),
            });
        }

        // Single stable WAL-G prefix per cluster. WAL-G needs every
        // basebackup + WAL segment under the same prefix so
        // backup-fetch + wal-fetch can find each other.
        let walg_prefix = format!(
            "s3://{}/{}/walg",
            s3_credentials.bucket_name,
            subpath_root.trim_matches('/'),
        );

        // Before anything is read or recorded: settings that cannot be written
        // to `walg.env` back nothing up.
        build_walg_env(
            s3_credentials,
            &walg_prefix,
            s3_credentials.endpoint.as_deref(),
        )
        .map_err(|reason| ExternalServiceError::ParameterValidationFailed {
            service_id: service.id,
            reason: format!("Invalid WAL-G S3 configuration: {reason}"),
        })?;

        let members = self.get_service_members(service.id).await?;
        let health = self.cluster_health(service).await;
        // Resolve the sole healthy, fresh writer back through persisted member
        // identity. Monitor state is authoritative for role, but never for a
        // credential destination.
        let primary = healthy_writable_primary_nodename(&health)
            .and_then(|nodename| trusted_primary_member(&members, nodename))
            .ok_or(ExternalServiceError::InitializationFailed {
                id: service.id,
                reason: "Cannot run backup: cluster has no unique healthy, recently reporting primary (monitor unreachable, election incomplete, or primary state ambiguous)".to_string(),
            })?;

        // Resolve the S3 endpoint relative to the primary's container.
        // Important for self-hosted MinIO setups where the endpoint
        // looks like `localhost:9000` from the host but needs to be
        // a Docker-routable address from inside the container.
        let resolved_endpoint = if primary.node_id.is_none() {
            let docker = self.require_docker()?;
            s3_credentials
                .resolve_endpoint_for_container(&docker, &primary.container_name)
                .await
        } else {
            // Remote primary — we can't introspect the worker's docker
            // from here. Use the configured endpoint as-is; the agent
            // sees the same network the user supplied.
            s3_credentials.endpoint.clone()
        };

        let walg_settings = ServiceOperation::WriteWalgSettings {
            destination: WorkerS3Destination {
                bucket: s3_credentials.bucket_name.clone(),
                region: s3_credentials.region.clone(),
                force_path_style: s3_credentials.uses_path_style(),
                endpoint: resolved_endpoint,
                access_key_id: s3_credentials.access_key_id.clone(),
                secret_access_key: s3_credentials.secret_key.clone(),
                session_token: s3_credentials.session_token.clone(),
            },
            walg_prefix: walg_prefix.clone(),
        };

        // Write the external_service_backups row before the backup starts so
        // the UI's backup listing reflects it in progress. Updated to
        // completed/failed at the end: nothing between here and the push may
        // return early, or the row would stay `running`.
        let metadata = serde_json::json!({
            "service_type": "postgres",
            "service_name": service.name,
            "topology": "cluster",
            "backup_tool": "wal-g",
            "primary_member_id": primary.id,
            "primary_container": primary.container_name,
        });
        let backup_record = external_service_backups::ActiveModel {
            service_id: Set(service.id),
            backup_id: Set(backup_id),
            backup_type: Set("full".to_string()),
            state: Set("running".to_string()),
            started_at: Set(Utc::now()),
            s3_location: Set(String::new()),
            metadata: Set(metadata),
            compression_type: Set("lz4".to_string()),
            created_by: Set(0),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await?;

        // Hand the settings to every data member (kilobytes per file) and run
        // the basebackup against the primary. With the file on the standbys a
        // failover doesn't lose archiving: ALTER SYSTEM below is replicated
        // via the data directory (postgresql.auto.conf), but the file isn't.
        info!(
            service_id = service.id,
            primary_container = %primary.container_name,
            primary_node_id = ?primary.node_id,
            walg_prefix,
            "Running wal-g backup-push on primary"
        );

        let backup_record = self
            .push_cluster_base_backup(&members, primary, &walg_settings, backup_record)
            .await?;

        info!(
            service_id = service.id,
            walg_prefix, "wal-g basebackup completed; enabling continuous WAL archiving"
        );

        // Enable archive_command via ALTER SYSTEM. Idempotent — if it's
        // already set to the same value, postgres just rewrites the
        // line. The setting lives in postgresql.auto.conf which IS
        // streamed to replicas, so a future failover doesn't need this
        // step repeated.
        if let Err(e) = self.enable_cluster_wal_archiving(primary, service).await {
            // Don't fail the backup — the basebackup is on S3. WAL
            // archiving will be off until the next backup retries it.
            warn!(
                service_id = service.id,
                error = %e,
                "Basebackup succeeded but enabling continuous WAL archiving failed"
            );
        }

        // Compute size by listing the WAL-G prefix in S3.
        let s3_list_prefix = format!("{}/walg/", subpath_root.trim_matches('/'));
        let s3_client = s3_credentials.build_s3_client().await;
        let size_bytes = match crate::externalsvc::s3_util::list_total_size(
            &s3_client,
            &s3_credentials.bucket_name,
            &s3_list_prefix,
        )
        .await
        {
            Ok(n) => Some(n),
            Err(e) => {
                warn!(
                    service_id = service.id,
                    error = %e,
                    "Cluster backup succeeded but failed to compute size from S3"
                );
                None
            }
        };

        // Success — mark the row completed with the prefix and size.
        let mut update: external_service_backups::ActiveModel = backup_record.into();
        update.state = Set("completed".to_string());
        update.s3_location = Set(walg_prefix.clone());
        update.finished_at = Set(Some(Utc::now()));
        update.size_bytes = Set(size_bytes);
        if let Err(e) = update.update(self.db.as_ref()).await {
            warn!(
                service_id = service.id,
                error = %e,
                "Backup succeeded but failed to mark external_service_backups row as completed"
            );
        }

        Ok(crate::externalsvc::BackupOutcome::new(
            walg_prefix,
            size_bytes,
        ))
    }

    /// Write `/var/lib/postgresql/walg.env` to a single cluster member.
    /// The file is sourced by both `archive_command` (every WAL
    /// segment) and `backup-push` (basebackups), so both paths use
    /// identical credentials without needing them in the postgres
    /// process environment (which would leak into pg_dump output).
    async fn write_walg_env_file(
        &self,
        member: &ServiceMemberInfo,
        settings: &ServiceOperation,
    ) -> Result<(), ExternalServiceError> {
        let (exit_code, _stdout, stderr) = self.run_operation_in_member(member, settings).await?;
        walg_env_written(member, exit_code, &stderr)
    }

    /// Run `ALTER SYSTEM SET archive_command` on the cluster's primary.
    /// `postgresql.auto.conf` is part of pgdata and gets streamed to
    /// replicas, so this only needs to run once per cluster (not per
    /// failover). Re-running is harmless.
    async fn enable_cluster_wal_archiving(
        &self,
        primary: &ServiceMemberInfo,
        service: &external_services::Model,
    ) -> Result<(), ExternalServiceError> {
        // Pull the app-user credentials so psql can authenticate. We
        // keep them in cluster parameters under `username` / `password`.
        let parameters = self.get_service_parameters(service.id).await?;
        let username = parameters
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or("postgres")
            .to_string();
        let password = parameters
            .get("password")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let database = parameters
            .get("database")
            .and_then(|v| v.as_str())
            .unwrap_or("postgres")
            .to_string();

        let (exit_code, _stdout, stderr) = self
            .run_operation_in_member(
                primary,
                &ServiceOperation::EnableClusterWalArchiving {
                    username,
                    password,
                    database,
                },
            )
            .await?;
        if exit_code != 0 {
            return Err(ExternalServiceError::InternalError {
                reason: format!(
                    "ALTER SYSTEM SET archive_command failed (exit {}): {}",
                    exit_code,
                    stderr.trim()
                ),
            });
        }
        Ok(())
    }

    /// Run `operation` in a cluster member's container, on this host or
    /// through the agent of the worker it runs on. Returns the exit code,
    /// stdout and stderr.
    pub(super) async fn run_operation_in_member(
        &self,
        member: &ServiceMemberInfo,
        operation: &ServiceOperation,
    ) -> Result<(i64, String, String), ExternalServiceError> {
        self.run_service_operation(member.node_id, &member.container_name, operation)
            .await
            .map_err(|error| member_operation_error(member, error))
    }

    /// Take a WAL-G base backup of PostgreSQL HA cluster `service_id` from
    /// `primary`, a data member on a worker node, with the cluster engine run
    /// by that node's agent: only that node's Docker reaches the member's
    /// container. The login is the service's stored one; the destination's
    /// credentials and the login travel sealed.
    pub async fn walg_backup_worker_postgres_cluster(
        &self,
        service_id: i32,
        primary: &ServiceMemberInfo,
        destination: crate::remote_service_client::WorkerS3Destination,
        bucket_path: String,
        backup_uuid: String,
    ) -> Result<crate::remote_service_client::PostgresWalgBackupResult, ExternalServiceError> {
        let node_id = cluster_member_node(service_id, primary)?;
        let request = self
            .cluster_walg_backup_request(service_id, primary, destination, bucket_path, backup_uuid)
            .await?;
        self.get_remote_client(node_id)
            .await?
            .postgres_cluster_walg_backup(&request)
            .await
    }

    /// The request [`Self::walg_backup_worker_postgres_cluster`] sends for
    /// `primary`.
    async fn cluster_walg_backup_request(
        &self,
        service_id: i32,
        primary: &ServiceMemberInfo,
        destination: crate::remote_service_client::WorkerS3Destination,
        bucket_path: String,
        backup_uuid: String,
    ) -> Result<crate::remote_service_client::PostgresClusterWalgBackupRequest, ExternalServiceError>
    {
        let service = self.get_service(service_id).await?;
        let parameters =
            serde_json::Value::Object(self.parameters_of(&service)?.into_iter().collect());
        let login =
            crate::externalsvc::postgres_walg_backup::PostgresLogin::from_parameters(&parameters);
        Ok(
            crate::remote_service_client::PostgresClusterWalgBackupRequest {
                service_id,
                service: service.name,
                ordinal: primary.ordinal,
                pg_port: primary.port.unwrap_or(5432),
                username: login.username,
                password: login.password,
                database: login.database,
                destination,
                bucket_path,
                backup_uuid,
            },
        )
    }

    /// Where the WAL-G base backup of cluster `service_id` started under
    /// `backup_uuid` on node `node_id` (its primary's) is, for a backup whose
    /// request went unanswered while the node's backup ran on.
    pub async fn walg_backup_outcome_worker_postgres_cluster(
        &self,
        service_id: i32,
        node_id: i32,
        backup_uuid: &str,
    ) -> Result<crate::remote_service_client::PostgresWalgBackupProgress, ExternalServiceError>
    {
        let service = self.get_service(service_id).await?;
        self.get_remote_client(node_id)
            .await?
            .postgres_walg_backup_outcome(
                &crate::remote_service_client::PostgresWalgBackupOutcomeRequest {
                    service: service.name,
                    backup_uuid: backup_uuid.to_string(),
                },
            )
            .await
    }

    /// Stop the WAL-G base backup of cluster `service_id` started under
    /// `backup_uuid` on node `node_id` (its primary's), for a backup
    /// cancelled on the control plane: the node stops the script in the
    /// member's container and frees its slot.
    pub async fn cancel_walg_backup_worker_postgres_cluster(
        &self,
        service_id: i32,
        node_id: i32,
        backup_uuid: &str,
    ) -> Result<crate::remote_service_client::PostgresWalgBackupCancel, ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        self.get_remote_client(node_id)
            .await?
            .postgres_walg_backup_cancel(
                &crate::remote_service_client::PostgresWalgBackupOutcomeRequest {
                    service: service.name,
                    backup_uuid: backup_uuid.to_string(),
                },
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Start the script that writes `contents`, as a member's shell runs it.
    fn write(path: &std::path::Path, contents: &str) -> std::process::Child {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(write_walg_env_script(path.to_str().unwrap()))
            .env(WALG_ENV_VAR, contents)
            .spawn()
            .unwrap()
    }

    #[test]
    fn a_member_gets_a_complete_walg_env_only_its_owner_can_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // A space and a quote, which the script must escape.
        let path = dir.path().join("pg data's").join("walg.env");
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        // What an interrupted write left behind.
        std::fs::write(path.with_extension("env.tmp"), "half").unwrap();
        let mut key = credentials();
        for secret in ["first'secret", "second"] {
            key.secret_key = secret.to_string();
            let env = build_walg_env(&key, "s3://backups/ha/walg", None)
                .unwrap()
                .join("\n");
            assert!(write(&path, &env).wait().unwrap().success());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{env}\n"));
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let mut left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["walg.env", "walg.env.lock"]);
    }

    /// Needs `flock` (util-linux), as in the PostgreSQL images; skips where it
    /// is missing.
    #[test]
    fn a_member_write_waits_for_a_renewal_of_the_key() {
        if std::process::Command::new("flock")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: flock is not installed here");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("walg.env");
        std::fs::write(&path, "old\n").unwrap();
        let renewal = std::fs::File::create(dir.path().join("walg.env.lock")).unwrap();
        renewal.lock().unwrap();

        let mut writer = write(&path, "new");
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(writer.try_wait().unwrap().is_none(), "it did not wait");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");

        renewal.unlock().unwrap();
        assert!(writer.wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
    }

    fn credentials() -> crate::S3Credentials {
        crate::S3Credentials {
            access_key_id: "key".to_string(),
            secret_key: "secret".to_string(),
            session_token: Some("token".to_string()),
            region: "us-east-1".to_string(),
            endpoint: None,
            bucket_name: "backups".to_string(),
            bucket_path: String::new(),
            force_path_style: true,
        }
    }

    fn worker_destination() -> crate::remote_service_client::WorkerS3Destination {
        crate::remote_service_client::WorkerS3Destination {
            bucket: "backups".to_string(),
            region: "us-east-1".to_string(),
            endpoint: Some("s3.example.test".to_string()),
            force_path_style: true,
            access_key_id: "scoped-key".to_string(),
            secret_access_key: "scoped-secret".to_string(),
            session_token: Some("scoped-session".to_string()),
        }
    }

    fn running_backup() -> external_service_backups::Model {
        external_service_backups::Model {
            id: 41,
            service_id: 7,
            backup_id: 5,
            backup_type: "full".to_string(),
            state: "running".to_string(),
            started_at: Utc::now(),
            finished_at: None,
            size_bytes: None,
            s3_location: String::new(),
            error_message: None,
            metadata: serde_json::json!({}),
            checksum: None,
            compression_type: "lz4".to_string(),
            created_by: 0,
            expires_at: None,
            service_name_snapshot: None,
            service_type_snapshot: None,
        }
    }

    fn walg_settings() -> ServiceOperation {
        ServiceOperation::WriteWalgSettings {
            destination: worker_destination(),
            walg_prefix: "s3://backups/orders/walg".to_string(),
        }
    }

    /// The push reads its destination from the settings file on the primary.
    /// Without a confirmed write of that file nothing is pushed, or the backup
    /// would be recorded at a place it did not go to, and the standby is not
    /// asked either: no member then archives anywhere new. A push comes after
    /// both, so one that fails leaves them on the same settings.
    #[tokio::test]
    async fn a_base_backup_is_pushed_only_once_its_settings_are_written() {
        use crate::services::test_support::{control_plane_manager_with_db, service_member_info};
        use crate::services::test_worker::{
            TestWorker, DENIED, DONE, HANGS_UP, NO_ROUTE, OPERATION,
        };
        use sea_orm::{DatabaseBackend, MockDatabase};

        const EXITS_1: (&str, &str) = (
            "200 OK",
            r#"{"success":true,"data":{"exit_code":1,"stdout":"","stderr":"disk full"},"error":null}"#,
        );
        const BAD_TOKEN: (&str, &str) = (
            "401 Unauthorized",
            r#"{"success":false,"data":null,"error":"invalid token"}"#,
        );
        const NO_CONTAINER: (&str, &str) = (
            "404 Not Found",
            r#"{"success":false,"data":null,"error":"no such container"}"#,
        );
        // Everything the node is asked for and answers, in order, and whether
        // the backup succeeds: the write on the primary, again while its
        // answer is lost, then the one on the standby, then the push.
        let cases: [(&'static [(&str, &str)], bool); 13] = [
            (&[DONE, DONE, DONE], true),
            (&[HANGS_UP, DONE, DONE, DONE], true),
            (&[HANGS_UP, HANGS_UP, DONE, DONE, DONE], true),
            (&[DONE, DENIED, DONE], true),
            (&[DONE, HANGS_UP, DONE], true),
            (&[DONE, DONE, EXITS_1], false),
            (&[DONE, DONE, HANGS_UP], false),
            (&[EXITS_1], false),
            (&[HANGS_UP, HANGS_UP, HANGS_UP], false),
            (&[DENIED], false),
            (&[NO_ROUTE], false),
            (&[BAD_TOKEN], false),
            (&[NO_CONTAINER], false),
        ];
        for (answers, pushed) in cases {
            let asked = std::sync::atomic::AtomicUsize::new(0);
            let worker = TestWorker::answering(move |_| {
                let nth = asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // Not asked for more than this: the count below checks it.
                answers.get(nth).copied().unwrap_or(DONE)
            })
            .await;
            let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
            for _ in answers {
                mock = mock
                    .append_query_results([vec![worker.node.clone()]])
                    .append_query_results([vec![worker.settings.clone()]]);
            }
            let db = std::sync::Arc::new(
                mock.append_query_results([vec![running_backup()]])
                    .into_connection(),
            );
            let manager = control_plane_manager_with_db(db.clone());
            let mut primary = service_member_info(1, "pg-1", "primary", "running");
            primary.node_id = Some(3);
            let on_worker = |id, name, role, status| {
                let mut member = service_member_info(id, name, role, status);
                member.node_id = Some(3);
                member
            };
            let members = [
                on_worker(4, "pg-monitor", "monitor", "running"),
                primary.clone(),
                on_worker(2, "pg-2", "replica", "running"),
                on_worker(3, "pg-3", "replica", "stopped"),
            ];
            let result = manager
                .push_cluster_base_backup(&members, &primary, &walg_settings(), running_backup())
                .await;
            assert_eq!(result.is_ok(), pushed, "{result:?}");
            assert_eq!(worker.asked(), vec![OPERATION; answers.len()]);
            // The write is repeated on the primary until it is answered, then
            // comes the standby's, and the push last.
            let answered = answers.iter().take_while(|a| **a == HANGS_UP).count() + 1;
            let order: Vec<(String, String)> =
                std::iter::repeat_n(("write_walg_settings", "pg-1"), answered)
                    .chain([
                        ("write_walg_settings", "pg-2"),
                        ("push_cluster_base_backup", "pg-1"),
                    ])
                    .take(answers.len())
                    .map(|(operation, container)| (operation.to_string(), container.to_string()))
                    .collect();
            assert_eq!(worker.operations(), order);
            drop(manager);
            let marked_failed = std::sync::Arc::try_unwrap(db)
                .expect("the manager released the database")
                .into_transaction_log()
                .iter()
                .flat_map(|transaction| transaction.statements())
                .any(|statement| {
                    statement
                        .sql
                        .starts_with("UPDATE \"external_service_backups\"")
                });
            assert_eq!(marked_failed, !pushed);
        }
    }

    /// A primary on this server whose Docker cannot run the write has said so:
    /// it is not asked again, and nothing is pushed.
    #[tokio::test(start_paused = true)]
    async fn a_local_docker_that_cannot_write_the_settings_is_asked_once() {
        use crate::services::test_support::{control_plane_manager_with_db, service_member_info};
        use sea_orm::{DatabaseBackend, MockDatabase};

        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![running_backup()]])
                .into_connection(),
        );
        // It has no Docker at all.
        let manager = control_plane_manager_with_db(db);
        let primary = service_member_info(1, "pg-1", "primary", "running");
        let started = tokio::time::Instant::now();
        let error = manager
            .push_cluster_base_backup(
                std::slice::from_ref(&primary),
                &primary,
                &walg_settings(),
                running_backup(),
            )
            .await
            .expect_err("there is no Docker to write with");
        assert!(
            matches!(&error, ExternalServiceError::DockerUnavailable(_)),
            "{error:?}"
        );
        // A retry would have waited first.
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);
    }

    /// Settings no `walg.env` can hold are refused before a backup is
    /// recorded, or its row would stay `running`.
    #[tokio::test]
    async fn unusable_settings_leave_no_running_backup() {
        use crate::services::test_support::{
            control_plane_manager_with_db, encrypted_service_model,
        };
        use sea_orm::{DatabaseBackend, MockDatabase};

        let db =
            std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let manager = control_plane_manager_with_db(db.clone());
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.topology = "cluster".to_string();
        let mut credentials = test_s3_credentials();
        credentials.region = "us-east-1\nexport X=1".to_string();
        let error = manager
            .backup_postgres_cluster(&service, &credentials, "orders", 5)
            .await
            .expect_err("the region cannot be written");
        assert!(
            matches!(
                &error,
                ExternalServiceError::ParameterValidationFailed { service_id: 7, .. }
            ),
            "{error}"
        );
        drop(manager);
        let log = std::sync::Arc::try_unwrap(db)
            .expect("the manager released the database")
            .into_transaction_log();
        assert!(log.is_empty(), "{log:?}");
    }

    /// The reason of a failed backup is shown and sent in notifications: when
    /// the agent cannot be reached, or its answer cannot be read, it names the
    /// member and the node, not the agent's address.
    #[tokio::test]
    async fn a_failed_base_backup_records_no_agent_address() {
        use crate::services::test_support::{control_plane_manager_with_db, service_member_info};
        use crate::services::test_worker::{TestWorker, HANGS_UP};
        use sea_orm::{DatabaseBackend, MockDatabase};

        for (answer, reachable) in [
            (HANGS_UP, false),
            (HANGS_UP, true),
            (("200 OK", "not an answer"), true),
        ] {
            let mut worker = TestWorker::start(answer).await;
            if !reachable {
                worker.node.address = "https://127.0.0.1:1".to_string();
            }
            let address = worker.node.address.trim_start_matches("https://");
            let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
            for _ in 0..PRIMARY_SETTINGS_RETRY.max_attempts {
                mock = mock
                    .append_query_results([vec![worker.node.clone()]])
                    .append_query_results([vec![worker.settings.clone()]]);
            }
            let db = std::sync::Arc::new(
                mock.append_query_results([vec![running_backup()]])
                    .into_connection(),
            );
            let manager = control_plane_manager_with_db(db.clone());
            let mut primary = service_member_info(1, "pg-1", "primary", "running");
            primary.node_id = Some(3);
            let error = manager
                .push_cluster_base_backup(&[], &primary, &walg_settings(), running_backup())
                .await
                .expect_err("nothing was pushed")
                .to_string();
            assert!(error.contains("'pg-1' (node 3)"), "{error}");
            drop(manager);
            let log = std::sync::Arc::try_unwrap(db)
                .expect("the manager released the database")
                .into_transaction_log();
            let recorded = format!("{:?}", log.last().expect("the row was updated"));
            assert!(recorded.contains("'pg-1' (node 3)"), "{recorded}");
            for text in [error, recorded] {
                assert!(!text.contains(address), "{text}");
            }
        }
    }

    /// A base backup its container never ran leaves a failed row that says
    /// why, not one that stays `running`.
    #[tokio::test]
    async fn a_base_backup_that_could_not_run_marks_its_row_failed() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let record = running_backup();
        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![record.clone()]])
                .into_connection(),
        );
        // No such container exists (nor, on some machines, a Docker daemon),
        // so the operation cannot run.
        let manager = crate::services::test_support::control_plane_manager_with_db(db.clone());
        let primary =
            crate::services::test_support::service_member_info(1, "pg-1", "primary", "running");
        let error = manager
            .push_cluster_base_backup(&[], &primary, &walg_settings(), record)
            .await
            .expect_err("nothing ran");

        drop(manager);
        let log = std::sync::Arc::try_unwrap(db)
            .expect("the manager released the database")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "{log:?}");
        let statement = &log[0].statements()[0];
        assert!(
            statement
                .sql
                .starts_with("UPDATE \"external_service_backups\""),
            "{}",
            statement.sql
        );
        let values = format!("{:?}", statement.values);
        assert!(values.contains("failed"), "{values}");
        assert!(values.contains(&error.to_string()), "{values}");
    }

    /// The primary of a cluster runs on a worker: its backup is sent to that
    /// worker, naming the member by ordinal with its own port, and carrying
    /// the service's stored login. The control plane's Docker, where the
    /// reported backups exec'd, has no such container.
    #[tokio::test]
    async fn a_worker_primarys_backup_request_names_the_member_and_its_port() {
        let mut service = crate::services::test_support::encrypted_service_model(
            9,
            serde_json::json!({"username": "app", "password": "db-pw", "db_name": "appdb"}),
        );
        service.name = "orders-ha".to_string();
        service.topology = "cluster".to_string();
        let manager = crate::services::test_support::control_plane_manager_with_db(Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![service]])
                .into_connection(),
        ));
        let mut primary = crate::services::test_support::service_member_info(
            3,
            "postgres-orders-ha-3",
            "replica",
            "running",
        );
        primary.node_id = Some(10);
        primary.port = Some(6013);

        let request = manager
            .cluster_walg_backup_request(
                9,
                &primary,
                worker_destination(),
                "base".to_string(),
                "u-1".to_string(),
            )
            .await
            .expect("the request is built from the stored service");
        assert_eq!(request.service, "orders-ha");
        assert_eq!(request.ordinal, 3);
        assert_eq!(request.pg_port, 6013);
        assert_eq!(request.username, "app");
        assert_eq!(request.password, "db-pw");
        assert_eq!(request.database, "appdb");
        assert_eq!(request.bucket_path, "base");
        assert_eq!(request.backup_uuid, "u-1");
        assert_eq!(cluster_member_node(9, &primary).ok(), Some(10));
    }

    /// A primary on the control plane is never sent to an agent: its backup
    /// runs on this server's Docker.
    #[tokio::test]
    async fn a_control_plane_primary_is_never_sent_to_a_worker() {
        let primary = crate::services::test_support::service_member_info(
            1,
            "postgres-orders-ha-1",
            "replica",
            "running",
        );
        let Err(ExternalServiceError::ParameterValidationFailed { reason, .. }) =
            cluster_member_node(9, &primary)
        else {
            panic!("a member on the control plane has no worker node");
        };
        assert!(reason.contains("runs on the control plane"), "{reason}");

        let manager = crate::services::test_support::control_plane_manager_with_db(Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        ));
        let error = manager
            .walg_backup_worker_postgres_cluster(
                9,
                &primary,
                worker_destination(),
                String::new(),
                "u-1".to_string(),
            )
            .await
            .expect_err("refused before any query or agent call");
        assert!(
            matches!(
                error,
                ExternalServiceError::ParameterValidationFailed { .. }
            ),
            "{error}"
        );
    }

    /// Env reaches the command, the streams stay apart and the output is not
    /// capped.
    #[tokio::test]
    async fn local_cluster_exec_keeps_streams_apart_and_passes_env() {
        use bollard::query_parameters::{
            CreateContainerOptionsBuilder, RemoveContainerOptions, StartContainerOptions,
        };
        use sea_orm::{DatabaseBackend, MockDatabase};

        let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        temps_docker_util::pull_image(&docker, temps_docker_util::PullSpec::new("busybox:1.36"))
            .await
            .expect("pull the test image");
        let name = format!("temps-cluster-exec-test-{}", uuid::Uuid::new_v4().simple());
        docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(&name).build()),
                bollard::models::ContainerCreateBody {
                    image: Some("busybox:1.36".to_string()),
                    cmd: Some(vec!["sleep".to_string(), "300".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .expect("create the test container");
        if let Err(error) = docker
            .start_container(&name, None::<StartContainerOptions>)
            .await
        {
            // The panic ends the test before its own cleanup can run.
            let _ = docker
                .remove_container(
                    &name,
                    Some(bollard::query_parameters::RemoveContainerOptions {
                        force: true,
                        v: true,
                        ..Default::default()
                    }),
                )
                .await;
            panic!("start the test container {name}: {error}");
        }

        let db =
            std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let enc = std::sync::Arc::new(
            temps_core::EncryptionService::new(&"0".repeat(64)).expect("encryption key"),
        );
        let dns = std::sync::Arc::new(temps_dns::DnsRegistry::new(db.clone()));
        let manager = crate::services::ExternalServiceManager::new(
            db,
            enc,
            std::sync::Arc::new(docker.clone()),
            dns,
        );

        let sh = |script: &str| vec!["sh".to_string(), "-c".to_string(), script.to_string()];
        let plain = manager
            .exec_in_local_container_with_env(
                &name,
                &sh(
                    "i=0; while [ $i -lt 10000 ]; do echo 0123456789; i=$((i+1)); done; \
                     echo err >&2; exit 8",
                ),
                None,
                None,
            )
            .await;
        let with_env = manager
            .exec_in_local_container_with_env(
                &name,
                &sh("echo \"$CLUSTER_VALUE\"; id -u"),
                Some("nobody"),
                Some(vec!["CLUSTER_VALUE=from-env"]),
            )
            .await;
        let missing = manager
            .exec_in_local_container_with_env(
                "temps-cluster-exec-test-no-such-container",
                &sh("true"),
                None,
                None,
            )
            .await;
        let _ = docker
            .remove_container(
                &name,
                Some(RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;

        let (exit_code, stdout, stderr) = plain.expect("exec");
        assert_eq!(exit_code, 8);
        assert_eq!(stdout.len(), 10_000 * 11);
        assert_eq!(stderr, "err\n");

        let (exit_code, stdout, _) = with_env.expect("exec");
        assert_eq!(exit_code, 0);
        assert_eq!(stdout, "from-env\n65534\n");

        match missing {
            Err(ExternalServiceError::DockerError { reason, .. }) => assert!(
                reason.starts_with(
                    "Failed to create exec in 'temps-cluster-exec-test-no-such-container': "
                ),
                "{reason}"
            ),
            other => panic!("expected a DockerError, got {other:?}"),
        }
    }

    fn test_s3_credentials() -> crate::S3Credentials {
        crate::S3Credentials {
            access_key_id: "key'quoted".to_string(),
            secret_key: "secret'quoted".to_string(),
            session_token: None,
            region: "us-east-1".to_string(),
            endpoint: Some("https://s3.example.test".to_string()),
            bucket_name: "backups".to_string(),
            bucket_path: "tenant".to_string(),
            force_path_style: true,
        }
    }

    #[test]
    fn cluster_seed_uses_the_selected_snapshot_and_its_repository() {
        use crate::externalsvc::postgres::WalgFetchSelector;
        let root = "s3://backups-bucket/service-a/walg";
        let sentinel = format!("{root}/basebackups_005/base_0001_backup_stop_sentinel.json");
        assert_eq!(
            cluster_fetch_target(&sentinel, None),
            (root, WalgFetchSelector::Snapshot("base_0001"))
        );
        let (_, by_user_data) = cluster_fetch_target(root, Some("{}"));
        assert!(by_user_data.fetch_argument().contains("--target-user-data"));
        assert_eq!(by_user_data.user_data(), Some("{}"));
    }

    #[test]
    fn cluster_seed_of_a_tracked_snapshot_does_not_also_select_by_user_data() {
        // A tracked backup carries both its exact snapshot and its user data.
        // WAL-G refuses a fetch given both, so only the snapshot is used.
        let root = "s3://backups-bucket/service-a/walg";
        let sentinel = format!("{root}/basebackups_005/base_0001_backup_stop_sentinel.json");
        let (repository, selector) =
            cluster_fetch_target(&sentinel, Some(r#"{"backup_uuid":"u-1"}"#));
        assert_eq!(repository, root);
        assert_eq!(selector.fetch_argument(), "base_0001");
        assert_eq!(selector.user_data(), None);
    }

    #[test]
    fn walg_env_file_values_are_posix_escaped() {
        let env = build_walg_env(
            &test_s3_credentials(),
            "s3://backups/repo'quoted",
            Some("https://s3.example.test/path'quoted"),
        )
        .expect("single quotes should be safely escaped");
        assert!(env
            .iter()
            .any(|line| line == "export AWS_ACCESS_KEY_ID='key'\\''quoted'"));
        assert!(env
            .iter()
            .any(|line| line == "export WALG_S3_PREFIX='s3://backups/repo'\\''quoted'"));
    }

    #[test]
    fn walg_env_file_rejects_line_break_injection() {
        let mut credentials = test_s3_credentials();
        credentials.secret_key = "secret\nWALG_RESTORE_EOF\nid".to_string();
        let error = build_walg_env(&credentials, "s3://backups/repo", None)
            .expect_err("line breaks must be rejected before heredoc interpolation");
        assert!(error.contains("AWS_SECRET_ACCESS_KEY"));
    }

    /// A long-lived, operator-configured credential must produce no
    /// `AWS_SESSION_TOKEN` export whatsoever — not an empty one, which the
    /// AWS SDKs would sign and the provider would then reject.
    #[test]
    fn walg_env_file_omits_the_session_token_for_a_long_lived_credential() {
        let env = build_walg_env(&test_s3_credentials(), "s3://backups/repo", None)
            .expect("long-lived credentials still build an env file");
        assert!(!env.iter().any(|line| line.contains("AWS_SESSION_TOKEN")));
    }

    #[test]
    fn walg_env_file_exports_and_escapes_a_session_token() {
        let mut credentials = test_s3_credentials();
        credentials.session_token = Some("token'quoted".to_string());
        let env = build_walg_env(&credentials, "s3://backups/repo", None)
            .expect("a session token is escaped like every other value");
        assert!(env
            .iter()
            .any(|line| line == "export AWS_SESSION_TOKEN='token'\\''quoted'"));
    }

    /// Parity with `aws_session_token_env` and `mc_host_credential`, which
    /// already filter this: `export AWS_SESSION_TOKEN=''` is worse than no
    /// export at all, because WAL-G signs the empty token and the provider
    /// rejects every request.
    #[test]
    fn walg_env_file_omits_an_empty_session_token() {
        let mut credentials = test_s3_credentials();
        credentials.session_token = Some(String::new());
        let env = build_walg_env(&credentials, "s3://backups/repo", None)
            .expect("an empty session token still builds an env file");
        assert!(
            !env.iter().any(|line| line.contains("AWS_SESSION_TOKEN")),
            "an empty session token must be absent, never exported as ''"
        );
    }

    #[test]
    fn walg_env_file_rejects_line_break_injection_through_the_session_token() {
        let mut credentials = test_s3_credentials();
        credentials.session_token = Some("token\nWALG_RESTORE_EOF\nid".to_string());
        let error = build_walg_env(&credentials, "s3://backups/repo", None)
            .expect_err("line breaks must be rejected before heredoc interpolation");
        assert!(error.contains("AWS_SESSION_TOKEN"));
    }

    // ── Container stats helpers ──────────────────────────────────────────────
}
