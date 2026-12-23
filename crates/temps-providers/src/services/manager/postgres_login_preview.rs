// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What switching a project's PostgreSQL databases to a scoped login would
//! do, before anything is switched.

use super::project_postgres_login::{can_adopt_database, project_login_applies_to_service};
use super::restored_databases::{short, LinkedDatabase};
use crate::services::*;
use futures::{stream, StreamExt};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use temps_entities::{
    project_postgres_login_settings, project_postgres_logins, project_services, projects,
};
use temps_providers_postgres::postgres::project_login::{
    project_login_read_command, reserved_database_reason, ProjectLoginAccess,
};
use temps_providers_postgres::postgres::project_login_preview::{
    database_preview_sql, server_preview_sql, DatabasePreview, ServerPreview,
};

/// The most databases one preview inspects. A project can have a preview
/// environment, and so a database, per branch.
const MAX_PREVIEWED_DATABASES: usize = 50;
/// Databases inspected at once, across the project's services.
const CONCURRENT_READS: usize = 4;
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const STANDALONE_PORT: u16 = 5432;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginPreviewOutcome {
    /// The database does not exist yet. The next deployment creates it with
    /// the login as its owner.
    New,
    /// The next deployment transfers the database.
    Ready,
    /// The database already belongs to this project's login.
    AlreadyScoped,
    /// The service cannot use scoped logins, so the administrator login
    /// stays in use.
    Unsupported,
    /// The switch would fail for the reasons given.
    Blocked,
    /// The database could not be read. Nothing is known about the switch.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseLoginPreview {
    pub service_id: i32,
    pub service_name: String,
    pub database: String,
    /// `None` when every environment of the project shares the database.
    pub environment: Option<String>,
    pub outcome: LoginPreviewOutcome,
    /// Why the outcome is what it is, when it needs saying.
    pub reasons: Vec<String>,
    /// Objects whose owner would change.
    pub objects: i64,
    /// Installed extensions the app can use but no longer update.
    pub administrator_extensions: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostgresLoginPreview {
    pub databases: Vec<DatabaseLoginPreview>,
    /// More databases than one preview inspects were left out.
    pub truncated: bool,
}

/// Where a service's administrator queries run.
#[derive(Clone)]
struct AdminTarget {
    node_id: Option<i32>,
    container: String,
    port: u16,
    user: String,
    password: String,
    /// The administrator's own database, which no project may take.
    database: String,
}

/// What the deployment knows about a project when it prepares a database.
struct ProjectLinks<'a> {
    /// Databases another project is linked to as well.
    shared: &'a BTreeSet<(i32, String)>,
    /// The settings row, while project logins are switched on.
    enabled: Option<&'a project_postgres_login_settings::Model>,
}

impl ProjectLinks<'_> {
    /// Whether the deployment may take the database over from the
    /// administrator. Switching logins on records every database linked at
    /// that moment, so until then all of them qualify; one linked later
    /// does not.
    fn may_adopt(&self, service_id: i32, database: &str) -> bool {
        self.enabled
            .is_none_or(|settings| can_adopt_database(settings, service_id, database))
    }
}

/// The outcome for a database whose owner is known, without reading it.
/// `None` means the objects inside decide.
fn outcome_from_owner(
    owner: Option<&str>,
    administrator: &str,
    project_role: Option<&str>,
    may_adopt: bool,
) -> Option<(LoginPreviewOutcome, Vec<String>)> {
    match owner {
        None => Some((LoginPreviewOutcome::New, Vec::new())),
        // The deployment looks inside a database it may adopt even when the
        // login owns it: work done as the administrator in the meantime left
        // objects to transfer.
        Some(owner) if Some(owner) == project_role => {
            (!may_adopt).then(|| (LoginPreviewOutcome::AlreadyScoped, Vec::new()))
        }
        Some(owner) if owner == administrator && may_adopt => None,
        Some(owner) if owner == administrator => Some((
            LoginPreviewOutcome::Blocked,
            vec!["The database was linked after this setting was turned on, so it stays with the administrator. Turn the setting off and on again to include it".into()],
        )),
        Some(owner) => Some((
            LoginPreviewOutcome::Blocked,
            vec![format!(
                "The database belongs to '{owner}', not to the service administrator '{administrator}'"
            )],
        )),
    }
}

/// Why the deployment stops at the running server. The service's settings
/// already said it takes project logins, so there is no falling back to the
/// administrator login here.
fn server_refusal(server: &ServerPreview) -> Option<String> {
    if !server.supports_project_logins() {
        return Some(
            "The running server is older than PostgreSQL 16, although the service is set to a \
             newer version. Upgrade it, or leave the setting off"
                .into(),
        );
    }
    (!server.managed_hba).then(|| {
        "Project logins require pg_hba.conf in the managed PostgreSQL data directory".into()
    })
}

fn outcome_from_objects(
    objects: &DatabasePreview,
    already_owned: bool,
) -> (LoginPreviewOutcome, Vec<String>) {
    if objects.blocked == 0 {
        let outcome = if already_owned && objects.transferable == 0 {
            LoginPreviewOutcome::AlreadyScoped
        } else {
            LoginPreviewOutcome::Ready
        };
        return (outcome, Vec::new());
    }
    let mut reasons: Vec<_> = objects
        .blocked_objects
        .iter()
        .map(|object| format!("An administrator must transfer or remove {object}"))
        .collect();
    let unlisted = objects.blocked - objects.blocked_objects.len() as i64;
    if unlisted > 0 {
        reasons.push(format!("{unlisted} more objects are not listed"));
    }
    (LoginPreviewOutcome::Blocked, reasons)
}

impl DatabaseLoginPreview {
    fn new(service: &external_services::Model, link: &LinkedDatabase) -> Self {
        Self {
            service_id: service.id,
            service_name: service.name.clone(),
            database: link.database.clone(),
            environment: link.environment.as_ref().map(|env| env.name.clone()),
            outcome: LoginPreviewOutcome::Unknown,
            reasons: Vec::new(),
            objects: 0,
            administrator_extensions: Vec::new(),
        }
    }

    fn with(mut self, outcome: LoginPreviewOutcome, reasons: Vec<String>) -> Self {
        self.outcome = outcome;
        self.reasons = reasons;
        self
    }
}

impl ExternalServiceManager {
    /// Inspect every PostgreSQL database linked to `project_id` and report
    /// what using a project login would change. Reads only.
    pub async fn preview_project_postgres_login(
        &self,
        project_id: i32,
    ) -> Result<PostgresLoginPreview, ExternalServiceError> {
        projects::Entity::find_by_id(project_id)
            .filter(projects::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::ProjectNotFound { id: project_id })?;
        let services: BTreeMap<i32, external_services::Model> = project_services::Entity::find()
            .filter(project_services::Column::ProjectId.eq(project_id))
            .find_also_related(external_services::Entity)
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .filter_map(|(_, service)| service)
            .filter(|service| service.service_type == "postgres")
            .map(|service| (service.id, service))
            .collect();
        if services.is_empty() {
            return Ok(PostgresLoginPreview::default());
        }
        let service_ids: Vec<_> = services.keys().copied().collect();
        let links = self.linked_databases_on_services(&service_ids).await?;
        let shared: BTreeSet<(i32, String)> = links
            .iter()
            .filter(|(_, link)| link.project_id != project_id)
            .map(|(service_id, link)| (*service_id, link.database.clone()))
            .collect();
        let roles: BTreeMap<i32, String> = project_postgres_logins::Entity::find()
            .filter(project_postgres_logins::Column::ProjectId.eq(project_id))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|login| (login.service_id, ProjectLoginAccess::role_name(login.id)))
            .collect();
        let settings = self.enabled_postgres_login_settings(project_id).await?;
        let project = ProjectLinks {
            shared: &shared,
            enabled: settings.as_ref(),
        };

        let mut own: Vec<_> = links
            .into_iter()
            .filter(|(_, link)| link.project_id == project_id)
            .collect();
        let truncated = own.len() > MAX_PREVIEWED_DATABASES;
        own.truncate(MAX_PREVIEWED_DATABASES);
        let mut by_service: BTreeMap<i32, Vec<LinkedDatabase>> = BTreeMap::new();
        for (service_id, link) in own {
            by_service.entry(service_id).or_default().push(link);
        }

        let mut databases = Vec::new();
        for (service_id, links) in by_service {
            let Some(service) = services.get(&service_id) else {
                continue;
            };
            databases.extend(
                self.preview_service_databases(
                    service,
                    links,
                    &project,
                    roles.get(&service_id).map(String::as_str),
                )
                .await?,
            );
        }
        Ok(PostgresLoginPreview {
            databases,
            truncated,
        })
    }

    async fn preview_service_databases(
        &self,
        service: &external_services::Model,
        links: Vec<LinkedDatabase>,
        project: &ProjectLinks<'_>,
        project_role: Option<&str>,
    ) -> Result<Vec<DatabaseLoginPreview>, ExternalServiceError> {
        let all = |outcome: LoginPreviewOutcome, reason: String| {
            links
                .iter()
                .map(|link| {
                    DatabaseLoginPreview::new(service, link).with(outcome, vec![reason.clone()])
                })
                .collect::<Vec<_>>()
        };
        let parameters = self.parameters_of(service)?;
        const TOO_OLD: &str =
            "Project logins require PostgreSQL 16 or newer. This service keeps using its administrator login";
        if !project_login_applies_to_service(service, &parameters) {
            return Ok(all(LoginPreviewOutcome::Unsupported, TOO_OLD.into()));
        }
        let names: Vec<_> = links.iter().map(|link| link.database.as_str()).collect();
        let read = async {
            let target = self.postgres_admin_target(service, &parameters).await?;
            let server: ServerPreview = self
                .read_as_postgres_admin(
                    service.id,
                    &target,
                    "postgres",
                    &server_preview_sql(&names),
                )
                .await?;
            let blocker = if service.topology == "cluster" {
                self.postgres_cluster_login_blocker(service.id).await?
            } else {
                None
            };
            Ok::<_, ExternalServiceError>((target, server, blocker))
        };
        let (target, server, blocker) = match read.await {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!(service_id = service.id, %error, "Could not preview PostgreSQL project logins");
                return Ok(all(LoginPreviewOutcome::Unknown, error.to_string()));
            }
        };
        if let Some(reason) = server_refusal(&server).or(blocker) {
            return Ok(all(LoginPreviewOutcome::Blocked, reason));
        }
        let (target, server) = (&target, &server);
        Ok(stream::iter(links)
            .map(|link| async move {
                let preview = DatabaseLoginPreview::new(service, &link);
                if let Some(reason) = reserved_database_reason(&link.database, &target.database) {
                    return preview.with(LoginPreviewOutcome::Blocked, vec![reason]);
                }
                if project
                    .shared
                    .contains(&(service.id, link.database.clone()))
                {
                    return preview.with(
                        LoginPreviewOutcome::Blocked,
                        vec!["The database is also linked to another project".into()],
                    );
                }
                let owner = server.owners.get(&link.database).map(String::as_str);
                if let Some((outcome, reasons)) = outcome_from_owner(
                    owner,
                    &target.user,
                    project_role,
                    project.may_adopt(service.id, &link.database),
                ) {
                    return preview.with(outcome, reasons);
                }
                if server.templates.contains(&link.database) {
                    return preview.with(
                        LoginPreviewOutcome::Blocked,
                        vec!["The database is marked as a template, which cannot change owner. Clear IS_TEMPLATE on it first".into()],
                    );
                }
                let objects: Result<DatabasePreview, _> = self
                    .read_as_postgres_admin(
                        service.id,
                        target,
                        &link.database,
                        &database_preview_sql(&target.user),
                    )
                    .await;
                match objects {
                    Ok(objects) => {
                        let already_owned = owner.is_some() && owner == project_role;
                        let (outcome, reasons) = outcome_from_objects(&objects, already_owned);
                        let mut preview = preview.with(outcome, reasons);
                        preview.objects = objects.transferable;
                        preview.administrator_extensions = objects.administrator_extensions;
                        preview
                    }
                    Err(error) => {
                        preview.with(LoginPreviewOutcome::Unknown, vec![error.to_string()])
                    }
                }
            })
            .buffered(CONCURRENT_READS)
            .collect()
            .await)
    }

    /// The container and credential for administrator queries on a service:
    /// the standalone container, or the cluster's current primary.
    async fn postgres_admin_target(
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

    async fn read_as_postgres_admin<T: serde::de::DeserializeOwned>(
        &self,
        service_id: i32,
        target: &AdminTarget,
        database: &str,
        statement: &str,
    ) -> Result<T, ExternalServiceError> {
        let failed = |reason: String| ExternalServiceError::InternalError {
            reason: format!(
                "Could not read database '{database}' of PostgreSQL service {service_id}: {reason}"
            ),
        };
        let (command, environment) = project_login_read_command(
            &target.user,
            &target.password,
            target.port,
            database,
            statement,
        );
        let run = self.exec_as_postgres(target, command, environment);
        let (exit, stdout, stderr) = tokio::time::timeout(READ_TIMEOUT, run)
            .await
            .map_err(|_| failed(format!("no answer within {}s", READ_TIMEOUT.as_secs())))??;
        if exit != 0 {
            return Err(failed(short(&stderr)));
        }
        serde_json::from_str(stdout.trim())
            .map_err(|error| failed(format!("unexpected answer: {error}")))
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

#[cfg(test)]
mod tests {
    use super::*;

    const ROLE: &str = "temps_project_00000000000000000000000000000001";

    #[test]
    fn a_missing_database_is_created_and_an_owned_one_stays() {
        assert_eq!(
            outcome_from_owner(None, "postgres", None, true),
            Some((LoginPreviewOutcome::New, Vec::new()))
        );
        assert_eq!(
            outcome_from_owner(Some(ROLE), "postgres", Some(ROLE), false),
            Some((LoginPreviewOutcome::AlreadyScoped, Vec::new()))
        );
    }

    /// Switched back to the administrator and on again: what the app created
    /// in between still changes owner.
    #[test]
    fn an_owned_database_the_deployment_looks_into_is_decided_by_its_objects() {
        assert_eq!(
            outcome_from_owner(Some(ROLE), "postgres", Some(ROLE), true),
            None
        );
        let outcome = |transferable, blocked| {
            outcome_from_objects(
                &DatabasePreview {
                    transferable,
                    blocked,
                    ..Default::default()
                },
                true,
            )
            .0
        };
        assert_eq!(outcome(0, 0), LoginPreviewOutcome::AlreadyScoped);
        assert_eq!(outcome(2, 0), LoginPreviewOutcome::Ready);
        assert_eq!(outcome(0, 1), LoginPreviewOutcome::Blocked);
    }

    #[test]
    fn the_administrators_database_is_decided_by_its_objects() {
        assert_eq!(
            outcome_from_owner(Some("postgres"), "postgres", None, true),
            None
        );
        assert_eq!(
            outcome_from_objects(
                &DatabasePreview {
                    transferable: 12,
                    ..Default::default()
                },
                false,
            ),
            (LoginPreviewOutcome::Ready, Vec::new())
        );
    }

    #[test]
    fn a_database_linked_after_the_switch_stays_with_the_administrator() {
        let settings = project_postgres_login_settings::Model {
            project_id: 7,
            enabled: true,
            legacy_databases: serde_json::json!({"10": ["shop"]}),
        };
        let shared = BTreeSet::new();
        let outcome = |enabled, database| {
            let project = ProjectLinks {
                shared: &shared,
                enabled,
            };
            outcome_from_owner(
                Some("postgres"),
                "postgres",
                None,
                project.may_adopt(10, database),
            )
        };
        assert_eq!(outcome(Some(&settings), "shop"), None);
        let (blocked, reasons) = outcome(Some(&settings), "orders").unwrap();
        assert_eq!(blocked, LoginPreviewOutcome::Blocked);
        assert!(reasons[0].contains("Turn the setting off and on again"));
        // Turning the setting on records every database linked at that point.
        assert_eq!(outcome(None, "orders"), None);
    }

    #[test]
    fn a_running_server_the_deployment_refuses_is_a_reason_to_stop() {
        let refusal = |version, managed_hba| {
            server_refusal(&ServerPreview {
                version,
                managed_hba,
                owners: Default::default(),
                templates: Vec::new(),
            })
        };
        assert_eq!(refusal(160_000, true), None);
        assert!(refusal(150_010, true).unwrap().contains("PostgreSQL 16"));
        assert!(refusal(160_000, false).unwrap().contains("pg_hba.conf"));
    }

    #[test]
    fn another_projects_login_blocks_the_switch() {
        // A project that has no login yet must not claim one it does not own.
        for own in [None, Some("temps_project_00000000000000000000000000000002")] {
            let (outcome, reasons) = outcome_from_owner(Some(ROLE), "postgres", own, true).unwrap();
            assert_eq!(outcome, LoginPreviewOutcome::Blocked);
            assert!(reasons[0].contains(ROLE));
        }
    }

    #[test]
    fn objects_temps_cannot_transfer_block_the_switch_and_are_counted() {
        let (outcome, reasons) = outcome_from_objects(
            &DatabasePreview {
                transferable: 3,
                blocked: 4,
                blocked_objects: vec!["event trigger audit".into()],
                administrator_extensions: Vec::new(),
            },
            false,
        );
        assert_eq!(outcome, LoginPreviewOutcome::Blocked);
        assert_eq!(
            reasons,
            [
                "An administrator must transfer or remove event trigger audit",
                "3 more objects are not listed"
            ]
        );
    }
}
