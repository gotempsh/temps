// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Run psql as the service administrator inside a managed PostgreSQL
//! container, on whichever node it is.

use super::restored_databases::short;
use crate::services::*;
use std::time::Duration;
use temps_providers_postgres::postgres::project_login::{
    project_login_read_command, project_login_write_command,
};

/// Longer than the statement timeout the commands set, so a slow statement
/// is cancelled and rolled back rather than left running unattended.
const PSQL_TIMEOUT: Duration = Duration::from_secs(30);
const STANDALONE_PORT: u16 = 5432;

/// Where a service's administrator queries run.
#[derive(Clone)]
pub(super) struct AdminTarget {
    node_id: Option<i32>,
    container: String,
    port: u16,
    pub(super) user: String,
    password: String,
    /// The administrator's own database, which no project may take.
    pub(super) database: String,
}

impl ExternalServiceManager {
    /// The container and credential for administrator queries on a service:
    /// the standalone container, or the cluster's current primary.
    pub(super) async fn postgres_admin_target(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<AdminTarget, ExternalServiceError> {
        let text = |key: &str| {
            parameters
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let user = text("username").unwrap_or_else(|| "postgres".into());
        let password = text("password").unwrap_or_default();
        let database = text("database").unwrap_or_else(|| "postgres".into());
        if service.topology == "cluster" {
            let primary = self
                .get_cluster_primary_member(service.id)
                .await?
                .ok_or_else(|| ExternalServiceError::InternalError {
                    reason: format!("PostgreSQL cluster {} has no writer", service.id),
                })?;
            let (_, port) = self.stored_member_endpoint(service.id, &primary).await?;
            return Ok(AdminTarget {
                node_id: primary.node_id,
                container: primary.container_name,
                port,
                user,
                password,
                database,
            });
        }
        let container = self
            .service_metadata(service.id, &service.name, ServiceType::Postgres, parameters)?
            .container_name();
        Ok(AdminTarget {
            node_id: service.node_id,
            container,
            port: STANDALONE_PORT,
            user,
            password,
            database,
        })
    }

    /// Run one read-only statement that answers with a JSON value.
    pub(super) async fn read_as_postgres_admin<T: serde::de::DeserializeOwned>(
        &self,
        service_id: i32,
        target: &AdminTarget,
        database: &str,
        statement: &str,
    ) -> Result<T, ExternalServiceError> {
        let command = project_login_read_command(
            &target.user,
            &target.password,
            target.port,
            database,
            statement,
        );
        let output = self
            .psql_as_admin(service_id, target, database, command)
            .await?;
        serde_json::from_str(output.trim()).map_err(|error| ExternalServiceError::InternalError {
            reason: format!(
                "Database '{database}' of PostgreSQL service {service_id} gave an unexpected answer: {error}"
            ),
        })
    }

    /// Run statements that apply completely or not at all.
    pub(super) async fn run_as_postgres_admin(
        &self,
        service_id: i32,
        target: &AdminTarget,
        database: &str,
        statements: &str,
    ) -> Result<(), ExternalServiceError> {
        let command = project_login_write_command(
            &target.user,
            &target.password,
            target.port,
            database,
            statements,
        );
        self.psql_as_admin(service_id, target, database, command)
            .await
            .map(|_| ())
    }

    async fn psql_as_admin(
        &self,
        service_id: i32,
        target: &AdminTarget,
        database: &str,
        (command, environment): (Vec<String>, HashMap<String, String>),
    ) -> Result<String, ExternalServiceError> {
        let failed = |reason: String| ExternalServiceError::InternalError {
            reason: format!(
                "psql failed on database '{database}' of PostgreSQL service {service_id}: {reason}"
            ),
        };
        let run = self.exec_as_postgres(target, command, environment);
        let (exit, stdout, stderr) = tokio::time::timeout(PSQL_TIMEOUT, run)
            .await
            .map_err(|_| failed(format!("no answer within {}s", PSQL_TIMEOUT.as_secs())))??;
        if exit != 0 {
            return Err(failed(short(&stderr)));
        }
        Ok(stdout)
    }

    async fn exec_as_postgres(
        &self,
        target: &AdminTarget,
        command: Vec<String>,
        environment: HashMap<String, String>,
    ) -> Result<(i64, String, String), ExternalServiceError> {
        if let Some(node_id) = target.node_id {
            let client = self.get_remote_client(node_id).await?;
            let result = client
                .exec_in_service(crate::remote_service_client::RemoteExecParams {
                    container_name: target.container.clone(),
                    command,
                    environment,
                    user: Some("postgres".into()),
                    detach: false,
                })
                .await
                .map_err(|error| ExternalServiceError::InternalError {
                    reason: format!(
                        "Could not run psql in '{}' on node {node_id}: {error}",
                        target.container
                    ),
                })?;
            return Ok((result.exit_code, result.stdout, result.stderr));
        }
        let environment: Vec<_> = environment
            .into_iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        self.exec_in_local_container_with_env(
            &target.container,
            &command,
            Some("postgres"),
            Some(environment.iter().map(String::as_str).collect()),
        )
        .await
    }
}
