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
const WALG_ENV_PATH: &str = "/var/lib/postgresql/walg.env";

impl ExternalServiceManager {
    /// Put the key of `s3` in the `walg.env` of every running PostgreSQL on
    /// this server that archives to its bucket. Returns how many were changed.
    /// One that fails is logged and keeps its key until the next renewal; the
    /// others go on. O(PostgreSQL services), one exec per container.
    pub async fn renew_local_archive_keys(
        &self,
        s3: &crate::S3Credentials,
    ) -> Result<usize, ExternalServiceError> {
        let services = external_services::Entity::find()
            .filter(external_services::Column::ServiceType.is_in([
                "postgres",
                "postgresql",
                "timescale",
                "timescaledb",
            ]))
            .filter(external_services::Column::Status.eq("running"))
            .all(self.db.as_ref())
            .await?;
        if services.is_empty() {
            return Ok(0);
        }
        // Without a local Docker there is no local database to refresh.
        let Ok(docker) = self.require_docker() else {
            return Ok(0);
        };
        let mut renewed = 0;
        for service in services {
            let containers = match self.resolve_member_containers(&service).await {
                Ok(containers) => containers,
                Err(error) => {
                    warn!(service_id = service.id, %error, "could not find the containers of a PostgreSQL service to renew its WAL archiving key");
                    continue;
                }
            };
            for container in containers
                .iter()
                .filter(|c| c.node_id.unwrap_or(0) == 0 && !is_role_monitor(&c.role))
            {
                let name = &container.container_name;
                match replace_walg_env_key(&docker, name, WALG_ENV_PATH, s3).await {
                    Ok(WalgEnvKey::Replaced) => renewed += 1,
                    Ok(
                        WalgEnvKey::NotArchiving
                        | WalgEnvKey::OtherBucket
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Arc;

    #[tokio::test]
    async fn only_running_postgres_services_are_looked_at() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<external_services::Model>::new()])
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
        let manager = ExternalServiceManager::new(db.clone(), encryption, Arc::new(docker), dns);
        let s3 = crate::S3Credentials {
            access_key_id: "id".to_string(),
            secret_key: "secret".to_string(),
            session_token: None,
            region: "auto".to_string(),
            endpoint: None,
            bucket_name: "backups".to_string(),
            bucket_path: String::new(),
            force_path_style: false,
        };
        assert_eq!(manager.renew_local_archive_keys(&s3).await.expect("ok"), 0);
    }
}
