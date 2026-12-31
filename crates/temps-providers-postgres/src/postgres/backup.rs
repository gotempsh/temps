// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Backing up managed PostgreSQL to S3 with WAL-G or pg_dumpall.

use super::*;
use crate::externalsvc::container_dump::{upload_container_dump, ContainerDumpError};
use crate::externalsvc::s3_multipart::UploadTarget;
use crate::externalsvc::ServiceConfig;
use temps_docker_util::dump_script::{gzip_stdout_script, report_cluster_size};
use temps_entities::external_service_backups;
use tracing::{error, info, warn};

/// Hard ceiling for a single backup `docker exec`. Hit this and we give up,
/// surface the captured output, and mark the backup row as failed. Six hours
/// covers very large WAL-G + pg_dumpall runs while still bounding stuck-exec
/// blast radius — without this, a hung exec would keep the row in `running`
/// indefinitely.
pub(super) const BACKUP_EXEC_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(6 * 3600);

impl PostgresService {
    /// Backup PostgreSQL data to S3 using WAL-G.
    ///
    /// Runs `wal-g backup-push` inside the running PostgreSQL container via `docker exec`.
    /// WAL-G uploads the backup directly to S3 from within the container — zero data flows
    /// through the Temps process, keeping memory usage flat regardless of database size.
    ///
    /// Before pushing a backup, this method also:
    /// 1. Writes WAL-G S3 credentials to `/var/lib/postgresql/walg.env` on the shared volume
    /// 2. Enables continuous WAL archiving via `ALTER SYSTEM SET archive_command`
    /// 3. Calls `pg_reload_conf()` so PostgreSQL picks up the change without restart
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn backup_to_s3_walg(
        &self,
        s3_client: &aws_sdk_s3::Client,
        s3_credentials: &crate::externalsvc::S3Credentials,
        backup: temps_entities::backups::Model,
        subpath_root: &str,
        pool: &temps_database::DbConnection,
        external_service: &temps_entities::external_services::Model,
        service_config: ServiceConfig,
    ) -> Result<crate::externalsvc::BackupOutcome> {
        use chrono::Utc;
        use sea_orm::*;

        let postgres_config = self.get_postgres_config(service_config.clone())?;
        let container_name = self.get_live_container_name(&postgres_config);

        let metadata = serde_json::json!({
            "service_type": "postgres",
            "service_name": self.name,
            "backup_tool": "wal-g",
        });

        let backup_record = external_service_backups::ActiveModel {
            service_id: Set(external_service.id),
            service_name_snapshot: Set(Some(external_service.name.clone())),
            service_type_snapshot: Set(Some(external_service.service_type.clone())),
            backup_id: Set(backup.id),
            backup_type: Set("full".to_string()),
            state: Set("running".to_string()),
            started_at: Set(Utc::now()),
            s3_location: Set("".to_string()),
            metadata: Set(metadata),
            compression_type: Set("lz4".to_string()),
            created_by: Set(0),
            ..Default::default()
        }
        .insert(pool)
        .await?;

        // Build the WAL-G S3 prefix using the STABLE subpath_root (no date component).
        let walg_s3_prefix = format!(
            "s3://{}/{}/walg",
            s3_credentials.bucket_name,
            subpath_root.trim_matches('/')
        );
        // Bucket-relative prefix used to list backup objects after success.
        let s3_list_prefix = format!("{}/walg/", subpath_root.trim_matches('/'));

        // Run the backup, then either persist success or mark failure. Any
        // `?` propagation in the inner block lands in the failure branch.
        let result = async {
            // Legacy callers need the same pre-backup policy and resource
            // verification as the v2 engine. Persist any refusal as a failed
            // child rather than completing an unrestorable base backup.
            let archiving = self
                .write_wal_archiving_config(service_config, s3_credentials, &walg_s3_prefix, true)
                .await?;
            if archiving.restarted {
                info!(
                    "PostgreSQL service '{}' was restarted to enable WAL archiving; its data was verified intact before the base backup",
                    self.name
                );
            }
            self.run_walg_backup_push(
                &container_name,
                &walg_s3_prefix,
                s3_credentials,
                &postgres_config,
            )
            .await
        }
        .await;

        match result {
            Ok(_) => {
                // Compute size by listing S3. WAL-G streams chunks; we
                // don't see them locally.
                let size_bytes = match crate::externalsvc::s3_util::list_total_size(
                    s3_client,
                    &s3_credentials.bucket_name,
                    &s3_list_prefix,
                )
                .await
                {
                    Ok(n) => Some(n),
                    Err(e) => {
                        warn!(
                            "WAL-G backup succeeded but failed to compute size for s3://{}/{}: {}",
                            s3_credentials.bucket_name, s3_list_prefix, e
                        );
                        None
                    }
                };

                let mut backup_update: external_service_backups::ActiveModel =
                    backup_record.clone().into();
                backup_update.state = Set("completed".to_string());
                backup_update.finished_at = Set(Some(Utc::now()));
                backup_update.s3_location = Set(walg_s3_prefix.clone());
                backup_update.size_bytes = Set(size_bytes);
                backup_update.update(pool).await?;

                info!(
                    "PostgreSQL WAL-G backup completed successfully (prefix: {}, size: {:?})",
                    walg_s3_prefix, size_bytes
                );

                Ok(crate::externalsvc::BackupOutcome::new(
                    walg_s3_prefix,
                    size_bytes,
                ))
            }
            Err(e) => {
                let error_msg = format!("WAL-G backup failed: {}", e);
                error!("{}", error_msg);
                let mut backup_update: external_service_backups::ActiveModel =
                    backup_record.clone().into();
                backup_update.state = Set("failed".to_string());
                backup_update.error_message = Set(Some(error_msg.clone()));
                backup_update.finished_at = Set(Some(Utc::now()));
                if let Err(update_err) = backup_update.update(pool).await {
                    error!(
                        "Failed to mark external_service_backups row {} as failed: {}",
                        backup_record.id, update_err
                    );
                }
                Err(e)
            }
        }
    }

    /// Build the wal-g env, run `wal-g backup-push` via `docker exec`, and
    /// return the env vector so the caller can also wire up WAL archiving.
    async fn run_walg_backup_push(
        &self,
        container_name: &str,
        walg_s3_prefix: &str,
        s3_credentials: &crate::externalsvc::S3Credentials,
        postgres_config: &PostgresConfig,
    ) -> Result<Vec<String>> {
        let mut walg_env: Vec<String> = vec![
            format!("WALG_S3_PREFIX={}", walg_s3_prefix),
            format!("AWS_ACCESS_KEY_ID={}", s3_credentials.access_key_id),
            format!("AWS_SECRET_ACCESS_KEY={}", s3_credentials.secret_key),
            format!("AWS_REGION={}", s3_credentials.region),
            format!("PGUSER={}", postgres_config.username),
            format!("PGPASSWORD={}", postgres_config.password),
            format!("PGDATABASE={}", postgres_config.database),
            "PGHOST=localhost".to_string(),
            format!("PGPORT={}", POSTGRES_INTERNAL_PORT),
        ];
        // Absent unless this source holds a temporary (STS-style)
        // credential, so a long-lived one produces the exact environment
        // it always did.
        walg_env.extend(s3_credentials.session_token_env());

        if let Some(resolved_endpoint) = s3_credentials
            .resolve_endpoint_for_container(&self.docker, container_name)
            .await
        {
            walg_env.push(format!("AWS_ENDPOINT={}", resolved_endpoint));
        }
        if s3_credentials.uses_path_style() {
            walg_env.push("AWS_S3_FORCE_PATH_STYLE=true".to_string());
        }

        info!(
            "Running wal-g backup-push in container '{}' (S3 prefix: {})",
            container_name, walg_s3_prefix
        );

        crate::externalsvc::exec_util::run_exec(
            &self.docker,
            container_name,
            vec![
                "sh".into(),
                "-c".into(),
                "wal-g backup-push $PGDATA 2>&1".into(),
            ],
            Some(walg_env.clone()),
            BACKUP_EXEC_TIMEOUT,
        )
        .await?;

        Ok(walg_env)
    }

    /// Backup PostgreSQL data to S3 using pg_dump via a sidecar container.
    ///
    /// Legacy fallback for containers without WAL-G (e.g., `postgres:18-alpine`,
    /// `pgvector/pgvector:pg17`). Runs pg_dump in a sidecar container on the same
    /// Docker network, streams output through gzip to a temp file, then uploads to S3.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn backup_to_s3_pgdump(
        &self,
        s3_client: &aws_sdk_s3::Client,
        backup: temps_entities::backups::Model,
        s3_source: &temps_entities::s3_sources::Model,
        subpath: &str,
        pool: &temps_database::DbConnection,
        external_service: &temps_entities::external_services::Model,
        service_config: ServiceConfig,
    ) -> Result<crate::externalsvc::BackupOutcome> {
        use chrono::Utc;
        use sea_orm::*;

        info!("Starting PostgreSQL backup to S3 via pg_dump sidecar");

        let postgres_config = self.get_postgres_config(service_config)?;

        let metadata = serde_json::json!({
            "service_type": "postgres",
            "service_name": self.name,
            "backup_tool": "pg_dumpall",
        });

        let backup_record = external_service_backups::ActiveModel {
            service_id: Set(external_service.id),
            backup_id: Set(backup.id),
            backup_type: Set("full".to_string()),
            state: Set("running".to_string()),
            started_at: Set(Utc::now()),
            s3_location: Set("".to_string()),
            metadata: Set(metadata),
            compression_type: Set("gzip".to_string()),
            created_by: Set(0),
            ..Default::default()
        }
        .insert(pool)
        .await?;

        let outcome = self
            .run_pg_dumpall_to_s3(s3_client, s3_source, subpath, &postgres_config)
            .await;

        match outcome {
            Ok((backup_key, size_bytes)) => {
                let mut backup_update: external_service_backups::ActiveModel =
                    backup_record.clone().into();
                backup_update.state = Set("completed".to_string());
                backup_update.finished_at = Set(Some(Utc::now()));
                backup_update.size_bytes = Set(Some(size_bytes));
                backup_update.s3_location = Set(backup_key.clone());
                backup_update.update(pool).await?;
                Ok(crate::externalsvc::BackupOutcome::new(
                    backup_key,
                    Some(size_bytes),
                ))
            }
            Err(e) => {
                let error_msg = format!("pg_dumpall backup failed: {}", e);
                error!("{}", error_msg);
                let mut backup_update: external_service_backups::ActiveModel =
                    backup_record.clone().into();
                backup_update.state = Set("failed".to_string());
                backup_update.error_message = Set(Some(error_msg.clone()));
                backup_update.finished_at = Set(Some(Utc::now()));
                if let Err(update_err) = backup_update.update(pool).await {
                    error!(
                        "Failed to mark external_service_backups row {} as failed: {}",
                        backup_record.id, update_err
                    );
                }
                Err(e.into())
            }
        }
    }

    /// Pull the image, run `pg_dumpall | gzip` in a sidecar and stream it into
    /// S3. Returns `(backup_key, size_bytes)`; a failure leaves no object and
    /// no sidecar.
    async fn run_pg_dumpall_to_s3(
        &self,
        s3_client: &aws_sdk_s3::Client,
        s3_source: &temps_entities::s3_sources::Model,
        subpath: &str,
        postgres_config: &PostgresConfig,
    ) -> Result<(String, i64), PgDumpallBackupError> {
        use chrono::Utc;

        let db_container_name = self.get_live_container_name(postgres_config);
        let sidecar_image = postgres_config.docker_image.clone();

        info!("Pulling sidecar image {} for pg_dump", sidecar_image);
        crate::utils::pull_image_with_retry(&self.docker, &sidecar_image, None)
            .await
            .map_err(|reason| PgDumpallBackupError::PullImage {
                service: self.name.clone(),
                image: sidecar_image.clone(),
                reason,
            })?;

        info!(
            "Running pg_dumpall sidecar for service '{}' (host={})",
            self.name, db_container_name
        );

        let attempt = uuid::Uuid::new_v4();
        let backup_key = dump_key(subpath, Utc::now(), attempt);
        let sidecar_name = format!("temps-pg-backup-{attempt}");
        let dump = upload_container_dump(
            &self.docker,
            s3_client,
            UploadTarget {
                bucket: &s3_source.bucket_name,
                key: &backup_key,
                service: &self.name,
                content_type: "application/x-gzip",
            },
            &sidecar_name,
            pg_dumpall_container(&PgDumpallSidecar {
                image: &sidecar_image,
                network: &temps_core::NETWORK_NAME,
                host: &db_container_name,
                port: POSTGRES_INTERNAL_PORT,
                username: &postgres_config.username,
                password: &postgres_config.password,
                database: &postgres_config.database,
            }),
            Some(BACKUP_EXEC_TIMEOUT),
        );
        let size = dump.await.map_err(|source| PgDumpallBackupError::Dump {
            service: self.name.clone(),
            host: db_container_name.clone(),
            source: Box::new(source),
        })?;
        let size_bytes = i64::try_from(size).unwrap_or(i64::MAX);

        info!(
            "Successfully uploaded pg_dumpall backup to s3://{}/{} ({} bytes)",
            s3_source.bucket_name, backup_key, size_bytes
        );

        Ok((backup_key, size_bytes))
    }
}

/// The object one backup attempt writes. Two attempts for a service can start
/// in the same second, so the time alone would let one replace the other.
fn dump_key(subpath: &str, started: chrono::DateTime<chrono::Utc>, attempt: uuid::Uuid) -> String {
    format!(
        "{}/postgres_backup_{}_{attempt}.sql.gz",
        subpath.trim_matches('/'),
        started.format("%Y%m%d_%H%M%S"),
    )
}

/// Where a [`pg_dumpall_container`] connects, and with what.
pub(super) struct PgDumpallSidecar<'a> {
    pub(super) image: &'a str,
    /// Docker network shared with the database container.
    pub(super) network: &'a str,
    pub(super) host: &'a str,
    pub(super) port: &'a str,
    pub(super) username: &'a str,
    pub(super) password: &'a str,
    pub(super) database: &'a str,
}

/// Why a pg_dumpall full backup of a PostgreSQL service failed. Every
/// variant names the service, and the step and resource that failed.
impl From<PgDumpallBackupError> for EngineError {
    fn from(error: PgDumpallBackupError) -> Self {
        EngineError::engine_failure("PostgreSQL", error.to_string())
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum PgDumpallBackupError {
    #[error("Failed to pull pg_dumpall sidecar image '{image}' for service '{service}': {reason}")]
    PullImage {
        service: String,
        image: String,
        reason: String,
    },

    #[error("pg_dumpall backup of service '{service}' (database host '{host}') failed: {source}")]
    Dump {
        service: String,
        host: String,
        /// Boxed: it carries several strings and would make every `Result`
        /// of this type large.
        #[source]
        source: Box<ContainerDumpError>,
    },
}

/// The sidecar that writes `pg_dumpall | gzip` to its standard output.
pub(super) fn pg_dumpall_container(
    spec: &PgDumpallSidecar<'_>,
) -> bollard::models::ContainerCreateBody {
    // pg_dumpall dumps the entire cluster (all DBs, roles, tablespaces);
    // `--database` is just the bootstrap connection target.
    let connection = format!(
        "--host={} --port={} --username={}",
        shell_escape(spec.host),
        shell_escape(spec.port),
        shell_escape(spec.username),
    );
    let database = shell_escape(spec.database);
    let script = format!(
        "{}{}",
        report_cluster_size(&format!("{connection} --dbname={database}")),
        gzip_stdout_script(&format!(
            "pg_dumpall --clean --if-exists --no-password {connection} --database={database}"
        )),
    );
    bollard::models::ContainerCreateBody {
        image: Some(spec.image.to_string()),
        entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
        cmd: Some(vec![script]),
        env: Some(vec![format!("PGPASSWORD={}", spec.password)]),
        user: Some("root".to_string()),
        host_config: Some(temps_docker_util::helper_limits::with_helper_memory_limit(
            bollard::models::HostConfig {
                network_mode: Some(spec.network.to_string()),
                oom_score_adj: Some(-500),
                ..Default::default()
            },
        )),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::externalsvc::container_dump::stream_container_dump;
    use bollard::query_parameters::InspectContainerOptions;
    use bollard::Docker;
    use std::time::Duration;

    #[test]
    fn backups_started_in_the_same_second_have_their_own_objects() {
        let started = chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("valid time");
        let [first, second] = [1, 2].map(|attempt| {
            dump_key(
                "/external_services/postgres/orders/",
                started,
                uuid::Uuid::from_u128(attempt),
            )
        });
        assert_ne!(first, second);
        assert_eq!(
            first,
            "external_services/postgres/orders/postgres_backup_20231114_221320_\
             00000000-0000-0000-0000-000000000001.sql.gz"
        );
    }

    #[test]
    fn pg_dumpall_errors_name_the_service_host_and_container() {
        let error = PgDumpallBackupError::Dump {
            service: "orders".to_string(),
            host: "postgres-orders".to_string(),
            source: Box::new(ContainerDumpError::Failed {
                container: "temps-pg-backup-7".to_string(),
                exit_code: 1,
                stderr: "connection refused".to_string(),
            }),
        };
        let message = error.to_string();
        for detail in [
            "service 'orders'",
            "'postgres-orders'",
            "temps-pg-backup-7",
            "connection refused",
        ] {
            assert!(message.contains(detail), "{message}");
        }
        assert!(std::error::Error::source(&error).is_some());
    }

    /// #1387: the dump must reach Temps even when the Docker daemon does not
    /// share the host's temporary directory (Docker in a VM such as Colima or
    /// Docker Desktop, or a remote daemon). What it sends must also bring lost
    /// data back. Skips without Docker.
    #[tokio::test]
    async fn pg_dumpall_sidecar_streams_the_whole_dump_or_fails() {
        use bollard::query_parameters::{
            CreateContainerOptionsBuilder, RemoveContainerOptions, StartContainerOptionsBuilder,
        };
        const IMAGE: &str = "gotempsh/postgres-walg:18-bookworm";
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        if docker.inspect_image(IMAGE).await.is_err()
            && crate::utils::pull_image_with_retry(&docker, IMAGE, None)
                .await
                .is_err()
        {
            println!("{IMAGE} not available, skipping");
            return;
        }

        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let database = format!("temps-test-pgdumpall-db-{}", &suffix[..12]);
        // Docker's default bridge: creating a network can fail on a host
        // whose address pools are used up, and the sidecar only needs to
        // reach the database by address.
        let network = "bridge";

        let outcome = async {
            docker
                .create_container(
                    Some(CreateContainerOptionsBuilder::new().name(&database).build()),
                    bollard::models::ContainerCreateBody {
                        image: Some(IMAGE.to_string()),
                        env: Some(vec!["POSTGRES_PASSWORD=test-password".to_string()]),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| format!("create database: {e}"))?;
            docker
                .start_container(&database, Some(StartContainerOptionsBuilder::new().build()))
                .await
                .map_err(|e| format!("start database: {e}"))?;
            let mut ready = false;
            for _ in 0..60 {
                let probe = crate::externalsvc::exec_util::run_exec(
                    &docker,
                    &database,
                    vec![
                        "pg_isready".into(),
                        "-h".into(),
                        "127.0.0.1".into(),
                        "-U".into(),
                        "postgres".into(),
                    ],
                    None,
                    Duration::from_secs(10),
                )
                .await;
                if probe.is_ok_and(|result| result.exit_code == 0) {
                    ready = true;
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            if !ready {
                return Err("database did not become ready".to_string());
            }
            let address = docker
                .inspect_container(&database, None::<InspectContainerOptions>)
                .await
                .map_err(|e| format!("inspect database: {e}"))?
                .network_settings
                .and_then(|settings| settings.networks)
                .and_then(|networks| networks.get(network).cloned())
                .and_then(|endpoint| endpoint.ip_address)
                .filter(|ip| !ip.is_empty())
                .ok_or_else(|| "database has no address on the default bridge".to_string())?;

            let run = |script: String| {
                let (docker, database) = (docker.clone(), database.clone());
                async move {
                    crate::externalsvc::exec_util::run_exec(
                        &docker,
                        &database,
                        vec!["sh".into(), "-c".into(), script],
                        None,
                        Duration::from_secs(120),
                    )
                    .await
                    .map(|result| (result.exit_code, result.output))
                    .map_err(|e| e.to_string())
                }
            };
            const PSQL: &str = "PGPASSWORD=test-password psql -h 127.0.0.1 -U postgres -X -q -At";
            let fingerprint = format!(
                "{PSQL} -d orders <<'SQL'
                 SELECT count(*), md5(string_agg(id || note, ',' ORDER BY id)) FROM items;
                 \nSQL\n"
            );
            // Text that careless quoting or a wrong encoding would change.
            let seed = format!(
                "{PSQL} -v ON_ERROR_STOP=1 <<'SQL'
                 CREATE DATABASE orders;
                 \\c orders
                 CREATE TABLE items (id int PRIMARY KEY, note text NOT NULL);
                 INSERT INTO items
                 SELECT n, $$note 'ñ' \\. $$ || md5(n::text) FROM generate_series(1, 5000) n;
                 \nSQL\n{fingerprint}"
            );
            let seeded = run(seed).await?;
            if seeded.0 != 0 || !seeded.1.contains("5000|") {
                return Err(format!("seed the database: {seeded:?}"));
            }

            let dump = |password: &'static str| {
                let docker = docker.clone();
                let body = pg_dumpall_container(&PgDumpallSidecar {
                    image: IMAGE,
                    network,
                    host: &address,
                    port: POSTGRES_INTERNAL_PORT,
                    username: "postgres",
                    password,
                    database: "postgres",
                });
                let name = format!("temps-test-pgdumpall-{}", uuid::Uuid::new_v4().simple());
                async move {
                    let (chunks, mut received) = tokio::sync::mpsc::channel(4);
                    let database_bytes = std::sync::atomic::AtomicU64::new(0);
                    let stream =
                        stream_container_dump(&docker, &name, body, chunks, &database_bytes);
                    let collect = async {
                        let mut dump = Vec::new();
                        while let Some(chunk) = received.recv().await {
                            dump.extend_from_slice(&chunk);
                        }
                        dump
                    };
                    let (size, dump) = tokio::join!(stream, collect);
                    size.map(|size| (size, dump, database_bytes.into_inner()))
                }
            };

            // A dump that fails is an error: gzip alone would still succeed.
            match dump("wrong-password").await {
                Err(ContainerDumpError::Failed { stderr, .. })
                    if stderr.contains("could not connect") => {}
                other => return Err(format!("a refused dump must fail: {other:?}")),
            }
            let (size, compressed, database_bytes) =
                dump("test-password").await.map_err(|e| e.to_string())?;
            // A server has three databases of several MiB before any data.
            if database_bytes < 20_000_000 {
                return Err(format!("the databases take {database_bytes} bytes"));
            }
            let mut sql = String::new();
            std::io::Read::read_to_string(
                &mut flate2::read::GzDecoder::new(compressed.as_slice()),
                &mut sql,
            )
            .map_err(|e| e.to_string())?;

            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&compressed);
            let dropped = run(format!("{PSQL} -c 'DROP DATABASE orders'")).await?;
            if dropped.0 != 0 {
                return Err(format!("lose the database: {dropped:?}"));
            }
            // One argument of a command may only be so long.
            for part in encoded.as_bytes().chunks(100_000) {
                let part = String::from_utf8_lossy(part);
                run(format!("printf %s '{part}' >> /tmp/dump.b64")).await?;
            }
            // Its errors are expected: `--clean` also drops the role in use.
            let restored = run(format!(
                "base64 -d /tmp/dump.b64 | gunzip | {PSQL} >/dev/null 2>&1; {fingerprint}"
            ))
            .await?;
            if restored != seeded {
                return Err(format!("restored {restored:?} instead of {seeded:?}"));
            }
            Ok::<_, String>((size, compressed.len(), sql))
        }
        .await;

        let _ = docker
            .remove_container(
                &database,
                Some(RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;

        let (size, read, sql) = outcome.expect("pg_dumpall backup through the sidecar");
        assert_eq!(size as usize, read);
        assert!(sql.contains("PostgreSQL database cluster dump"), "{sql}");
    }
}
