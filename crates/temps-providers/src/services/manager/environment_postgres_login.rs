// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! PostgreSQL logins that belong to one environment.
//!
//! A project login opens the databases of every environment of its project,
//! so a preview deployment can read production's. An environment that opts
//! in deploys with a login that opens its own database only.
//!
//! A database that changes between two Temps logins is handed over in two
//! steps (`project_login_handover` in the PostgreSQL provider): the running
//! containers keep their access until a deployment created after the switch
//! has replaced them, then [`ExternalServiceManager::settle_postgres_logins`]
//! ends it.

use super::project_postgres_login::{
    can_adopt_database, project_login_applies_to_service, ProjectPostgresLogin,
};
use crate::services::*;
use chrono::{DateTime, Utc};
use sea_orm::{
    sea_query::{LockType, OnConflict},
    ActiveModelTrait, DatabaseBackend, EntityTrait, FromQueryResult, IntoActiveModel, ModelTrait,
    QuerySelect, Set, Statement, TransactionTrait,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Duration;
use temps_entities::{
    environment_postgres_login_settings as login_settings, environment_postgres_logins as logins,
    environments, postgres_login_handovers as handovers, project_postgres_logins, project_services,
};
use temps_providers_postgres::postgres::project_login::ProjectLoginAccess;
use temps_providers_postgres::postgres::project_login_handover::{
    end_membership_sql, handover_sql, release_sql, settle_sql,
};
use temps_providers_postgres::postgres::project_login_preview::{
    server_preview_sql, ServerPreview,
};
use uuid::Uuid;

const SETTLE_INTERVAL: Duration = Duration::from_secs(60);
/// The most switches held in memory at once. A pass goes through all of them,
/// so those of a server that is down do not keep the others waiting.
const SETTLE_BATCH: usize = 50;

/// Switches no running container depends on any more: the environment serves
/// a deployment created after the switch (or serves nothing, and none from
/// before is still on its way; one a crash left behind never ends, so a day
/// is the limit), and every
/// container of an earlier one is gone. A deployment reads its credentials
/// after it is created, so a later one cannot hold the previous login. A
/// container being removed is marked as deleted before it stops. So is one on
/// a node that is drained or lost, whose end may never be confirmed: it is out
/// of routing, and a day is well over the longest time it may take to stop.
///
/// The project's other environments count too when the service was linked
/// differently after they were deployed: their containers still use the
/// database they were given then, which may be this one. Without a link to
/// tell, any of them deployed before the database moved may use it.
const SETTLED_HANDOVERS: &str = "
    SELECT h.* FROM postgres_login_handovers h
    LEFT JOIN environments e ON e.id = h.environment_id
    WHERE (
        e.id IS NULL OR e.deleted_at IS NOT NULL OR (
            e.current_deployment_id IS NULL AND NOT EXISTS (
                SELECT 1 FROM deployments d
                WHERE d.environment_id = e.id AND d.created_at <= h.switched_at
                  AND d.state IN ('pending', 'running', 'deploying', 'built', 'ready')
                  AND d.created_at > now() - interval '1 day'
            )
        ) OR EXISTS (
            SELECT 1 FROM deployments d
            WHERE d.id = e.current_deployment_id AND d.created_at > h.switched_at
        )
    ) AND NOT EXISTS (
        SELECT 1 FROM deployment_containers c
        JOIN deployments d ON d.id = c.deployment_id
        WHERE d.environment_id = h.environment_id AND (
              c.deleted_at IS NULL OR c.status = 'removing' OR (
                  c.status IN ('retired', 'failed_over', 'failed_over_recovering')
                  AND c.deleted_at > now() - interval '1 day'
              )
          )
          AND d.created_at <= h.switched_at
    ) AND NOT EXISTS (
        SELECT 1 FROM environment_postgres_logins l
        LEFT JOIN project_services s ON s.project_id = l.project_id AND s.service_id = h.service_id
        JOIN deployments d ON d.project_id = l.project_id
        JOIN deployment_containers c ON c.deployment_id = d.id
        WHERE l.id IN (h.previous_login, h.current_login)
          AND d.environment_id <> h.environment_id AND (
              c.deleted_at IS NULL OR c.status = 'removing' OR (
                  c.status IN ('retired', 'failed_over', 'failed_over_recovering')
                  AND c.deleted_at > now() - interval '1 day'
              )
          )
          AND d.created_at <= COALESCE(s.updated_at, h.recorded_at)
    ) AND (h.service_id, h.environment_id, h.database_name) > ($1, $2, $3)
    ORDER BY h.service_id, h.environment_id, h.database_name
    LIMIT $4";

/// Whose login an environment's next deployment uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostgresLoginScope {
    /// The service administrator's.
    Administrator,
    Project,
    Environment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentPostgresLogin {
    pub enabled: bool,
    pub scope: PostgresLoginScope,
    /// Services on which the previous login keeps access until the
    /// containers using it are replaced.
    pub handing_over: Vec<i32>,
}

/// The login the next deployment uses.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ScopedPostgresLogin {
    pub scope: PostgresLoginScope,
    /// Databases this scope may take over from the administrator.
    pub adoptable: serde_json::Value,
    /// When this environment last chose; `None` if it never did.
    pub switched_at: Option<DateTime<Utc>>,
}

/// A login Temps recorded for a project, and the environment it belongs to:
/// `None` for the project's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RecordedPostgresLogin {
    pub id: Uuid,
    pub environment_id: Option<i32>,
}

/// Another login of the same project that owns `owner`'s database.
fn previous_login(
    owner: Option<&str>,
    siblings: &[RecordedPostgresLogin],
) -> Option<RecordedPostgresLogin> {
    let owner = owner?;
    siblings
        .iter()
        .copied()
        .find(|login| ProjectLoginAccess::role_name(login.id) == owner)
}

/// Why no environment can have its own login on `service`, which is older than
/// PostgreSQL 16. Falling back to the administrator's, as a project does, would
/// open every database to an environment that asked for less.
pub(super) fn environment_login_unsupported(service: &external_services::Model) -> String {
    format!(
        "Service '{}' is older than PostgreSQL 16 and cannot give an environment a login of its \
         own. Upgrade it, or leave the environment's own login off",
        service.name
    )
}

/// Why a database cannot change hands while `database` is still going the
/// opposite way.
pub(super) fn opposite_switch_pending(database: &str) -> String {
    format!(
        "Containers may still use the previous PostgreSQL login on database '{database}'. \
         Deploy again once they are gone"
    )
}

/// The databases environment `environment_id` alone reads, by service, or
/// why it cannot have a login of its own.
fn environment_databases(
    links: &[(i32, LinkedDatabase)],
    project_id: i32,
    environment_id: i32,
) -> Result<BTreeMap<i32, BTreeSet<String>>, ExternalServiceError> {
    let is_own = |link: &LinkedDatabase| {
        link.project_id == project_id
            && link
                .environment
                .as_ref()
                .is_some_and(|environment| environment.id == environment_id)
    };
    let shared = |service_id: i32, database: &str, with: &str| {
        ExternalServiceError::InvalidDatabaseProvisioning {
            service_id,
            project_id,
            reason: format!(
                "Database '{database}' is shared with {with}. An environment with its own \
                 PostgreSQL login needs a database of its own"
            ),
        }
    };
    let mut own: BTreeMap<i32, BTreeSet<String>> = BTreeMap::new();
    for (service_id, link) in links {
        if link.project_id == project_id && link.environment.is_none() {
            return Err(shared(
                *service_id,
                &link.database,
                "every environment of the project",
            ));
        }
        if is_own(link) {
            own.entry(*service_id)
                .or_default()
                .insert(link.database.clone());
        }
    }
    for (service_id, link) in links.iter().filter(|(_, link)| !is_own(link)) {
        if own
            .get(service_id)
            .is_some_and(|databases| databases.contains(&link.database))
        {
            let with = if link.project_id == project_id {
                "another environment of the project"
            } else {
                "another project"
            };
            return Err(shared(*service_id, &link.database, with));
        }
    }
    Ok(own)
}

impl ExternalServiceManager {
    async fn live_environment(
        &self,
        db: &impl sea_orm::ConnectionTrait,
        project_id: i32,
        environment_id: i32,
        lock: bool,
    ) -> Result<environments::Model, ExternalServiceError> {
        let mut query = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null());
        if lock {
            query = query.lock(LockType::Update);
        }
        query
            .one(db)
            .await?
            .ok_or(ExternalServiceError::EnvironmentNotFound {
                environment_id,
                project_id,
            })
    }

    pub async fn environment_postgres_login(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<EnvironmentPostgresLogin, ExternalServiceError> {
        self.live_environment(self.db.as_ref(), project_id, environment_id, false)
            .await?;
        let scoped = self
            .scoped_postgres_login(project_id, environment_id)
            .await?;
        let scope = scoped.scope;
        let handing_over: BTreeSet<i32> = handovers::Entity::find()
            .filter(handovers::Column::EnvironmentId.eq(environment_id))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|handover| handover.service_id)
            .collect();
        Ok(EnvironmentPostgresLogin {
            enabled: scope == PostgresLoginScope::Environment,
            scope,
            handing_over: handing_over.into_iter().collect(),
        })
    }

    /// The login the next deployment of `environment_id` uses.
    pub(super) async fn scoped_postgres_login(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<ScopedPostgresLogin, ExternalServiceError> {
        let own = login_settings::Entity::find_by_id(environment_id)
            .one(self.db.as_ref())
            .await?;
        let switched_at = own.as_ref().map(|own| own.changed_at);
        if let Some(own) = own.filter(|own| own.enabled) {
            return Ok(ScopedPostgresLogin {
                scope: PostgresLoginScope::Environment,
                adoptable: own.legacy_databases,
                switched_at,
            });
        }
        Ok(
            match self.enabled_postgres_login_settings(project_id).await? {
                Some(project) => ScopedPostgresLogin {
                    scope: PostgresLoginScope::Project,
                    adoptable: project.legacy_databases,
                    switched_at,
                },
                None => ScopedPostgresLogin {
                    scope: PostgresLoginScope::Administrator,
                    adoptable: serde_json::Value::Null,
                    switched_at,
                },
            },
        )
    }

    /// [`Self::scoped_postgres_login`] on one service. One that is too old for
    /// scoped logins keeps the administrator's for a project and refuses an
    /// environment that has its own: it was linked after that was turned on.
    pub(super) async fn scoped_postgres_login_on(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
        project_id: i32,
        environment_id: i32,
    ) -> Result<ScopedPostgresLogin, ExternalServiceError> {
        let scoped = self
            .scoped_postgres_login(project_id, environment_id)
            .await?;
        if project_login_applies_to_service(service, parameters) {
            return Ok(scoped);
        }
        match scoped.scope {
            PostgresLoginScope::Environment => {
                Err(ExternalServiceError::InvalidDatabaseProvisioning {
                    service_id: service.id,
                    project_id,
                    reason: environment_login_unsupported(service),
                })
            }
            // Nothing on it ever belonged to an environment's login.
            PostgresLoginScope::Project | PostgresLoginScope::Administrator => {
                Ok(ScopedPostgresLogin {
                    scope: PostgresLoginScope::Administrator,
                    adoptable: serde_json::Value::Null,
                    switched_at: None,
                })
            }
        }
    }

    /// The role of the environment's own login on a service once a deployment
    /// has made one, for showing it.
    pub(super) async fn environment_postgres_role(
        &self,
        environment_id: i32,
        service_id: i32,
    ) -> Result<Option<String>, ExternalServiceError> {
        Ok(logins::Entity::find()
            .select_only()
            .column(logins::Column::Id)
            .filter(logins::Column::EnvironmentId.eq(environment_id))
            .filter(logins::Column::ServiceId.eq(service_id))
            .into_tuple::<Uuid>()
            .one(self.db.as_ref())
            .await?
            .map(ProjectLoginAccess::role_name))
    }

    /// Record the choice for the environment's next deployment and return
    /// the previous value. Running containers keep the login they have.
    pub async fn set_environment_postgres_login_enabled(
        &self,
        project_id: i32,
        environment_id: i32,
        enabled: bool,
    ) -> Result<bool, ExternalServiceError> {
        let txn = self.db.begin().await?;
        self.live_environment(&txn, project_id, environment_id, true)
            .await?;
        let previous = login_settings::Entity::find_by_id(environment_id)
            .one(&txn)
            .await?
            .is_some_and(|settings| settings.enabled);
        if previous == enabled {
            txn.commit().await?;
            return Ok(previous);
        }
        let databases = if enabled {
            let services: Vec<_> = project_services::Entity::find()
                .filter(project_services::Column::ProjectId.eq(project_id))
                .find_also_related(external_services::Entity)
                .all(&txn)
                .await?
                .into_iter()
                .filter_map(|(_, service)| service)
                .filter(|service| service.service_type == "postgres")
                .collect();
            for service in &services {
                if !project_login_applies_to_service(service, &self.parameters_of(service)?) {
                    return Err(ExternalServiceError::InvalidDatabaseProvisioning {
                        service_id: service.id,
                        project_id,
                        reason: environment_login_unsupported(service),
                    });
                }
            }
            let service_ids: Vec<_> = services.iter().map(|service| service.id).collect();
            let links = self
                .linked_databases_on_services_with_connection(&txn, &service_ids)
                .await?;
            environment_databases(&links, project_id, environment_id)?
        } else {
            BTreeMap::new()
        };
        let legacy_databases = serde_json::to_value(databases).map_err(|error| {
            ExternalServiceError::InternalError {
                reason: format!(
                    "Could not record databases selected for environment {environment_id}: {error}"
                ),
            }
        })?;
        login_settings::Entity::insert(login_settings::ActiveModel {
            environment_id: Set(environment_id),
            enabled: Set(enabled),
            legacy_databases: Set(legacy_databases),
            changed_at: Set(Utc::now()),
        })
        .on_conflict(
            OnConflict::column(login_settings::Column::EnvironmentId)
                .update_columns([
                    login_settings::Column::Enabled,
                    login_settings::Column::LegacyDatabases,
                    login_settings::Column::ChangedAt,
                ])
                .to_owned(),
        )
        .exec(&txn)
        .await?;
        txn.commit().await?;
        Ok(previous)
    }

    /// Refuse to deploy an environment login onto a database that started
    /// being shared after the environment opted in.
    async fn check_environment_database_assignment(
        &self,
        service_id: i32,
        project_id: i32,
        environment_id: i32,
    ) -> Result<(), ExternalServiceError> {
        let links = self.linked_databases_on_services(&[service_id]).await?;
        environment_databases(&links, project_id, environment_id).map(|_| ())
    }

    /// Reserve the login a deployment uses for `database` and move the database
    /// to it, with whether it may take over what the administrator owns there.
    /// `None` for the administrator's. The caller holds the service's
    /// assignment lock.
    pub(super) async fn scoped_login_for_deployment(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
        database: &str,
        (project_id, environment_id): (i32, i32),
        scoped: ScopedPostgresLogin,
    ) -> Result<Option<(ProjectPostgresLogin, bool)>, ExternalServiceError> {
        if scoped.scope != PostgresLoginScope::Administrator {
            self.check_project_database_assignment(service.id, project_id, database)
                .await?;
        }
        let login = self
            .allocate_scoped_postgres_login(scoped.scope, project_id, environment_id, service.id)
            .await?;
        self.hand_over_postgres_database(
            service,
            parameters,
            database,
            (project_id, environment_id),
            login.as_ref().map(|login| login.id),
            scoped.switched_at,
        )
        .await?;
        let adopt = can_adopt_database(&scoped.adoptable, service.id, database);
        Ok(login.map(|login| (login, adopt)))
    }

    /// The login a deployment uses on a service: the environment's own, once
    /// the databases it opens are known to be only its own, the project's, or
    /// `None` for the administrator's, which is the service's own.
    pub(super) async fn allocate_scoped_postgres_login(
        &self,
        scope: PostgresLoginScope,
        project_id: i32,
        environment_id: i32,
        service_id: i32,
    ) -> Result<Option<ProjectPostgresLogin>, ExternalServiceError> {
        match scope {
            PostgresLoginScope::Environment => {
                self.check_environment_database_assignment(service_id, project_id, environment_id)
                    .await?;
                self.allocate_environment_postgres_login(project_id, environment_id, service_id)
                    .await
                    .map(Some)
            }
            PostgresLoginScope::Project => self
                .allocate_project_postgres_login(self.db.as_ref(), project_id, service_id)
                .await
                .map(Some),
            PostgresLoginScope::Administrator => Ok(None),
        }
    }

    /// Reserve the environment's stable login on a service. Competing
    /// deploys and retries use the credential that won the unique index.
    async fn allocate_environment_postgres_login(
        &self,
        project_id: i32,
        environment_id: i32,
        service_id: i32,
    ) -> Result<ProjectPostgresLogin, ExternalServiceError> {
        let failed = |reason: String| {
            ExternalServiceError::InternalError {
            reason: format!(
                "Could not reserve the PostgreSQL login for environment {environment_id} on service {service_id}: {reason}"
            ),
        }
        };
        let password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let password_encrypted = self
            .encryption_service
            .encrypt_string_in("environment_postgres_logins.password_encrypted", &password)
            .map_err(|error| failed(error.to_string()))?;
        logins::Entity::insert(logins::ActiveModel {
            id: Set(Uuid::new_v4()),
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            service_id: Set(service_id),
            password_encrypted: Set(password_encrypted),
        })
        .on_conflict(
            OnConflict::columns([logins::Column::EnvironmentId, logins::Column::ServiceId])
                .do_nothing()
                .to_owned(),
        )
        .do_nothing()
        .exec(self.db.as_ref())
        .await?;
        let login = logins::Entity::find()
            .filter(logins::Column::EnvironmentId.eq(environment_id))
            .filter(logins::Column::ServiceId.eq(service_id))
            .filter(logins::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| failed("the record was not found".into()))?;
        let password = self
            .encryption_service
            .decrypt_string(&login.password_encrypted)
            .map_err(|error| failed(error.to_string()))?;
        Ok(ProjectPostgresLogin {
            id: login.id,
            password,
        })
    }

    /// Every login Temps recorded for this project on this service, with
    /// those of environments deleted since. Another project's never appear.
    pub(super) async fn postgres_logins_of_project(
        &self,
        project_id: i32,
        service_id: i32,
    ) -> Result<Vec<RecordedPostgresLogin>, ExternalServiceError> {
        let projects: Vec<Uuid> = project_postgres_logins::Entity::find()
            .select_only()
            .column(project_postgres_logins::Column::Id)
            .filter(project_postgres_logins::Column::ProjectId.eq(project_id))
            .filter(project_postgres_logins::Column::ServiceId.eq(service_id))
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        let environments: Vec<(Uuid, i32)> = logins::Entity::find()
            .select_only()
            .column(logins::Column::Id)
            .column(logins::Column::EnvironmentId)
            .filter(logins::Column::ProjectId.eq(project_id))
            .filter(logins::Column::ServiceId.eq(service_id))
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        let own = projects.into_iter().map(|id| (id, None));
        let theirs = environments
            .into_iter()
            .map(|(id, environment)| (id, Some(environment)));
        Ok(own
            .chain(theirs)
            .map(|(id, environment_id)| RecordedPostgresLogin { id, environment_id })
            .collect())
    }

    /// The environment `login` belongs to, if that is another one than
    /// `environment_id` and still exists.
    async fn other_live_holder(
        &self,
        login: RecordedPostgresLogin,
        environment_id: i32,
    ) -> Result<Option<environments::Model>, ExternalServiceError> {
        let Some(holder) = login.environment_id.filter(|id| *id != environment_id) else {
            return Ok(None);
        };
        Ok(environments::Entity::find_by_id(holder)
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?)
    }

    /// Refuse to take a database from the login of another environment that
    /// still exists: its containers depend on it, and only its own next
    /// deployment knows when they are gone.
    async fn check_previous_login(
        &self,
        previous: RecordedPostgresLogin,
        service_id: i32,
        database: &str,
        (project_id, environment_id): (i32, i32),
    ) -> Result<(), ExternalServiceError> {
        match self.other_live_holder(previous, environment_id).await? {
            None => Ok(()),
            Some(holder) => Err(ExternalServiceError::InvalidDatabaseProvisioning {
                service_id,
                project_id,
                reason: format!(
                    "Database '{database}' belongs to the PostgreSQL login of environment '{}'. \
                     Turn that environment's own login off and deploy it, then deploy again, or \
                     link another database",
                    holder.name
                ),
            }),
        }
    }

    /// Refuse a switch from `previous` to `login` while another database is
    /// still going the opposite way: PostgreSQL has one of the logins in the
    /// other and never both, so the containers of the first switch would lose
    /// their database early.
    async fn check_opposite_switch(
        &self,
        service_id: i32,
        project_id: i32,
        database: &str,
        previous: Uuid,
        login: Uuid,
    ) -> Result<(), ExternalServiceError> {
        let opposite = handovers::Entity::find()
            .filter(handovers::Column::ServiceId.eq(service_id))
            .filter(handovers::Column::PreviousLogin.eq(login))
            .filter(handovers::Column::CurrentLogin.eq(previous))
            .filter(handovers::Column::DatabaseName.ne(database))
            .one(self.db.as_ref())
            .await?;
        match opposite {
            None => Ok(()),
            Some(opposite) => Err(ExternalServiceError::InvalidDatabaseProvisioning {
                service_id,
                project_id,
                reason: opposite_switch_pending(&opposite.database_name),
            }),
        }
    }

    /// Before a deployment provisions `login`, move the database to it when
    /// another login of the same project owns it. `None` is the administrator's,
    /// which can use the database as it is: only what the environment's own
    /// login owns is remembered, to take it back later. The caller holds the
    /// service's assignment lock.
    pub(super) async fn hand_over_postgres_database(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
        database: &str,
        (project_id, environment_id): (i32, i32),
        login: Option<Uuid>,
        switched_at: Option<DateTime<Utc>>,
    ) -> Result<(), ExternalServiceError> {
        if login.is_none() && switched_at.is_none() {
            return Ok(());
        }
        let siblings: Vec<_> = self
            .postgres_logins_of_project(project_id, service.id)
            .await?
            .into_iter()
            .filter(|sibling| match login {
                Some(login) => sibling.id != login,
                None => sibling.environment_id == Some(environment_id),
            })
            .collect();
        let server = if siblings.is_empty() {
            None
        } else {
            let target = self.postgres_admin_target(service, parameters).await?;
            let server: ServerPreview = self
                .read_as_postgres_admin(
                    service.id,
                    &target,
                    "postgres",
                    &server_preview_sql(&[database]),
                )
                .await?;
            Some((server, target))
        };
        let owner = server
            .as_ref()
            .and_then(|(server, _)| server.owners.get(database))
            .map(String::as_str);
        let (previous, target) = match (previous_login(owner, &siblings), &server) {
            (Some(previous), Some((_, target))) => (previous, target),
            (_, server) => {
                if let Some(login) = login {
                    let still_in = server
                        .as_ref()
                        .and_then(|(server, _)| server.members.get(database))
                        .filter(|_| owner == Some(ProjectLoginAccess::role_name(login).as_str()))
                        .map_or(&[][..], Vec::as_slice);
                    self.keep_postgres_login(
                        (service.id, environment_id, database.to_string()),
                        login,
                        &siblings,
                        still_in,
                        switched_at,
                    )
                    .await?;
                }
                return Ok(());
            }
        };
        self.check_previous_login(previous, service.id, database, (project_id, environment_id))
            .await?;
        let previous = previous.id;
        if let Some(login) = login {
            self.check_opposite_switch(service.id, project_id, database, previous, login)
                .await?;
        }
        let statements = login
            .map(|login| handover_sql(database, previous, login))
            .transpose()
            .map_err(|error| {
                ExternalServiceError::from_engine(service.id, error, handover_failed)
            })?;
        // Recorded first: a move nobody remembers would leave the previous
        // login its access for good.
        handovers::Entity::insert(handovers::ActiveModel {
            service_id: Set(service.id),
            environment_id: Set(environment_id),
            database_name: Set(database.to_string()),
            previous_login: Set(previous),
            current_login: Set(login),
            switched_at: Set(switched_at.unwrap_or(DateTime::UNIX_EPOCH)),
            recorded_at: Set(Utc::now()),
        })
        .on_conflict(
            OnConflict::columns([
                handovers::Column::ServiceId,
                handovers::Column::EnvironmentId,
                handovers::Column::DatabaseName,
            ])
            .update_columns([
                handovers::Column::PreviousLogin,
                handovers::Column::CurrentLogin,
                handovers::Column::SwitchedAt,
                handovers::Column::RecordedAt,
            ])
            .to_owned(),
        )
        .exec(self.db.as_ref())
        .await?;
        if let Some(statements) = statements {
            // The second time takes along what the running version created
            // while the first was at work.
            for _ in 0..2 {
                self.run_as_postgres_admin(service.id, target, database, &statements)
                    .await?;
            }
        }
        tracing::info!(
            service_id = service.id,
            project_id,
            environment_id,
            database,
            "Handed the PostgreSQL database over to the login of the next deployment"
        );
        Ok(())
    }

    /// `login` was given up and is used again, before that settled or because
    /// the move to the other login failed. The login it had the database from
    /// may still be in it, so that access is ended in place of its own.
    ///
    /// Without a record, no login should be in `login`. One of `still_in` that
    /// is came back with a backup from the time of a switch, and is recorded to
    /// be ended like then. That of another environment is left to its own next
    /// deployment, because its containers may need it until then.
    async fn keep_postgres_login(
        &self,
        key: (i32, i32, String),
        login: Uuid,
        siblings: &[RecordedPostgresLogin],
        still_in: &[String],
        switched_at: Option<DateTime<Utc>>,
    ) -> Result<(), ExternalServiceError> {
        let switched_at = switched_at.unwrap_or(DateTime::UNIX_EPOCH);
        let Some(given_up) = handovers::Entity::find_by_id(key.clone())
            .one(self.db.as_ref())
            .await?
        else {
            let (service_id, environment_id, database) = key;
            for sibling in siblings {
                if !still_in.contains(&ProjectLoginAccess::role_name(sibling.id))
                    || self
                        .logins_share_another_database(service_id, &database, sibling.id, login)
                        .await?
                    || self
                        .other_live_holder(*sibling, environment_id)
                        .await?
                        .is_some()
                {
                    continue;
                }
                handovers::Entity::insert(handovers::ActiveModel {
                    service_id: Set(service_id),
                    environment_id: Set(environment_id),
                    database_name: Set(database),
                    previous_login: Set(sibling.id),
                    current_login: Set(Some(login)),
                    switched_at: Set(switched_at),
                    recorded_at: Set(Utc::now()),
                })
                .exec(self.db.as_ref())
                .await?;
                break;
            }
            return Ok(());
        };
        if given_up.previous_login != login {
            return Ok(());
        }
        let former = given_up.current_login.or_else(|| {
            siblings
                .iter()
                .find(|sibling| sibling.environment_id.is_none())
                .map(|project| project.id)
        });
        match former {
            Some(former) => {
                let mut handover = given_up.into_active_model();
                handover.previous_login = Set(former);
                handover.current_login = Set(Some(login));
                handover.switched_at = Set(switched_at);
                handover.recorded_at = Set(Utc::now());
                handover.update(self.db.as_ref()).await?;
            }
            None => {
                given_up.delete(self.db.as_ref()).await?;
            }
        }
        Ok(())
    }

    /// End the access previous logins kept during a switch, for every switch
    /// whose old containers are gone. Returns how many were settled and
    /// what stopped the others.
    pub async fn settle_postgres_logins(
        &self,
    ) -> Result<(usize, Vec<PostgresLoginNotSettled>), ExternalServiceError> {
        let mut settled = 0;
        let mut failures = Vec::new();
        let mut after = (i32::MIN, i32::MIN, String::new());
        loop {
            let ready = self.settled_handovers(&after).await?;
            let last = ready.len() < SETTLE_BATCH;
            for handover in ready {
                after = handover_key(&handover);
                match self.settle_postgres_login(&handover).await {
                    Ok(()) => settled += 1,
                    Err(error) => failures.push(PostgresLoginNotSettled { handover, error }),
                }
            }
            if last {
                return Ok((settled, failures));
            }
        }
    }

    /// The next switches after `(service, environment, database)` nothing
    /// depends on.
    async fn settled_handovers(
        &self,
        (service_id, environment_id, database): &(i32, i32, String),
    ) -> Result<Vec<handovers::Model>, ExternalServiceError> {
        Ok(
            handovers::Model::find_by_statement(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                SETTLED_HANDOVERS,
                [
                    (*service_id).into(),
                    (*environment_id).into(),
                    database.clone().into(),
                    (SETTLE_BATCH as i64).into(),
                ],
            ))
            .all(self.db.as_ref())
            .await?,
        )
    }

    async fn settle_postgres_login(
        &self,
        handover: &handovers::Model,
    ) -> Result<(), ExternalServiceError> {
        let service_id = handover.service_id;
        let lock = self.postgres_database_assignment_lock(service_id).await;
        let _assignment = lock.lock().await;
        // A deployment may have switched it again while this waited.
        let current = handovers::Entity::find_by_id(handover_key(handover))
            .one(self.db.as_ref())
            .await?;
        if current.as_ref() != Some(handover) {
            return Ok(());
        }
        let service = self.get_service(service_id).await?;
        let parameters = self.parameters_of(&service)?;
        let target = self.postgres_admin_target(&service, &parameters).await?;
        let database = handover.database_name.as_str();
        let server: ServerPreview = self
            .read_as_postgres_admin(
                service_id,
                &target,
                "postgres",
                &server_preview_sql(&[database]),
            )
            .await?;
        let previous = handover.previous_login;
        let owned_by =
            |login| server.owners.get(database) == Some(&ProjectLoginAccess::role_name(login));
        // The membership covers every database, also one still handed over.
        let still_members: Vec<Uuid> = handovers::Entity::find()
            .select_only()
            .column(handovers::Column::PreviousLogin)
            .filter(handovers::Column::ServiceId.eq(service_id))
            .filter(handovers::Column::CurrentLogin.eq(previous))
            .filter(handovers::Column::DatabaseName.ne(database))
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        // Otherwise it was dropped, restored or moved since, and only the
        // membership is left.
        let logins = settling_logins(handover, server.owners.get(database).map(String::as_str));
        let statements = match logins {
            Some((from, to)) if owned_by(to) => Some(settle_sql(database, from, to)),
            None if owned_by(previous) => Some(release_sql(database, previous, &still_members)),
            Some(_) | None => None,
        }
        .transpose()
        .map_err(|error| ExternalServiceError::from_engine(service_id, error, handover_failed))?;
        if let Some(statements) = statements {
            self.run_as_postgres_admin(service_id, &target, database, &statements)
                .await?;
        }
        if let Some((from, to)) = logins {
            if !self
                .logins_share_another_database(service_id, database, from, to)
                .await?
            {
                self.run_as_postgres_admin(
                    service_id,
                    &target,
                    "postgres",
                    &end_membership_sql(from, to),
                )
                .await?;
            }
        }
        handovers::Entity::delete_many()
            .filter(handovers::Column::ServiceId.eq(service_id))
            .filter(handovers::Column::EnvironmentId.eq(handover.environment_id))
            .filter(handovers::Column::DatabaseName.eq(database))
            .filter(handovers::Column::PreviousLogin.eq(previous))
            .filter(handovers::Column::SwitchedAt.eq(handover.switched_at))
            .exec(self.db.as_ref())
            .await?;
        tracing::info!(
            service_id,
            environment_id = handover.environment_id,
            database,
            "The previous PostgreSQL login no longer reaches the database"
        );
        Ok(())
    }

    /// Whether containers may still use the login `from` on another database
    /// it handed to `to`. The membership covers them all.
    async fn logins_share_another_database(
        &self,
        service_id: i32,
        database: &str,
        from: Uuid,
        to: Uuid,
    ) -> Result<bool, ExternalServiceError> {
        Ok(handovers::Entity::find()
            .filter(handovers::Column::ServiceId.eq(service_id))
            .filter(handovers::Column::PreviousLogin.eq(from))
            .filter(handovers::Column::CurrentLogin.eq(to))
            .filter(handovers::Column::DatabaseName.ne(database))
            .one(self.db.as_ref())
            .await?
            .is_some())
    }

    /// Settle switches in the background. One small query a minute while
    /// none is pending.
    pub fn spawn_postgres_login_settlement(self: &Arc<Self>) {
        let manager = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SETTLE_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // A failure that repeats is reported once.
            let mut reported: HashSet<(i32, i32, String)> = HashSet::new();
            loop {
                tick.tick().await;
                let Some(manager) = manager.upgrade() else {
                    return;
                };
                match manager.settle_postgres_logins().await {
                    Ok((_, failures)) => {
                        let failing: HashSet<_> = failures
                            .iter()
                            .map(|failure| handover_key(&failure.handover))
                            .collect();
                        for PostgresLoginNotSettled { handover, error } in failures {
                            if !reported.contains(&handover_key(&handover)) {
                                tracing::warn!(
                                    service_id = handover.service_id,
                                    environment_id = handover.environment_id,
                                    database = handover.database_name,
                                    %error,
                                    "The previous PostgreSQL login keeps access to the database for now; retrying every minute"
                                );
                            }
                        }
                        reported = failing;
                    }
                    Err(error) => tracing::warn!(
                        %error,
                        "Could not list the PostgreSQL logins to settle; retrying in a minute"
                    ),
                }
            }
        });
    }
}

/// A switch that could not be settled yet.
#[derive(Debug)]
pub struct PostgresLoginNotSettled {
    pub handover: handovers::Model,
    pub error: ExternalServiceError,
}

fn handover_key(handover: &handovers::Model) -> (i32, i32, String) {
    (
        handover.service_id,
        handover.environment_id,
        handover.database_name.clone(),
    )
}

/// The login whose access a switch between two of them ends, and the one that
/// keeps the database; `None` for a switch to the administrator's. A move is
/// recorded before it is made: if it failed, the database still belongs to the
/// login it should have left, and the other one may still be in that from an
/// earlier switch.
fn settling_logins(handover: &handovers::Model, owner: Option<&str>) -> Option<(Uuid, Uuid)> {
    let (previous, current) = (handover.previous_login, handover.current_login?);
    if owner == Some(ProjectLoginAccess::role_name(previous).as_str()) {
        Some((current, previous))
    } else {
        Some((previous, current))
    }
}

fn handover_failed(error: String) -> ExternalServiceError {
    ExternalServiceError::InternalError {
        reason: format!("Could not hand the PostgreSQL database over: {error}"),
    }
}

#[cfg(test)]
#[path = "environment_postgres_login/tests.rs"]
mod tests;
