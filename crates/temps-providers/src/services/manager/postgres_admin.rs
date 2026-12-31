// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Run psql as the service administrator inside a managed PostgreSQL
//! container, on whichever node it is. The node the container is on builds
//! each command from a typed operation; no SQL is sent to it.

use super::restored_databases::short;
use crate::services::*;
use std::time::Duration;
use temps_service_protocol::ServiceOperation;
use uuid::Uuid;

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

impl AdminTarget {
    pub(super) fn preview_server(&self, databases: Vec<String>) -> ServiceOperation {
        ServiceOperation::PreviewProjectLoginServer {
            databases,
            admin_user: self.user.clone(),
            admin_password: self.password.clone(),
            port: self.port,
        }
    }

    pub(super) fn preview_database(&self, database: &str, owner: &str) -> ServiceOperation {
        ServiceOperation::PreviewProjectLoginDatabase {
            database: database.to_string(),
            owner: owner.to_string(),
            admin_user: self.user.clone(),
            admin_password: self.password.clone(),
            port: self.port,
        }
    }

    pub(super) fn hand_over(&self, database: &str, previous: Uuid, next: Uuid) -> ServiceOperation {
        ServiceOperation::HandOverLoginDatabase {
            database: database.to_string(),
            previous_login: previous.to_string(),
            next_login: next.to_string(),
            admin_user: self.user.clone(),
            admin_password: self.password.clone(),
            port: self.port,
        }
    }

    pub(super) fn settle(&self, database: &str, previous: Uuid, next: Uuid) -> ServiceOperation {
        ServiceOperation::SettleLoginHandover {
            database: database.to_string(),
            previous_login: previous.to_string(),
            next_login: next.to_string(),
            admin_user: self.user.clone(),
            admin_password: self.password.clone(),
            port: self.port,
        }
    }

    pub(super) fn release(
        &self,
        database: &str,
        previous: Uuid,
        still_members: &[Uuid],
    ) -> ServiceOperation {
        ServiceOperation::ReleaseLoginDatabase {
            database: database.to_string(),
            previous_login: previous.to_string(),
            still_members: still_members.iter().map(Uuid::to_string).collect(),
            admin_user: self.user.clone(),
            admin_password: self.password.clone(),
            port: self.port,
        }
    }

    pub(super) fn end_membership(&self, previous: Uuid, next: Uuid) -> ServiceOperation {
        ServiceOperation::EndLoginMembership {
            previous_login: previous.to_string(),
            next_login: next.to_string(),
            admin_user: self.user.clone(),
            admin_password: self.password.clone(),
            port: self.port,
        }
    }

    /// Whether `operation` can be run at all, before anything is recorded
    /// about it.
    pub(super) fn check(&self, operation: &ServiceOperation) -> Result<(), ExternalServiceError> {
        service_operation_command(operation)
            .map(|_| ())
            .map_err(|source| ExternalServiceError::InvalidServiceOperation {
                container: self.container.clone(),
                source,
            })
    }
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

    /// Run a read-only operation of [`AdminTarget`] that answers with a JSON
    /// value. `database` names it in messages.
    pub(super) async fn read_as_postgres_admin<T: serde::de::DeserializeOwned>(
        &self,
        service_id: i32,
        target: &AdminTarget,
        database: &str,
        operation: &ServiceOperation,
    ) -> Result<T, ExternalServiceError> {
        let output = self
            .run_as_postgres_admin(service_id, target, database, operation)
            .await?;
        serde_json::from_str(output.trim()).map_err(|error| ExternalServiceError::InternalError {
            reason: format!(
                "Database '{database}' of PostgreSQL service {service_id} gave an unexpected answer: {error}"
            ),
        })
    }

    /// Run an operation of [`AdminTarget`]: a change applies completely or not
    /// at all. `database` names it in messages.
    pub(super) async fn run_as_postgres_admin(
        &self,
        service_id: i32,
        target: &AdminTarget,
        database: &str,
        operation: &ServiceOperation,
    ) -> Result<String, ExternalServiceError> {
        let failed = |reason: String| ExternalServiceError::InternalError {
            reason: format!(
                "psql failed on database '{database}' of PostgreSQL service {service_id}: {reason}"
            ),
        };
        let run = self.run_service_operation(target.node_id, &target.container, operation);
        let (exit, stdout, stderr) = tokio::time::timeout(PSQL_TIMEOUT, run)
            .await
            .map_err(|_| failed(format!("no answer within {}s", PSQL_TIMEOUT.as_secs())))??;
        if exit != 0 {
            return Err(failed(short(&stderr)));
        }
        Ok(stdout)
    }
}
