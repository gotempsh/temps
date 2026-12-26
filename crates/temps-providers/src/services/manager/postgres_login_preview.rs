// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What switching a project's PostgreSQL databases to a scoped login would
//! do, before anything is switched.

use super::environment_postgres_login::environment_login_unsupported;
use super::project_postgres_login::{can_adopt_database, project_login_applies_to_service};
use super::restored_databases::LinkedDatabase;
use crate::services::*;
use futures::{stream, StreamExt};
use sea_orm::QuerySelect;
use std::collections::{BTreeMap, BTreeSet};
use temps_entities::{
    environment_postgres_login_settings, environment_postgres_logins, environments,
    project_postgres_logins, project_services, projects,
};
use temps_providers_postgres::postgres::project_login::{
    reserved_database_reason, ProjectLoginAccess,
};
use temps_providers_postgres::postgres::project_login_preview::{
    database_preview_sql, server_preview_sql, DatabasePreview, ServerPreview,
};

/// The most databases one preview inspects. A project can have a preview
/// environment, and so a database, per branch.
const MAX_PREVIEWED_DATABASES: usize = 50;
/// Databases inspected at once, across the project's services.
const CONCURRENT_READS: usize = 4;
const SHARED: &str = "The database is also linked to another project or environment";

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

/// The roles Temps recorded for the project on one service.
#[derive(Debug, Default)]
struct ProjectRoles {
    /// Owning a database with one of these needs no change.
    in_use: Vec<String>,
    /// A database of one of these is handed over like the administrator's.
    movable: Vec<String>,
    /// The logins of other environments that still exist, with the
    /// environment's name. The deployment does not take their databases.
    held: BTreeMap<String, String>,
}

impl ProjectRoles {
    fn uses(&self, owner: &str) -> bool {
        self.in_use.iter().any(|role| role == owner)
    }
}

/// What the deployment knows about the previewed databases.
struct RecordedLinks {
    /// Databases with readers outside the previewed scope.
    shared: BTreeSet<(i32, String)>,
    /// The databases recorded when the project's setting was turned on, while
    /// it is on and the preview is about the project.
    project: Option<serde_json::Value>,
    /// The same for each environment whose own setting is on.
    environments: BTreeMap<i32, serde_json::Value>,
}

impl RecordedLinks {
    /// Whether the deployment may take the database over from the
    /// administrator. Turning a setting on records every database linked at
    /// that moment, so until then all of them qualify; one linked later does
    /// not.
    fn may_adopt(&self, service_id: i32, link: &LinkedDatabase) -> bool {
        link.environment
            .as_ref()
            .and_then(|environment| self.environments.get(&environment.id))
            .or(self.project.as_ref())
            .is_none_or(|recorded| can_adopt_database(recorded, service_id, &link.database))
    }
}

/// The outcome for a database whose owner is known, without reading it.
/// `None` means the objects inside decide.
fn outcome_from_owner(
    owner: Option<&str>,
    administrator: &str,
    roles: &ProjectRoles,
    may_adopt: bool,
) -> Option<(LoginPreviewOutcome, Vec<String>)> {
    if let Some(environment) = owner.and_then(|owner| roles.held.get(owner)) {
        return Some((
            LoginPreviewOutcome::Blocked,
            vec![format!(
                "The database belongs to the login of environment '{environment}'. Turn that \
                 environment's own login off and deploy it first"
            )],
        ));
    }
    match owner {
        None => Some((LoginPreviewOutcome::New, Vec::new())),
        // The deployment looks inside a database it may adopt even when the
        // login owns it: work done as the administrator in the meantime left
        // objects to transfer.
        Some(owner) if roles.uses(owner) => {
            (!may_adopt).then(|| (LoginPreviewOutcome::AlreadyScoped, Vec::new()))
        }
        Some(owner) if roles.movable.iter().any(|role| role == owner) => None,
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
        self.preview_postgres_login(project_id, None).await
    }

    /// The same for `environment_id` using a login of its own.
    pub async fn preview_environment_postgres_login(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<PostgresLoginPreview, ExternalServiceError> {
        environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::EnvironmentNotFound {
                environment_id,
                project_id,
            })?;
        self.preview_postgres_login(project_id, Some(environment_id))
            .await
    }

    async fn preview_postgres_login(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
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
        // The databases this preview is about, and those with other readers.
        let is_own = |link: &LinkedDatabase| {
            link.project_id == project_id
                && environment_id.is_none_or(|id| {
                    link.environment
                        .as_ref()
                        .is_none_or(|environment| environment.id == id)
                })
        };
        let shared: BTreeSet<(i32, String)> = links
            .iter()
            .filter(|(_, link)| {
                !is_own(link) || (environment_id.is_some() && link.environment.is_none())
            })
            .map(|(service_id, link)| (*service_id, link.database.clone()))
            .collect();
        let recorded = self
            .recorded_links(project_id, environment_id, &links, shared)
            .await?;
        let roles = self.recorded_roles(project_id, environment_id).await?;

        let mut own: Vec<_> = links.into_iter().filter(|(_, link)| is_own(link)).collect();
        let truncated = own.len() > MAX_PREVIEWED_DATABASES;
        own.truncate(MAX_PREVIEWED_DATABASES);
        let mut by_service: BTreeMap<i32, Vec<LinkedDatabase>> = BTreeMap::new();
        for (service_id, link) in own {
            by_service.entry(service_id).or_default().push(link);
        }

        let no_roles = ProjectRoles::default();
        let mut databases = Vec::new();
        for (service_id, links) in by_service {
            let Some(service) = services.get(&service_id) else {
                continue;
            };
            databases.extend(
                self.preview_service_databases(
                    service,
                    links,
                    &recorded,
                    roles.get(&service_id).unwrap_or(&no_roles),
                    environment_id.is_some(),
                )
                .await?,
            );
        }
        Ok(PostgresLoginPreview {
            databases,
            truncated,
        })
    }

    async fn recorded_links(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        links: &[(i32, LinkedDatabase)],
        shared: BTreeSet<(i32, String)>,
    ) -> Result<RecordedLinks, ExternalServiceError> {
        let project = match environment_id {
            // Turning an environment's own setting on makes a new record.
            Some(_) => None,
            None => self
                .enabled_postgres_login_settings(project_id)
                .await?
                .map(|settings| settings.legacy_databases),
        };
        let environments = environment_postgres_login_settings::Entity::find()
            .filter(
                environment_postgres_login_settings::Column::EnvironmentId.is_in(
                    links
                        .iter()
                        .filter(|(_, link)| link.project_id == project_id)
                        .filter_map(|(_, link)| link.environment.as_ref())
                        .map(|environment| environment.id),
                ),
            )
            .filter(environment_postgres_login_settings::Column::Enabled.eq(true))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|settings| (settings.environment_id, settings.legacy_databases))
            .collect();
        Ok(RecordedLinks {
            shared,
            project,
            environments,
        })
    }

    async fn recorded_roles(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> Result<BTreeMap<i32, ProjectRoles>, ExternalServiceError> {
        let project = project_postgres_logins::Entity::find()
            .filter(project_postgres_logins::Column::ProjectId.eq(project_id))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|login| (login.service_id, login.id, None));
        let environments = environment_postgres_logins::Entity::find()
            .filter(environment_postgres_logins::Column::ProjectId.eq(project_id))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|login| (login.service_id, login.id, Some(login.environment_id)));
        let live: HashMap<i32, String> = environments::Entity::find()
            .select_only()
            .column(environments::Column::Id)
            .column(environments::Column::Name)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .into_tuple::<(i32, String)>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .collect();
        let mut roles: BTreeMap<i32, ProjectRoles> = BTreeMap::new();
        for (service_id, login, login_environment) in project.chain(environments) {
            let roles = roles.entry(service_id).or_default();
            let role = ProjectLoginAccess::role_name(login);
            if environment_id.is_none() || login_environment == environment_id {
                roles.in_use.push(role);
            } else if let Some(name) = login_environment.and_then(|id| live.get(&id)) {
                roles.held.insert(role, name.clone());
            } else {
                roles.movable.push(role);
            }
        }
        Ok(roles)
    }

    async fn preview_service_databases(
        &self,
        service: &external_services::Model,
        links: Vec<LinkedDatabase>,
        recorded: &RecordedLinks,
        roles: &ProjectRoles,
        for_environment: bool,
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
            if for_environment {
                let reason = environment_login_unsupported(service);
                return Ok(all(LoginPreviewOutcome::Blocked, reason));
            }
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
                if recorded
                    .shared
                    .contains(&(service.id, link.database.clone()))
                {
                    return preview.with(LoginPreviewOutcome::Blocked, vec![SHARED.into()]);
                }
                let owner = server.owners.get(&link.database).map(String::as_str);
                if let Some((outcome, reasons)) = outcome_from_owner(
                    owner,
                    &target.user,
                    roles,
                    recorded.may_adopt(service.id, &link),
                ) {
                    return preview.with(outcome, reasons);
                }
                let already_owned = owner.is_some_and(|owner| roles.uses(owner));
                // Whose objects change hands: the administrator's, or those of
                // the login the database moves from.
                let from = owner.filter(|_| !already_owned).unwrap_or(&target.user);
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
                        &database_preview_sql(from),
                    )
                    .await;
                match objects {
                    Ok(objects) => {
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
}

#[cfg(test)]
mod tests {
    use super::super::restored_databases::LinkedEnvironment;
    use super::*;

    const ROLE: &str = "temps_project_00000000000000000000000000000001";

    fn roles(in_use: &[&str], movable: &[&str]) -> ProjectRoles {
        let owned = |roles: &[&str]| roles.iter().map(|role| role.to_string()).collect();
        ProjectRoles {
            in_use: owned(in_use),
            movable: owned(movable),
            held: BTreeMap::new(),
        }
    }

    #[test]
    fn a_database_of_another_live_environment_blocks_the_switch() {
        let mut roles = roles(&[], &[]);
        roles.held.insert(ROLE.into(), "production".into());
        for may_adopt in [false, true] {
            let (outcome, reasons) =
                outcome_from_owner(Some(ROLE), "postgres", &roles, may_adopt).unwrap();
            assert_eq!(outcome, LoginPreviewOutcome::Blocked);
            assert!(reasons[0].contains("'production'"), "{reasons:?}");
        }
    }

    #[test]
    fn a_missing_database_is_created_and_an_owned_one_stays() {
        assert_eq!(
            outcome_from_owner(None, "postgres", &roles(&[], &[]), true),
            Some((LoginPreviewOutcome::New, Vec::new()))
        );
        assert_eq!(
            outcome_from_owner(Some(ROLE), "postgres", &roles(&[ROLE], &[]), false),
            Some((LoginPreviewOutcome::AlreadyScoped, Vec::new()))
        );
    }

    /// Switched back to the administrator and on again: what the app created
    /// in between still changes owner.
    #[test]
    fn an_owned_database_the_deployment_looks_into_is_decided_by_its_objects() {
        assert_eq!(
            outcome_from_owner(Some(ROLE), "postgres", &roles(&[ROLE], &[]), true),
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
    fn a_database_that_can_move_is_decided_by_its_objects() {
        for owner in ["postgres", ROLE] {
            assert_eq!(
                outcome_from_owner(Some(owner), "postgres", &roles(&[], &[ROLE]), true),
                None
            );
        }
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
        let link = |environment: Option<i32>, database: &str| LinkedDatabase {
            project_id: 7,
            project_name: "Shop".into(),
            project_slug: "shop".into(),
            environment: environment.map(|id| LinkedEnvironment {
                id,
                name: "production".into(),
                slug: "production".into(),
            }),
            mode: Default::default(),
            database: database.into(),
            scope: database.into(),
        };
        let recorded = |project: Option<serde_json::Value>| RecordedLinks {
            shared: BTreeSet::new(),
            project,
            environments: BTreeMap::from([(3, serde_json::json!({"10": ["shop_production"]}))]),
        };
        // Turning the setting on records every database linked at that point.
        assert!(recorded(None).may_adopt(10, &link(Some(4), "orders")));

        let on = recorded(Some(serde_json::json!({"10": ["shop_staging"]})));
        assert!(on.may_adopt(10, &link(Some(4), "shop_staging")));
        assert!(!on.may_adopt(10, &link(Some(4), "orders")));
        assert!(!on.may_adopt(10, &link(None, "orders")));
        // An environment with a login of its own goes by its own record.
        assert!(on.may_adopt(10, &link(Some(3), "shop_production")));
        assert!(!on.may_adopt(10, &link(Some(3), "shop_staging")));

        let (outcome, reasons) =
            outcome_from_owner(Some("postgres"), "postgres", &roles(&[], &[]), false).unwrap();
        assert_eq!(outcome, LoginPreviewOutcome::Blocked);
        assert!(reasons[0].contains("Turn the setting off and on again"));
        // Another login of the project hands its database over either way.
        assert_eq!(
            outcome_from_owner(Some(ROLE), "postgres", &roles(&[], &[ROLE]), false),
            None
        );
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
        const OTHER: &str = "temps_project_00000000000000000000000000000002";
        for own in [roles(&[], &[]), roles(&[OTHER], &[OTHER])] {
            let (outcome, reasons) =
                outcome_from_owner(Some(ROLE), "postgres", &own, true).unwrap();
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
