// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The control plane's record of which PostgreSQL login a project deploys with.

use crate::services::*;
use sea_orm::{
    sea_query::{LockType, OnConflict},
    ConnectionTrait, EntityTrait, QuerySelect, Set, TransactionTrait,
};
use std::collections::{BTreeMap, BTreeSet};
use temps_entities::{
    project_postgres_login_settings, project_postgres_logins, project_services, projects,
};
use temps_providers_postgres::postgres::project_login::{
    cluster_start_guard_installer, project_login_identity_command, ProjectLoginAccess,
    ProjectLoginServer,
};
use uuid::Uuid;

pub(super) struct ProjectPostgresLogin {
    pub id: Uuid,
    pub password: String,
}

pub(super) fn can_adopt_database(
    settings: &project_postgres_login_settings::Model,
    service_id: i32,
    database: &str,
) -> bool {
    settings
        .legacy_databases
        .get(service_id.to_string())
        .and_then(serde_json::Value::as_array)
        .is_some_and(|names| names.iter().any(|name| name.as_str() == Some(database)))
}

impl ExternalServiceManager {
    /// Project-scoped previews describe the login without exposing a stored
    /// password. Runtime provisioning supplies the credential to deployments.
    pub(super) async fn project_postgres_environment_parameters(
        &self,
        mut parameters: HashMap<String, serde_json::Value>,
        service_id: i32,
        project_id: i32,
    ) -> Result<HashMap<String, serde_json::Value>, ExternalServiceError> {
        if self
            .enabled_postgres_login_settings(project_id)
            .await?
            .is_none()
        {
            return Ok(parameters);
        }
        let login = project_postgres_logins::Entity::find()
            .select_only()
            .column(project_postgres_logins::Column::Id)
            .filter(project_postgres_logins::Column::ProjectId.eq(project_id))
            .filter(project_postgres_logins::Column::ServiceId.eq(service_id))
            .into_tuple::<Uuid>()
            .one(self.db.as_ref())
            .await?;
        let username = login
            .map(ProjectLoginAccess::role_name)
            .unwrap_or_else(|| "project_login_pending".into());
        parameters.insert("username".into(), serde_json::Value::String(username));
        parameters.insert("password".into(), serde_json::Value::String("***".into()));
        Ok(parameters)
    }

    pub(super) async fn provision_cluster_project_postgres_login(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
        database: &str,
        login: &ProjectPostgresLogin,
        adopt_existing: bool,
    ) -> Result<String, ExternalServiceError> {
        let failed = |reason| ExternalServiceError::InternalError { reason };
        let parameters = Self::params_to_strings(parameters);
        let user = parameters
            .get("username")
            .map_or("postgres", String::as_str);
        let password = parameters.get("password").map_or("", String::as_str);
        let admin_database = parameters
            .get("database")
            .map_or("postgres", String::as_str);
        let members = self.get_service_members(service.id).await?;
        let data_members: Vec<_> = members
            .iter()
            .filter(|member| member.is_data_member())
            .collect();
        let installed_members: BTreeSet<_> = data_members.iter().map(|member| member.id).collect();
        if installed_members.is_empty() {
            return Err(failed(format!(
                "PostgreSQL cluster {} has no data members for project login provisioning",
                service.id
            )));
        }
        let writer = self
            .get_cluster_primary_member(service.id)
            .await?
            .ok_or_else(|| {
                failed(format!(
                    "PostgreSQL cluster {} has no writer for project login provisioning",
                    service.id
                ))
            })?;
        let (host, port) = self.stored_member_endpoint(service.id, &writer).await?;
        let (command, environment) = project_login_identity_command(user, password, port);
        let (exit, identity, stderr) = self
            .exec_in_member_with_env(&writer, command, Some("postgres"), environment)
            .await?;
        if exit != 0 {
            return Err(failed(format!(
                "Could not identify the PostgreSQL writer {}: {stderr}",
                writer.container_name
            )));
        }
        let identity = identity.trim();
        let (system_identifier, _) = identity.split_once(':').ok_or_else(|| {
            failed(format!(
                "PostgreSQL writer {} did not return its system identity",
                writer.container_name
            ))
        })?;
        let installer = cluster_start_guard_installer();
        for member in &data_members {
            let (exit, _, stderr) = self
                .exec_in_member_with_env(
                    member,
                    vec!["sh".into(), "-c".into(), installer.clone()],
                    Some("0"),
                    HashMap::new(),
                )
                .await?;
            if exit != 0 {
                return Err(failed(format!(
                    "Could not install the project login startup guard on PostgreSQL member {}: {stderr}",
                    member.container_name
                )));
            }
        }
        let server = ProjectLoginServer {
            service: &service.name,
            host: &host,
            port,
            admin_user: user,
            admin_password: password,
            admin_database,
        };
        let prepared = server
            .prepare(database, login.id, adopt_existing, identity)
            .await
            .map_err(|error| {
                ExternalServiceError::from_engine(service.id, error, |error| {
                    failed(format!(
                        "Could not provision project login '{}' on PostgreSQL cluster {}: {error}",
                        login.id, service.id
                    ))
                })
            })?;
        for member in data_members {
            let port = member
                .port
                .and_then(|port| u16::try_from(port).ok())
                .ok_or_else(|| {
                    failed(format!(
                        "PostgreSQL cluster member {} has no valid data port",
                        member.container_name
                    ))
                })?;
            let (command, mut environment) = prepared.access.install_command(user, password, port);
            environment.insert("TEMPS_KEEP_PROJECT_HBA".into(), "1".into());
            let expected = if member.id == writer.id {
                identity
            } else {
                system_identifier
            };
            environment.insert("TEMPS_PROJECT_POSTGRES_IDENTITY".into(), expected.into());
            let (exit, _, stderr) = self
                .exec_in_member_with_env(member, command, Some("postgres"), environment)
                .await?;
            if exit != 0 {
                return Err(failed(format!(
                    "Could not update the project login rules on PostgreSQL member {}: {stderr}",
                    member.container_name
                )));
            }
        }
        let current_members: BTreeSet<_> = self
            .get_service_members(service.id)
            .await?
            .into_iter()
            .filter(ServiceMemberInfo::is_data_member)
            .map(|member| member.id)
            .collect();
        if current_members != installed_members {
            return Err(failed(format!(
                "PostgreSQL cluster {} changed its data members during project login provisioning. Retry the deployment",
                service.id
            )));
        }
        let role = prepared.access.role().to_string();
        prepared.enable(&login.password).await.map_err(|error| {
            failed(format!(
                "Could not enable project login '{role}' on PostgreSQL cluster {}: {error}",
                service.id
            ))
        })?;
        Ok(role)
    }

    /// Existing projects have no settings row until someone opts in.
    pub async fn project_postgres_login_enabled(
        &self,
        project_id: i32,
    ) -> Result<bool, ExternalServiceError> {
        projects::Entity::find_by_id(project_id)
            .filter(projects::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::ProjectNotFound { id: project_id })?;
        Ok(
            project_postgres_login_settings::Entity::find_by_id(project_id)
                .one(self.db.as_ref())
                .await?
                .is_some_and(|settings| settings.enabled),
        )
    }

    pub(super) async fn enabled_postgres_login_settings(
        &self,
        project_id: i32,
    ) -> Result<Option<project_postgres_login_settings::Model>, ExternalServiceError> {
        Ok(
            project_postgres_login_settings::Entity::find_by_id(project_id)
                .one(self.db.as_ref())
                .await?
                .filter(|settings| settings.enabled),
        )
    }

    pub(super) async fn check_project_database_assignment(
        &self,
        service_id: i32,
        project_id: i32,
        database: &str,
    ) -> Result<(), ExternalServiceError> {
        let links = self.linked_databases_on_services(&[service_id]).await?;
        if links
            .iter()
            .any(|(_, link)| link.database == database && link.project_id != project_id)
        {
            return Err(ExternalServiceError::InvalidDatabaseProvisioning {
                service_id,
                project_id,
                reason: format!("Database '{database}' is also linked to another project"),
            });
        }
        Ok(())
    }

    /// Record the choice for future deployments and return the previous
    /// value for the audit record. Running deployments retain their login.
    pub async fn set_project_postgres_login_enabled(
        &self,
        project_id: i32,
        enabled: bool,
    ) -> Result<bool, ExternalServiceError> {
        let txn = self.db.begin().await?;
        projects::Entity::find_by_id(project_id)
            .filter(projects::Column::DeletedAt.is_null())
            .lock(LockType::Update)
            .one(&txn)
            .await?
            .ok_or(ExternalServiceError::ProjectNotFound { id: project_id })?;
        let current = project_postgres_login_settings::Entity::find_by_id(project_id)
            .one(&txn)
            .await?;
        let previous = current.as_ref().is_some_and(|settings| settings.enabled);
        if previous == enabled {
            txn.commit().await?;
            return Ok(previous);
        }
        let legacy_databases = if enabled {
            let services = project_services::Entity::find()
                .filter(project_services::Column::ProjectId.eq(project_id))
                .find_also_related(external_services::Entity)
                .all(&txn)
                .await?;
            let service_ids: Vec<_> = services
                .into_iter()
                .filter_map(|(_, service)| service)
                .filter(|service| service.service_type == "postgres")
                .map(|service| service.id)
                .collect();
            let links = self
                .linked_databases_on_services_with_connection(&txn, &service_ids)
                .await?;
            let peers: BTreeSet<_> = links
                .iter()
                .filter(|(_, link)| link.project_id != project_id)
                .map(|(service_id, link)| (*service_id, link.database.as_str()))
                .collect();
            let mut candidates: BTreeMap<i32, BTreeSet<&str>> = BTreeMap::new();
            for (service_id, link) in links
                .iter()
                .filter(|(_, link)| link.project_id == project_id)
            {
                if peers.contains(&(*service_id, link.database.as_str())) {
                    return Err(ExternalServiceError::InvalidDatabaseProvisioning {
                        service_id: *service_id,
                        project_id,
                        reason: format!(
                            "Database '{}' is also linked to another project",
                            link.database
                        ),
                    });
                }
                candidates
                    .entry(*service_id)
                    .or_default()
                    .insert(&link.database);
            }
            serde_json::to_value(candidates).map_err(|error| {
                ExternalServiceError::InternalError {
                    reason: format!(
                        "Could not record databases selected for project {project_id}: {error}"
                    ),
                }
            })?
        } else {
            serde_json::json!({})
        };
        project_postgres_login_settings::Entity::insert(
            project_postgres_login_settings::ActiveModel {
                project_id: Set(project_id),
                enabled: Set(enabled),
                legacy_databases: Set(legacy_databases),
            },
        )
        .on_conflict(
            OnConflict::column(project_postgres_login_settings::Column::ProjectId)
                .update_columns([
                    project_postgres_login_settings::Column::Enabled,
                    project_postgres_login_settings::Column::LegacyDatabases,
                ])
                .to_owned(),
        )
        .exec(&txn)
        .await?;
        txn.commit().await?;
        Ok(previous)
    }

    /// Reserve a single stable login for a project on a service. Competing
    /// deploys and retries use the credential that won the unique index.
    pub(super) async fn allocate_project_postgres_login(
        &self,
        db: &impl ConnectionTrait,
        project_id: i32,
        service_id: i32,
    ) -> Result<ProjectPostgresLogin, ExternalServiceError> {
        let credential_error = |error| {
            ExternalServiceError::InternalError {
            reason: format!(
                "Could not protect the PostgreSQL login for project {project_id} on service {service_id}: {error}"
            ),
        }
        };
        let candidate_password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let password_encrypted = self
            .encryption_service
            .encrypt_string(&candidate_password)
            .map_err(credential_error)?;
        project_postgres_logins::Entity::insert(project_postgres_logins::ActiveModel {
            id: Set(Uuid::new_v4()),
            project_id: Set(project_id),
            service_id: Set(service_id),
            password_encrypted: Set(password_encrypted),
        })
        .on_conflict(
            OnConflict::columns([
                project_postgres_logins::Column::ProjectId,
                project_postgres_logins::Column::ServiceId,
            ])
            .do_nothing()
            .to_owned(),
        )
        .do_nothing()
        .exec(db)
        .await?;
        let login = project_postgres_logins::Entity::find()
            .filter(project_postgres_logins::Column::ProjectId.eq(project_id))
            .filter(project_postgres_logins::Column::ServiceId.eq(service_id))
            .one(db)
            .await?
            .ok_or_else(|| ExternalServiceError::InternalError {
                reason: format!(
                    "The PostgreSQL login reserved for project {project_id} on service {service_id} was not found"
                ),
            })?;
        let password = self
            .encryption_service
            .decrypt_string(&login.password_encrypted)
            .map_err(credential_error)?;
        Ok(ProjectPostgresLogin {
            id: login.id,
            password,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_in_only_authorizes_the_recorded_database_on_its_service() {
        let settings = project_postgres_login_settings::Model {
            project_id: 7,
            enabled: true,
            legacy_databases: serde_json::json!({"10": ["application", "application_preview"]}),
        };
        assert!(can_adopt_database(&settings, 10, "application_preview"));
        assert!(!can_adopt_database(&settings, 11, "application_preview"));
        assert!(!can_adopt_database(&settings, 10, "neighbor"));
        assert!(!can_adopt_database(
            &settings,
            10,
            "application_preview_extra"
        ));
    }
}
