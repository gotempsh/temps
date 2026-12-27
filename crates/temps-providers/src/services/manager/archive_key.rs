// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Continuous archiving follows the key of its S3 source when Temps renews it.
//!
//! A base backup copies the key into `walg.env`. When the source is Temps
//! Cloud's, that key expires, so the copy is swapped every time a new one is
//! fetched instead of only at the next base backup. PostgreSQL on a worker node
//! has its own, narrower key and its own refresh
//! ([`ExternalServiceManager::refresh_worker_archive_credentials`]).

use crate::externalsvc::walg_env_key::{replace_walg_env_key, WalgEnvKey};
use crate::services::cluster_state::is_role_monitor;
use crate::services::*;
use temps_entities::external_services;
use tracing::warn;

/// Where a PostgreSQL container keeps the file `archive_command` reads.
pub(super) const WALG_ENV_PATH: &str = "/var/lib/postgresql/walg.env";

impl ExternalServiceManager {
    /// Put the key of `s3` in the `walg.env` of every running PostgreSQL on
    /// this server that archives to it. Returns how many were changed.
    /// One that fails is logged and keeps its key until the next renewal; the
    /// others go on. O(PostgreSQL services), one exec per container.
    pub async fn renew_local_archive_keys(
        &self,
        s3: &crate::S3Credentials,
    ) -> Result<usize, ExternalServiceError> {
        let services = running_postgres().all(self.db.as_ref()).await?;
        if services.is_empty() {
            return Ok(0);
        }
        // Without a local Docker there is no local database to refresh.
        let Ok(docker) = self.require_docker() else {
            return Ok(0);
        };
        let mut renewed = 0;
        for service in services {
            let containers = match self.local_archiving_containers(&service).await {
                Ok(containers) => containers,
                Err(error) => {
                    warn!(service_id = service.id, %error, "could not find the containers of a PostgreSQL service to renew its WAL archiving key");
                    continue;
                }
            };
            for name in &containers {
                match replace_walg_env_key(&docker, name, WALG_ENV_PATH, s3).await {
                    Ok(WalgEnvKey::Replaced) => renewed += 1,
                    Ok(
                        WalgEnvKey::NotArchiving
                        | WalgEnvKey::OtherDestination
                        | WalgEnvKey::ChangedMeanwhile,
                    ) => {}
                    Err(error) => warn!(
                        service_id = service.id,
                        container = %name,
                        %error,
                        "could not renew the WAL archiving key of a PostgreSQL; it is tried \
                         again at the next renewal, and a backup of the service writes it too"
                    ),
                }
            }
        }
        Ok(renewed)
    }

    /// The containers of `service` that hold data on this server. The source's
    /// key reaches every database that archives there, so it never goes to a
    /// worker node, and a monitor archives nothing.
    async fn local_archiving_containers(
        &self,
        service: &external_services::Model,
    ) -> Result<Vec<String>, ExternalServiceError> {
        Ok(self
            .resolve_member_containers(service)
            .await?
            .into_iter()
            .filter(|member| member.worker().is_none() && !is_role_monitor(&member.role))
            .map(|member| member.container_name)
            .collect())
    }
}

fn running_postgres() -> sea_orm::Select<external_services::Entity> {
    external_services::Entity::find()
        .filter(external_services::Column::ServiceType.is_in([
            "postgres",
            "postgresql",
            "timescale",
            "timescaledb",
        ]))
        .filter(external_services::Column::Status.eq("running"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, QueryTrait};
    use std::sync::Arc;
    use temps_entities::service_members;

    #[test]
    fn only_running_postgres_services_are_looked_at() {
        let sql = running_postgres()
            .build(DatabaseBackend::Postgres)
            .to_string();
        assert!(
            sql.contains("IN ('postgres', 'postgresql', 'timescale', 'timescaledb')"),
            "{sql}"
        );
        assert!(sql.contains(r#""status" = 'running'"#), "{sql}");
    }

    fn member(id: i32, role: &str, node_id: Option<i32>) -> service_members::Model {
        let now = chrono::Utc::now();
        service_members::Model {
            id,
            service_id: 1,
            node_id,
            role: role.to_string(),
            container_id: None,
            container_name: format!("pg-{id}"),
            hostname: None,
            port: None,
            compute_ip: None,
            status: "running".to_string(),
            ordinal: id,
            config: None,
            provisioning_step: None,
            provisioning_error: None,
            monitor_dropped_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn the_key_only_goes_to_the_data_members_on_this_server() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![
                    member(1, "monitor", None),
                    member(2, "primary", None),
                    member(3, "replica", Some(0)),
                    member(4, "replica", Some(7)),
                ]])
                .into_connection(),
        );
        let encryption =
            Arc::new(temps_core::EncryptionService::new(&"0".repeat(64)).expect("encryption key"));
        let dns = Arc::new(temps_dns::DnsRegistry::new(db.clone()));
        let docker = bollard::Docker::connect_with_http(
            "http://127.0.0.1:9",
            1,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client that is never used");
        let manager = ExternalServiceManager::new(db, encryption, Arc::new(docker), dns);
        let mut service = super::super::backup_support::tests::repoint_test_service(1, "postgres");
        service.topology = "cluster".to_string();

        let containers = manager.local_archiving_containers(&service).await;
        assert_eq!(containers.expect("members"), ["pg-2", "pg-3"]);
    }
}
