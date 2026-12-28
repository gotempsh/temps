// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! WAL-G backup of PostgreSQL clusters. The in-place restore is in
//! `cluster_restore`.

use crate::services::*;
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

/// WAL-G's settings as plain `NAME=value` entries, for a container's
/// environment (no shell in between).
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

impl ExternalServiceManager {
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

    /// The error of an operation in a member is shown and sent in
    /// notifications: when the agent cannot be reached, or its answer cannot
    /// be read, it names the member and the node, not the agent's address.
    #[tokio::test]
    async fn a_failed_member_operation_names_no_agent_address() {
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
            let manager = control_plane_manager_with_db(Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![worker.node.clone()]])
                    .append_query_results([vec![worker.settings.clone()]])
                    .into_connection(),
            ));
            let mut member = service_member_info(1, "pg-1", "primary", "running");
            member.node_id = Some(3);
            let error = manager
                .run_operation_in_member(&member, &ServiceOperation::ReadServedCertificate {})
                .await
                .expect_err("the agent gave no answer")
                .to_string();
            assert!(error.contains("'pg-1' (node 3)"), "{error}");
            assert!(!error.contains(address), "{error}");
        }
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

    /// A restore passes these to the container's environment, where a line
    /// break or a NUL would end the value early.
    #[test]
    fn walg_env_entries_refuse_a_value_that_ends_early() {
        for (region, token) in [
            ("us-east-1\nX=1", None),
            ("us-east-1\rX=1", None),
            ("us-east-1\0", None),
            ("us-east-1", Some("token\nX=1")),
        ] {
            let mut credentials = test_s3_credentials();
            credentials.region = region.to_string();
            credentials.session_token = token.map(str::to_string);
            let error = walg_env_entries(&credentials, "s3://backups/repo", None)
                .expect_err("the value cannot be one entry");
            assert!(error.contains("must not contain"), "{error}");
        }
    }

    /// Values are taken as they are, no shell reads them, and a session token
    /// is only there for a temporary credential: an empty one would be signed
    /// and rejected.
    #[test]
    fn walg_env_entries_carry_a_session_token_only_when_there_is_one() {
        for (token, expected) in [
            (None, None),
            (Some(""), None),
            (Some("a'token"), Some("AWS_SESSION_TOKEN=a'token")),
        ] {
            let mut credentials = test_s3_credentials();
            credentials.session_token = token.map(str::to_string);
            let env =
                walg_env_entries(&credentials, "s3://backups/repo", Some("http://store:9000"))
                    .expect("usable settings");
            assert_eq!(
                env.iter()
                    .find(|entry| entry.starts_with("AWS_SESSION_TOKEN"))
                    .map(String::as_str),
                expected
            );
            for entry in [
                "WALG_S3_PREFIX=s3://backups/repo",
                "AWS_SECRET_ACCESS_KEY=secret'quoted",
                "AWS_ENDPOINT=http://store:9000",
                "AWS_S3_FORCE_PATH_STYLE=true",
            ] {
                assert!(env.iter().any(|line| line == entry), "{entry}: {env:?}");
            }
        }
    }
}
