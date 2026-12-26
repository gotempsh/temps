// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What switching a project's PostgreSQL databases to a scoped login would
//! do, before anything is switched.

use super::environment_postgres_login::{environment_login_unsupported, opposite_switch_pending};
use super::project_postgres_login::{can_adopt_database, project_login_applies_to_service};
use super::restored_databases::LinkedDatabase;
use crate::services::*;
use futures::{stream, StreamExt};
use sea_orm::QuerySelect;
use std::collections::{BTreeMap, BTreeSet};
use temps_entities::{
    environment_postgres_login_settings, environment_postgres_logins, environments,
    postgres_login_handovers, project_postgres_logins, project_services, projects,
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

/// The logins Temps recorded for the project, and what its environments are
/// called.
#[derive(Debug, Default)]
struct RecordedLogins {
    /// For each service, the role and the environment it belongs to: `None`
    /// for the project's own.
    roles: BTreeMap<i32, Vec<(String, Option<i32>)>>,
    /// The environments that still exist.
    live: HashMap<i32, String>,
    /// Databases whose move from one of them to another did not settle yet.
    pending: Vec<PendingMove>,
}

#[derive(Debug)]
struct PendingMove {
    service_id: i32,
    database: String,
    from: String,
    to: String,
}

impl RecordedLogins {
    /// Why the deployments of some environments stop at a database that all of
    /// them use.
    fn shared_with_own_login(&self, recorded: &RecordedLinks) -> String {
        let mut names: Vec<_> = recorded
            .environments
            .keys()
            .filter_map(|id| self.live.get(id))
            .map(|name| format!("'{name}'"))
            .collect();
        names.sort();
        format!(
            "Every environment uses this database, and these have a login of their own, which \
             needs a database of its own: {}. Turn their own login off, or link a database for \
             each environment",
            names.join(", ")
        )
    }

    /// Another database still going from a login in `roles` to `owner`, which
    /// stops a deployment from moving `database` the other way.
    fn opposite_move(
        &self,
        service_id: i32,
        database: &str,
        owner: &str,
        roles: &ProjectRoles,
    ) -> Option<&str> {
        self.pending
            .iter()
            .find(|pending| {
                pending.service_id == service_id
                    && pending.database != database
                    && pending.to == owner
                    && roles.uses(&pending.from)
            })
            .map(|pending| pending.database.as_str())
    }

    /// What each login on a service is to a deployment of `environment` that
    /// uses the login of `target`: an environment, or `None` for the
    /// project's.
    fn seen_by(
        &self,
        service_id: i32,
        environment: Option<i32>,
        target: Option<i32>,
    ) -> ProjectRoles {
        let mut roles = ProjectRoles::default();
        for (role, owner) in self.roles.get(&service_id).into_iter().flatten() {
            let other = owner.filter(|id| Some(*id) != environment);
            if *owner == target {
                roles.in_use.push(role.clone());
            } else if let Some(name) = other.and_then(|id| self.live.get(&id)) {
                roles.held.insert(role.clone(), name.clone());
            } else {
                roles.movable.push(role.clone());
            }
        }
        roles
    }
}

/// The logins of the project on one service, as one deployment sees them.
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
    /// Databases that several environments of the project use by name, which
    /// the project's login allows and one of their own does not.
    between_environments: BTreeSet<(i32, String)>,
    /// The databases recorded when the project's setting was turned on, while
    /// it is on and the preview is about the project.
    project: Option<serde_json::Value>,
    /// The same for each environment of the project whose own setting is on.
    environments: BTreeMap<i32, serde_json::Value>,
}

impl RecordedLinks {
    fn is_shared(&self, service_id: i32, link: &LinkedDatabase) -> bool {
        let database = (service_id, link.database.clone());
        self.shared.contains(&database)
            || (self.has_own_login(link) && self.between_environments.contains(&database))
    }

    /// Whether an environment that uses the linked database has a login of its
    /// own. All of them use one without an environment.
    fn has_own_login(&self, link: &LinkedDatabase) -> bool {
        match &link.environment {
            Some(environment) => self.environments.contains_key(&environment.id),
            None => !self.environments.is_empty(),
        }
    }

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

/// The databases that more than one environment of `project_id` uses because
/// their names shorten to the same one.
fn between_environments(
    links: &[(i32, LinkedDatabase)],
    project_id: i32,
) -> BTreeSet<(i32, String)> {
    let mut readers: BTreeMap<(i32, String), i32> = BTreeMap::new();
    let mut shared = BTreeSet::new();
    for (service_id, link) in links {
        let Some(environment) = &link.environment else {
            continue;
        };
        if link.project_id != project_id {
            continue;
        }
        let database = (*service_id, link.database.clone());
        let first = readers.entry(database.clone()).or_insert(environment.id);
        if *first != environment.id {
            shared.insert(database);
        }
    }
    shared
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

/// What a deployment transfers from two owners, one after the other.
fn both_sources(mut first: DatabasePreview, second: DatabasePreview) -> DatabasePreview {
    first.transferable += second.transferable;
    first.blocked += second.blocked;
    first.blocked_objects.extend(second.blocked_objects);
    first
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
        let between_environments = between_environments(&links, project_id);
        let recorded = self
            .recorded_links(project_id, environment_id, shared, between_environments)
            .await?;
        let logins = self.recorded_logins(project_id).await?;

        let mut own: Vec<_> = links.into_iter().filter(|(_, link)| is_own(link)).collect();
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
                self.preview_service_databases(service, links, &recorded, &logins, environment_id)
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
        shared: BTreeSet<(i32, String)>,
        between_environments: BTreeSet<(i32, String)>,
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
                environment_postgres_login_settings::Column::EnvironmentId.in_subquery(
                    sea_orm::QuerySelect::query(
                        &mut environments::Entity::find()
                            .select_only()
                            .column(environments::Column::Id)
                            .filter(environments::Column::ProjectId.eq(project_id))
                            .filter(environments::Column::DeletedAt.is_null()),
                    )
                    .to_owned(),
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
            between_environments,
            project,
            environments,
        })
    }

    async fn recorded_logins(
        &self,
        project_id: i32,
    ) -> Result<RecordedLogins, ExternalServiceError> {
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
        let live = environments::Entity::find()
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
        let mut roles: BTreeMap<i32, Vec<_>> = BTreeMap::new();
        let mut ids = Vec::new();
        for (service_id, login, environment_id) in project.chain(environments) {
            ids.push(login);
            roles
                .entry(service_id)
                .or_default()
                .push((ProjectLoginAccess::role_name(login), environment_id));
        }
        let pending = postgres_login_handovers::Entity::find()
            .filter(postgres_login_handovers::Column::PreviousLogin.is_in(ids))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .filter_map(|handover| {
                Some(PendingMove {
                    service_id: handover.service_id,
                    database: handover.database_name,
                    from: ProjectLoginAccess::role_name(handover.previous_login),
                    to: ProjectLoginAccess::role_name(handover.current_login?),
                })
            })
            .collect();
        Ok(RecordedLogins {
            roles,
            live,
            pending,
        })
    }

    async fn preview_service_databases(
        &self,
        service: &external_services::Model,
        links: Vec<LinkedDatabase>,
        recorded: &RecordedLinks,
        logins: &RecordedLogins,
        environment_id: Option<i32>,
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
            return Ok(links
                .iter()
                .map(|link| {
                    let (outcome, reason) =
                        if environment_id.is_some() || recorded.has_own_login(link) {
                            (
                                LoginPreviewOutcome::Blocked,
                                environment_login_unsupported(service),
                            )
                        } else {
                            (LoginPreviewOutcome::Unsupported, TOO_OLD.into())
                        };
                    DatabaseLoginPreview::new(service, link).with(outcome, vec![reason])
                })
                .collect());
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
                if recorded.is_shared(service.id, &link) {
                    return preview.with(LoginPreviewOutcome::Blocked, vec![SHARED.into()]);
                }
                if link.environment.is_none() && recorded.has_own_login(&link) {
                    return preview.with(
                        LoginPreviewOutcome::Blocked,
                        vec![logins.shared_with_own_login(recorded)],
                    );
                }
                let owner = server.owners.get(&link.database).map(String::as_str);
                let linked = link.environment.as_ref().map(|environment| environment.id);
                let deployed = environment_id.or(linked);
                let own_login = environment_id.is_some() || recorded.has_own_login(&link);
                let roles = logins.seen_by(service.id, deployed, deployed.filter(|_| own_login));
                if let Some((outcome, reasons)) = outcome_from_owner(
                    owner,
                    &target.user,
                    &roles,
                    recorded.may_adopt(service.id, &link),
                ) {
                    return preview.with(outcome, reasons);
                }
                if let Some(other) = owner.and_then(|owner| {
                    logins.opposite_move(service.id, &link.database, owner, &roles)
                }) {
                    return preview.with(
                        LoginPreviewOutcome::Blocked,
                        vec![opposite_switch_pending(other)],
                    );
                }
                let already_owned = owner.is_some_and(|owner| roles.uses(owner));
                // Whose objects change hands: those of the login the database
                // moves from, and the administrator's where the deployment may
                // take them over.
                let mut sources: Vec<&str> = owner.filter(|_| !already_owned).into_iter().collect();
                if sources.is_empty()
                    || (sources != [target.user.as_str()] && recorded.may_adopt(service.id, &link))
                {
                    sources.push(&target.user);
                }
                if server.templates.contains(&link.database) {
                    return preview.with(
                        LoginPreviewOutcome::Blocked,
                        vec!["The database is marked as a template, which cannot change owner. Clear IS_TEMPLATE on it first".into()],
                    );
                }
                let mut objects = Ok(DatabasePreview::default());
                for (index, source) in sources.into_iter().enumerate() {
                    let read: Result<DatabasePreview, _> = self
                        .read_as_postgres_admin(
                            service.id,
                            target,
                            &link.database,
                            &database_preview_sql(source),
                        )
                        .await;
                    objects = match (objects, read) {
                        // The extensions depend on who owns the database.
                        (Ok(_), Ok(read)) if index == 0 => Ok(read),
                        (Ok(first), Ok(read)) => Ok(both_sources(first, read)),
                        (Err(error), _) | (_, Err(error)) => Err(error),
                    };
                    if objects.is_err() {
                        break;
                    }
                }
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

    /// Environment 20 has its own login, 21 went back to the project's and 22
    /// was deleted.
    #[test]
    fn each_environment_sees_the_logins_as_its_deployment_does() {
        let logins = RecordedLogins {
            roles: BTreeMap::from([(
                4,
                vec![
                    ("project".into(), None),
                    ("own".into(), Some(20)),
                    ("given-up".into(), Some(21)),
                    ("deleted".into(), Some(22)),
                ],
            )]),
            live: HashMap::from([(20, "production".into()), (21, "preview".into())]),
            pending: Vec::new(),
        };
        for (environment, target, in_use, movable, held) in [
            (
                Some(20),
                Some(20),
                vec!["own"],
                vec!["project", "deleted"],
                vec!["given-up"],
            ),
            (
                Some(21),
                None,
                vec!["project"],
                vec!["given-up", "deleted"],
                vec!["own"],
            ),
            (
                None,
                None,
                vec!["project"],
                vec!["deleted"],
                vec!["given-up", "own"],
            ),
        ] {
            let roles = logins.seen_by(4, environment, target);
            assert_eq!(roles.in_use, in_use, "{environment:?}");
            assert_eq!(roles.movable, movable, "{environment:?}");
            assert_eq!(
                roles.held.keys().collect::<Vec<_>>(),
                held,
                "{environment:?}"
            );
        }
        assert!(logins.seen_by(5, Some(20), Some(20)).in_use.is_empty());
    }

    fn link(environment: Option<i32>, database: &str) -> LinkedDatabase {
        LinkedDatabase {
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
        }
    }

    /// An environment turned its own login on before the project's link became
    /// one database for all of them.
    #[test]
    fn a_database_of_all_environments_names_those_with_their_own_login() {
        let recorded = |environments: &[i32]| RecordedLinks {
            shared: BTreeSet::new(),
            between_environments: BTreeSet::new(),
            project: None,
            environments: environments
                .iter()
                .map(|id| (*id, serde_json::json!({})))
                .collect(),
        };
        let link = |environment| link(environment, "shop");
        assert!(!recorded(&[]).has_own_login(&link(None)));
        assert!(recorded(&[20]).has_own_login(&link(None)));
        assert!(recorded(&[20]).has_own_login(&link(Some(20))));
        assert!(!recorded(&[20]).has_own_login(&link(Some(21))));
        let logins = RecordedLogins {
            roles: BTreeMap::new(),
            live: HashMap::from([(20, "production".into()), (21, "preview".into())]),
            pending: Vec::new(),
        };
        let reason = logins.shared_with_own_login(&recorded(&[20]));
        assert!(
            reason.contains("'production'")
                && !reason.contains("'preview'")
                && !reason.contains("  "),
            "{reason}"
        );
    }

    /// Two long environment names shorten to one database: the project's login
    /// opens it for both, and the deployment refuses one of their own.
    #[test]
    fn environments_share_a_database_only_through_the_projects_login() {
        let mut elsewhere = link(Some(30), "shop");
        elsewhere.project_id = 8;
        let links = [
            (4, link(Some(20), "shop")),
            (4, link(Some(21), "shop")),
            (5, link(Some(20), "shop")),
            (4, link(Some(20), "own")),
            (5, elsewhere),
        ];
        let recorded = |own_login: &[i32]| RecordedLinks {
            shared: BTreeSet::new(),
            between_environments: between_environments(&links, 7),
            project: None,
            environments: own_login
                .iter()
                .map(|id| (*id, serde_json::json!({})))
                .collect(),
        };
        assert!(recorded(&[20]).is_shared(4, &links[0].1));
        assert!(!recorded(&[20]).is_shared(4, &links[1].1));
        assert!(!recorded(&[20]).is_shared(5, &links[2].1));
        assert!(!recorded(&[20]).is_shared(4, &links[3].1));
        assert!(!recorded(&[]).is_shared(4, &links[0].1));
    }

    /// `shop` still goes from the environment's login to the project's, so the
    /// deployment refuses to move `shop_two` the other way.
    #[test]
    fn a_database_going_the_other_way_blocks_the_switch() {
        let logins = RecordedLogins {
            pending: vec![PendingMove {
                service_id: 4,
                database: "shop".into(),
                from: "own".into(),
                to: "project".into(),
            }],
            ..Default::default()
        };
        let own = roles(&["own"], &["project"]);
        let opposite =
            |service, database, owner, roles| logins.opposite_move(service, database, owner, roles);
        assert_eq!(opposite(4, "shop_two", "project", &own), Some("shop"));
        assert_eq!(opposite(4, "shop", "project", &own), None);
        assert_eq!(opposite(5, "shop_two", "project", &own), None);
        assert_eq!(opposite(4, "shop_two", "postgres", &own), None);
        let project = roles(&["project"], &["own"]);
        assert_eq!(opposite(4, "shop_two", "own", &project), None);
    }

    /// The deployment takes over what the previous login owns and then what
    /// the administrator owns: one object it cannot transfer stops it.
    #[test]
    fn objects_of_both_owners_decide() {
        let objects = |transferable, blocked: &[&str]| DatabasePreview {
            transferable,
            blocked: blocked.len() as i64,
            blocked_objects: blocked.iter().map(|name| name.to_string()).collect(),
            administrator_extensions: Vec::new(),
        };
        let both = both_sources(objects(2, &[]), objects(3, &["operator public.+"]));
        assert_eq!(both, objects(5, &["operator public.+"]));
        let (outcome, reasons) = outcome_from_objects(&both, false);
        assert_eq!(outcome, LoginPreviewOutcome::Blocked);
        assert!(reasons[0].contains("operator"), "{reasons:?}");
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
        let recorded = |project: Option<serde_json::Value>| RecordedLinks {
            shared: BTreeSet::new(),
            between_environments: BTreeSet::new(),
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
                members: Default::default(),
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
