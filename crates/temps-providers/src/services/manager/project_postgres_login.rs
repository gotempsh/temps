// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The control plane's record of which PostgreSQL login a project deploys with.

use crate::services::*;
use sea_orm::{
    sea_query::{LockType, OnConflict},
    ConnectionTrait, DatabaseBackend, EntityTrait, QuerySelect, Set, Statement, TransactionTrait,
};
use std::collections::{BTreeMap, BTreeSet};
use temps_entities::{
    project_postgres_login_settings, project_postgres_logins, project_services, projects,
    service_member_postgres_login_guards as member_guards,
};
use temps_providers_postgres::postgres::project_login::{
    project_login_supported_by_tag, ProjectLoginAccess, ProjectLoginServer,
};
use temps_service_protocol::ServiceOperation;
use uuid::Uuid;

pub(super) struct ProjectPostgresLogin {
    pub id: Uuid,
    pub password: String,
}

/// `recorded` holds the databases by service that the administrator agreed to
/// transfer when a scoped login was switched on.
pub(super) fn can_adopt_database(
    recorded: &serde_json::Value,
    service_id: i32,
    database: &str,
) -> bool {
    recorded
        .get(service_id.to_string())
        .and_then(serde_json::Value::as_array)
        .is_some_and(|names| names.iter().any(|name| name.as_str() == Some(database)))
}

/// Keep the existing credential path for services configured with an older
/// PostgreSQL version. Unknown tags still require a live capability check in
/// the engine before any scoped role or database can be changed.
pub(super) fn project_login_applies_to_service(
    service: &external_services::Model,
    parameters: &HashMap<String, serde_json::Value>,
) -> bool {
    parameters
        .get("docker_image")
        .and_then(serde_json::Value::as_str)
        .and_then(|image| image.rsplit_once(':'))
        .and_then(|(_, tag)| project_login_supported_by_tag(tag))
        .or_else(|| {
            service
                .version
                .as_deref()
                .and_then(project_login_supported_by_tag)
        })
        .unwrap_or(true)
}

fn first_unavailable_member<'a>(
    members: &[&'a ServiceMemberInfo],
    reachable_ids: &BTreeSet<i32>,
) -> Option<&'a ServiceMemberInfo> {
    members
        .iter()
        .copied()
        .find(|member| !reachable_ids.contains(&member.id))
}

fn unavailable_member_reason(service_id: i32, member: &ServiceMemberInfo) -> String {
    format!(
        "PostgreSQL cluster {service_id} cannot refresh login protection on unavailable member '{}'. Bring this member online before deploying with a project login",
        member.container_name
    )
}

/// Why a deployment could not give a cluster's members the login rules now:
/// it needs every data member, the writer among them.
fn cluster_login_blocker(
    service_id: i32,
    members: &[ServiceMemberInfo],
    lost: &HashMap<i32, super::node_loss::LostNode>,
) -> Option<String> {
    let data_members: Vec<_> = members
        .iter()
        .filter(|member| member.is_data_member())
        .collect();
    if data_members.is_empty() {
        return Some(format!(
            "PostgreSQL cluster {service_id} has no data members for project login provisioning"
        ));
    }
    let reachable_ids = super::env_vars::reachable_data_members(members, lost)
        .into_iter()
        .map(|member| member.id)
        .collect();
    first_unavailable_member(&data_members, &reachable_ids)
        .map(|member| unavailable_member_reason(service_id, member))
}

fn bind_member_container(
    member: &ServiceMemberInfo,
    guards: &BTreeMap<i32, member_guards::Model>,
) -> ServiceMemberInfo {
    let mut target = member.clone();
    if let Some(id) = guards
        .get(&member.id)
        .and_then(|guard| guard.container_id.as_ref())
    {
        target.container_name = id.clone();
    }
    target
}

impl ExternalServiceManager {
    pub(crate) async fn postgres_database_assignment_lock(
        &self,
        service_id: i32,
    ) -> Arc<tokio::sync::Mutex<()>> {
        self.project_database_assignment_locks
            .for_service(service_id)
            .await
    }

    /// Previews of a project, or of one environment that may have a login of
    /// its own, describe the login without exposing a stored
    /// password. Runtime provisioning supplies the credential to deployments.
    /// A service the deployment refuses is refused here too.
    pub(super) async fn project_postgres_environment_parameters(
        &self,
        mut parameters: HashMap<String, serde_json::Value>,
        service: &external_services::Model,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> Result<HashMap<String, serde_json::Value>, ExternalServiceError> {
        let scope = match environment_id {
            Some(environment_id) => {
                self.scoped_postgres_login_on(service, &parameters, project_id, environment_id)
                    .await?
                    .scope
            }
            None if project_login_applies_to_service(service, &parameters)
                && self
                    .enabled_postgres_login_settings(project_id)
                    .await?
                    .is_some() =>
            {
                PostgresLoginScope::Project
            }
            None => PostgresLoginScope::Administrator,
        };
        let username = match (scope, environment_id) {
            (PostgresLoginScope::Administrator, _) => return Ok(parameters),
            (PostgresLoginScope::Environment, Some(environment_id)) => self
                .environment_postgres_role(environment_id, service.id)
                .await?
                .unwrap_or_else(|| "environment_login_pending".into()),
            (PostgresLoginScope::Project | PostgresLoginScope::Environment, _) => {
                project_postgres_logins::Entity::find()
                    .select_only()
                    .column(project_postgres_logins::Column::Id)
                    .filter(project_postgres_logins::Column::ProjectId.eq(project_id))
                    .filter(project_postgres_logins::Column::ServiceId.eq(service.id))
                    .into_tuple::<Uuid>()
                    .one(self.db.as_ref())
                    .await?
                    .map(ProjectLoginAccess::role_name)
                    .unwrap_or_else(|| "project_login_pending".into())
            }
        };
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
        let member_ids: BTreeSet<_> = data_members.iter().map(|member| member.id).collect();
        if member_ids.is_empty() {
            return Err(failed(format!(
                "PostgreSQL cluster {} has no data members for project login provisioning",
                service.id
            )));
        }
        let guards = self.postgres_login_member_guards(&member_ids).await?;
        let lost = self
            .lost_nodes(data_members.iter().filter_map(|member| member.node_id))
            .await?;
        let reachable: Vec<_> = super::env_vars::reachable_data_members(&members, &lost)
            .into_iter()
            .filter(|member| member.is_data_member())
            .collect();
        let reachable_ids = reachable.iter().map(|member| member.id).collect();
        // A standby may become primary as soon as it rejoins. Require all
        // members to load the rules before publishing the new credential.
        if let Some(member) = first_unavailable_member(&data_members, &reachable_ids) {
            return Err(failed(unavailable_member_reason(service.id, member)));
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
        if !reachable_ids.contains(&writer.id) {
            return Err(failed(format!(
                "PostgreSQL cluster {} changed its writer during project login provisioning. Retry the deployment",
                service.id
            )));
        }
        let writer_container = bind_member_container(&writer, &guards);
        let (host, port) = self.stored_member_endpoint(service.id, &writer).await?;
        let (exit, identity, stderr) = self
            .run_operation_in_member(
                &writer_container,
                &ServiceOperation::ReadPostgresIdentity {
                    admin_user: user.to_string(),
                    admin_password: password.to_string(),
                    port,
                },
            )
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
        let targets: Vec<_> = reachable
            .iter()
            .map(|&member| (member, bind_member_container(member, &guards)))
            .collect();
        for (member, target) in &targets {
            if guards
                .get(&member.id)
                .is_some_and(member_guards::Model::is_guarded)
            {
                continue;
            }
            let (exit, _, stderr) = self
                .run_operation_in_member(target, &ServiceOperation::InstallProjectLoginGuard {})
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
        let mut verified = Vec::new();
        for (member, target) in targets {
            let port = member
                .port
                .and_then(|port| u16::try_from(port).ok())
                .ok_or_else(|| {
                    failed(format!(
                        "PostgreSQL cluster member {} has no valid data port",
                        member.container_name
                    ))
                })?;
            let expected = if member.id == writer.id {
                identity
            } else {
                system_identifier
            };
            let install = ServiceOperation::InstallProjectLoginAccess {
                login_id: prepared.access.login_id().to_string(),
                databases: prepared.access.databases().to_vec(),
                admin_user: user.to_string(),
                admin_password: password.to_string(),
                port,
                server_identity: expected.to_string(),
            };
            self
                .run_operation_in_member(&target, &install)
                .await
                .and_then(|(exit, _, stderr)| {
                    if exit == 0 {
                        Ok(())
                    } else {
                        Err(failed(format!(
                            "Could not update the project login rules on PostgreSQL member {}: {stderr}",
                            member.container_name
                        )))
                    }
                })?;
            if let Some(container_id) = guards
                .get(&member.id)
                .filter(|guard| !guard.is_guarded())
                .and_then(|guard| guard.container_id.as_deref())
            {
                verified.push(serde_json::json!({ "id": member.id, "container_id": container_id }));
            }
        }
        let current_members: BTreeSet<_> = self
            .get_service_members(service.id)
            .await?
            .into_iter()
            .filter(ServiceMemberInfo::is_data_member)
            .map(|member| member.id)
            .collect();
        let current_guards = self.postgres_login_member_guards(&current_members).await?;
        if current_members != member_ids
            || current_guards
                .iter()
                .map(|(id, guard)| (id, &guard.container_id))
                .ne(guards.iter().map(|(id, guard)| (id, &guard.container_id)))
        {
            return Err(failed(format!(
                "PostgreSQL cluster {} changed its data members during project login provisioning. Retry the deployment",
                service.id
            )));
        }
        self.record_postgres_login_member_guards(service.id, verified)
            .await?;
        let role = prepared.access.role().to_string();
        prepared.enable(&login.password).await.map_err(|error| {
            failed(format!(
                "Could not enable project login '{role}' on PostgreSQL cluster {}: {error}",
                service.id
            ))
        })?;
        Ok(role)
    }

    async fn postgres_login_member_guards(
        &self,
        ids: &BTreeSet<i32>,
    ) -> Result<BTreeMap<i32, member_guards::Model>, ExternalServiceError> {
        Ok(member_guards::Entity::find()
            .filter(member_guards::Column::Id.is_in(ids.iter().copied()))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|guard| (guard.id, guard))
            .collect())
    }

    async fn record_postgres_login_member_guards(
        &self,
        service_id: i32,
        verified: Vec<serde_json::Value>,
    ) -> Result<(), ExternalServiceError> {
        if verified.is_empty() {
            return Ok(());
        }
        let verified_count = verified.len() as u64;
        let updated = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE service_members AS member
                 SET project_login_guard_container_id = checked.container_id
                 FROM jsonb_to_recordset($1::jsonb) AS checked(id integer, container_id text)
                 WHERE member.service_id = $2 AND member.id = checked.id
                    AND member.container_id = checked.container_id",
                [serde_json::Value::Array(verified).into(), service_id.into()],
            ))
            .await?;
        if updated.rows_affected() != verified_count {
            return Err(ExternalServiceError::InternalError {
                reason: format!(
                    "PostgreSQL cluster {service_id} replaced a member while recording its login protection. Retry the deployment"
                ),
            });
        }
        Ok(())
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

    /// Why this cluster cannot take project logins now, read as the
    /// deployment reads it.
    pub(super) async fn postgres_cluster_login_blocker(
        &self,
        service_id: i32,
    ) -> Result<Option<String>, ExternalServiceError> {
        let members = self.get_service_members(service_id).await?;
        let lost = self
            .lost_nodes(
                members
                    .iter()
                    .filter(|member| member.is_data_member())
                    .filter_map(|member| member.node_id),
            )
            .await?;
        Ok(cluster_login_blocker(service_id, &members, &lost))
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
            .encrypt_string_in(
                "project_postgres_logins.password_encrypted",
                &candidate_password,
            )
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
    use crate::services::test_support::service_member_info;

    #[test]
    fn opt_in_only_authorizes_the_recorded_database_on_its_service() {
        let settings = serde_json::json!({"10": ["application", "application_preview"]});
        assert!(can_adopt_database(&settings, 10, "application_preview"));
        assert!(!can_adopt_database(&settings, 11, "application_preview"));
        assert!(!can_adopt_database(&settings, 10, "neighbor"));
        assert!(!can_adopt_database(
            &settings,
            10,
            "application_preview_extra"
        ));
    }

    #[test]
    fn a_standby_must_be_available_before_a_project_login_is_published() {
        let primary = service_member_info(1, "primary", "primary", "running");
        let standby = service_member_info(2, "standby", "replica", "stopped");
        let members = [&primary, &standby];
        assert_eq!(
            first_unavailable_member(&members, &BTreeSet::from([primary.id]))
                .map(|member| member.id),
            Some(standby.id)
        );
        assert!(
            first_unavailable_member(&members, &BTreeSet::from([primary.id, standby.id])).is_none()
        );
    }

    #[test]
    fn a_cluster_takes_project_logins_only_with_every_data_member() {
        let primary = service_member_info(1, "primary", "primary", "running");
        let running = service_member_info(2, "standby", "replica", "running");
        let stopped = service_member_info(2, "standby", "replica", "stopped");
        let mut elsewhere = service_member_info(3, "far-standby", "replica", "running");
        elsewhere.node_id = Some(9);
        let lost = HashMap::from([(
            9,
            crate::services::manager::node_loss::LostNode {
                node_id: 9,
                node_name: "worker-9".into(),
            },
        )]);
        let none = HashMap::new();

        assert_eq!(
            cluster_login_blocker(4, &[primary.clone(), running, elsewhere.clone()], &none),
            None
        );
        let reason = cluster_login_blocker(4, &[primary.clone(), stopped], &none).unwrap();
        assert!(reason.contains("unavailable member"), "{reason}");
        assert!(cluster_login_blocker(4, &[primary, elsewhere], &lost).is_some());
        assert!(cluster_login_blocker(4, &[], &none).is_some());
    }

    #[tokio::test]
    async fn link_updates_wait_for_database_assignment() {
        let db = sea_orm::MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let manager = crate::services::test_support::control_plane_manager_with_db(Arc::new(db));
        let assignment = manager
            .project_database_assignment_locks
            .for_service(4)
            .await
            .lock_owned()
            .await;
        let change = manager.set_link_database(4, 5, DatabaseProvisioningConfig::default());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), change)
                .await
                .is_err()
        );
        drop(assignment);
    }
}
