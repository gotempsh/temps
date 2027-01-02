// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::types::{Notification, NotificationSeverity, NotificationSource};
use chrono::Utc;
use sea_orm::sea_query::{Expr, LockType};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DbErr, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use temps_entities::{
    environments, notification_providers, notification_route_projects,
    notification_route_providers, notification_routes, projects,
};
use utoipa::ToSchema;

/// A project a route forwards, optionally narrowed to one of its environments.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, ToSchema,
)]
pub struct NotificationRouteProject {
    pub project_id: i32,
    /// `None` (or absent) forwards every environment of the project.
    #[serde(default)]
    pub environment_id: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NotificationRoute {
    pub id: i32,
    pub name: String,
    pub enabled: bool,
    pub min_severity: String,
    pub max_severity: String,
    pub provider_ids: Vec<i32>,
    /// Projects the route forwards. Empty with `project_filter` false: every
    /// project, and notifications that belong to no project.
    pub projects: Vec<NotificationRouteProject>,
    /// Whether the route forwards only `projects`. Still true when every one
    /// of them was deleted: the route then forwards nothing.
    pub project_filter: bool,
    /// Kinds of notification the route forwards; empty means every kind.
    pub sources: Vec<NotificationSource>,
    /// The route also forwards projects the caller cannot access: some left
    /// out of `projects`, or every project (no project filter) while the
    /// caller's access is limited to some. The caller cannot save or delete
    /// the route: only someone who can access every project it forwards can.
    pub has_hidden_projects: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Which notifications the route created with a new provider forwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatchAllScope {
    /// Every notification: the provider's creator may act on every project.
    Global,
    /// Only these projects' notifications, each whole; none, or more than a
    /// route may name, creates no route.
    Projects(Vec<i32>),
    /// The creator may access `count` projects, more than a route may name:
    /// no route is created, and the projects are not listed.
    TooManyProjects { count: usize },
}

/// What a route forwarded when a caller's access to it was checked: whether it
/// had a project filter, and its projects. A filtered route whose projects
/// were all deleted forwards nothing and an unfiltered one forwards every
/// project, yet both list none, so the filter is part of what is compared
/// again under the route's lock.
///
/// The projects are those of every row stored for the route, including a row
/// no read shows because its environment is deleted: that environment comes
/// back under the same id when it is created again, and the row forwards
/// again. A caller who could change the route without access to that project
/// would choose where its notifications go once it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedRouteProjects {
    project_filter: bool,
    project_ids: Vec<i32>,
}

impl AuthorizedRouteProjects {
    pub fn new(project_filter: bool, mut project_ids: Vec<i32>) -> Self {
        project_ids.sort_unstable();
        project_ids.dedup();
        Self {
            project_filter,
            project_ids,
        }
    }

    /// The projects the route forwarded, sorted, each once.
    pub fn project_ids(&self) -> &[i32] {
        &self.project_ids
    }
}

/// A route a change to a provider acts on (one delivering to it, or the route
/// it was created with), with the projects it forwards: those of every stored
/// row, as [`AuthorizedRouteProjects`] holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRouteScope {
    pub route_id: i32,
    /// False: the route forwards every project's notifications.
    pub project_filter: bool,
    pub project_ids: Vec<i32>,
}

/// SQL conditions on `notification_route_projects` keeping only rows that
/// still match something: a project not deleted, and no environment or one
/// not deleted. Every read of the rows a route shows and matches applies
/// both, so a count and the rows it counts agree. A deleted project is never
/// restored, but a deleted environment is (under the same id, when one of the
/// same name is created again), so what decides who may change a route reads
/// the rows of live projects whatever their environment
/// ([`NotificationRoutingService::load_stored_project_ids`]).
const LIVE_ROUTE_PROJECT: &str = "notification_route_projects.project_id IN \
     (SELECT id FROM projects WHERE is_deleted = false)";
const LIVE_ROUTE_ENVIRONMENT: &str = "(notification_route_projects.environment_id IS NULL \
     OR notification_route_projects.environment_id IN \
     (SELECT id FROM environments WHERE deleted_at IS NULL))";

/// Which projects the caller of a route read may see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteVisibility {
    /// Every project.
    All,
    /// Only these projects. A route forwarding none of them (and at least
    /// one project) is not shown; one forwarding some of them is shown
    /// without the others, marked [`NotificationRoute::has_hidden_projects`].
    Only(HashSet<i32>),
}

/// Which routes a list reads and counts, decided in the query. It selects
/// routes only: which projects of them are shown is decided by the
/// [`RouteVisibility`] given to [`ReadRoutePage::show`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteListFilter {
    /// Every route.
    All,
    /// Routes forwarding one of these projects, or no project.
    Only(Vec<i32>),
    /// Routes forwarding a project that is not one of these, or no project.
    Hiding(Vec<i32>),
}

impl RouteListFilter {
    /// The condition a `notification_route_projects` row meets when the list
    /// shows it; `None` when every row is shown. The ids are bound as one
    /// array, so their number is not limited by the bind parameters.
    fn shown_project(&self) -> Option<sea_orm::sea_query::SimpleExpr> {
        match self {
            Self::All => None,
            Self::Only(project_ids) => Some(Expr::cust_with_values(
                "notification_route_projects.project_id = ANY($1)",
                [project_ids.clone()],
            )),
            Self::Hiding(project_ids) => Some(Expr::cust_with_values(
                "notification_route_projects.project_id <> ALL($1)",
                [project_ids.clone()],
            )),
        }
    }
}

impl From<&RouteVisibility> for RouteListFilter {
    fn from(visibility: &RouteVisibility) -> Self {
        match visibility {
            RouteVisibility::All => Self::All,
            RouteVisibility::Only(visible) => Self::Only(visible.iter().copied().collect()),
        }
    }
}

/// Routes as stored, before they are cut to what the caller may see. The
/// contents are reachable only through `show`, which takes that decision;
/// [`Self::project_ids`] names the projects it has to be made for, so access
/// is checked for the routes read and no others.
#[derive(Debug)]
struct ReadRoutes {
    routes: Vec<notification_routes::Model>,
    provider_ids: HashMap<i32, Vec<i32>>,
    projects: HashMap<i32, Vec<NotificationRouteProject>>,
    /// The projects of every stored row, per route: those of `projects` and
    /// those of rows whose environment is deleted for now.
    stored_project_ids: HashMap<i32, Vec<i32>>,
}

impl ReadRoutes {
    fn project_ids(&self) -> Vec<i32> {
        let mut project_ids: Vec<i32> = self
            .stored_project_ids
            .values()
            .flatten()
            .copied()
            .collect();
        project_ids.sort_unstable();
        project_ids.dedup();
        project_ids
    }

    fn show(mut self, visibility: &RouteVisibility) -> Vec<NotificationRoute> {
        self.routes
            .into_iter()
            .filter_map(|route| {
                NotificationRoutingService::map_route(
                    route,
                    &mut self.provider_ids,
                    &mut self.projects,
                    &mut self.stored_project_ids,
                    visibility,
                )
            })
            .collect()
    }
}

/// One page of routes read, not yet cut to what the caller may see.
#[derive(Debug)]
pub struct ReadRoutePage {
    routes: ReadRoutes,
    total: u64,
    page: u64,
    page_size: u64,
}

impl ReadRoutePage {
    /// The projects the routes of this page forward.
    pub fn project_ids(&self) -> Vec<i32> {
        self.routes.project_ids()
    }

    /// The page as `visibility` shows it: a route forwarding only projects
    /// it does not show is left out.
    pub fn show(self, visibility: &RouteVisibility) -> NotificationRoutePage {
        NotificationRoutePage {
            items: self.routes.show(visibility),
            total: self.total,
            page: self.page,
            page_size: self.page_size,
        }
    }
}

/// One route read, not yet cut to what the caller may see.
#[derive(Debug)]
pub struct ReadRoute {
    route_id: i32,
    project_filter: bool,
    routes: ReadRoutes,
}

impl ReadRoute {
    /// The projects the route forwards, and would forward again once a
    /// deleted environment of one is restored.
    pub fn project_ids(&self) -> Vec<i32> {
        self.routes.project_ids()
    }

    /// Whether the route forwards only its projects; false: every project.
    pub fn project_filter(&self) -> bool {
        self.project_filter
    }

    /// What the route forwards, for checking a caller's access to all of it
    /// and comparing again under the route's lock.
    pub fn authorized(&self) -> AuthorizedRouteProjects {
        AuthorizedRouteProjects::new(self.project_filter, self.project_ids())
    }

    /// The route as `visibility` shows it; not found when it forwards only
    /// projects the caller cannot see.
    pub fn show(
        self,
        visibility: &RouteVisibility,
    ) -> Result<NotificationRoute, NotificationRouteError> {
        self.routes
            .show(visibility)
            .pop()
            .ok_or(NotificationRouteError::RouteNotFound {
                route_id: self.route_id,
            })
    }
}

impl RouteVisibility {
    fn sees(&self, project_id: i32) -> bool {
        match self {
            Self::All => true,
            Self::Only(visible) => visible.contains(&project_id),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CreateNotificationRoute {
    pub name: String,
    pub enabled: bool,
    pub min_severity: String,
    pub max_severity: String,
    pub provider_ids: Vec<i32>,
    /// Empty: no project filter.
    pub projects: Vec<NotificationRouteProject>,
    /// `NotificationSource` names; empty: every source.
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateNotificationRoute {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub min_severity: Option<String>,
    pub max_severity: Option<String>,
    pub provider_ids: Option<Vec<i32>>,
    /// Replacement project filter; an empty list removes it.
    pub projects: Option<Vec<NotificationRouteProject>>,
    /// Replacement source filter; an empty list removes it.
    pub sources: Option<Vec<String>>,
    /// The route's `updated_at` as the caller read it. The update is refused
    /// ([`NotificationRouteError::RouteChanged`]) when the route was saved
    /// since, so a list built from an older read never puts back a project
    /// or a source someone else removed meanwhile.
    pub expected_updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A requested project filter: the rows to store, and the environment rows
/// a whole-project row makes redundant, which are validated but not stored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct NormalizedProjects {
    kept: Vec<NotificationRouteProject>,
    redundant: Vec<NotificationRouteProject>,
}

impl NormalizedProjects {
    fn requested(&self) -> Vec<NotificationRouteProject> {
        self.kept.iter().chain(&self.redundant).copied().collect()
    }
}

/// One dimension of a [`RouteQuery`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope<T> {
    /// Unknown: matches whatever a route filters on it, as long as the filter
    /// could match something.
    Any,
    /// The notification's own value; `None` when it has none.
    Exactly(Option<T>),
}

/// The sources of one notification, as a bit per [`NotificationSource`], so a
/// combined notification matches a route that accepts any of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SourceSet(u8);

impl SourceSet {
    fn of(sources: impl IntoIterator<Item = NotificationSource>) -> Self {
        Self(
            sources
                .into_iter()
                .fold(0, |bits, source| bits | Self::bit(source)),
        )
    }

    fn bit(source: NotificationSource) -> u8 {
        NotificationSource::ALL
            .iter()
            .position(|candidate| *candidate == source)
            .map_or(0, |index| 1 << index)
    }

    fn contains(self, source: NotificationSource) -> bool {
        self.0 & Self::bit(source) != 0
    }
}

/// What routes are matched against, besides the severity: a notification's
/// project, environment and source, or the part of them a form already knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteQuery {
    project: Scope<i32>,
    environment: Scope<i32>,
    source: Scope<SourceSet>,
}

impl RouteQuery {
    /// Routes that could receive some notification of the severity, whatever
    /// its project or source.
    pub fn any() -> Self {
        Self {
            project: Scope::Any,
            environment: Scope::Any,
            source: Scope::Any,
        }
    }

    /// Exactly this notification: one without a project skips routes filtered
    /// by project, and one without a source skips routes filtered by source.
    /// A notification with several sources reaches a route accepting any.
    pub fn for_notification(notification: &Notification) -> Self {
        let sources = notification.sources();
        Self {
            project: Scope::Exactly(notification.project_id),
            environment: Scope::Exactly(notification.environment_id),
            source: Scope::Exactly((!sources.is_empty()).then(|| SourceSet::of(sources))),
        }
    }

    /// Exactly what a notification about `scope` carries, as
    /// [`Self::for_notification`] reads it from the notification itself.
    pub fn exactly(scope: &temps_core::notifications::NotificationScope) -> Self {
        Self {
            project: Scope::Exactly(scope.project_id),
            environment: Scope::Exactly(scope.environment_id),
            source: Scope::Exactly(scope.source.map(|source| SourceSet::of([source]))),
        }
    }

    /// What a form knows before anything is sent. `project_id` is always
    /// known: `None` is a notification that carries no project, which skips
    /// routes filtered by project as in [`Self::for_notification`]. The
    /// environment and source may depend on the event, so `None` there is
    /// unknown and matches any filter on that dimension.
    pub fn partial(
        project_id: Option<i32>,
        environment_id: Option<i32>,
        source: Option<NotificationSource>,
    ) -> Self {
        Self {
            project: Scope::Exactly(project_id),
            environment: environment_id
                .map_or(Scope::Any, |environment| Scope::Exactly(Some(environment))),
            source: source.map_or(Scope::Any, |source| {
                Scope::Exactly(Some(SourceSet::of([source])))
            }),
        }
    }

    /// The notification is known to carry no environment, as a metric alert
    /// from a rule created in the console: routes narrowed to an environment
    /// do not receive it.
    pub fn without_environment(self) -> Self {
        Self {
            environment: Scope::Exactly(None),
            ..self
        }
    }

    fn matches_sources(&self, sources: Option<&[String]>) -> bool {
        let Some(sources) = sources else {
            return true;
        };
        match self.source {
            // Only a source this binary knows can ever be sent, so a filter
            // naming none of them matches nothing, as delivery finds.
            Scope::Any => sources
                .iter()
                .any(|stored| NotificationSource::parse(stored).is_some()),
            Scope::Exactly(None) => false,
            Scope::Exactly(Some(accepted)) => sources
                .iter()
                .filter_map(|stored| NotificationSource::parse(stored))
                .any(|stored| accepted.contains(stored)),
        }
    }

    /// [`Self::matches_projects`] through the projects `visibility` shows: a
    /// route that also forwards hidden projects still matches a visible one,
    /// and one matching only through hidden projects does not match.
    fn matches_visible_projects(
        &self,
        project_filter: bool,
        mut projects: Vec<NotificationRouteProject>,
        visibility: &RouteVisibility,
    ) -> bool {
        projects.retain(|row| visibility.sees(row.project_id));
        self.matches_projects(project_filter, &projects)
    }

    fn matches_projects(
        &self,
        project_filter: bool,
        projects: &[NotificationRouteProject],
    ) -> bool {
        if !project_filter {
            return true;
        }
        let environment_matches =
            |row: &NotificationRouteProject| match (row.environment_id, self.environment) {
                (None, _) | (Some(_), Scope::Any) => true,
                (Some(_), Scope::Exactly(None)) => false,
                (Some(route_environment), Scope::Exactly(Some(environment))) => {
                    route_environment == environment
                }
            };
        match self.project {
            Scope::Any => projects.iter().any(environment_matches),
            Scope::Exactly(None) => false,
            Scope::Exactly(Some(project_id)) => projects
                .iter()
                .any(|row| row.project_id == project_id && environment_matches(row)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NotificationRoutePage {
    pub items: Vec<NotificationRoute>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

/// Which enabled routes and enabled providers a notification of one severity
/// would reach.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NotificationRouteCoverage {
    pub severity: String,
    /// Enabled routes whose severity range contains `severity`.
    pub route_ids: Vec<i32>,
    /// Enabled providers assigned to those routes.
    pub provider_ids: Vec<i32>,
    /// Whether any notification provider exists at all, enabled or not.
    pub any_provider_configured: bool,
}

/// Outcome of sending a test notification to one provider of a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RouteTestDeliveryStatus {
    Sent,
    Failed,
    /// The provider is disabled, so real notifications skip it too.
    SkippedDisabled,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RouteTestDelivery {
    pub provider_id: i32,
    pub provider_name: String,
    pub provider_type: String,
    pub status: RouteTestDeliveryStatus,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NotificationRouteTestResult {
    pub route_id: i32,
    pub route_name: String,
    /// A disabled route is still tested, but real notifications skip it.
    pub route_enabled: bool,
    /// Severity of the sample notification: the lowest one the route matches.
    pub severity: String,
    pub deliveries: Vec<RouteTestDelivery>,
}

#[derive(Debug, thiserror::Error)]
pub enum NotificationRouteError {
    #[error("Notification route name must not be empty")]
    InvalidName,
    #[error("Notification route name is {length} characters; the maximum is {max}")]
    NameTooLong { length: usize, max: usize },
    #[error(
        "Minimum severity '{value}' is invalid; expected one of: debug, info, warning, error, critical, emergency"
    )]
    InvalidMinimumSeverity { value: String },
    #[error(
        "Maximum severity '{value}' is invalid; expected one of: debug, info, warning, error, critical, emergency"
    )]
    InvalidMaximumSeverity { value: String },
    #[error("Minimum severity '{min}' must not be higher than maximum severity '{max}'")]
    InvalidSeverityRange { min: String, max: String },
    #[error("A notification route must contain at least one provider")]
    NoProviders,
    #[error("Notification provider {provider_id} assigned to the route was not found")]
    ProviderNotFound { provider_id: i32 },
    #[error(
        "Notification source '{value}' is invalid; expected one of: uptime, http_check, cron_monitor, error_tracking, metric_alert, deployment, platform"
    )]
    InvalidSource { value: String },
    #[error("Project {project_id} assigned to the route was not found")]
    ProjectNotFound { project_id: i32 },
    #[error("Environment {environment_id} was not found in project {project_id}")]
    EnvironmentNotFound {
        project_id: i32,
        environment_id: i32,
    },
    #[error("Environment {environment_id} was given without the project it belongs to")]
    EnvironmentWithoutProject { environment_id: i32 },
    #[error(
        "Environment {environment_id} was given for a notification marked as having no environment"
    )]
    EnvironmentAndNoEnvironment { environment_id: i32 },
    #[error("A notification route lists {count} projects; the maximum is {max}")]
    TooManyProjects { count: usize, max: usize },
    #[error(
        "Severity '{value}' is invalid; expected one of: debug, info, warning, error, critical, emergency"
    )]
    InvalidSeverity { value: String },
    #[error("Notification route {route_id} was not found")]
    RouteNotFound { route_id: i32 },
    #[error(
        "Notification route {route_id} forwards other projects than when this request was authorized; reload the route and try again"
    )]
    ProjectsChanged { route_id: i32 },
    #[error(
        "Notification route {route_id} was changed after it was loaded; reload the route and apply your changes again"
    )]
    RouteChanged { route_id: i32 },
    #[error("A notification route named '{name}' already exists")]
    DuplicateName { name: String },
    #[error("Failed to {operation} notification route {route_id:?}: {source}")]
    Database {
        route_id: Option<i32>,
        operation: &'static str,
        #[source]
        source: DbErr,
    },
    #[error(
        "Failed to {operation} catch-all notification route for provider {provider_id}: {source}"
    )]
    CatchAllRouteDatabase {
        provider_id: i32,
        operation: &'static str,
        #[source]
        source: DbErr,
    },
}

#[derive(Clone)]
pub struct NotificationRoutingService {
    db: Arc<DatabaseConnection>,
}

impl NotificationRoutingService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    pub(crate) fn catch_all_route_name(provider_id: i32, provider_name: &str) -> String {
        // Provider names aren't length-validated on creation (unlike route
        // names — see `normalize_name`/`MAX_NAME_LENGTH`), so truncate the
        // embedded name defensively to keep the generated route name within
        // the same display bound rather than letting an unusually long
        // provider name make the routes list unreadable.
        let suffix = format!(" (provider {provider_id})");
        let budget = Self::MAX_NAME_LENGTH
            .saturating_sub("All notifications - ".len())
            .saturating_sub(suffix.len());
        let truncated_name: String = if provider_name.chars().count() > budget {
            provider_name
                .chars()
                .take(budget.saturating_sub(1))
                .collect::<String>()
                + "…"
        } else {
            provider_name.to_string()
        };
        format!("All notifications - {truncated_name}{suffix}")
    }

    /// Creates the route a new provider starts with, forwarding what `scope`
    /// allows. Returns whether one was created: none for a scope of no
    /// projects, which would forward nothing, and none for more projects
    /// than a route may name ([`Self::MAX_PROJECTS`]), which no save through
    /// the API could have produced.
    pub(crate) async fn create_catch_all_route_for_provider<C>(
        db: &C,
        provider_id: i32,
        provider_name: &str,
        scope: &CatchAllScope,
    ) -> Result<bool, NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        let projects: Vec<NotificationRouteProject> = match scope {
            CatchAllScope::Global => Vec::new(),
            CatchAllScope::TooManyProjects { .. } => return Ok(false),
            CatchAllScope::Projects(project_ids) if project_ids.is_empty() => return Ok(false),
            CatchAllScope::Projects(project_ids) => {
                let mut project_ids = project_ids.clone();
                project_ids.sort_unstable();
                project_ids.dedup();
                if project_ids.len() > Self::MAX_PROJECTS {
                    return Ok(false);
                }
                project_ids
                    .into_iter()
                    .map(|project_id| NotificationRouteProject {
                        project_id,
                        environment_id: None,
                    })
                    .collect()
            }
        };
        let (enabled, filtered_enabled) = Self::stored_enabled(true, !projects.is_empty());
        let now = Utc::now();
        let route = notification_routes::ActiveModel {
            name: Set(Self::catch_all_route_name(provider_id, provider_name)),
            enabled: Set(enabled),
            filtered_enabled: Set(filtered_enabled),
            project_filter: Set(!projects.is_empty()),
            min_severity: Set(NotificationSeverity::Debug.as_str().to_string()),
            max_severity: Set(NotificationSeverity::Emergency.as_str().to_string()),
            catch_all_provider_id: Set(Some(provider_id)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .map_err(|source| NotificationRouteError::CatchAllRouteDatabase {
            provider_id,
            operation: "create",
            source,
        })?;

        notification_route_providers::ActiveModel {
            route_id: Set(route.id),
            provider_id: Set(provider_id),
            created_at: Set(now),
        }
        .insert(db)
        .await
        .map_err(|source| NotificationRouteError::CatchAllRouteDatabase {
            provider_id,
            operation: "assign provider to",
            source,
        })?;
        if !projects.is_empty() {
            Self::replace_projects(db, route.id, &projects).await?;
        }

        Ok(true)
    }

    /// Keeps route names (and the provider-name-derived catch-all names) to
    /// a sane display length. Postgres itself has no practical limit on an
    /// unbounded `VARCHAR`, but an unbounded name would render badly in the
    /// routes list and in the unique-name error message.
    const MAX_NAME_LENGTH: usize = 255;

    fn normalize_name(name: String) -> Result<String, NotificationRouteError> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(NotificationRouteError::InvalidName);
        }
        if name.chars().count() > Self::MAX_NAME_LENGTH {
            return Err(NotificationRouteError::NameTooLong {
                length: name.chars().count(),
                max: Self::MAX_NAME_LENGTH,
            });
        }
        Ok(name)
    }

    fn normalize_min_severity(value: String) -> Result<String, NotificationRouteError> {
        NotificationSeverity::from_str(value.trim())
            .map(|severity| severity.as_str().to_string())
            .ok_or(NotificationRouteError::InvalidMinimumSeverity { value })
    }

    /// Parses a source query value (e.g. `?source=uptime`).
    pub fn parse_source(value: &str) -> Result<NotificationSource, NotificationRouteError> {
        NotificationSource::parse(value).ok_or_else(|| NotificationRouteError::InvalidSource {
            value: value.to_string(),
        })
    }

    /// Parses a severity query value (e.g. `?severity=warning`).
    pub fn parse_severity(value: &str) -> Result<NotificationSeverity, NotificationRouteError> {
        NotificationSeverity::from_str(value.trim()).ok_or_else(|| {
            NotificationRouteError::InvalidSeverity {
                value: value.to_string(),
            }
        })
    }

    fn normalize_max_severity(value: String) -> Result<String, NotificationRouteError> {
        NotificationSeverity::from_str(value.trim())
            .map(|severity| severity.as_str().to_string())
            .ok_or(NotificationRouteError::InvalidMaximumSeverity { value })
    }

    fn validate_severity_range(
        min_severity: &str,
        max_severity: &str,
    ) -> Result<(), NotificationRouteError> {
        let minimum = NotificationSeverity::from_str(min_severity).ok_or_else(|| {
            NotificationRouteError::InvalidMinimumSeverity {
                value: min_severity.to_string(),
            }
        })?;
        let maximum = NotificationSeverity::from_str(max_severity).ok_or_else(|| {
            NotificationRouteError::InvalidMaximumSeverity {
                value: max_severity.to_string(),
            }
        })?;
        if minimum > maximum {
            return Err(NotificationRouteError::InvalidSeverityRange {
                min: min_severity.to_string(),
                max: max_severity.to_string(),
            });
        }
        Ok(())
    }

    fn normalize_provider_ids(
        mut provider_ids: Vec<i32>,
    ) -> Result<Vec<i32>, NotificationRouteError> {
        provider_ids.sort_unstable();
        provider_ids.dedup();
        if provider_ids.is_empty() {
            return Err(NotificationRouteError::NoProviders);
        }
        Ok(provider_ids)
    }

    /// Bounds the rows one route can hold, and so the work of matching it.
    pub(crate) const MAX_PROJECTS: usize = 100;

    /// Parses source names; `None` (stored as NULL) when there are none, so
    /// an empty filter cannot be stored as a route that matches nothing.
    fn normalize_sources(
        sources: Vec<String>,
    ) -> Result<Option<Vec<String>>, NotificationRouteError> {
        let mut parsed = sources
            .into_iter()
            .map(|value| {
                NotificationSource::parse(&value)
                    .ok_or(NotificationRouteError::InvalidSource { value })
            })
            .collect::<Result<Vec<_>, _>>()?;
        parsed.sort_unstable();
        parsed.dedup();
        Ok((!parsed.is_empty()).then(|| {
            parsed
                .into_iter()
                .map(|source| source.as_str().to_string())
                .collect()
        }))
    }

    /// Parses stored source names, skipping any this binary does not know.
    fn stored_sources(sources: Option<&Vec<String>>) -> Vec<NotificationSource> {
        sources
            .map(|sources| {
                sources
                    .iter()
                    .filter_map(|value| NotificationSource::parse(value))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether a stored route is enabled: `enabled` for a route without
    /// filters, `filtered_enabled` for one with them (the schema keeps
    /// `enabled` false on those, whichever binary writes it).
    fn route_enabled(route: &notification_routes::Model) -> bool {
        route.enabled || route.filtered_enabled
    }

    /// The `(enabled, filtered_enabled)` columns to store for a route. A
    /// filtered route keeps `enabled` false, so a binary that predates the
    /// filters, which reads only `enabled` and would ignore them, never
    /// sends other projects' or kinds' notifications through it after a
    /// binary-only rollback.
    fn stored_enabled(enabled: bool, filtered: bool) -> (bool, bool) {
        if filtered {
            (false, enabled)
        } else {
            (enabled, false)
        }
    }

    /// Routes enabled in either column.
    fn enabled_condition() -> sea_orm::Condition {
        sea_orm::Condition::any()
            .add(notification_routes::Column::Enabled.eq(true))
            .add(notification_routes::Column::FilteredEnabled.eq(true))
    }

    /// Sorts and deduplicates, and sets apart the environment rows of a
    /// project the route already forwards whole: they are not stored, but
    /// they are still validated, so a foreign environment is refused rather
    /// than silently dropped.
    fn normalize_projects(
        mut projects: Vec<NotificationRouteProject>,
    ) -> Result<NormalizedProjects, NotificationRouteError> {
        projects.sort_unstable();
        projects.dedup();
        let whole: HashSet<i32> = projects
            .iter()
            .filter(|row| row.environment_id.is_none())
            .map(|row| row.project_id)
            .collect();
        let (kept, redundant): (Vec<_>, Vec<_>) = projects
            .into_iter()
            .partition(|row| row.environment_id.is_none() || !whole.contains(&row.project_id));
        if kept.len() > Self::MAX_PROJECTS {
            return Err(NotificationRouteError::TooManyProjects {
                count: kept.len(),
                max: Self::MAX_PROJECTS,
            });
        }
        Ok(NormalizedProjects { kept, redundant })
    }

    async fn validate_projects<C>(
        db: &C,
        rows: &[NotificationRouteProject],
        route_id: Option<i32>,
    ) -> Result<(), NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        if rows.is_empty() {
            return Ok(());
        }
        let project_ids: HashSet<i32> = rows.iter().map(|row| row.project_id).collect();
        let found: HashSet<i32> = projects::Entity::find()
            .filter(projects::Column::Id.is_in(project_ids.iter().copied()))
            .filter(projects::Column::IsDeleted.eq(false))
            .all(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id,
                operation: "validate projects for",
                source,
            })?
            .into_iter()
            .map(|project| project.id)
            .collect();
        if let Some(row) = rows.iter().find(|row| !found.contains(&row.project_id)) {
            return Err(NotificationRouteError::ProjectNotFound {
                project_id: row.project_id,
            });
        }
        let environment_ids: Vec<i32> = rows.iter().filter_map(|row| row.environment_id).collect();
        if environment_ids.is_empty() {
            return Ok(());
        }
        let environment_projects: HashMap<i32, i32> = environments::Entity::find()
            .filter(environments::Column::Id.is_in(environment_ids))
            .filter(environments::Column::DeletedAt.is_null())
            .all(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id,
                operation: "validate environments for",
                source,
            })?
            .into_iter()
            .map(|environment| (environment.id, environment.project_id))
            .collect();
        for row in rows {
            if let Some(environment_id) = row.environment_id {
                if environment_projects.get(&environment_id) != Some(&row.project_id) {
                    return Err(NotificationRouteError::EnvironmentNotFound {
                        project_id: row.project_id,
                        environment_id,
                    });
                }
            }
        }
        Ok(())
    }

    async fn load_projects<C>(
        db: &C,
        route_ids: &[i32],
        route_id: Option<i32>,
    ) -> Result<HashMap<i32, Vec<NotificationRouteProject>>, NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        if route_ids.is_empty() {
            return Ok(HashMap::new());
        }
        // Rows of a soft-deleted project or environment match nothing and could not be saved back.
        let rows = notification_route_projects::Entity::find()
            .filter(notification_route_projects::Column::RouteId.is_in(route_ids.iter().copied()))
            .filter(Expr::cust(LIVE_ROUTE_PROJECT))
            .filter(Expr::cust(LIVE_ROUTE_ENVIRONMENT))
            .all(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id,
                operation: "load project filter of",
                source,
            })?;
        let mut by_route = HashMap::<i32, Vec<NotificationRouteProject>>::new();
        for row in rows {
            by_route
                .entry(row.route_id)
                .or_default()
                .push(NotificationRouteProject {
                    project_id: row.project_id,
                    environment_id: row.environment_id,
                });
        }
        for projects in by_route.values_mut() {
            projects.sort_unstable();
        }
        Ok(by_route)
    }

    /// The projects of every row stored for the routes, each once and in id
    /// order: the ones [`Self::load_projects`] reads, and the ones it leaves
    /// out because their environment is deleted. Such a row forwards again
    /// once the environment is restored, so every check of who may change a
    /// route or its destinations is made on these.
    async fn load_stored_project_ids<C>(
        db: &C,
        route_ids: &[i32],
        route_id: Option<i32>,
    ) -> Result<HashMap<i32, Vec<i32>>, NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        if route_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(i32, i32)> = notification_route_projects::Entity::find()
            .select_only()
            .column(notification_route_projects::Column::RouteId)
            .column(notification_route_projects::Column::ProjectId)
            .distinct()
            .filter(notification_route_projects::Column::RouteId.is_in(route_ids.iter().copied()))
            .filter(Expr::cust(LIVE_ROUTE_PROJECT))
            .order_by_asc(notification_route_projects::Column::RouteId)
            .order_by_asc(notification_route_projects::Column::ProjectId)
            .into_tuple()
            .all(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id,
                operation: "load the stored projects of",
                source,
            })?;
        let mut by_route = HashMap::<i32, Vec<i32>>::new();
        for (route, project_id) in rows {
            by_route.entry(route).or_default().push(project_id);
        }
        Ok(by_route)
    }

    /// Deletes the rows of `route_id` no read shows: those of a deleted
    /// project or environment. Done when a save replaces the route's
    /// destinations, which the caller chose for the projects the route
    /// showed them: an environment restored later is then not forwarded to a
    /// destination nobody chose for it.
    async fn retire_unshown_projects<C>(db: &C, route_id: i32) -> Result<(), NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        notification_route_projects::Entity::delete_many()
            .filter(notification_route_projects::Column::RouteId.eq(route_id))
            .filter(Expr::cust(format!(
                "NOT ({LIVE_ROUTE_PROJECT} AND {LIVE_ROUTE_ENVIRONMENT})"
            )))
            .exec(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "retire the deleted environments of",
                source,
            })?;
        Ok(())
    }

    async fn replace_projects<C>(
        db: &C,
        route_id: i32,
        rows: &[NotificationRouteProject],
    ) -> Result<(), NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        notification_route_projects::Entity::delete_many()
            .filter(notification_route_projects::Column::RouteId.eq(route_id))
            .exec(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "replace project filter of",
                source,
            })?;
        if rows.is_empty() {
            return Ok(());
        }
        let now = Utc::now();
        notification_route_projects::Entity::insert_many(rows.iter().map(|row| {
            notification_route_projects::ActiveModel {
                route_id: Set(route_id),
                project_id: Set(row.project_id),
                environment_id: Set(row.environment_id),
                created_at: Set(now),
                ..Default::default()
            }
        }))
        .exec(db)
        .await
        .map_err(|source| NotificationRouteError::Database {
            route_id: Some(route_id),
            operation: "save project filter of",
            source,
        })?;
        Ok(())
    }

    /// Locks the ones of `provider_ids` that exist against a change or a
    /// delete, and returns them.
    ///
    /// Every write that touches both kinds of row locks providers before
    /// routes, each in id order. A provider save locks the provider, then the
    /// routes using it; a route save that locked its route first would hold
    /// what the provider save waits for while waiting for the provider.
    async fn lock_providers<C>(
        db: &C,
        provider_ids: &[i32],
        route_id: Option<i32>,
    ) -> Result<HashSet<i32>, NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        Ok(notification_providers::Entity::find()
            .filter(notification_providers::Column::Id.is_in(provider_ids.iter().copied()))
            .order_by_asc(notification_providers::Column::Id)
            .lock(LockType::KeyShare)
            .all(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id,
                operation: "validate providers for",
                source,
            })?
            .into_iter()
            .map(|provider| provider.id)
            .collect())
    }

    fn require_providers(
        provider_ids: &[i32],
        found: &HashSet<i32>,
    ) -> Result<(), NotificationRouteError> {
        match provider_ids
            .iter()
            .find(|provider_id| !found.contains(provider_id))
        {
            Some(provider_id) => Err(NotificationRouteError::ProviderNotFound {
                provider_id: *provider_id,
            }),
            None => Ok(()),
        }
    }

    async fn load_provider_ids<C>(
        db: &C,
        route_ids: &[i32],
        route_id: Option<i32>,
    ) -> Result<HashMap<i32, Vec<i32>>, NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        if route_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let assignments = notification_route_providers::Entity::find()
            .filter(notification_route_providers::Column::RouteId.is_in(route_ids.iter().copied()))
            .order_by_asc(notification_route_providers::Column::ProviderId)
            .all(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id,
                operation: "load provider assignments for",
                source,
            })?;
        let mut by_route = HashMap::<i32, Vec<i32>>::new();
        for assignment in assignments {
            by_route
                .entry(assignment.route_id)
                .or_default()
                .push(assignment.provider_id);
        }
        Ok(by_route)
    }

    /// The route as `visibility` shows it, or `None` when it forwards only
    /// projects the caller cannot see. `stored_project_ids` decides that, and
    /// `has_hidden_projects`: a row whose environment is deleted for now is
    /// in no list of `projects`, but a caller without access to its project
    /// cannot save the route, and is told so.
    fn map_route(
        route: notification_routes::Model,
        provider_ids: &mut HashMap<i32, Vec<i32>>,
        projects: &mut HashMap<i32, Vec<NotificationRouteProject>>,
        stored_project_ids: &mut HashMap<i32, Vec<i32>>,
        visibility: &RouteVisibility,
    ) -> Option<NotificationRoute> {
        let stored = stored_project_ids.remove(&route.id).unwrap_or_default();
        let mut visible = projects.remove(&route.id).unwrap_or_default();
        visible.retain(|row| visibility.sees(row.project_id));
        let hidden = stored
            .iter()
            .any(|project_id| !visibility.sees(*project_id));
        if hidden && !stored.iter().any(|project_id| visibility.sees(*project_id)) {
            return None;
        }
        // Without a project filter the route forwards every project, some of
        // which a caller shown only some projects cannot access.
        let every_project_hidden =
            !route.project_filter && matches!(visibility, RouteVisibility::Only(_));
        Some(NotificationRoute {
            id: route.id,
            sources: Self::stored_sources(route.sources.as_ref()),
            projects: visible,
            has_hidden_projects: hidden || every_project_hidden,
            project_filter: route.project_filter,
            enabled: Self::route_enabled(&route),
            name: route.name,
            min_severity: route.min_severity,
            max_severity: route.max_severity,
            provider_ids: provider_ids.remove(&route.id).unwrap_or_default(),
            created_at: route.created_at,
            updated_at: route.updated_at,
        })
    }

    /// Every route, for a caller who may see every project.
    pub async fn list(
        &self,
        page: u64,
        page_size: u64,
    ) -> Result<NotificationRoutePage, NotificationRouteError> {
        self.list_visible(page, page_size, &RouteVisibility::All)
            .await
    }

    /// Up to `limit` projects some route forwards, in id order, starting
    /// after `after`. For a project access checker that cannot name the
    /// projects a user must not see, so each one is asked about in batches.
    pub async fn referenced_project_ids_after(
        &self,
        after: Option<i32>,
        limit: u64,
    ) -> Result<Vec<i32>, NotificationRouteError> {
        let mut query = notification_route_projects::Entity::find()
            .select_only()
            .column(notification_route_projects::Column::ProjectId)
            .distinct()
            .order_by_asc(notification_route_projects::Column::ProjectId)
            .limit(limit);
        if let Some(after) = after {
            query = query.filter(notification_route_projects::Column::ProjectId.gt(after));
        }
        query
            .into_tuple::<i32>()
            .all(self.db.as_ref())
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "list the projects forwarded by",
                source,
            })
    }

    /// Up to `limit` projects not deleted, in id order, starting after
    /// `after`; only the ones of `only` when given. For deciding in batches
    /// which projects a caller confined to some may access, without loading
    /// every project of the instance.
    pub async fn live_project_ids_after(
        &self,
        after: Option<i32>,
        only: Option<&[i32]>,
        limit: u64,
    ) -> Result<Vec<i32>, NotificationRouteError> {
        let mut query = projects::Entity::find()
            .select_only()
            .column(projects::Column::Id)
            .filter(projects::Column::IsDeleted.eq(false))
            .order_by_asc(projects::Column::Id)
            .limit(limit);
        if let Some(after) = after {
            query = query.filter(projects::Column::Id.gt(after));
        }
        if let Some(only) = only {
            query = query.filter(Expr::cust_with_values(
                "projects.id = ANY($1)",
                [only.to_vec()],
            ));
        }
        query
            .into_tuple::<i32>()
            .all(self.db.as_ref())
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "list the projects for",
                source,
            })
    }

    /// The routes a change to `provider_id` acts on, with the projects each
    /// forwards: whose notifications it redirects, silences or, for the route
    /// the provider was created with, renames or deletes.
    pub async fn routes_using_provider(
        &self,
        provider_id: i32,
    ) -> Result<Vec<ProviderRouteScope>, NotificationRouteError> {
        let snapshot = self.read_snapshot(None).await?;
        let scopes = Self::provider_route_scopes(&snapshot, provider_id, false).await?;
        snapshot
            .commit()
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "finish loading the routes of a provider for",
                source,
            })?;
        Ok(scopes)
    }

    /// [`Self::routes_using_provider`] inside the transaction that changes the
    /// provider, locking the routes so they forward the projects returned
    /// until it ends. The caller must hold the provider's row lock: assigning
    /// a route to the provider needs that row, so no route can start using it
    /// in the meantime either.
    pub(crate) async fn lock_routes_using_provider<C>(
        db: &C,
        provider_id: i32,
    ) -> Result<Vec<ProviderRouteScope>, NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        Self::provider_route_scopes(db, provider_id, true).await
    }

    async fn provider_route_scopes<C>(
        db: &C,
        provider_id: i32,
        lock: bool,
    ) -> Result<Vec<ProviderRouteScope>, NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        let assigned: Vec<i32> = notification_route_providers::Entity::find()
            .filter(notification_route_providers::Column::ProviderId.eq(provider_id))
            .all(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "load the routes of a provider for",
                source,
            })?
            .into_iter()
            .map(|assignment| assignment.route_id)
            .collect();
        // The route the provider was created with is renamed and deleted with
        // it, even when it delivers somewhere else by now.
        let mut query = notification_routes::Entity::find()
            .filter(
                sea_orm::Condition::any()
                    .add(notification_routes::Column::CatchAllProviderId.eq(provider_id))
                    .add(notification_routes::Column::Id.is_in(assigned)),
            )
            .order_by_asc(notification_routes::Column::Id);
        if lock {
            query = query.lock_exclusive();
        }
        let routes = query
            .all(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "load the routes of a provider for",
                source,
            })?;
        // Read after the locks: a route save waited for has committed by now.
        let route_ids: Vec<i32> = routes.iter().map(|route| route.id).collect();
        let mut projects = Self::load_stored_project_ids(db, &route_ids, None).await?;
        Ok(routes
            .into_iter()
            .map(|route| ProviderRouteScope {
                route_id: route.id,
                project_filter: route.project_filter,
                project_ids: projects.remove(&route.id).unwrap_or_default(),
            })
            .collect())
    }

    /// One read-only snapshot, so a route, its destinations and its projects
    /// are read as one save left them: a save committed between the reads
    /// can never pair one route's destinations with another state's projects.
    async fn read_snapshot(
        &self,
        route_id: Option<i32>,
    ) -> Result<sea_orm::DatabaseTransaction, NotificationRouteError> {
        self.db
            .begin_with_config(
                Some(sea_orm::IsolationLevel::RepeatableRead),
                Some(sea_orm::AccessMode::ReadOnly),
            )
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id,
                operation: "begin reading",
                source,
            })
    }

    /// The routes `visibility` shows: a route forwarding only projects the
    /// caller cannot see is left out (and not counted), and the others show
    /// only the projects the caller can see.
    pub async fn list_visible(
        &self,
        page: u64,
        page_size: u64,
        visibility: &RouteVisibility,
    ) -> Result<NotificationRoutePage, NotificationRouteError> {
        Ok(self
            .read_page(page, page_size, &visibility.into())
            .await?
            .show(visibility))
    }

    /// One page of the routes `filter` selects, for a caller whose access to
    /// the projects of that page is decided next. The transaction has ended
    /// when this returns, so that decision holds no database connection.
    pub async fn read_page(
        &self,
        page: u64,
        page_size: u64,
        filter: &RouteListFilter,
    ) -> Result<ReadRoutePage, NotificationRouteError> {
        let page = temps_core::pagination::clamp_page(Some(page));
        let page_size = page_size.clamp(1, 100);
        let snapshot = self.read_snapshot(None).await?;
        let mut query =
            notification_routes::Entity::find().order_by_asc(notification_routes::Column::Name);
        if let Some(shown_project) = filter.shown_project() {
            // Shown: no project filter, a filter whose projects were all
            // deleted (it forwards nothing), or at least one visible project.
            // The rows counted are the stored ones `map_route` decides on,
            // a deleted environment's included, so the count and the page
            // agree.
            let with_projects = sea_orm::sea_query::Query::select()
                .column(notification_route_projects::Column::RouteId)
                .from(notification_route_projects::Entity)
                .and_where(Expr::cust(LIVE_ROUTE_PROJECT))
                .to_owned();
            let with_visible_projects = sea_orm::sea_query::Query::select()
                .column(notification_route_projects::Column::RouteId)
                .from(notification_route_projects::Entity)
                .and_where(Expr::cust(LIVE_ROUTE_PROJECT))
                .and_where(shown_project)
                .to_owned();
            query = query.filter(
                sea_orm::Condition::any()
                    .add(notification_routes::Column::ProjectFilter.eq(false))
                    .add(notification_routes::Column::Id.not_in_subquery(with_projects))
                    .add(notification_routes::Column::Id.in_subquery(with_visible_projects)),
            );
        }
        let paginator = query.paginate(&snapshot, page_size);
        let total =
            paginator
                .num_items()
                .await
                .map_err(|source| NotificationRouteError::Database {
                    route_id: None,
                    operation: "count",
                    source,
                })?;
        let routes = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "list",
                source,
            })?;
        let route_ids: Vec<i32> = routes.iter().map(|route| route.id).collect();
        let provider_ids = Self::load_provider_ids(&snapshot, &route_ids, None).await?;
        let projects = Self::load_projects(&snapshot, &route_ids, None).await?;
        let stored_project_ids = Self::load_stored_project_ids(&snapshot, &route_ids, None).await?;
        snapshot
            .commit()
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "finish listing",
                source,
            })?;
        Ok(ReadRoutePage {
            routes: ReadRoutes {
                routes,
                provider_ids,
                projects,
                stored_project_ids,
            },
            total,
            page,
            page_size,
        })
    }

    /// The route, for a caller who may see every project.
    pub async fn get(&self, route_id: i32) -> Result<NotificationRoute, NotificationRouteError> {
        self.get_visible(route_id, &RouteVisibility::All).await
    }

    /// The route as `visibility` shows it; not found when it forwards only
    /// projects the caller cannot see.
    pub async fn get_visible(
        &self,
        route_id: i32,
        visibility: &RouteVisibility,
    ) -> Result<NotificationRoute, NotificationRouteError> {
        self.read_route(route_id).await?.show(visibility)
    }

    /// The route, for a caller whose access to its projects is decided next;
    /// see [`Self::read_page`].
    pub async fn read_route(&self, route_id: i32) -> Result<ReadRoute, NotificationRouteError> {
        let snapshot = self.read_snapshot(Some(route_id)).await?;
        let route = notification_routes::Entity::find_by_id(route_id)
            .one(&snapshot)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "load",
                source,
            })?
            .ok_or(NotificationRouteError::RouteNotFound { route_id })?;
        let provider_ids = Self::load_provider_ids(&snapshot, &[route_id], Some(route_id)).await?;
        let projects = Self::load_projects(&snapshot, &[route_id], Some(route_id)).await?;
        let stored_project_ids =
            Self::load_stored_project_ids(&snapshot, &[route_id], Some(route_id)).await?;
        snapshot
            .commit()
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "finish loading",
                source,
            })?;
        Ok(ReadRoute {
            route_id,
            project_filter: route.project_filter,
            routes: ReadRoutes {
                routes: vec![route],
                provider_ids,
                projects,
                stored_project_ids,
            },
        })
    }

    pub async fn create(
        &self,
        input: CreateNotificationRoute,
    ) -> Result<NotificationRoute, NotificationRouteError> {
        let name = Self::normalize_name(input.name)?;
        let min_severity = Self::normalize_min_severity(input.min_severity)?;
        let max_severity = Self::normalize_max_severity(input.max_severity)?;
        Self::validate_severity_range(&min_severity, &max_severity)?;
        let provider_ids = Self::normalize_provider_ids(input.provider_ids)?;
        let normalized_projects = Self::normalize_projects(input.projects)?;
        let sources = Self::normalize_sources(input.sources)?;
        let transaction =
            self.db
                .begin()
                .await
                .map_err(|source| NotificationRouteError::Database {
                    route_id: None,
                    operation: "begin creating",
                    source,
                })?;
        let found_providers = Self::lock_providers(&transaction, &provider_ids, None).await?;
        Self::require_providers(&provider_ids, &found_providers)?;
        Self::validate_projects(&transaction, &normalized_projects.requested(), None).await?;
        let projects = normalized_projects.kept;
        let (enabled, filtered_enabled) =
            Self::stored_enabled(input.enabled, !projects.is_empty() || sources.is_some());
        let now = Utc::now();
        let route = notification_routes::ActiveModel {
            name: Set(name.clone()),
            enabled: Set(enabled),
            filtered_enabled: Set(filtered_enabled),
            min_severity: Set(min_severity),
            max_severity: Set(max_severity),
            project_filter: Set(!projects.is_empty()),
            sources: Set(sources),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&transaction)
        .await
        .map_err(|source| {
            if source
                .sql_err()
                .is_some_and(|error| matches!(error, sea_orm::SqlErr::UniqueConstraintViolation(_)))
            {
                NotificationRouteError::DuplicateName { name }
            } else {
                NotificationRouteError::Database {
                    route_id: None,
                    operation: "create",
                    source,
                }
            }
        })?;
        notification_route_providers::Entity::insert_many(provider_ids.iter().map(|provider_id| {
            notification_route_providers::ActiveModel {
                route_id: Set(route.id),
                provider_id: Set(*provider_id),
                created_at: Set(now),
            }
        }))
        .exec(&transaction)
        .await
        .map_err(|source| NotificationRouteError::Database {
            route_id: Some(route.id),
            operation: "assign providers to",
            source,
        })?;
        Self::replace_projects(&transaction, route.id, &projects).await?;
        transaction
            .commit()
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route.id),
                operation: "commit creating",
                source,
            })?;
        Ok(NotificationRoute {
            id: route.id,
            sources: Self::stored_sources(route.sources.as_ref()),
            projects,
            has_hidden_projects: false,
            project_filter: route.project_filter,
            enabled: Self::route_enabled(&route),
            name: route.name,
            min_severity: route.min_severity,
            max_severity: route.max_severity,
            provider_ids,
            created_at: route.created_at,
            updated_at: route.updated_at,
        })
    }

    /// Updates the route, whatever projects it forwards.
    pub async fn update(
        &self,
        route_id: i32,
        input: UpdateNotificationRoute,
    ) -> Result<NotificationRoute, NotificationRouteError> {
        self.update_checked(route_id, input, None).await
    }

    /// Updates the route only if it still forwards exactly what `authorized`
    /// records, the projects the caller's access was checked against.
    /// Compared under the row lock the update holds, so a route moved to
    /// other projects, or to every project, after the check is refused
    /// ([`NotificationRouteError::ProjectsChanged`]), never saved.
    pub async fn update_authorized(
        &self,
        route_id: i32,
        input: UpdateNotificationRoute,
        authorized: &AuthorizedRouteProjects,
    ) -> Result<NotificationRoute, NotificationRouteError> {
        self.update_checked(route_id, input, Some(authorized)).await
    }

    /// Refuses when what `route` forwards, read under its row lock, is not
    /// what `authorized` records.
    async fn ensure_projects_unchanged<C>(
        db: &C,
        route: &notification_routes::Model,
        authorized: Option<&AuthorizedRouteProjects>,
    ) -> Result<(), NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        let Some(authorized) = authorized else {
            return Ok(());
        };
        let stored = Self::load_stored_project_ids(db, &[route.id], Some(route.id))
            .await?
            .remove(&route.id)
            .unwrap_or_default();
        if AuthorizedRouteProjects::new(route.project_filter, stored) == *authorized {
            Ok(())
        } else {
            Err(NotificationRouteError::ProjectsChanged { route_id: route.id })
        }
    }

    async fn update_checked(
        &self,
        route_id: i32,
        input: UpdateNotificationRoute,
        authorized_projects: Option<&AuthorizedRouteProjects>,
    ) -> Result<NotificationRoute, NotificationRouteError> {
        let name = input.name.map(Self::normalize_name).transpose()?;
        let min_severity = input
            .min_severity
            .map(Self::normalize_min_severity)
            .transpose()?;
        let max_severity = input
            .max_severity
            .map(Self::normalize_max_severity)
            .transpose()?;
        let provider_ids = input
            .provider_ids
            .map(Self::normalize_provider_ids)
            .transpose()?;
        let normalized_projects = input.projects.map(Self::normalize_projects).transpose()?;
        let sources = input.sources.map(Self::normalize_sources).transpose()?;
        let transaction =
            self.db
                .begin()
                .await
                .map_err(|source| NotificationRouteError::Database {
                    route_id: Some(route_id),
                    operation: "begin updating",
                    source,
                })?;
        // Before the route, as `lock_providers` requires; a missing one is
        // reported below, after the checks on the route itself.
        let found_providers = match provider_ids.as_deref() {
            Some(provider_ids) => {
                Self::lock_providers(&transaction, provider_ids, Some(route_id)).await?
            }
            None => HashSet::new(),
        };
        // Locked: `enabled`, `filtered_enabled` and the filters are written
        // from this read, so a concurrent save must not change them between
        // the read and the write (a rename would re-enable a route another
        // operator just disabled).
        let route = notification_routes::Entity::find_by_id(route_id)
            .lock_exclusive()
            .one(&transaction)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "load for update",
                source,
            })?
            .ok_or(NotificationRouteError::RouteNotFound { route_id })?;
        Self::ensure_projects_unchanged(&transaction, &route, authorized_projects).await?;
        // Under the lock, so two saves made from the same read cannot both
        // pass: the second finds the first one's `updated_at`.
        if input.expected_updated_at.is_some_and(|expected| {
            expected.timestamp_micros() != route.updated_at.timestamp_micros()
        }) {
            return Err(NotificationRouteError::RouteChanged { route_id });
        }
        Self::validate_severity_range(
            min_severity.as_deref().unwrap_or(&route.min_severity),
            max_severity.as_deref().unwrap_or(&route.max_severity),
        )?;
        if let Some(ref provider_ids) = provider_ids {
            Self::require_providers(provider_ids, &found_providers)?;
        }
        if let Some(ref normalized) = normalized_projects {
            Self::validate_projects(&transaction, &normalized.requested(), Some(route_id)).await?;
        }
        let projects = normalized_projects.map(|normalized| normalized.kept);
        let filtered = projects
            .as_ref()
            .map_or(route.project_filter, |projects| !projects.is_empty())
            || sources
                .as_ref()
                .map_or(route.sources.is_some(), |sources| sources.is_some());
        let (enabled, filtered_enabled) = Self::stored_enabled(
            input.enabled.unwrap_or_else(|| Self::route_enabled(&route)),
            filtered,
        );
        let previous_updated_at = route.updated_at;
        let mut active: notification_routes::ActiveModel = route.into();
        if let Some(name) = name.clone() {
            active.name = Set(name);
        }
        active.enabled = Set(enabled);
        active.filtered_enabled = Set(filtered_enabled);
        if let Some(min_severity) = min_severity {
            active.min_severity = Set(min_severity);
        }
        if let Some(max_severity) = max_severity {
            active.max_severity = Set(max_severity);
        }
        if let Some(ref projects) = projects {
            active.project_filter = Set(!projects.is_empty());
        }
        if let Some(sources) = sources {
            active.sources = Set(sources);
        }
        let mut route = active.update(&transaction).await.map_err(|source| {
            if source
                .sql_err()
                .is_some_and(|error| matches!(error, sea_orm::SqlErr::UniqueConstraintViolation(_)))
            {
                NotificationRouteError::DuplicateName {
                    name: name.unwrap_or_else(|| route_id.to_string()),
                }
            } else {
                NotificationRouteError::Database {
                    route_id: Some(route_id),
                    operation: "update",
                    source,
                }
            }
        })?;
        // The entity stamps `updated_at` with the clock on every save. A
        // clock that has not moved past the stored value (stepped back, or
        // the same microsecond) would leave a save that looks like the state
        // before it, so that save is stamped one microsecond later instead.
        if route.updated_at <= previous_updated_at {
            let updated_at = previous_updated_at + chrono::Duration::microseconds(1);
            notification_routes::Entity::update_many()
                .col_expr(
                    notification_routes::Column::UpdatedAt,
                    Expr::value(updated_at),
                )
                .filter(notification_routes::Column::Id.eq(route_id))
                .exec(&transaction)
                .await
                .map_err(|source| NotificationRouteError::Database {
                    route_id: Some(route_id),
                    operation: "stamp the update of",
                    source,
                })?;
            route.updated_at = updated_at;
        }
        let provider_ids = if let Some(provider_ids) = provider_ids {
            notification_route_providers::Entity::delete_many()
                .filter(notification_route_providers::Column::RouteId.eq(route_id))
                .exec(&transaction)
                .await
                .map_err(|source| NotificationRouteError::Database {
                    route_id: Some(route_id),
                    operation: "replace provider assignments for",
                    source,
                })?;
            notification_route_providers::Entity::insert_many(provider_ids.iter().map(
                |provider_id| notification_route_providers::ActiveModel {
                    route_id: Set(route_id),
                    provider_id: Set(*provider_id),
                    created_at: Set(Utc::now()),
                },
            ))
            .exec(&transaction)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "assign providers to",
                source,
            })?;
            if projects.is_none() {
                Self::retire_unshown_projects(&transaction, route_id).await?;
            }
            provider_ids
        } else {
            Self::load_provider_ids(&transaction, &[route_id], Some(route_id))
                .await?
                .remove(&route_id)
                .unwrap_or_default()
        };
        let projects = if let Some(projects) = projects {
            Self::replace_projects(&transaction, route_id, &projects).await?;
            projects
        } else {
            Self::load_projects(&transaction, &[route_id], Some(route_id))
                .await?
                .remove(&route_id)
                .unwrap_or_default()
        };
        transaction
            .commit()
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "commit updating",
                source,
            })?;
        Ok(NotificationRoute {
            id: route.id,
            sources: Self::stored_sources(route.sources.as_ref()),
            projects,
            has_hidden_projects: false,
            project_filter: route.project_filter,
            enabled: Self::route_enabled(&route),
            name: route.name,
            min_severity: route.min_severity,
            max_severity: route.max_severity,
            provider_ids,
            created_at: route.created_at,
            updated_at: route.updated_at,
        })
    }

    /// Deletes the route, whatever projects it forwards.
    pub async fn delete(&self, route_id: i32) -> Result<(), NotificationRouteError> {
        self.delete_checked(route_id, None).await
    }

    /// Deletes the route only if it still forwards exactly what `authorized`
    /// records, as [`Self::update_authorized`] does.
    pub async fn delete_authorized(
        &self,
        route_id: i32,
        authorized: &AuthorizedRouteProjects,
    ) -> Result<(), NotificationRouteError> {
        self.delete_checked(route_id, Some(authorized)).await
    }

    async fn delete_checked(
        &self,
        route_id: i32,
        authorized_projects: Option<&AuthorizedRouteProjects>,
    ) -> Result<(), NotificationRouteError> {
        let transaction =
            self.db
                .begin()
                .await
                .map_err(|source| NotificationRouteError::Database {
                    route_id: Some(route_id),
                    operation: "begin deleting",
                    source,
                })?;
        // Locked, as an update is, so the projects compared below are the
        // ones the route forwards when it is deleted.
        let route = notification_routes::Entity::find_by_id(route_id)
            .lock_exclusive()
            .one(&transaction)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "load for deletion",
                source,
            })?
            .ok_or(NotificationRouteError::RouteNotFound { route_id })?;
        Self::ensure_projects_unchanged(&transaction, &route, authorized_projects).await?;
        let result = notification_routes::Entity::delete_by_id(route_id)
            .exec(&transaction)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "delete",
                source,
            })?;
        if result.rows_affected == 0 {
            return Err(NotificationRouteError::RouteNotFound { route_id });
        }
        transaction
            .commit()
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "commit deleting",
                source,
            })?;
        Ok(())
    }

    /// Enabled routes whose severity range contains `severity` (any valid
    /// range when `None`) and whose project and source filters match `query`,
    /// paired with the enabled providers those routes deliver to.
    async fn routed_providers(
        &self,
        severity: Option<NotificationSeverity>,
        query: &RouteQuery,
    ) -> Result<(Vec<i32>, Vec<notification_providers::Model>), NotificationRouteError> {
        self.routed_providers_between(severity, query, &RouteVisibility::All, || {
            std::future::ready(())
        })
        .await
    }

    /// [`Self::routed_providers`], running `between` after the routes are
    /// read and before their projects and providers are. Every read happens
    /// in one REPEATABLE READ transaction, so a route update committed in
    /// between (a new project filter together with new destinations) is seen
    /// whole or not at all: never the old filter with the new destinations.
    async fn routed_providers_between<F, Fut>(
        &self,
        severity: Option<NotificationSeverity>,
        query: &RouteQuery,
        visibility: &RouteVisibility,
        between: F,
    ) -> Result<(Vec<i32>, Vec<notification_providers::Model>), NotificationRouteError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let snapshot = self
            .db
            .begin_with_config(
                Some(sea_orm::IsolationLevel::RepeatableRead),
                Some(sea_orm::AccessMode::ReadOnly),
            )
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "begin resolving routes for",
                source,
            })?;
        let routes = notification_routes::Entity::find()
            .filter(Self::enabled_condition())
            .order_by_asc(notification_routes::Column::Id)
            .all(&snapshot)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "load enabled routes for",
                source,
            })?;
        between().await;
        let candidates: Vec<notification_routes::Model> = routes
            .into_iter()
            .filter(|route| Self::accepts(route, severity, query))
            .collect();
        let filtered_route_ids: Vec<i32> = candidates
            .iter()
            .filter(|route| route.project_filter)
            .map(|route| route.id)
            .collect();
        let mut projects = Self::load_projects(&snapshot, &filtered_route_ids, None).await?;
        let matching_route_ids: Vec<i32> = candidates
            .into_iter()
            .filter(|route| {
                let rows = projects.remove(&route.id).unwrap_or_default();
                query.matches_visible_projects(route.project_filter, rows, visibility)
            })
            .map(|route| route.id)
            .collect();
        let assignments = Self::load_provider_ids(&snapshot, &matching_route_ids, None).await?;
        let provider_ids: HashSet<i32> = assignments.into_values().flatten().collect();
        let providers = if provider_ids.is_empty() {
            Vec::new()
        } else {
            notification_providers::Entity::find()
                .filter(notification_providers::Column::Enabled.eq(true))
                .filter(notification_providers::Column::Id.is_in(provider_ids))
                .order_by_asc(notification_providers::Column::CreatedAt)
                .all(&snapshot)
                .await
                .map_err(|source| NotificationRouteError::Database {
                    route_id: None,
                    operation: "resolve providers for",
                    source,
                })?
        };
        snapshot
            .commit()
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "finish resolving routes for",
                source,
            })?;
        Ok((matching_route_ids, providers))
    }

    /// Whether `route`'s severity range contains `severity` (any valid range
    /// when `None`) and its source filter accepts `query`. Its project
    /// filter is checked apart, on the rows read for it.
    fn accepts(
        route: &notification_routes::Model,
        severity: Option<NotificationSeverity>,
        query: &RouteQuery,
    ) -> bool {
        let minimum = NotificationSeverity::from_str(&route.min_severity);
        let maximum = NotificationSeverity::from_str(&route.max_severity);
        match (minimum, maximum) {
            (Some(minimum), Some(maximum)) => {
                severity.is_none_or(|severity| severity >= minimum && severity <= maximum)
                    && query.matches_sources(route.sources.as_deref())
            }
            _ => {
                tracing::error!(
                    route_id = route.id,
                    minimum_severity = %route.min_severity,
                    maximum_severity = %route.max_severity,
                    "Notification route has an invalid severity range and was skipped"
                );
                false
            }
        }
    }

    /// How many enabled providers each of `cases` would reach: a
    /// notification at that severity about that query, in the order given.
    ///
    /// Every case is answered from the same REPEATABLE READ snapshot, with
    /// one read of the routes, of their projects and of their providers
    /// however many cases there are. So a caller asking about one alarm for
    /// each of several projects does not load the route table once per
    /// project, and a route moved from one project to another meanwhile is
    /// not counted for both or for neither.
    pub async fn provider_counts(
        &self,
        cases: &[(NotificationSeverity, RouteQuery)],
    ) -> Result<Vec<usize>, NotificationRouteError> {
        if cases.is_empty() {
            return Ok(Vec::new());
        }
        let snapshot = self
            .db
            .begin_with_config(
                Some(sea_orm::IsolationLevel::RepeatableRead),
                Some(sea_orm::AccessMode::ReadOnly),
            )
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "begin counting destinations of",
                source,
            })?;
        let routes = notification_routes::Entity::find()
            .filter(Self::enabled_condition())
            .order_by_asc(notification_routes::Column::Id)
            .all(&snapshot)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "load enabled routes for",
                source,
            })?;
        // Per case, the routes whose severity range and source filter accept it.
        let candidates: Vec<Vec<&notification_routes::Model>> = cases
            .iter()
            .map(|(severity, query)| {
                routes
                    .iter()
                    .filter(|route| Self::accepts(route, Some(*severity), query))
                    .collect()
            })
            .collect();
        let mut filtered_route_ids: Vec<i32> = candidates
            .iter()
            .flatten()
            .filter(|route| route.project_filter)
            .map(|route| route.id)
            .collect();
        filtered_route_ids.sort_unstable();
        filtered_route_ids.dedup();
        let projects = Self::load_projects(&snapshot, &filtered_route_ids, None).await?;
        let matching: Vec<Vec<i32>> = cases
            .iter()
            .zip(candidates)
            .map(|((_, query), candidates)| {
                candidates
                    .into_iter()
                    .filter(|route| {
                        let rows = projects.get(&route.id).map_or(&[][..], Vec::as_slice);
                        query.matches_projects(route.project_filter, rows)
                    })
                    .map(|route| route.id)
                    .collect()
            })
            .collect();
        let mut matching_route_ids: Vec<i32> = matching.iter().flatten().copied().collect();
        matching_route_ids.sort_unstable();
        matching_route_ids.dedup();
        let assignments = Self::load_provider_ids(&snapshot, &matching_route_ids, None).await?;
        let provider_ids: HashSet<i32> = assignments.values().flatten().copied().collect();
        let enabled: HashSet<i32> = if provider_ids.is_empty() {
            HashSet::new()
        } else {
            notification_providers::Entity::find()
                .select_only()
                .column(notification_providers::Column::Id)
                .filter(notification_providers::Column::Enabled.eq(true))
                .filter(notification_providers::Column::Id.is_in(provider_ids))
                .into_tuple::<i32>()
                .all(&snapshot)
                .await
                .map_err(|source| NotificationRouteError::Database {
                    route_id: None,
                    operation: "resolve providers for",
                    source,
                })?
                .into_iter()
                .collect()
        };
        snapshot
            .commit()
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "finish counting destinations of",
                source,
            })?;
        Ok(matching
            .iter()
            .map(|route_ids| {
                route_ids
                    .iter()
                    .filter_map(|route_id| assignments.get(route_id))
                    .flatten()
                    .filter(|provider_id| enabled.contains(*provider_id))
                    .collect::<HashSet<_>>()
                    .len()
            })
            .collect())
    }

    pub async fn resolve_provider_models(
        &self,
        severity: NotificationSeverity,
        query: &RouteQuery,
    ) -> Result<Vec<notification_providers::Model>, NotificationRouteError> {
        self.routed_providers(Some(severity), query)
            .await
            .map(|(_, providers)| providers)
    }

    /// The enabled providers a notification about `query` could reach at some
    /// severity.
    pub async fn resolve_provider_models_at_any_severity(
        &self,
        query: &RouteQuery,
    ) -> Result<Vec<notification_providers::Model>, NotificationRouteError> {
        self.routed_providers(None, query)
            .await
            .map(|(_, providers)| providers)
    }

    /// Whether a notification about `query`, at some severity, reaches an
    /// enabled provider: a route accepts its project and source and has one.
    pub async fn has_routable_provider_for(
        &self,
        query: &RouteQuery,
    ) -> Result<bool, NotificationRouteError> {
        self.routed_providers(None, query)
            .await
            .map(|(_, providers)| !providers.is_empty())
    }

    /// Reports which routes and providers a notification at `severity` would
    /// reach, so a form that creates something that notifies (an alert rule)
    /// can warn before it is saved rather than after it silently fails.
    pub async fn coverage(
        &self,
        severity: NotificationSeverity,
        query: &RouteQuery,
    ) -> Result<NotificationRouteCoverage, NotificationRouteError> {
        self.coverage_visible(severity, query, &RouteVisibility::All)
            .await
    }

    /// [`Self::coverage`] matching routes only through the projects
    /// `visibility` shows. A route shared with a hidden project delivers the
    /// visible one's notifications, so it counts; a route that matches only
    /// through hidden projects is left out, with its destinations.
    pub async fn coverage_visible(
        &self,
        severity: NotificationSeverity,
        query: &RouteQuery,
        visibility: &RouteVisibility,
    ) -> Result<NotificationRouteCoverage, NotificationRouteError> {
        let (route_ids, providers) = self
            .routed_providers_between(Some(severity), query, visibility, || std::future::ready(()))
            .await?;
        let any_provider_configured = notification_providers::Entity::find()
            .filter(notification_providers::Column::ProviderType.ne("cloud"))
            .count(self.db.as_ref())
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "count providers for coverage of",
                source,
            })?
            > 0;
        Ok(NotificationRouteCoverage {
            severity: severity.as_str().to_string(),
            route_ids,
            provider_ids: providers.into_iter().map(|provider| provider.id).collect(),
            any_provider_configured,
        })
    }

    /// The route plus every provider assigned to it (enabled or not), for
    /// sending a test notification through exactly that route.
    pub async fn route_with_providers(
        &self,
        route_id: i32,
    ) -> Result<(NotificationRoute, Vec<notification_providers::Model>), NotificationRouteError>
    {
        self.authorized_route_with_providers(route_id)
            .await
            .map(|(route, _, providers)| (route, providers))
    }

    /// [`Self::route_with_providers`] with what the route forwards, read in
    /// the same snapshot, for comparing with what a caller was authorized on.
    pub(crate) async fn authorized_route_with_providers(
        &self,
        route_id: i32,
    ) -> Result<
        (
            NotificationRoute,
            AuthorizedRouteProjects,
            Vec<notification_providers::Model>,
        ),
        NotificationRouteError,
    > {
        let read = self.read_route(route_id).await?;
        let authorized = read.authorized();
        let route = read.show(&RouteVisibility::All)?;
        if route.provider_ids.is_empty() {
            return Ok((route, authorized, Vec::new()));
        }
        let providers = notification_providers::Entity::find()
            .filter(notification_providers::Column::Id.is_in(route.provider_ids.iter().copied()))
            .order_by_asc(notification_providers::Column::Id)
            .all(self.db.as_ref())
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "load providers for test of",
                source,
            })?;
        Ok((route, authorized, providers))
    }

    pub async fn has_routable_provider(&self) -> Result<bool, NotificationRouteError> {
        let route_ids: Vec<i32> = notification_routes::Entity::find()
            .filter(Self::enabled_condition())
            .all(self.db.as_ref())
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "load enabled routes for configuration check",
                source,
            })?
            .into_iter()
            .map(|route| route.id)
            .collect();
        let provider_ids: HashSet<i32> =
            Self::load_provider_ids(self.db.as_ref(), &route_ids, None)
                .await?
                .into_values()
                .flatten()
                .collect();
        if provider_ids.is_empty() {
            return Ok(false);
        }
        notification_providers::Entity::find()
            .filter(notification_providers::Column::Enabled.eq(true))
            .filter(notification_providers::Column::Id.is_in(provider_ids))
            .one(self.db.as_ref())
            .await
            .map(|provider| provider.is_some())
            .map_err(|source| NotificationRouteError::Database {
                route_id: None,
                operation: "check enabled routed providers for",
                source,
            })
    }
}

#[cfg(test)]
pub(crate) mod tests;
