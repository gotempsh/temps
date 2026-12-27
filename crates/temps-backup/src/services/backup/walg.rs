// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! WAL-G for the control-plane database, locating its container, enabling WAL
//! archiving and taking base backups.

use super::internal_archive::BaseBackupSteps;
use super::*;
use temps_providers::externalsvc::walg_env_key::lock_walg_env_script;

impl BackupService {
    /// Find the Docker container that hosts the internal database by matching the host
    /// from DATABASE_URL against Docker container names, network aliases and network
    /// addresses.
    ///
    /// Returns `(container_id, pgdata_path)` if found.
    pub(super) async fn find_internal_db_container(&self) -> Result<(String, String), BackupError> {
        use bollard::query_parameters::ListContainersOptions;
        use bollard::Docker;

        let database_url = self.config_service.get_database_url();
        let url = url::Url::parse(&database_url).map_err(|e| BackupError::Internal {
            message: format!("Invalid DATABASE_URL: {}", e),
        })?;

        let db_host = url.host_str().unwrap_or("localhost").to_string();

        // Skip Docker discovery for local connections
        if db_host == "localhost" || db_host == "127.0.0.1" || db_host == "::1" {
            return Err(BackupError::Internal {
                message: format!(
                    "Database host '{}' is local — cannot exec into a Docker container",
                    db_host
                ),
            });
        }

        let docker = Docker::connect_with_local_defaults().map_err(|e| BackupError::Internal {
            message: format!("Failed to connect to Docker: {}", e),
        })?;

        // List all running containers
        let containers = docker
            .list_containers(Some(ListContainersOptions {
                all: false, // only running
                ..Default::default()
            }))
            .await
            .map_err(|e| BackupError::Internal {
                message: format!("Failed to list Docker containers: {}", e),
            })?;

        // Find the container the database host names: by container name
        // (`/temps-postgres` matches "temps-postgres"), by network alias (the
        // Compose service name), or by an address it has on one of its
        // networks (the bundled Compose files connect by a static IP). A
        // match is only a candidate: it must also be the server Temps is
        // connected to, since every archiving change goes through that
        // connection. A candidate that is another server, or that cannot be
        // checked, is skipped and named in the error if none qualifies.
        let mut rejected = Vec::new();
        for container in &containers {
            let container_id = container.id.as_deref().unwrap_or("");
            if container_id.is_empty() || !container_serves_host(container, &db_host) {
                continue;
            }
            match self
                .verify_container_is_connected_database(&docker, container_id)
                .await
            {
                Ok(()) => {
                    return self
                        .resolve_pgdata_for_container(&docker, container_id)
                        .await
                }
                Err(error) => {
                    debug!(
                        container_id = %container_id,
                        db_host = %db_host,
                        "Container matching the database host is not the connected database: {}",
                        error
                    );
                    rejected.push(error.to_string());
                }
            }
        }

        if !rejected.is_empty() {
            return Err(BackupError::Internal {
                message: format!(
                    "No Docker container matching database host '{}' is the database Temps is \
                     connected to: {}",
                    db_host,
                    rejected.join("; ")
                ),
            });
        }
        Err(BackupError::Internal {
            message: format!(
                "No Docker container found for database host '{}'. \
                 Ensure the database is running in a Docker container with WAL-G installed.",
                db_host
            ),
        })
    }

    /// Resolve the PGDATA path for a container by inspecting its environment variables.
    async fn resolve_pgdata_for_container(
        &self,
        docker: &bollard::Docker,
        container_id: &str,
    ) -> Result<(String, String), BackupError> {
        let inspect = docker
            .inspect_container(
                container_id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .map_err(|e| BackupError::Internal {
                message: format!("Failed to inspect container {}: {}", container_id, e),
            })?;

        // Try to find PGDATA from container environment
        let mut pgdata = String::from("/var/lib/postgresql/data");
        if let Some(config) = &inspect.config {
            if let Some(env) = &config.env {
                for var in env {
                    if let Some(val) = var.strip_prefix("PGDATA=") {
                        pgdata = val.to_string();
                        break;
                    }
                }
            }
        }

        Ok((container_id.to_string(), pgdata))
    }

    /// Perform a WAL-G backup by exec'ing into the internal database container.
    /// WAL-G uploads directly to S3 — no data flows through the Temps process.
    ///
    /// Returns `(s3_location, size_bytes)` on success. The `s3_location` is the WAL-G
    /// S3 prefix (starts with `s3://`), used by the restore logic to detect WAL-G backups.
    pub(super) async fn backup_postgres_walg(
        &self,
        s3_source: &S3Source,
        backup_id: &str,
    ) -> Result<(String, i64), BackupError> {
        use bollard::exec::{CreateExecOptions, StartExecOptions};
        use bollard::Docker;

        let (container_id, pgdata) = self.find_internal_db_container().await?;

        info!(
            "Starting WAL-G backup via container {} (PGDATA={})",
            container_id, pgdata
        );

        let docker = Docker::connect_with_local_defaults().map_err(|e| BackupError::Internal {
            message: format!("Failed to connect to Docker: {}", e),
        })?;

        ensure_walg_installed(&docker, &container_id).await?;

        // Build WAL-G S3 prefix using a STABLE path (no date or backup_id).
        // WAL-G requires all backups and WAL segments to share the same prefix so that:
        // - wal-g wal-push archives WAL to {prefix}/wal_005/
        // - wal-g backup-push stores base backups in {prefix}/basebackups_005/
        // - wal-g backup-fetch LATEST finds the right backup + WAL chain
        // - wal-g delete retain works across all backups
        let repository_key = build_s3_key(&s3_source.bucket_path, "internal_db/walg");
        let mut walg_s3_prefix = format!("s3://{}/{repository_key}", s3_source.bucket_name);

        let s3_creds = self.walg_credentials(s3_source)?;

        // Build environment variables for WAL-G
        let mut env_vars: Vec<String> = vec![
            format!("WALG_S3_PREFIX={}", walg_s3_prefix),
            format!("AWS_ACCESS_KEY_ID={}", s3_creds.access_key_id),
            format!("AWS_SECRET_ACCESS_KEY={}", s3_creds.secret_key),
            format!("AWS_REGION={}", s3_source.region),
            format!("PGDATA={}", pgdata),
        ];
        // Absent for a long-lived credential, so its environment is unchanged.
        env_vars.extend(s3_creds.session_token_env());

        // Resolve S3 endpoint for use inside the Docker container.
        // localhost/127.0.0.1 endpoints are translated to Docker-resolvable addresses.
        let resolved_endpoint = s3_creds
            .resolve_endpoint_for_container(&docker, &container_id)
            .await;
        if let Some(resolved_endpoint) = &resolved_endpoint {
            env_vars.push(format!("AWS_ENDPOINT={}", resolved_endpoint));
        }

        if s3_source.effective_path_style(true).force_path_style {
            env_vars.push("AWS_S3_FORCE_PATH_STYLE=true".to_string());
        }

        // Point archive_command at WAL-G before the base backup starts. Until
        // now it may be the placeholder that discards WAL
        // (`reconcile_internal_wal_archiving`), and a base backup is only
        // restorable together with the WAL written while it ran, so that WAL
        // must reach the archive. Without archiving the base backup would be
        // unrestorable, so the error ends the WAL-G attempt and the caller
        // falls back to pg_dump. The settings are read first so a failure
        // can put back what was there. `archive_then_push` owns that order.
        let archive_before = self.read_archive_settings().await?;
        let archiving_command = internal_walg_archive_command(&pgdata);
        let walg_env_path = internal_walg_env_path(&pgdata);
        if archive_before.archive_command == archiving_command {
            let recorded = run_walg_env_script(
                &docker,
                &container_id,
                walg_env_destination_script(&walg_env_path),
                "read the WAL-G destination from",
            )
            .await?;
            if let Some(legacy) =
                legacy_internal_root(&recorded, &s3_source.bucket_name, &s3_source.bucket_path)
            {
                walg_s3_prefix = legacy;
                env_vars[0] = format!("WALG_S3_PREFIX={walg_s3_prefix}");
            }
            let archiving_to = parse_walg_env_destination(&recorded);
            if let Some(reason) = archive_before.walg_destination_change_blocker(
                &archiving_command,
                archiving_to.as_deref(),
                &walg_destination(&walg_s3_prefix, resolved_endpoint.as_deref()),
            ) {
                return Err(BackupError::Internal {
                    message: format!(
                        "Not taking a WAL-G base backup of the control-plane database in \
                         container '{}': {}",
                        container_id, reason
                    ),
                });
            }
        }
        // Marks the walg.env this attempt writes, so a failure puts back the
        // previous one exactly when this attempt replaced it, including when
        // Docker loses the result of the write.
        let attempt = format!("# temps-walg-attempt {}", Uuid::new_v4());
        let write_env =
            self.write_internal_walg_env(&docker, &container_id, &env_vars, &pgdata, &attempt);
        let restore_env = async {
            run_walg_env_script(
                &docker,
                &container_id,
                walg_env_restore_script(&walg_env_path, &attempt),
                "put back the previous",
            )
            .await
            .map(|_| ())
        };
        let discard_previous_env = async {
            run_walg_env_script(
                &docker,
                &container_id,
                format!("rm -f {}", shell_escape(&format!("{walg_env_path}.prev"))),
                "delete the copy of the previous",
            )
            .await
            .map(|_| ())
        };

        // A push that fails from inside the container (an endpoint or bucket
        // only the Temps process can reach, a credential wal-g rejects) would
        // otherwise leave archive_command failing on every segment, so
        // PostgreSQL keeps all WAL again.
        let push = async {
            // Run wal-g backup-push
            info!("Running wal-g backup-push in container {}", container_id);

            let identity = format!(
                "WALG_SENTINEL_USER_DATA={}",
                json!({"temps_backup_id": backup_id})
            );
            let mut env_refs: Vec<_> = env_vars.iter().map(String::as_str).collect();
            env_refs.push(&identity);
            let exec = docker
                .create_exec(
                    &container_id,
                    CreateExecOptions {
                        cmd: Some(vec!["wal-g", "backup-push", &pgdata]),
                        attach_stdout: Some(false),
                        attach_stderr: Some(false),
                        env: Some(env_refs),
                        user: Some("postgres"),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| BackupError::Internal {
                    message: format!("Failed to create WAL-G exec: {}", e),
                })?;

            docker
                .start_exec(
                    &exec.id,
                    Some(StartExecOptions {
                        detach: true,
                        ..Default::default()
                    }),
                )
                .await
                .map_err(|e| BackupError::Internal {
                    message: format!("Failed to start WAL-G exec: {}", e),
                })?;

            // Poll for completion
            loop {
                let inspect =
                    docker
                        .inspect_exec(&exec.id)
                        .await
                        .map_err(|e| BackupError::Internal {
                            message: format!("Failed to inspect WAL-G exec: {}", e),
                        })?;
                if let Some(running) = inspect.running {
                    if !running {
                        if let Some(exit_code) = inspect.exit_code {
                            if exit_code != 0 {
                                return Err(BackupError::Internal {
                                    message: format!(
                                        "wal-g backup-push failed with exit code {} in container {}",
                                        exit_code, container_id
                                    ),
                                });
                            }
                        }
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            Ok::<(), BackupError>(())
        };
        self.archive_then_push(
            &archive_before,
            &archiving_command,
            &container_id,
            BaseBackupSteps {
                write_env,
                push,
                restore_env,
                discard_previous_env,
            },
        )
        .await?;

        // Calculate total backup size by listing objects under the WAL-G prefix
        let s3_client = self.create_s3_client(s3_source).await?;
        let prefix = format!("{repository_key}/basebackups_005/");

        let mut total_size: i64 = 0;
        let mut continuation_token: Option<String> = None;
        loop {
            let mut req = s3_client
                .list_objects_v2()
                .bucket(&s3_source.bucket_name)
                .prefix(&prefix);

            if let Some(token) = continuation_token.take() {
                req = req.continuation_token(token);
            }

            let resp = req
                .send()
                .await
                .map_err(|e| BackupError::S3(format!("Failed to list WAL-G objects: {}", e)))?;

            for obj in resp.contents() {
                total_size += obj.size().unwrap_or(0);
            }

            if resp.is_truncated() == Some(true) {
                continuation_token = resp.next_continuation_token().map(|s| s.to_string());
            } else {
                break;
            }
        }

        info!(
            "WAL-G backup completed: {} ({} bytes)",
            walg_s3_prefix, total_size
        );

        Ok((walg_s3_prefix, total_size))
    }

    /// `s3_source` with its key decrypted, as WAL-G takes it.
    fn walg_credentials(
        &self,
        s3_source: &S3Source,
    ) -> Result<temps_providers::S3Credentials, BackupError> {
        let decrypt = |field: &str, value: &str| {
            self.encryption_service
                .decrypt_string(value)
                .map_err(|e| BackupError::Internal {
                    message: format!(
                        "Failed to decrypt the {field} of S3 source {}: {e}",
                        s3_source.id
                    ),
                })
        };
        Ok(temps_providers::S3Credentials {
            access_key_id: decrypt("access key", &s3_source.access_key_id)?,
            secret_key: decrypt("secret key", &s3_source.secret_key)?,
            // `None` unless this source holds a temporary (STS-style) credential.
            session_token: temps_entities::s3_sources::decrypt_session_token(
                self.encryption_service.as_ref(),
                s3_source,
            )
            .map_err(|e| BackupError::Internal {
                message: format!("Failed to decrypt S3 session token: {}", e),
            })?,
            region: s3_source.region.clone(),
            endpoint: s3_source.endpoint.clone(),
            bucket_name: s3_source.bucket_name.clone(),
            bucket_path: s3_source.bucket_path.clone(),
            force_path_style: s3_source.effective_path_style(true).force_path_style,
        })
    }

    /// The key of S3 source `s3_source_id` was renewed: swap it in the
    /// `walg.env` of every database on this server that archives there, the
    /// control-plane one included, so archiving never outlives its key.
    /// Returns how many changed; what fails is logged and tried again at the
    /// next renewal. A key that already expired is not handed out: a database
    /// may archive to the same bucket with the working key of another source.
    pub async fn renew_archive_keys(&self, s3_source_id: i32) -> Result<usize, BackupError> {
        let source = self.get_s3_source(s3_source_id).await?;
        if let Some(expired_at) = source
            .credentials_expire_at
            .filter(|expire_at| *expire_at <= Utc::now())
        {
            warn!(
                s3_source_id,
                %expired_at,
                "the stored key of the S3 source has expired, so the databases that archive there \
                 keep the one they have until a new key is fetched"
            );
            return Ok(0);
        }
        let s3 = self.walg_credentials(&source)?;
        let internal = match self.renew_internal_archive_key(&s3).await {
            Ok(renewed) => usize::from(renewed),
            Err(error) => {
                warn!(
                    s3_source_id,
                    %error,
                    "could not renew the WAL archiving key of the control-plane database; it is \
                     tried again at the next renewal, and a backup writes it too"
                );
                0
            }
        };
        let services = self
            .external_service_manager
            .renew_local_archive_keys(&s3)
            .await
            .map_err(|error| BackupError::Internal {
                message: format!(
                    "Failed to list the PostgreSQL services that archive to S3 source \
                     {s3_source_id}: {error}"
                ),
            })?;
        Ok(internal + services)
    }

    /// `false` when the control-plane database does not archive with WAL-G to
    /// the bucket of `s3`.
    async fn renew_internal_archive_key(
        &self,
        s3: &temps_providers::S3Credentials,
    ) -> Result<bool, BackupError> {
        use temps_providers::externalsvc::walg_env_key::{replace_walg_env_key, WalgEnvKey};
        // Only a base backup of ours points archive_command at walg.env.
        // Otherwise there is no container to look for.
        let command = self.read_archive_settings().await?.archive_command;
        if !command.contains("/walg.env && wal-g wal-push") {
            return Ok(false);
        }
        let (container_id, pgdata) = self.find_internal_db_container().await?;
        let docker =
            bollard::Docker::connect_with_local_defaults().map_err(|e| BackupError::Internal {
                message: format!("Failed to connect to Docker: {}", e),
            })?;
        replace_walg_env_key(&docker, &container_id, &internal_walg_env_path(&pgdata), s3)
            .await
            .map(|outcome| outcome == WalgEnvKey::Replaced)
            .map_err(|e| BackupError::Internal {
                message: e.to_string(),
            })
    }

    /// Write WAL-G credentials to an env file on the shared volume, which the
    /// internal database's archive_command sources.
    ///
    /// Same approach as external PostgreSQL services: the env file is refreshed on
    /// every backup so credential rotations are picked up automatically. The
    /// file it replaces is kept as `walg.env.prev`, and the new one starts with
    /// the `attempt` line, so a failed backup can put the old one back.
    async fn write_internal_walg_env(
        &self,
        docker: &bollard::Docker,
        container_id: &str,
        env_vars: &[String],
        pgdata: &str,
        attempt: &str,
    ) -> Result<(), BackupError> {
        let walg_env_path = internal_walg_env_path(pgdata);

        // The credentials reach the shell through the exec's environment,
        // never its command line, which any process in the container can read.
        let contents = format!(
            "{}={}",
            WALG_ENV_CONTENTS_VAR,
            walg_env_file_contents(env_vars, attempt)
        );
        temps_providers::externalsvc::exec_util::run_exec_as(
            docker,
            container_id,
            vec![
                "sh".to_string(),
                "-c".to_string(),
                walg_env_replace_script(&walg_env_path),
            ],
            Some(vec![contents]),
            // Longer than the wait for the lock.
            std::time::Duration::from_secs(60),
            Some("postgres"),
        )
        .await
        .map_err(|e| BackupError::Internal {
            message: format!(
                "Failed to write {} in container '{}': {}",
                walg_env_path, container_id, e
            ),
        })?;

        info!(
            "Written WAL-G credentials to {} in container '{}'",
            walg_env_path, container_id
        );
        Ok(())
    }
}

/// Fail unless `wal-g` is on the PATH of `container_id`.
async fn ensure_walg_installed(
    docker: &bollard::Docker,
    container_id: &str,
) -> Result<(), BackupError> {
    use bollard::exec::{CreateExecOptions, StartExecOptions};

    let check_exec = docker
        .create_exec(
            container_id,
            CreateExecOptions {
                cmd: Some(vec!["which", "wal-g"]),
                attach_stdout: Some(false),
                attach_stderr: Some(false),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| BackupError::Internal {
            message: format!("Failed to check WAL-G in container: {}", e),
        })?;

    docker
        .start_exec(
            &check_exec.id,
            Some(StartExecOptions {
                detach: true,
                ..Default::default()
            }),
        )
        .await
        .map_err(|e| BackupError::Internal {
            message: format!("Failed to run WAL-G check: {}", e),
        })?;

    // Wait for check to complete
    loop {
        let inspect =
            docker
                .inspect_exec(&check_exec.id)
                .await
                .map_err(|e| BackupError::Internal {
                    message: format!("Failed to inspect WAL-G check exec: {}", e),
                })?;
        if let Some(running) = inspect.running {
            if !running {
                if let Some(exit_code) = inspect.exit_code {
                    if exit_code != 0 {
                        return Err(BackupError::Internal {
                            message: format!(
                                "WAL-G is not installed in container {}. \
                                 Use the gotempsh/timescaledb-walg image.",
                                container_id
                            ),
                        });
                    }
                }
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    Ok(())
}

/// Where the internal database's WAL-G credentials are written: next to
/// PGDATA, e.g. `/var/lib/postgresql/walg.env` for
/// `PGDATA=/var/lib/postgresql/data`.
fn internal_walg_env_path(pgdata: &str) -> String {
    let volume_root = std::path::Path::new(pgdata)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "/var/lib/postgresql".to_string());
    format!("{}/walg.env", volume_root)
}

/// The exec environment variable that carries walg.env's contents to the
/// script writing it.
const WALG_ENV_CONTENTS_VAR: &str = "TEMPS_WALG_ENV";

/// walg.env's contents: the `attempt` comment line, then an `export` line for
/// each WAL-G and S3 variable (no PGDATA, no PostgreSQL connection variables).
fn walg_env_file_contents(env_vars: &[String], attempt: &str) -> String {
    std::iter::once(attempt.to_string())
        .chain(
            env_vars
                .iter()
                .filter(|line| line.starts_with("WALG_") || line.starts_with("AWS_"))
                .filter_map(|line| shell_export_assignment(line)),
        )
        .collect::<Vec<_>>()
        .join("\n")
}

/// Shell that replaces walg.env at `path` with the contents of
/// [`WALG_ENV_CONTENTS_VAR`], readable only by its owner, and keeps the file it
/// replaces as `<path>.prev`. It succeeds only once both are in place, and
/// otherwise leaves walg.env as it was: the new file is written aside and
/// renamed over it. It holds the lock that a renewal of the key takes too.
/// `path` is derived from the container's PGDATA and is escaped like any other value reaching `sh -c`.
fn walg_env_replace_script(path: &str) -> String {
    let env = shell_escape(path);
    let prev = shell_escape(&format!("{path}.prev"));
    let tmp = shell_escape(&format!("{path}.tmp"));
    let lock = lock_walg_env_script(path);
    format!(
        "{lock}rm -f {prev} {tmp} && {{ [ ! -e {env} ] || cp -p {env} {prev}; }} && umask 077 && \
         printf '%s\\n' \"${WALG_ENV_CONTENTS_VAR}\" > {tmp} && chmod 600 {tmp} && \
         mv -f {tmp} {env}"
    )
}

/// Shell that prints the `WALG_S3_PREFIX` and `AWS_ENDPOINT` walg.env at
/// `path` archives to, as `prefix=` and `endpoint=` lines, or nothing when
/// there is no walg.env. It reads the file the way archive_command does, by
/// sourcing it, in a subshell that prints nothing else.
fn walg_env_destination_script(path: &str) -> String {
    let env = shell_escape(path);
    format!(
        "[ -e {env} ] || exit 0; ( . {env} >/dev/null 2>&1; \
         printf 'prefix=%s\\nendpoint=%s' \"$WALG_S3_PREFIX\" \"$AWS_ENDPOINT\" )"
    )
}

/// Keep archiving to the exact prefix this installation already uses.
fn legacy_internal_root(recorded: &str, bucket: &str, path: &str) -> Option<String> {
    if !path.trim_matches('/').is_empty() {
        return None;
    }
    let legacy = format!("s3://{bucket}//internal_db/walg");
    recorded
        .lines()
        .any(|line| line.strip_prefix("prefix=") == Some(legacy.as_str()))
        .then_some(legacy)
}

/// The destination [`walg_env_destination_script`] printed, as
/// [`walg_destination`] describes it, or `None` when walg.env sets no prefix.
fn parse_walg_env_destination(output: &str) -> Option<String> {
    let value = |key: &str| {
        output
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    value("prefix=").map(|prefix| walg_destination(prefix, value("endpoint=")))
}

/// Where WAL-G ships WAL: the S3 prefix, and the store the endpoint names
/// when one is set ([`endpoint_store`]). Two destinations are the same only if
/// both match; without an endpoint WAL-G uses AWS's default for the region,
/// which is not assumed to equal any explicit endpoint.
fn walg_destination(prefix: &str, endpoint: Option<&str>) -> String {
    match endpoint.and_then(endpoint_store) {
        Some(store) => format!("{} at {}", prefix.trim(), store),
        None => prefix.trim().to_string(),
    }
}

/// The store an endpoint names: its host, explicit non-default port and path,
/// parsed the way every S3 client's endpoint is. The scheme is left out:
/// walg.env written before endpoints were normalized holds the stored text
/// (`s3.example.test`), while a backup now resolves the same store with a
/// scheme (`http://s3.example.test`), and both name one archive.
fn endpoint_store(endpoint: &str) -> Option<String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return None;
    }
    // The normalized URL omits a default port; unparseable text is compared
    // as written. Either way the scheme is dropped.
    let url = temps_core::s3_endpoint::S3Endpoint::parse(endpoint, None)
        .map(|parsed| parsed.url())
        .unwrap_or_else(|_| endpoint.to_string());
    let store = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
    Some(store.trim_end_matches('/').to_ascii_lowercase())
}

/// Shell that undoes [`walg_env_replace_script`] if walg.env is the one the
/// `attempt` wrote: the kept file goes back, or, when there was none, the new
/// walg.env is removed. Any other walg.env is left as it is.
fn walg_env_restore_script(path: &str, attempt: &str) -> String {
    let env = shell_escape(path);
    let prev = shell_escape(&format!("{path}.prev"));
    let attempt = shell_escape(attempt);
    let lock = lock_walg_env_script(path);
    format!(
        "{lock}if [ -e {env} ] && grep -qxF {attempt} {env}; then \
         if [ -e {prev} ]; then mv -f {prev} {env}; else rm -f {env}; fi; fi"
    )
}

/// Run a walg.env maintenance `script` as the postgres user and return what
/// it printed; `action` says what it does to walg.env, for the error.
async fn run_walg_env_script(
    docker: &bollard::Docker,
    container_id: &str,
    script: String,
    action: &str,
) -> Result<String, BackupError> {
    temps_providers::externalsvc::exec_util::run_exec_as(
        docker,
        container_id,
        vec!["sh".to_string(), "-c".to_string(), script],
        None,
        std::time::Duration::from_secs(60),
        Some("postgres"),
    )
    .await
    .map(|result| result.output.trim().to_string())
    .map_err(|e| BackupError::Internal {
        message: format!(
            "Failed to {} walg.env in container '{}': {}",
            action, container_id, e
        ),
    })
}

/// The `archive_command` that ships the internal database's WAL with WAL-G.
pub(super) fn internal_walg_archive_command(pgdata: &str) -> String {
    format!(". {} && wal-g wal-push %p", internal_walg_env_path(pgdata))
}

/// Whether `container` is the one `db_host` (the DATABASE_URL host) names: by
/// container name, by a network alias, or by an address it has on one of its
/// networks.
fn container_serves_host(container: &bollard::models::ContainerSummary, db_host: &str) -> bool {
    // `Url::host_str` keeps the brackets around an IPv6 literal.
    let host = db_host.trim_start_matches('[').trim_end_matches(']');
    let host_ip = host.parse::<std::net::IpAddr>().ok();
    let same_address = |address: &Option<String>| match (address.as_deref(), host_ip) {
        (Some(address), Some(host_ip)) => address.parse::<std::net::IpAddr>().ok() == Some(host_ip),
        _ => false,
    };

    // Docker prefixes container names with '/'.
    let by_name = container
        .names
        .iter()
        .flatten()
        .any(|name| name.trim_start_matches('/') == host);
    let by_network = container
        .network_settings
        .iter()
        .filter_map(|settings| settings.networks.as_ref())
        .flat_map(|networks| networks.values())
        .any(|endpoint| {
            endpoint.aliases.iter().flatten().any(|alias| alias == host)
                || same_address(&endpoint.ip_address)
                || same_address(&endpoint.global_ipv6_address)
        });
    by_name || by_network
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "docker-tests")]
    use super::super::test_support::config_service_for;
    use super::super::test_support::make_scope_test_service;
    use super::*;
    use bollard::models::{ContainerSummary, ContainerSummaryNetworkSettings, EndpointSettings};
    use std::collections::HashMap;

    fn container(name: &str, aliases: &[&str], ipv4: &str, ipv6: &str) -> ContainerSummary {
        let endpoint = EndpointSettings {
            aliases: Some(aliases.iter().map(|a| a.to_string()).collect()),
            ip_address: Some(ipv4.to_string()),
            global_ipv6_address: Some(ipv6.to_string()),
            ..Default::default()
        };
        ContainerSummary {
            names: Some(vec![format!("/{name}")]),
            network_settings: Some(ContainerSummaryNetworkSettings {
                networks: Some(HashMap::from([("temps-network".to_string(), endpoint)])),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn database_container_is_found_by_its_static_network_address() {
        // The bundled Compose files connect to the database by IP.
        let db = container("temps-postgres", &["postgres"], "198.18.255.11", "");
        assert!(container_serves_host(&db, "198.18.255.11"));
        assert!(!container_serves_host(&db, "198.18.255.12"));
    }

    #[test]
    fn database_container_is_found_by_name_alias_or_ipv6_address() {
        let db = container("temps-postgres", &["postgres"], "", "fd00::11");
        assert!(container_serves_host(&db, "temps-postgres"));
        assert!(container_serves_host(&db, "postgres"));
        assert!(container_serves_host(&db, "[fd00::11]"));
        assert!(!container_serves_host(&db, "db.example.internal"));
    }

    #[test]
    fn a_container_with_no_address_matches_no_ip_host() {
        // Docker reports an empty address for a container not yet on a network.
        let db = container("worker", &[], "", "");
        assert!(!container_serves_host(&db, "198.18.255.11"));
        assert!(!container_serves_host(&db, ""));
    }

    /// Run a walg.env script with `sh`, as the container would, with `contents`
    /// in the variable the replace script reads.
    fn run_script(script: &str, contents: &str) -> bool {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .env(WALG_ENV_CONTENTS_VAR, contents)
            .status()
            .expect("sh runs")
            .success()
    }

    const ATTEMPT: &str = "# temps-walg-attempt 1b4e28ba-2fa1-11d2-883f-0016d3cca427";
    const WORKING: &str = "export WALG_S3_PREFIX='s3://working'\n";

    /// walg.env as an attempt writes it.
    fn new_walg_env() -> String {
        format!("{ATTEMPT}\nexport WALG_S3_PREFIX='s3://new'")
    }

    #[test]
    fn walg_env_credentials_stay_out_of_the_command_line() {
        let env_vars = [
            "WALG_S3_PREFIX=s3://backups/internal_db/walg".to_string(),
            "AWS_SECRET_ACCESS_KEY=s3cr3t'key".to_string(),
            "PGDATA=/home/postgres/pgdata/pgroot/data".to_string(),
        ];

        let contents = walg_env_file_contents(&env_vars, ATTEMPT);
        let path = "/home/postgres/pgdata/pgroot/walg.env";

        assert_eq!(
            contents,
            format!(
                "{ATTEMPT}\n\
                 export WALG_S3_PREFIX='s3://backups/internal_db/walg'\n\
                 export AWS_SECRET_ACCESS_KEY='s3cr3t'\\''key'"
            )
        );
        for script in [
            walg_env_replace_script(path),
            walg_env_restore_script(path, ATTEMPT),
        ] {
            assert!(!script.contains("s3cr3t"), "{script}");
            assert!(!script.contains("WALG_S3_PREFIX"), "{script}");
        }
    }

    /// Both scripts change the file only once a renewal of the key has let go
    /// of it. Needs `flock` (util-linux), as in the PostgreSQL images; skips
    /// where it is missing.
    #[test]
    fn a_backup_waits_for_a_renewal_of_the_key() {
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
        let path_str = path.to_str().unwrap();
        std::fs::write(&path, WORKING).unwrap();
        let replaced = format!("{}\n", new_walg_env());
        for (script, before, after) in [
            (walg_env_replace_script(path_str), WORKING, &replaced[..]),
            (
                walg_env_restore_script(path_str, ATTEMPT),
                &replaced[..],
                WORKING,
            ),
        ] {
            let renewal = std::fs::File::create(dir.path().join("walg.env.lock")).unwrap();
            renewal.lock().unwrap();
            let mut backup = std::process::Command::new("sh")
                .arg("-c")
                .arg(&script)
                .env(WALG_ENV_CONTENTS_VAR, new_walg_env())
                .spawn()
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(500));
            assert!(backup.try_wait().unwrap().is_none(), "no wait: {script}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

            renewal.unlock().unwrap();
            assert!(backup.wait().unwrap().success());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
        }
    }

    /// The key `id` of a source for `s3://backups`, as it is stored.
    fn source(
        service: &BackupService,
        id: &str,
        credentials_expire_at: Option<chrono::DateTime<Utc>>,
    ) -> S3Source {
        let encrypt = |value: &str| service.encryption_service.encrypt_string(value).unwrap();
        S3Source {
            id: 4,
            name: "source".to_string(),
            bucket_name: "backups".to_string(),
            region: "auto".to_string(),
            endpoint: Some("https://s3.example.test".to_string()),
            bucket_path: String::new(),
            access_key_id: encrypt(id),
            secret_key: encrypt("secret"),
            session_token: Some(encrypt("token")),
            credentials_expire_at,
            force_path_style: None,
            is_default: false,
            managed_by_cloud: true,
            lifecycle_reconcile_failed_at: None,
            lifecycle_reconcile_generation: 0,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            backing_service_id: None,
            worker_credentials: temps_entities::s3_sources::WORKER_CREDENTIALS_SCOPED.to_string(),
        }
    }

    /// A service whose database answers each query with the next of `rows`.
    fn service_over(rows: sea_orm::MockDatabase) -> BackupService {
        make_scope_test_service(Arc::new(rows.into_connection()))
    }

    #[tokio::test]
    async fn a_stored_key_that_expired_replaces_no_other() {
        let encryption = service_over(mock_database());
        let hour = chrono::Duration::hours(1);
        for (expire_at, handed_out) in [
            (Some(Utc::now() - hour), false),
            (Some(Utc::now() + hour), true),
            (None, true),
        ] {
            let source = source(&encryption, "stored", expire_at);
            // The source is all the database answers, so going on to look for
            // the databases that archive there fails.
            let service = service_over(mock_database().append_query_results([[source]]));
            let outcome = service.renew_archive_keys(4).await;
            assert_eq!(outcome.is_err(), handed_out, "{expire_at:?}: {outcome:?}");
            assert!(handed_out || matches!(outcome, Ok(0)), "{outcome:?}");
        }
    }

    /// Only a base backup of Temps leaves a copy of the key. Without one no
    /// container is looked for, which here would fail: the database is local.
    #[tokio::test]
    async fn only_a_database_that_archives_with_wal_g_is_looked_for() {
        for (command, looked_for) in [
            ("", false),
            ("cp %p /mnt/wal/%f", false),
            (". /var/lib/postgresql/walg.env && wal-g wal-push %p", true),
        ] {
            let null = || sea_orm::Value::String(None);
            let settings = std::collections::BTreeMap::from([
                ("archive_mode", sea_orm::Value::from("on")),
                ("archive_command", sea_orm::Value::from(command)),
                ("archive_library", null()),
                ("archive_command_source", null()),
                ("archive_command_sourcefile", null()),
            ]);
            let service = service_over(mock_database().append_query_results([[settings]]));
            let s3 = service
                .walg_credentials(&source(&service, "stored", None))
                .unwrap();
            let outcome = service.renew_internal_archive_key(&s3).await;
            match outcome {
                Ok(renewed) => assert!(!renewed && !looked_for, "{command}"),
                Err(error) => {
                    assert!(looked_for, "{command}: {error}");
                    assert!(error.to_string().contains("is local"), "{error}");
                }
            }
        }
    }

    fn mock_database() -> sea_orm::MockDatabase {
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
    }

    /// The whole renewal against the image of the bundled database: which
    /// container it is, where its `walg.env` is, and the swap. One that could
    /// not be done is done at the next renewal from the stored key, without a
    /// new one having come.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn the_control_plane_database_gets_the_stored_key_once_it_can() {
        use sea_orm::{ActiveModelTrait, ConnectionTrait, Database, IntoActiveModel};
        use sea_orm_migration::MigratorTrait;
        use temps_providers::externalsvc::exec_util::run_exec_as;
        use temps_test_containers::TestContainerExt;
        use testcontainers::core::{ContainerPort, WaitFor};
        use testcontainers::runners::AsyncRunner;
        use testcontainers::{GenericImage, ImageExt};

        if !temps_test_utils::docker_available().await {
            println!("Docker not available, skipping");
            return;
        }
        let name = format!("temps-renew-key-test-{}", uuid::Uuid::new_v4().simple());
        let container = GenericImage::new("timescale/timescaledb-ha", "pg18")
            .with_exposed_port(ContainerPort::Tcp(5432))
            .with_wait_for(WaitFor::message_on_stderr(
                "database system is ready to accept connections",
            ))
            .with_env_var("POSTGRES_PASSWORD", "postgres")
            // With it off PostgreSQL hides the command: nothing is archived.
            .with_cmd(["postgres", "-c", "archive_mode=on"])
            .with_container_name(&name)
            .with_test_labels()
            .start()
            .await
            .expect("PostgreSQL container failed to start");
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
        // The init-time server logs the ready message too, and then restarts.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let db = loop {
            match Database::connect(&url).await {
                Ok(db) if db.execute_unprepared("SELECT 1").await.is_ok() => break Arc::new(db),
                _ => assert!(
                    std::time::Instant::now() < deadline,
                    "PostgreSQL never accepted connections"
                ),
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        };
        temps_migrations::Migrator::up(&*db, None).await.unwrap();

        // The database is reached by the name of its container, as in Compose.
        let mut service = make_scope_test_service(db.clone());
        service.config_service =
            config_service_for(&format!("postgres://postgres:postgres@{name}/postgres"));
        let expires = Utc::now() + chrono::Duration::days(1);
        let stored = source(&service, "stored-id", Some(expires));
        stored
            .clone()
            .into_active_model()
            .insert(db.as_ref())
            .await
            .unwrap();

        let docker = bollard::Docker::connect_with_local_defaults().unwrap();
        let sh = |user: &'static str, script: String| {
            let (docker, name) = (&docker, &name);
            async move {
                run_exec_as(
                    docker,
                    name,
                    vec!["sh".to_string(), "-c".to_string(), script],
                    None,
                    std::time::Duration::from_secs(30),
                    Some(user),
                )
                .await
                .unwrap()
                .output
            }
        };
        let pgdata = sh("postgres", "printf %s \"$PGDATA\"".to_string()).await;
        let path = internal_walg_env_path(pgdata.trim());
        let dir = path.trim_end_matches("/walg.env").to_string();
        sh(
            "postgres",
            format!(
                "printf '%s\\n' \"export WALG_S3_PREFIX='s3://backups/internal_db/walg'\" \
                 \"export AWS_ENDPOINT='https://s3.example.test'\" \
                 \"export AWS_ACCESS_KEY_ID='old-id'\" > {path}"
            ),
        )
        .await;
        let key = || {
            sh(
                "postgres",
                format!(". {path}; printf %s \"$AWS_ACCESS_KEY_ID\""),
            )
        };

        // It does not archive with WAL-G yet.
        assert_eq!(service.renew_archive_keys(4).await.unwrap(), 0);
        assert_eq!(key().await, "old-id");

        db.execute_unprepared(&format!(
            "ALTER SYSTEM SET archive_command = '{}'",
            internal_walg_archive_command(pgdata.trim())
        ))
        .await
        .unwrap();
        db.execute_unprepared("SELECT pg_reload_conf()")
            .await
            .unwrap();
        // The reload only signals the server.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let settings = service.read_archive_settings().await.unwrap();
            if settings.archive_command.contains("wal-g") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{settings:?}");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        // The file cannot be replaced for now: the old key stays, whole.
        sh("root", format!("chmod 500 {dir}")).await;
        let s3 = service.walg_credentials(&stored).unwrap();
        let error = service.renew_internal_archive_key(&s3).await.unwrap_err();
        assert!(error.to_string().contains(&path), "{error}");
        assert_eq!(service.renew_archive_keys(4).await.unwrap(), 0);
        assert_eq!(key().await, "old-id");

        // It can again, and the next renewal does it.
        sh("root", format!("chmod 700 {dir}")).await;
        assert_eq!(service.renew_archive_keys(4).await.unwrap(), 1);
        assert_eq!(key().await, "stored-id");

        // The stored key ran out, and the database has a working one by now.
        sh("postgres", format!("sed -i s/stored-id/other-id/ {path}")).await;
        let mut expired = stored.into_active_model();
        expired.credentials_expire_at =
            sea_orm::Set(Some(Utc::now() - chrono::Duration::minutes(1)));
        expired.update(db.as_ref()).await.unwrap();
        assert_eq!(service.renew_archive_keys(4).await.unwrap(), 0);
        assert_eq!(key().await, "other-id");
    }

    #[test]
    fn a_replaced_walg_env_can_be_put_back() {
        let dir = tempfile::tempdir().unwrap();
        // A space and a quote, which the scripts must escape.
        let path = dir.path().join("pg data's").join("walg.env");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let path_str = path.to_str().unwrap();
        let prev = format!("{path_str}.prev");
        std::fs::write(&path, WORKING).unwrap();

        assert!(run_script(
            &walg_env_replace_script(path_str),
            &new_walg_env()
        ));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n", new_walg_env())
        );
        assert_eq!(std::fs::read_to_string(&prev).unwrap(), WORKING);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert!(run_script(&walg_env_restore_script(path_str, ATTEMPT), ""));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WORKING);
        assert!(!std::path::Path::new(&prev).exists());
    }

    /// The destination walg.env at `path` archives to, read the way a
    /// backup reads it.
    fn read_destination(path: &str) -> Option<String> {
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(walg_env_destination_script(path))
            .output()
            .expect("sh runs");
        assert!(output.status.success(), "{output:?}");
        parse_walg_env_destination(String::from_utf8(output.stdout).unwrap().trim())
    }

    #[test]
    fn root_source_preserves_the_active_legacy_archive_only_for_its_own_bucket() {
        let recorded = "prefix=s3://backups-bucket//internal_db/walg\nendpoint=";
        for path in ["", "/"] {
            assert_eq!(
                legacy_internal_root(recorded, "backups-bucket", path).as_deref(),
                Some("s3://backups-bucket//internal_db/walg")
            );
        }
        assert_eq!(legacy_internal_root(recorded, "another-bucket", ""), None);
        assert_eq!(
            legacy_internal_root(recorded, "backups-bucket", "nested"),
            None
        );
    }

    #[test]
    fn the_walg_destination_is_read_back_from_walg_env() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pg data's").join("walg.env");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let path_str = path.to_str().unwrap();

        // No walg.env yet: nothing archives with WAL-G.
        assert_eq!(read_destination(path_str), None);

        let env_vars = [
            "WALG_S3_PREFIX=s3://backups/it's/internal_db/walg".to_string(),
            "AWS_SECRET_ACCESS_KEY=s3cr3t".to_string(),
        ];
        assert!(run_script(
            &walg_env_replace_script(path_str),
            &walg_env_file_contents(&env_vars, ATTEMPT)
        ));
        assert_eq!(
            read_destination(path_str).as_deref(),
            Some("s3://backups/it's/internal_db/walg")
        );

        let env_vars = [
            "WALG_S3_PREFIX=s3://backups/internal_db/walg".to_string(),
            "AWS_ENDPOINT=http://minio:9000/".to_string(),
        ];
        assert!(run_script(
            &walg_env_replace_script(path_str),
            &walg_env_file_contents(&env_vars, ATTEMPT)
        ));
        assert_eq!(
            read_destination(path_str),
            Some(walg_destination(
                "s3://backups/internal_db/walg",
                Some("http://minio:9000")
            ))
        );
    }

    #[test]
    fn an_endpoint_written_before_normalization_is_the_same_destination() {
        // walg.env from before endpoints got a scheme holds the stored text;
        // the backup now resolves the same store with one.
        let prefix = "s3://backups/internal_db/walg";
        for (written, resolved) in [
            ("s3.example.test", "http://s3.example.test"),
            ("s3.example.test", "https://S3.Example.Test/"),
            ("minio.lan:9000", "http://minio.lan:9000"),
            ("http://minio.lan:80", "http://minio.lan"),
            ("[fd00::5]:9000", "http://[fd00::5]:9000/"),
        ] {
            assert_eq!(
                walg_destination(prefix, Some(written)),
                walg_destination(prefix, Some(resolved)),
                "{written} and {resolved}"
            );
        }
        // Another port is another server.
        assert_ne!(
            walg_destination(prefix, Some("minio.lan:9000")),
            walg_destination(prefix, Some("http://minio.lan:9001"))
        );
    }

    #[test]
    fn a_walg_destination_is_its_prefix_and_endpoint() {
        let prefix = "s3://backups/internal_db/walg";
        // Credential rotation keeps both, so it is the same destination.
        assert_eq!(
            walg_destination(prefix, Some("http://minio:9000/")),
            walg_destination(prefix, Some("http://minio:9000"))
        );
        assert_eq!(
            walg_destination(prefix, None),
            walg_destination(prefix, Some(" "))
        );
        // Another endpoint with the same bucket and prefix is another archive.
        assert_ne!(
            walg_destination(prefix, Some("http://minio:9000")),
            walg_destination(prefix, Some("https://s3.example.test"))
        );
        assert_ne!(
            walg_destination(prefix, None),
            walg_destination(prefix, Some("http://minio:9000"))
        );
    }

    #[test]
    fn putting_back_a_first_walg_env_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("walg.env");
        let path_str = path.to_str().unwrap();

        assert!(run_script(
            &walg_env_replace_script(path_str),
            &new_walg_env()
        ));
        assert!(path.exists());
        assert!(run_script(&walg_env_restore_script(path_str, ATTEMPT), ""));
        assert!(!path.exists());
    }

    #[test]
    fn putting_back_leaves_a_walg_env_the_attempt_did_not_write() {
        // The attempt's write never happened (or its result was lost before
        // it ran): a copy from an earlier attempt must not replace the file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("walg.env");
        let path_str = path.to_str().unwrap();
        std::fs::write(&path, WORKING).unwrap();
        std::fs::write(
            dir.path().join("walg.env.prev"),
            "export WALG_S3_PREFIX='s3://stale'\n",
        )
        .unwrap();

        assert!(run_script(&walg_env_restore_script(path_str, ATTEMPT), ""));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WORKING);

        // Nor is a missing walg.env created.
        std::fs::remove_file(&path).unwrap();
        assert!(run_script(&walg_env_restore_script(path_str, ATTEMPT), ""));
        assert!(!path.exists());
    }

    #[test]
    fn a_walg_env_that_cannot_be_written_is_left_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("walg.env");
        let path_str = path.to_str().unwrap();
        std::fs::write(&path, WORKING).unwrap();
        // A directory where the new file would be written makes the write fail.
        std::fs::create_dir_all(dir.path().join("walg.env.tmp").join("busy")).unwrap();

        assert!(!run_script(
            &walg_env_replace_script(path_str),
            &new_walg_env()
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WORKING);
        // Putting it back after that failure changes nothing.
        assert!(run_script(&walg_env_restore_script(path_str, ATTEMPT), ""));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WORKING);
    }
}
