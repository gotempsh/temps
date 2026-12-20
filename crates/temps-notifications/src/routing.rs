// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::types::{Notification, NotificationSeverity, NotificationSource};
use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DbErr, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, Set, TransactionTrait,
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
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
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

    /// What a form knows before anything is sent: each `None` is unknown and
    /// matches any filter on that dimension.
    pub fn partial(
        project_id: Option<i32>,
        environment_id: Option<i32>,
        source: Option<NotificationSource>,
    ) -> Self {
        let known =
            |value: Option<i32>| value.map_or(Scope::Any, |value| Scope::Exactly(Some(value)));
        Self {
            project: known(project_id),
            environment: known(environment_id),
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

    pub(crate) async fn create_catch_all_route_for_provider<C>(
        db: &C,
        provider_id: i32,
        provider_name: &str,
    ) -> Result<(), NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        let now = Utc::now();
        let route = notification_routes::ActiveModel {
            name: Set(Self::catch_all_route_name(provider_id, provider_name)),
            enabled: Set(true),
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

        Ok(())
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
    const MAX_PROJECTS: usize = 100;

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
    /// filters, `filtered_enabled` for one with them (or `enabled`, when a
    /// binary that predates the filters re-enabled it).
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
            .filter(Expr::cust(
                "notification_route_projects.project_id IN \
                 (SELECT id FROM projects WHERE is_deleted = false)",
            ))
            .filter(Expr::cust(
                "(notification_route_projects.environment_id IS NULL \
                 OR notification_route_projects.environment_id IN \
                 (SELECT id FROM environments WHERE deleted_at IS NULL))",
            ))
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

    async fn validate_providers<C>(
        db: &C,
        provider_ids: &[i32],
        route_id: Option<i32>,
    ) -> Result<(), NotificationRouteError>
    where
        C: sea_orm::ConnectionTrait,
    {
        let found = notification_providers::Entity::find()
            .filter(notification_providers::Column::Id.is_in(provider_ids.iter().copied()))
            .all(db)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id,
                operation: "validate providers for",
                source,
            })?;
        let found_ids: HashSet<i32> = found.into_iter().map(|provider| provider.id).collect();
        if let Some(provider_id) = provider_ids
            .iter()
            .find(|provider_id| !found_ids.contains(provider_id))
        {
            return Err(NotificationRouteError::ProviderNotFound {
                provider_id: *provider_id,
            });
        }
        Ok(())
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

    fn map_route(
        route: notification_routes::Model,
        provider_ids: &mut HashMap<i32, Vec<i32>>,
        projects: &mut HashMap<i32, Vec<NotificationRouteProject>>,
    ) -> NotificationRoute {
        NotificationRoute {
            id: route.id,
            sources: Self::stored_sources(route.sources.as_ref()),
            projects: projects.remove(&route.id).unwrap_or_default(),
            project_filter: route.project_filter,
            enabled: Self::route_enabled(&route),
            name: route.name,
            min_severity: route.min_severity,
            max_severity: route.max_severity,
            provider_ids: provider_ids.remove(&route.id).unwrap_or_default(),
            created_at: route.created_at,
            updated_at: route.updated_at,
        }
    }

    pub async fn list(
        &self,
        page: u64,
        page_size: u64,
    ) -> Result<NotificationRoutePage, NotificationRouteError> {
        let page = temps_core::pagination::clamp_page(Some(page));
        let page_size = page_size.clamp(1, 100);
        let paginator = notification_routes::Entity::find()
            .order_by_asc(notification_routes::Column::Name)
            .paginate(self.db.as_ref(), page_size);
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
        let mut provider_ids = Self::load_provider_ids(self.db.as_ref(), &route_ids, None).await?;
        let mut projects = Self::load_projects(self.db.as_ref(), &route_ids, None).await?;
        Ok(NotificationRoutePage {
            items: routes
                .into_iter()
                .map(|route| Self::map_route(route, &mut provider_ids, &mut projects))
                .collect(),
            total,
            page,
            page_size,
        })
    }

    pub async fn get(&self, route_id: i32) -> Result<NotificationRoute, NotificationRouteError> {
        let route = notification_routes::Entity::find_by_id(route_id)
            .one(self.db.as_ref())
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "load",
                source,
            })?
            .ok_or(NotificationRouteError::RouteNotFound { route_id })?;
        let mut provider_ids =
            Self::load_provider_ids(self.db.as_ref(), &[route_id], Some(route_id)).await?;
        let mut projects =
            Self::load_projects(self.db.as_ref(), &[route_id], Some(route_id)).await?;
        Ok(Self::map_route(route, &mut provider_ids, &mut projects))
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
        Self::validate_providers(&transaction, &provider_ids, None).await?;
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

    pub async fn update(
        &self,
        route_id: i32,
        input: UpdateNotificationRoute,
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
        let route = notification_routes::Entity::find_by_id(route_id)
            .one(&transaction)
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "load for update",
                source,
            })?
            .ok_or(NotificationRouteError::RouteNotFound { route_id })?;
        Self::validate_severity_range(
            min_severity.as_deref().unwrap_or(&route.min_severity),
            max_severity.as_deref().unwrap_or(&route.max_severity),
        )?;
        if let Some(ref provider_ids) = provider_ids {
            Self::validate_providers(&transaction, provider_ids, Some(route_id)).await?;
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
        active.updated_at = Set(Utc::now());
        let route = active.update(&transaction).await.map_err(|source| {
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

    pub async fn delete(&self, route_id: i32) -> Result<(), NotificationRouteError> {
        let result = notification_routes::Entity::delete_by_id(route_id)
            .exec(self.db.as_ref())
            .await
            .map_err(|source| NotificationRouteError::Database {
                route_id: Some(route_id),
                operation: "delete",
                source,
            })?;
        if result.rows_affected == 0 {
            return Err(NotificationRouteError::RouteNotFound { route_id });
        }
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
        self.routed_providers_between(severity, query, || std::future::ready(()))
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
            .filter(|route| {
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
            })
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
                query.matches_projects(route.project_filter, &rows)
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

    pub async fn resolve_provider_models(
        &self,
        severity: NotificationSeverity,
        query: &RouteQuery,
    ) -> Result<Vec<notification_providers::Model>, NotificationRouteError> {
        self.routed_providers(Some(severity), query)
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
        let (route_ids, providers) = self.routed_providers(Some(severity), query).await?;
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
        let route = self.get(route_id).await?;
        if route.provider_ids.is_empty() {
            return Ok((route, Vec::new()));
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
        Ok((route, providers))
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
pub(crate) mod tests {
    use super::*;
    use sea_orm::ConnectionTrait;
    use sea_orm_migration::MigratorTrait;
    use temps_migrations::Migrator;
    use temps_test_utils::TestDatabase;

    macro_rules! routing_test_database_or_skip {
        () => {
            match TestDatabase::with_migrations().await {
                Ok(test_db) => test_db,
                Err(error) => {
                    let message = format!("{error:#}");
                    if temps_test_utils::is_container_runtime_unavailable(&message)
                        || message.contains("Docker Desktop is unable to start")
                    {
                        eprintln!("Skipping Docker-dependent routing test: {message}");
                        return;
                    }
                    panic!("Failed to create routing test database: {message}");
                }
            }
        };
    }

    #[test]
    fn severity_range_is_inclusive() {
        let minimum = NotificationSeverity::Warning;
        let maximum = NotificationSeverity::Error;
        assert!(NotificationSeverity::Warning >= minimum);
        assert!(NotificationSeverity::Error <= maximum);
        assert!(NotificationSeverity::Info < minimum);
        assert!(NotificationSeverity::Critical > maximum);
    }

    #[test]
    fn catch_all_route_names_are_stable_and_provider_specific() {
        assert_eq!(
            NotificationRoutingService::catch_all_route_name(42, "Slack alerts"),
            "All notifications - Slack alerts (provider 42)"
        );
        assert_ne!(
            NotificationRoutingService::catch_all_route_name(42, "Slack alerts"),
            NotificationRoutingService::catch_all_route_name(43, "Slack alerts")
        );
    }

    #[test]
    fn catch_all_route_name_truncates_unusually_long_provider_names() {
        let long_name = "x".repeat(500);
        let name = NotificationRoutingService::catch_all_route_name(1, &long_name);
        assert!(
            name.chars().count() <= NotificationRoutingService::MAX_NAME_LENGTH,
            "generated catch-all route name must stay within the display bound: {} chars",
            name.chars().count()
        );
        assert!(name.starts_with("All notifications - "));
        assert!(name.ends_with("(provider 1)"));
    }

    #[test]
    fn route_name_longer_than_the_limit_is_rejected() {
        let long_name = "x".repeat(NotificationRoutingService::MAX_NAME_LENGTH + 1);
        assert!(matches!(
            NotificationRoutingService::normalize_name(long_name),
            Err(NotificationRouteError::NameTooLong { .. })
        ));
    }

    #[test]
    fn provider_ids_are_deduplicated_and_sorted() {
        let provider_ids = NotificationRoutingService::normalize_provider_ids(vec![3, 1, 3, 2])
            .expect("valid provider IDs should normalize");
        assert_eq!(provider_ids, vec![1, 2, 3]);
    }

    #[test]
    fn route_requires_a_provider() {
        assert!(matches!(
            NotificationRoutingService::normalize_provider_ids(Vec::new()),
            Err(NotificationRouteError::NoProviders)
        ));
    }

    #[test]
    fn severity_alias_is_stored_canonically() {
        assert_eq!(
            NotificationRoutingService::normalize_min_severity("warn".to_string())
                .expect("warn alias should be accepted"),
            "warning"
        );
    }

    #[test]
    fn reversed_severity_range_is_rejected() {
        assert!(matches!(
            NotificationRoutingService::validate_severity_range("critical", "warning"),
            Err(NotificationRouteError::InvalidSeverityRange { .. })
        ));
    }

    #[tokio::test]
    async fn route_crud_filters_severity_ranges_and_providers() {
        let test_db = routing_test_database_or_skip!();
        let now = Utc::now();
        let primary = notification_providers::ActiveModel {
            name: Set("Slack team alerts".to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("primary provider should insert");
        let disabled = notification_providers::ActiveModel {
            name: Set("Disabled Slack".to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("disabled provider should insert");
        let on_call = notification_providers::ActiveModel {
            name: Set("Slack on-call".to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("on-call provider should insert");
        let service = NotificationRoutingService::new(test_db.connection_arc());

        let missing_provider_error = service
            .create(CreateNotificationRoute {
                name: "Broken route".to_string(),
                enabled: true,
                min_severity: "warning".to_string(),
                max_severity: "error".to_string(),
                provider_ids: vec![i32::MAX],
                ..Default::default()
            })
            .await
            .expect_err("unknown provider must reject the route");
        assert!(matches!(
            missing_provider_error,
            NotificationRouteError::ProviderNotFound { .. }
        ));
        assert_eq!(
            service
                .list(1, 20)
                .await
                .expect("failed route creation must roll back")
                .total,
            0
        );

        let warning_route = service
            .create(CreateNotificationRoute {
                name: "Team alerts".to_string(),
                enabled: true,
                min_severity: "warning".to_string(),
                max_severity: "error".to_string(),
                provider_ids: vec![primary.id, disabled.id, primary.id],
                ..Default::default()
            })
            .await
            .expect("warning route should create");
        assert_eq!(warning_route.min_severity, "warning");
        assert_eq!(warning_route.max_severity, "error");
        assert_eq!(warning_route.provider_ids, vec![primary.id, disabled.id]);

        let critical_route = service
            .create(CreateNotificationRoute {
                name: "On-call".to_string(),
                enabled: true,
                min_severity: "critical".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![on_call.id],
                ..Default::default()
            })
            .await
            .expect("critical route should create");
        assert!(matches!(
            service
                .create(CreateNotificationRoute {
                    name: "On-call".to_string(),
                    enabled: true,
                    min_severity: "error".to_string(),
                    max_severity: "emergency".to_string(),
                    provider_ids: vec![primary.id],
                    ..Default::default()
                })
                .await,
            Err(NotificationRouteError::DuplicateName { .. })
        ));

        assert!(service
            .resolve_provider_models(NotificationSeverity::Info, &RouteQuery::any())
            .await
            .expect("info routing should resolve")
            .is_empty());
        let warning = service
            .resolve_provider_models(NotificationSeverity::Warning, &RouteQuery::any())
            .await
            .expect("warning routing should resolve");
        assert_eq!(warning.len(), 1, "disabled providers must be excluded");
        assert_eq!(warning[0].id, primary.id);

        let critical = service
            .resolve_provider_models(NotificationSeverity::Critical, &RouteQuery::any())
            .await
            .expect("critical routing should resolve");
        assert_eq!(critical.len(), 1, "bounded ranges must not overlap");
        assert_eq!(critical[0].id, on_call.id);
        assert!(service
            .has_routable_provider()
            .await
            .expect("configured routing check should succeed"));

        let updated = service
            .update(
                warning_route.id,
                UpdateNotificationRoute {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("route should update");
        assert!(!updated.enabled);
        assert!(service
            .resolve_provider_models(NotificationSeverity::Warning, &RouteQuery::any())
            .await
            .expect("disabled route should resolve")
            .is_empty());

        service
            .delete(critical_route.id)
            .await
            .expect("route should delete");
        assert!(matches!(
            service.get(critical_route.id).await,
            Err(NotificationRouteError::RouteNotFound { .. })
        ));

        test_db
            .cleanup_all_tables()
            .await
            .expect("routing test data should clean up");
    }

    #[tokio::test]
    async fn coverage_reports_matching_routes_and_enabled_providers() {
        let test_db = routing_test_database_or_skip!();
        let service = NotificationRoutingService::new(test_db.connection_arc());

        let empty = service
            .coverage(NotificationSeverity::Warning, &RouteQuery::any())
            .await
            .expect("coverage with no providers should resolve");
        assert!(empty.route_ids.is_empty());
        assert!(empty.provider_ids.is_empty());
        assert!(!empty.any_provider_configured);

        let now = Utc::now();
        let insert_provider =
            |name: &'static str, enabled: bool| notification_providers::ActiveModel {
                name: Set(name.to_string()),
                provider_type: Set("slack".to_string()),
                config: Set("test-config".to_string()),
                enabled: Set(enabled),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
        let on_call = insert_provider("On-call channel", true)
            .insert(test_db.db.as_ref())
            .await
            .expect("on-call provider should insert");
        let muted = insert_provider("Muted channel", false)
            .insert(test_db.db.as_ref())
            .await
            .expect("muted provider should insert");
        let critical_route = service
            .create(CreateNotificationRoute {
                name: "Critical only".to_string(),
                enabled: true,
                min_severity: "critical".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![on_call.id],
                ..Default::default()
            })
            .await
            .expect("critical route should create");
        let warning_route = service
            .create(CreateNotificationRoute {
                name: "Warnings to muted".to_string(),
                enabled: true,
                min_severity: "warning".to_string(),
                max_severity: "error".to_string(),
                provider_ids: vec![muted.id],
                ..Default::default()
            })
            .await
            .expect("warning route should create");

        let warning = service
            .coverage(NotificationSeverity::Warning, &RouteQuery::any())
            .await
            .expect("warning coverage should resolve");
        assert_eq!(warning.route_ids, vec![warning_route.id]);
        assert!(
            warning.provider_ids.is_empty(),
            "a route whose only provider is disabled delivers nothing"
        );
        assert!(warning.any_provider_configured);

        let critical = service
            .coverage(NotificationSeverity::Critical, &RouteQuery::any())
            .await
            .expect("critical coverage should resolve");
        assert_eq!(critical.route_ids, vec![critical_route.id]);
        assert_eq!(critical.provider_ids, vec![on_call.id]);

        let (route, providers) = service
            .route_with_providers(warning_route.id)
            .await
            .expect("route providers should load");
        assert_eq!(route.id, warning_route.id);
        assert_eq!(
            providers.iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![muted.id],
            "route tests must see disabled providers so they can be reported"
        );
        assert!(matches!(
            service.route_with_providers(i32::MAX).await,
            Err(NotificationRouteError::RouteNotFound { .. })
        ));

        test_db
            .cleanup_all_tables()
            .await
            .expect("coverage test data should clean up");
    }

    #[test]
    fn coverage_severity_parsing_rejects_unknown_values() {
        assert_eq!(
            NotificationRoutingService::parse_severity(" Warn ").expect("alias should parse"),
            NotificationSeverity::Warning
        );
        assert!(matches!(
            NotificationRoutingService::parse_severity("loud"),
            Err(NotificationRouteError::InvalidSeverity { value }) if value == "loud"
        ));
    }

    #[tokio::test]
    async fn migration_backfills_and_reverses_provider_specific_routes() {
        let mut test_db = routing_test_database_or_skip!();
        let migrations = Migrator::migrations();
        let migration_index = migrations
            .iter()
            .position(|migration| migration.name() == "m20260827_000001_create_notification_routes")
            .expect("notification routes migration must be registered");
        let migrations_to_remove = (migrations.len() - migration_index) as u32;

        Migrator::down(test_db.db.as_ref(), Some(migrations_to_remove))
            .await
            .expect("notification routes migration should roll down before legacy data is seeded");

        let now = Utc::now();
        let slack = notification_providers::ActiveModel {
            name: Set("Existing Slack".to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("encrypted-slack-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("legacy Slack provider should insert");
        let email = notification_providers::ActiveModel {
            name: Set("Existing email".to_string()),
            provider_type: Set("email".to_string()),
            config: Set("encrypted-email-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("legacy email provider should insert");
        let disabled_webhook = notification_providers::ActiveModel {
            name: Set("Disabled webhook".to_string()),
            provider_type: Set("webhook".to_string()),
            config: Set("encrypted-webhook-config".to_string()),
            enabled: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("disabled legacy webhook provider should insert");

        // Apply every later migration too, so the route columns the service reads exist
        Migrator::up(test_db.db.as_ref(), None)
            .await
            .expect("notification routes migration should apply to legacy providers");

        let routing = NotificationRoutingService::new(test_db.connection_arc());
        let routes = routing
            .list(1, 20)
            .await
            .expect("backfilled routes should be readable");
        assert_eq!(routes.total, 3);
        let provider_assignments: HashSet<Vec<i32>> = routes
            .items
            .iter()
            .map(|route| {
                assert!(route.enabled);
                assert_eq!(route.min_severity, "debug");
                assert_eq!(route.max_severity, "emergency");
                route.provider_ids.clone()
            })
            .collect();
        assert_eq!(
            provider_assignments,
            HashSet::from([vec![slack.id], vec![email.id], vec![disabled_webhook.id],])
        );
        let resolved = routing
            .resolve_provider_models(NotificationSeverity::Debug, &RouteQuery::any())
            .await
            .expect("backfilled routes should resolve enabled providers");
        assert_eq!(
            resolved
                .into_iter()
                .map(|provider| provider.id)
                .collect::<HashSet<_>>(),
            HashSet::from([slack.id, email.id]),
            "disabled providers keep their route for later re-enabling but do not receive alerts"
        );

        let mut disabled_webhook_active: notification_providers::ActiveModel =
            disabled_webhook.clone().into();
        disabled_webhook_active.enabled = Set(true);
        disabled_webhook_active
            .update(test_db.db.as_ref())
            .await
            .expect("legacy disabled provider should be enableable");
        let resolved_after_enabling = routing
            .resolve_provider_models(NotificationSeverity::Debug, &RouteQuery::any())
            .await
            .expect("backfilled route should activate when its provider is enabled");
        assert_eq!(
            resolved_after_enabling
                .into_iter()
                .map(|provider| provider.id)
                .collect::<HashSet<_>>(),
            HashSet::from([slack.id, email.id, disabled_webhook.id])
        );

        Migrator::down(test_db.db.as_ref(), Some(migrations_to_remove))
            .await
            .expect("notification routes migration should reverse cleanly");
        let down_error = notification_routes::Entity::find()
            .one(test_db.db.as_ref())
            .await
            .expect_err("notification_routes table must be removed by down migration");
        assert!(down_error.to_string().contains("notification_routes"));
        let join_down_error = notification_route_providers::Entity::find()
            .one(test_db.db.as_ref())
            .await
            .expect_err("notification_route_providers table must be removed by down migration");
        assert!(join_down_error
            .to_string()
            .contains("notification_route_providers"));
        assert_eq!(
            notification_providers::Entity::find()
                .count(test_db.db.as_ref())
                .await
                .expect("legacy providers must remain after route migration rollback"),
            3
        );

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn overlapping_routes_fan_out_and_deduplicate_providers() {
        let test_db = routing_test_database_or_skip!();
        let now = Utc::now();
        let general = notification_providers::ActiveModel {
            name: Set("Slack general".to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("general provider should insert");
        let incidents = notification_providers::ActiveModel {
            name: Set("Slack incidents".to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("incidents provider should insert");
        let service = NotificationRoutingService::new(test_db.connection_arc());

        // "Default route" matches everything and points at #general.
        service
            .create(CreateNotificationRoute {
                name: "Default route".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![general.id],
                ..Default::default()
            })
            .await
            .expect("default route should create");
        // "Critical incidents" overlaps Default's range for Critical/Emergency
        // and points at #incidents — both routes must fire, once each, for a
        // Critical event.
        service
            .create(CreateNotificationRoute {
                name: "Critical incidents".to_string(),
                enabled: true,
                min_severity: "critical".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![incidents.id, general.id],
                ..Default::default()
            })
            .await
            .expect("critical incidents route should create");

        let warning = service
            .resolve_provider_models(NotificationSeverity::Warning, &RouteQuery::any())
            .await
            .expect("warning routing should resolve");
        assert_eq!(
            warning.iter().map(|p| p.id).collect::<HashSet<_>>(),
            HashSet::from([general.id]),
            "only the non-overlapping Default route matches a Warning event"
        );

        let critical = service
            .resolve_provider_models(NotificationSeverity::Critical, &RouteQuery::any())
            .await
            .expect("critical routing should resolve");
        let critical_ids: Vec<i32> = critical.iter().map(|p| p.id).collect();
        assert_eq!(
            critical_ids.len(),
            2,
            "a Critical event matched by both overlapping routes must still \
             deliver once per distinct provider, not once per matching route: {critical_ids:?}"
        );
        assert_eq!(
            critical.into_iter().map(|p| p.id).collect::<HashSet<_>>(),
            HashSet::from([general.id, incidents.id]),
            "fan-out must include every provider from every matching route, deduplicated"
        );

        test_db
            .cleanup_all_tables()
            .await
            .expect("overlapping route test data should clean up");
    }

    fn row(project_id: i32, environment_id: Option<i32>) -> NotificationRouteProject {
        NotificationRouteProject {
            project_id,
            environment_id,
        }
    }

    fn notification_in(
        project_id: Option<i32>,
        environment_id: Option<i32>,
        source: Option<NotificationSource>,
    ) -> RouteQuery {
        let mut notification = Notification::new("t", "m");
        notification.project_id = project_id;
        notification.environment_id = environment_id;
        notification.source = source;
        RouteQuery::for_notification(&notification)
    }

    #[test]
    fn a_route_without_filters_matches_every_notification() {
        for query in [
            notification_in(None, None, None),
            notification_in(Some(1), Some(2), Some(NotificationSource::Uptime)),
            RouteQuery::any(),
        ] {
            assert!(query.matches_sources(None));
            assert!(query.matches_projects(false, &[]));
        }
    }

    #[test]
    fn a_project_filter_matches_its_projects_and_environments() {
        let rows = [row(1, None), row(2, Some(20))];
        assert!(notification_in(Some(1), Some(10), None).matches_projects(true, &rows));
        assert!(notification_in(Some(1), None, None).matches_projects(true, &rows));
        assert!(notification_in(Some(2), Some(20), None).matches_projects(true, &rows));
        assert!(
            !notification_in(Some(2), Some(21), None).matches_projects(true, &rows),
            "another environment of a project narrowed to one is not forwarded"
        );
        assert!(
            !notification_in(Some(2), None, None).matches_projects(true, &rows),
            "a project-wide notification is not forwarded by an environment row"
        );
        assert!(!notification_in(Some(3), None, None).matches_projects(true, &rows));
        assert!(
            !notification_in(None, None, None).matches_projects(true, &rows),
            "a notification without a project skips project-filtered routes"
        );
    }

    #[test]
    fn a_notification_known_to_have_no_environment_skips_environment_rows() {
        let environment_rows = [row(2, Some(20))];
        let whole_project = [row(2, None)];
        let known = RouteQuery::partial(Some(2), None, Some(NotificationSource::MetricAlert));
        assert!(
            known.matches_projects(true, &environment_rows),
            "an unknown environment may be the one the route forwards"
        );
        assert!(!known
            .without_environment()
            .matches_projects(true, &environment_rows));
        assert!(known
            .without_environment()
            .matches_projects(true, &whole_project));
        let any_project = RouteQuery::any().without_environment();
        assert!(!any_project.matches_projects(true, &environment_rows));
        assert!(any_project.matches_projects(true, &whole_project));
    }

    #[test]
    fn a_route_whose_projects_were_all_deleted_matches_nothing() {
        for query in [
            notification_in(Some(1), Some(10), Some(NotificationSource::Uptime)),
            notification_in(None, None, None),
            RouteQuery::any(),
        ] {
            assert!(!query.matches_projects(true, &[]));
        }
    }

    #[test]
    fn a_source_filter_matches_only_its_sources() {
        let sources = vec!["uptime".to_string(), "cron_monitor".to_string()];
        assert!(
            notification_in(None, None, Some(NotificationSource::Uptime))
                .matches_sources(Some(&sources))
        );
        assert!(
            !notification_in(None, None, Some(NotificationSource::ErrorTracking))
                .matches_sources(Some(&sources))
        );
        assert!(
            !notification_in(None, None, None).matches_sources(Some(&sources)),
            "a notification without a source skips source-filtered routes"
        );
    }

    /// A source this binary does not know (stored by a newer one) is never
    /// sent, so coverage must not report a route filtered only on such
    /// sources as covering anything: delivery would skip it.
    #[test]
    fn coverage_and_delivery_agree_on_a_filter_of_unknown_sources() {
        let unknown = vec!["future_kind".to_string()];
        assert!(!RouteQuery::any().matches_sources(Some(&unknown)));
        assert!(!RouteQuery::partial(Some(1), None, None).matches_sources(Some(&unknown)));
        for source in NotificationSource::ALL {
            assert!(!notification_in(None, None, Some(source)).matches_sources(Some(&unknown)));
        }
        let mixed = vec!["future_kind".to_string(), "uptime".to_string()];
        assert!(RouteQuery::any().matches_sources(Some(&mixed)));
    }

    #[test]
    fn a_partial_query_treats_what_it_does_not_know_as_any() {
        let rows = [row(1, Some(10))];
        let sources = vec!["uptime".to_string()];
        assert!(RouteQuery::partial(None, None, None).matches_projects(true, &rows));
        assert!(RouteQuery::partial(None, None, None).matches_sources(Some(&sources)));
        assert!(RouteQuery::partial(Some(1), None, None).matches_projects(true, &rows));
        assert!(!RouteQuery::partial(Some(2), None, None).matches_projects(true, &rows));
        assert!(!RouteQuery::partial(Some(1), Some(11), None).matches_projects(true, &rows));
        assert!(
            !RouteQuery::partial(None, None, Some(NotificationSource::Platform))
                .matches_sources(Some(&sources))
        );
    }

    #[test]
    fn sources_are_parsed_deduplicated_and_empty_means_every_source() {
        assert_eq!(
            NotificationRoutingService::normalize_sources(vec![
                "platform".to_string(),
                " Uptime ".to_string(),
                "uptime".to_string(),
            ])
            .expect("known sources should parse"),
            Some(vec!["uptime".to_string(), "platform".to_string()])
        );
        assert_eq!(
            NotificationRoutingService::normalize_sources(Vec::new()).expect("empty is valid"),
            None
        );
        assert!(matches!(
            NotificationRoutingService::normalize_sources(vec!["backup".to_string()]),
            Err(NotificationRouteError::InvalidSource { value }) if value == "backup"
        ));
    }

    #[test]
    fn project_rows_drop_environments_of_projects_forwarded_whole() {
        assert_eq!(
            NotificationRoutingService::normalize_projects(vec![
                row(2, Some(20)),
                row(1, Some(10)),
                row(1, None),
                row(2, Some(20)),
            ])
            .expect("rows should normalize"),
            NormalizedProjects {
                kept: vec![row(1, None), row(2, Some(20))],
                redundant: vec![row(1, Some(10))],
            }
        );
        let too_many = (0..=NotificationRoutingService::MAX_PROJECTS as i32)
            .map(|project_id| row(project_id, None))
            .collect();
        assert!(matches!(
            NotificationRoutingService::normalize_projects(too_many),
            Err(NotificationRouteError::TooManyProjects { .. })
        ));
    }

    pub(crate) async fn insert_project(db: &DatabaseConnection, slug: &str) -> (i32, i32) {
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        let now = Utc::now();
        let project = projects::ActiveModel {
            name: Set(slug.to_string()),
            slug: Set(slug.to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set(slug.to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("project should insert");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set(format!("{slug}-production")),
            host: Set(format!("{slug}.example.com")),
            subdomain: Set(format!("{slug}.example.com")),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("environment should insert");
        (project.id, environment.id)
    }

    async fn provider_ids_for(
        service: &NotificationRoutingService,
        severity: NotificationSeverity,
        query: RouteQuery,
    ) -> HashSet<i32> {
        service
            .resolve_provider_models(severity, &query)
            .await
            .expect("routing should resolve")
            .into_iter()
            .map(|provider| provider.id)
            .collect()
    }

    #[tokio::test]
    async fn routes_filtered_by_project_and_source_reach_only_their_channels() {
        let test_db = routing_test_database_or_skip!();
        let db = test_db.db.as_ref();
        let now = Utc::now();
        let insert_provider = |name: &'static str| notification_providers::ActiveModel {
            name: Set(name.to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let status = insert_provider("status channel")
            .insert(db)
            .await
            .expect("provider");
        let alerts = insert_provider("alerts channel")
            .insert(db)
            .await
            .expect("provider");
        let infra = insert_provider("infra channel")
            .insert(db)
            .await
            .expect("provider");
        let (shop, shop_production) = insert_project(db, "shop").await;
        let (blog, blog_production) = insert_project(db, "blog").await;
        let service = NotificationRoutingService::new(test_db.connection_arc());

        let status_route = service
            .create(CreateNotificationRoute {
                name: "Shop uptime, production".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![status.id],
                projects: vec![row(shop, Some(shop_production))],
                sources: vec!["uptime".to_string()],
            })
            .await
            .expect("project and source route should create");
        assert!(status_route.project_filter);
        assert_eq!(
            status_route.projects,
            vec![row(shop, Some(shop_production))]
        );
        assert_eq!(status_route.sources, vec![NotificationSource::Uptime]);
        service
            .create(CreateNotificationRoute {
                name: "Blog cron and errors".to_string(),
                enabled: true,
                min_severity: "warning".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![alerts.id],
                projects: vec![row(blog, None)],
                sources: vec!["cron_monitor".to_string(), "error_tracking".to_string()],
            })
            .await
            .expect("project route should create");
        service
            .create(CreateNotificationRoute {
                name: "Platform".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![infra.id],
                sources: vec!["platform".to_string()],
                ..Default::default()
            })
            .await
            .expect("source-only route should create");

        let warning = NotificationSeverity::Warning;
        let uptime = Some(NotificationSource::Uptime);
        assert_eq!(
            provider_ids_for(
                &service,
                warning,
                notification_in(Some(shop), Some(shop_production), uptime)
            )
            .await,
            HashSet::from([status.id])
        );
        assert!(
            provider_ids_for(
                &service,
                warning,
                notification_in(Some(blog), Some(blog_production), uptime)
            )
            .await
            .is_empty(),
            "uptime of a project no route forwards reaches nobody"
        );
        assert_eq!(
            provider_ids_for(
                &service,
                warning,
                notification_in(
                    Some(blog),
                    Some(blog_production),
                    Some(NotificationSource::ErrorTracking)
                )
            )
            .await,
            HashSet::from([alerts.id])
        );
        assert!(
            provider_ids_for(
                &service,
                NotificationSeverity::Info,
                notification_in(Some(blog), None, Some(NotificationSource::CronMonitor))
            )
            .await
            .is_empty(),
            "the severity range still applies to a filtered route"
        );
        assert_eq!(
            provider_ids_for(
                &service,
                warning,
                notification_in(None, None, Some(NotificationSource::Platform))
            )
            .await,
            HashSet::from([infra.id]),
            "a notification without a project reaches only routes without a project filter"
        );
        assert!(
            provider_ids_for(&service, warning, notification_in(Some(shop), None, None))
                .await
                .is_empty(),
            "a notification without a source skips source-filtered routes"
        );

        let coverage = service
            .coverage(warning, &RouteQuery::partial(Some(shop), None, uptime))
            .await
            .expect("coverage should resolve");
        assert_eq!(coverage.route_ids, vec![status_route.id]);
        assert_eq!(coverage.provider_ids, vec![status.id]);

        assert!(matches!(
            service
                .create(CreateNotificationRoute {
                    name: "Unknown source".to_string(),
                    enabled: true,
                    min_severity: "debug".to_string(),
                    max_severity: "emergency".to_string(),
                    provider_ids: vec![status.id],
                    sources: vec!["backup".to_string()],
                    ..Default::default()
                })
                .await,
            Err(NotificationRouteError::InvalidSource { .. })
        ));
        assert!(matches!(
            service
                .create(CreateNotificationRoute {
                    name: "Missing project".to_string(),
                    enabled: true,
                    min_severity: "debug".to_string(),
                    max_severity: "emergency".to_string(),
                    provider_ids: vec![status.id],
                    projects: vec![row(i32::MAX, None)],
                    ..Default::default()
                })
                .await,
            Err(NotificationRouteError::ProjectNotFound { project_id }) if project_id == i32::MAX
        ));
        assert!(matches!(
            service
                .create(CreateNotificationRoute {
                    name: "Environment of another project".to_string(),
                    enabled: true,
                    min_severity: "debug".to_string(),
                    max_severity: "emergency".to_string(),
                    provider_ids: vec![status.id],
                    projects: vec![row(shop, Some(blog_production))],
                    ..Default::default()
                })
                .await,
            Err(NotificationRouteError::EnvironmentNotFound { project_id, environment_id })
                if project_id == shop && environment_id == blog_production
        ));
        // A whole-project row makes its environment rows redundant, but a foreign one is still refused.
        assert!(matches!(
            service
                .create(CreateNotificationRoute {
                    name: "Whole project with a foreign environment".to_string(),
                    enabled: true,
                    min_severity: "debug".to_string(),
                    max_severity: "emergency".to_string(),
                    provider_ids: vec![status.id],
                    projects: vec![row(shop, None), row(shop, Some(blog_production))],
                    ..Default::default()
                })
                .await,
            Err(NotificationRouteError::EnvironmentNotFound { project_id, environment_id })
                if project_id == shop && environment_id == blog_production
        ));
        assert!(matches!(
            service
                .update(
                    status_route.id,
                    UpdateNotificationRoute {
                        projects: Some(vec![row(shop, None), row(shop, Some(i32::MAX))]),
                        ..Default::default()
                    },
                )
                .await,
            Err(NotificationRouteError::EnvironmentNotFound { project_id, environment_id })
                if project_id == shop && environment_id == i32::MAX
        ));
        let whole = service
            .create(CreateNotificationRoute {
                name: "Whole shop".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![status.id],
                projects: vec![row(shop, None), row(shop, Some(shop_production))],
                ..Default::default()
            })
            .await
            .expect("an own redundant environment row should be accepted");
        assert_eq!(whole.projects, vec![row(shop, None)]);
        service
            .delete(whole.id)
            .await
            .expect("the whole-project route should delete");

        // Clearing both filters makes the route forward everything again.
        let cleared = service
            .update(
                status_route.id,
                UpdateNotificationRoute {
                    projects: Some(Vec::new()),
                    sources: Some(Vec::new()),
                    ..Default::default()
                },
            )
            .await
            .expect("filters should clear");
        assert!(!cleared.project_filter);
        assert!(cleared.projects.is_empty());
        assert!(cleared.sources.is_empty());
        assert!(
            provider_ids_for(&service, warning, notification_in(None, None, None))
                .await
                .contains(&status.id)
        );

        test_db
            .cleanup_all_tables()
            .await
            .expect("filter test data should clean up");
    }

    #[tokio::test]
    async fn a_route_update_during_resolution_is_seen_whole_or_not_at_all() {
        let test_db = routing_test_database_or_skip!();
        let db = test_db.db.as_ref();
        let now = Utc::now();
        let insert_provider = |name: &'static str| notification_providers::ActiveModel {
            name: Set(name.to_string()),
            provider_type: Set("webhook".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let operations = insert_provider("operations webhook")
            .insert(db)
            .await
            .expect("provider");
        let project_b_hook = insert_provider("project B webhook")
            .insert(db)
            .await
            .expect("provider");
        let (project_a, _) = insert_project(db, "project-a").await;
        let (project_b, _) = insert_project(db, "project-b").await;
        let service = NotificationRoutingService::new(test_db.connection_arc());
        let route = service
            .create(CreateNotificationRoute {
                name: "Everything to operations".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![operations.id],
                ..Default::default()
            })
            .await
            .expect("route should create");

        // While a project A alert is being resolved, an admin narrows the
        // route to project B and points it at B's webhook in one save.
        let editor = service.clone();
        let (_, providers) = service
            .routed_providers_between(
                Some(NotificationSeverity::Critical),
                &notification_in(Some(project_a), None, None),
                || async move {
                    editor
                        .update(
                            route.id,
                            UpdateNotificationRoute {
                                provider_ids: Some(vec![project_b_hook.id]),
                                projects: Some(vec![row(project_b, None)]),
                                ..Default::default()
                            },
                        )
                        .await
                        .expect("route should update");
                },
            )
            .await
            .expect("routing should resolve");
        let reached: Vec<i32> = providers.iter().map(|provider| provider.id).collect();
        assert_eq!(
            reached,
            vec![operations.id],
            "project A's alert follows the route as it was when resolution began, \
             never the old filter with the new destinations"
        );
        assert!(
            provider_ids_for(
                &service,
                NotificationSeverity::Critical,
                notification_in(Some(project_a), None, None)
            )
            .await
            .is_empty(),
            "after the update, project A's alerts reach nobody"
        );

        test_db
            .cleanup_all_tables()
            .await
            .expect("snapshot test data should clean up");
    }

    #[tokio::test]
    async fn a_route_whose_projects_are_deleted_stops_forwarding_instead_of_widening() {
        let test_db = routing_test_database_or_skip!();
        let db = test_db.db.as_ref();
        let now = Utc::now();
        let provider = notification_providers::ActiveModel {
            name: Set("project channel".to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("provider should insert");
        let (project_id, environment_id) = insert_project(db, "gone").await;
        let service = NotificationRoutingService::new(test_db.connection_arc());
        let route = service
            .create(CreateNotificationRoute {
                name: "Gone project".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![provider.id],
                projects: vec![row(project_id, Some(environment_id))],
                ..Default::default()
            })
            .await
            .expect("route should create");

        projects::Entity::delete_by_id(project_id)
            .exec(db)
            .await
            .expect("project should delete");

        let reloaded = service.get(route.id).await.expect("route should remain");
        assert!(
            reloaded.projects.is_empty(),
            "rows cascade with the project"
        );
        assert!(reloaded.project_filter, "the route stays narrowed");
        for query in [
            notification_in(None, None, None),
            notification_in(Some(project_id), Some(environment_id), None),
            RouteQuery::any(),
        ] {
            assert!(
                provider_ids_for(&service, NotificationSeverity::Critical, query)
                    .await
                    .is_empty(),
                "a route whose projects are gone must not widen to every project"
            );
        }

        test_db
            .cleanup_all_tables()
            .await
            .expect("deleted project test data should clean up");
    }

    #[tokio::test]
    async fn a_combined_notification_reaches_each_destination_of_its_sources_once() {
        let test_db = routing_test_database_or_skip!();
        let db = test_db.db.as_ref();
        let now = Utc::now();
        let insert_provider = |name: &'static str| notification_providers::ActiveModel {
            name: Set(name.to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let shared = insert_provider("shared channel")
            .insert(db)
            .await
            .expect("provider");
        let deploys = insert_provider("deploy channel")
            .insert(db)
            .await
            .expect("provider");
        let metrics = insert_provider("metrics channel")
            .insert(db)
            .await
            .expect("provider");
        let service = NotificationRoutingService::new(test_db.connection_arc());
        for (name, provider_id, sources) in [
            (
                "Shared, both kinds",
                shared.id,
                vec!["deployment", "metric_alert"],
            ),
            ("Shared, everything", shared.id, vec![]),
            ("Deployments", deploys.id, vec!["deployment"]),
            ("Metric alerts", metrics.id, vec!["metric_alert"]),
        ] {
            service
                .create(CreateNotificationRoute {
                    name: name.to_string(),
                    enabled: true,
                    min_severity: "debug".to_string(),
                    max_severity: "emergency".to_string(),
                    provider_ids: vec![provider_id],
                    sources: sources.into_iter().map(str::to_string).collect(),
                    ..Default::default()
                })
                .await
                .expect("route should create");
        }

        for (primary, extra) in [
            (
                NotificationSource::Deployment,
                NotificationSource::MetricAlert,
            ),
            (
                NotificationSource::MetricAlert,
                NotificationSource::Deployment,
            ),
        ] {
            let mut recovery = Notification::new("Resolved: 2 alarms", "Both cleared");
            recovery.source = Some(primary);
            recovery.extra_sources = vec![extra];
            let reached: Vec<i32> = service
                .resolve_provider_models(
                    NotificationSeverity::Info,
                    &RouteQuery::for_notification(&recovery),
                )
                .await
                .expect("routing should resolve")
                .into_iter()
                .map(|provider| provider.id)
                .collect();
            let mut sorted = reached.clone();
            sorted.sort_unstable();
            let mut expected = vec![shared.id, deploys.id, metrics.id];
            expected.sort_unstable();
            assert_eq!(
                sorted, expected,
                "{primary}+{extra}: each destination once, including the one per source"
            );
        }

        let mut lifecycle_only = Notification::new("Resolved: restart", "Cleared");
        lifecycle_only.source = Some(NotificationSource::Deployment);
        assert_eq!(
            provider_ids_for(
                &service,
                NotificationSeverity::Info,
                RouteQuery::for_notification(&lifecycle_only)
            )
            .await,
            HashSet::from([shared.id, deploys.id]),
            "a single-source notification still skips the other source's destination"
        );

        test_db
            .cleanup_all_tables()
            .await
            .expect("combined notification test data should clean up");
    }

    #[tokio::test]
    async fn soft_deleted_environments_and_projects_leave_the_route_editable() {
        let test_db = routing_test_database_or_skip!();
        let db = test_db.db.as_ref();
        let now = Utc::now();
        let provider = notification_providers::ActiveModel {
            name: Set("project channel".to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("provider should insert");
        let (shop, shop_production) = insert_project(db, "shop").await;
        let (blog, blog_production) = insert_project(db, "blog").await;
        let (gone, _) = insert_project(db, "gone").await;
        let staging = environments::ActiveModel {
            project_id: Set(shop),
            name: Set("staging".to_string()),
            slug: Set("shop-staging".to_string()),
            host: Set("shop-staging.example.com".to_string()),
            subdomain: Set("shop-staging.example.com".to_string()),
            upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("environment should insert");
        let service = NotificationRoutingService::new(test_db.connection_arc());
        let route = service
            .create(CreateNotificationRoute {
                name: "Shop and blog".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![provider.id],
                projects: vec![
                    row(shop, Some(shop_production)),
                    row(shop, Some(staging.id)),
                    row(blog, Some(blog_production)),
                    row(gone, None),
                ],
                ..Default::default()
            })
            .await
            .expect("route should create");

        let mut retired: environments::ActiveModel = staging.into();
        retired.deleted_at = Set(Some(now));
        retired
            .update(db)
            .await
            .expect("environment should soft-delete");
        let mut deleted: projects::ActiveModel = projects::Entity::find_by_id(gone)
            .one(db)
            .await
            .expect("project should load")
            .expect("project should exist")
            .into();
        deleted.is_deleted = Set(true);
        deleted
            .update(db)
            .await
            .expect("project should soft-delete");

        let reloaded = service.get(route.id).await.expect("route should load");
        assert_eq!(
            reloaded.projects,
            vec![
                row(shop, Some(shop_production)),
                row(blog, Some(blog_production))
            ],
            "rows of a soft-deleted environment or project are not shown"
        );
        let listed = service
            .list(1, 20)
            .await
            .expect("routes should list")
            .items
            .into_iter()
            .find(|listed| listed.id == route.id)
            .expect("the route should be listed");
        assert_eq!(listed.projects, reloaded.projects);

        // Saving back what the form shows succeeds instead of refusing the retired rows.
        let renamed = service
            .update(
                route.id,
                UpdateNotificationRoute {
                    name: Some("Shop and blog, renamed".to_string()),
                    projects: Some(reloaded.projects.clone()),
                    ..Default::default()
                },
            )
            .await
            .expect("the route should save with the rows it shows");
        assert_eq!(renamed.projects, reloaded.projects);
        assert!(provider_ids_for(
            &service,
            NotificationSeverity::Critical,
            notification_in(Some(shop), Some(shop_production), None)
        )
        .await
        .contains(&provider.id));

        test_db
            .cleanup_all_tables()
            .await
            .expect("soft delete test data should clean up");
    }

    async fn stored_enabled_columns(db: &DatabaseConnection, route_id: i32) -> (bool, bool) {
        let route = notification_routes::Entity::find_by_id(route_id)
            .one(db)
            .await
            .expect("route should load")
            .expect("route exists");
        (route.enabled, route.filtered_enabled)
    }

    /// What a binary from before the route filters delivers through: it reads
    /// only `enabled` and ignores the filters.
    async fn routes_an_older_binary_delivers_through(db: &DatabaseConnection) -> Vec<i32> {
        db.query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM notification_routes WHERE enabled ORDER BY id".to_string(),
        ))
        .await
        .expect("routes should list")
        .into_iter()
        .map(|row| row.try_get::<i32>("", "id").expect("an id"))
        .collect()
    }

    /// A binary-only rollback leaves this schema under a binary that ignores
    /// the filters: it must see a filtered route as disabled rather than
    /// forward every project's notifications through it.
    #[tokio::test]
    async fn an_older_binary_never_delivers_through_a_filtered_route() {
        let mut test_db = routing_test_database_or_skip!();
        let db = test_db.db.as_ref();
        let now = Utc::now();
        let provider = notification_providers::ActiveModel {
            name: Set("Rollback Slack".to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("provider should insert");
        let (project_id, _) = insert_project(db, "binary-rollback").await;
        let service = NotificationRoutingService::new(test_db.connection_arc());
        let create = |name: &str, projects: Vec<NotificationRouteProject>, sources: Vec<String>| {
            CreateNotificationRoute {
                name: name.to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![provider.id],
                projects,
                sources,
            }
        };
        let by_project = service
            .create(create("By project", vec![row(project_id, None)], vec![]))
            .await
            .expect("project route should create");
        let by_source = service
            .create(create("By source", vec![], vec!["uptime".to_string()]))
            .await
            .expect("source route should create");
        let everything = service
            .create(create("Everything", vec![], vec![]))
            .await
            .expect("unfiltered route should create");
        // The catch-all route of the provider was not created here; leave it out.
        let ours = [by_project.id, by_source.id, everything.id];

        assert!(by_project.enabled && by_source.enabled && everything.enabled);
        assert_eq!(
            stored_enabled_columns(db, by_project.id).await,
            (false, true)
        );
        assert_eq!(
            stored_enabled_columns(db, by_source.id).await,
            (false, true)
        );
        assert_eq!(
            stored_enabled_columns(db, everything.id).await,
            (true, false)
        );
        let older: Vec<i32> = routes_an_older_binary_delivers_through(db)
            .await
            .into_iter()
            .filter(|id| ours.contains(id))
            .collect();
        assert_eq!(older, vec![everything.id], "only the unfiltered route");

        // This binary still delivers through the filtered routes.
        let reached = service
            .coverage(
                NotificationSeverity::Error,
                &RouteQuery::partial(Some(project_id), None, Some(NotificationSource::Uptime)),
            )
            .await
            .expect("coverage should resolve")
            .route_ids;
        for id in ours {
            assert!(reached.contains(&id), "{id} in {reached:?}");
        }

        // Lifting the filter moves the state back to `enabled`; adding one moves it away.
        let lifted = service
            .update(
                by_source.id,
                UpdateNotificationRoute {
                    sources: Some(vec![]),
                    ..Default::default()
                },
            )
            .await
            .expect("filter should lift");
        assert!(lifted.enabled);
        assert_eq!(
            stored_enabled_columns(db, by_source.id).await,
            (true, false)
        );
        let narrowed = service
            .update(
                everything.id,
                UpdateNotificationRoute {
                    projects: Some(vec![row(project_id, None)]),
                    ..Default::default()
                },
            )
            .await
            .expect("filter should apply");
        assert!(narrowed.enabled);
        assert_eq!(
            stored_enabled_columns(db, everything.id).await,
            (false, true)
        );

        // Disabling a filtered route clears both columns.
        let disabled = service
            .update(
                by_project.id,
                UpdateNotificationRoute {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("route should disable");
        assert!(!disabled.enabled);
        assert_eq!(
            stored_enabled_columns(db, by_project.id).await,
            (false, false)
        );

        // An older binary re-enabled a filtered route: it stays filtered here.
        db.execute_unprepared(&format!(
            "UPDATE notification_routes SET enabled = TRUE WHERE id = {}",
            by_project.id
        ))
        .await
        .expect("older binary write");
        let reenabled = service.get(by_project.id).await.expect("route loads");
        assert!(reenabled.enabled && reenabled.project_filter);
        let elsewhere = service
            .coverage(
                NotificationSeverity::Error,
                &RouteQuery::partial(Some(project_id + 1_000), None, None),
            )
            .await
            .expect("coverage should resolve");
        assert!(!elsewhere.route_ids.contains(&by_project.id));

        test_db.cleanup().await;
    }

    #[tokio::test]
    async fn route_filters_migration_applies_and_reverts() {
        let mut test_db = routing_test_database_or_skip!();
        let migrations = Migrator::migrations();
        let migration_index = migrations
            .iter()
            .position(|migration| migration.name() == "m20261222_000001_notification_route_filters")
            .expect("notification route filters migration must be registered");
        let migrations_to_remove = (migrations.len() - migration_index) as u32;
        let now = Utc::now();
        let provider = notification_providers::ActiveModel {
            name: Set("Existing Slack".to_string()),
            provider_type: Set("slack".to_string()),
            config: Set("test-config".to_string()),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("provider should insert");
        let service = NotificationRoutingService::new(test_db.connection_arc());
        let route = service
            .create(CreateNotificationRoute {
                name: "Existing route".to_string(),
                enabled: true,
                min_severity: "warning".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![provider.id],
                sources: vec!["uptime".to_string()],
                ..Default::default()
            })
            .await
            .expect("route should create");
        let (project_id, _) = insert_project(test_db.db.as_ref(), "rollback").await;
        let project_route = service
            .create(CreateNotificationRoute {
                name: "One project".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![provider.id],
                projects: vec![row(project_id, None)],
                ..Default::default()
            })
            .await
            .expect("project route should create");
        let unfiltered_route = service
            .create(CreateNotificationRoute {
                name: "Everything".to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![provider.id],
                ..Default::default()
            })
            .await
            .expect("unfiltered route should create");

        Migrator::down(test_db.db.as_ref(), Some(migrations_to_remove))
            .await
            .expect("route filters migration should revert");
        let columns: Vec<String> = test_db
            .db
            .query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = 'notification_routes'"
                    .to_string(),
            ))
            .await
            .expect("columns should list")
            .into_iter()
            .map(|row| {
                row.try_get::<String>("", "column_name")
                    .expect("column name")
            })
            .collect();
        assert!(!columns.contains(&"sources".to_string()), "{columns:?}");
        assert!(
            !columns.contains(&"project_filter".to_string()),
            "{columns:?}"
        );
        assert!(
            !columns.contains(&"filtered_enabled".to_string()),
            "{columns:?}"
        );
        assert!(notification_route_projects::Entity::find()
            .one(test_db.db.as_ref())
            .await
            .is_err());

        Migrator::up(test_db.db.as_ref(), None)
            .await
            .expect("route filters migration should apply again");
        let reapplied = service
            .get(route.id)
            .await
            .expect("route survives the round trip");
        assert!(
            reapplied.sources.is_empty(),
            "a reverted filter comes back unfiltered"
        );
        assert!(!reapplied.project_filter);
        assert_eq!(reapplied.provider_ids, vec![provider.id]);
        for filtered in [route.id, project_route.id] {
            assert!(
                !service.get(filtered).await.expect("route survives").enabled,
                "a route that lost its filters is disabled rather than widened to every project"
            );
        }
        assert!(
            service
                .get(unfiltered_route.id)
                .await
                .expect("route survives")
                .enabled,
            "a route without filters keeps forwarding"
        );
        assert!(
            test_db
                .db
                .execute_unprepared(&format!(
                    "UPDATE notification_routes SET sources = ARRAY['backup'] WHERE id = {}",
                    route.id
                ))
                .await
                .is_err(),
            "the CHECK refuses an unknown source"
        );
        assert!(
            test_db
                .db
                .execute_unprepared(&format!(
                    "UPDATE notification_routes SET sources = ARRAY[]::TEXT[] WHERE id = {}",
                    route.id
                ))
                .await
                .is_err(),
            "the CHECK refuses an empty filter, which would match nothing"
        );

        test_db.cleanup().await;
    }
}
