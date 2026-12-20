// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which projects a caller may act on through notification routes and
//! providers.
//!
//! A route forwards its projects' notifications to its providers, so a caller
//! confined to some projects (a project-scoped credential, a plugin's grant,
//! a team membership) must never read, test, redirect or create delivery for
//! a route whose projects they cannot all access. A route without a project
//! filter forwards every project's notifications, and platform ones, so only
//! a caller confined to nothing may change it. Every route and provider
//! handler decides through this module.

use super::notification_route_problem;
use crate::routing::{
    CatchAllScope, NotificationRoute, NotificationRouteError, NotificationRouteProject,
    NotificationRoutingService, RouteVisibility,
};
use axum::http::StatusCode;
use std::sync::Arc;
use temps_authz::{project_access_guard, project_scope_guard, AuthContext, Permission};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::ProjectAccessChecker;
use tracing::error;

type Checker = Option<Arc<dyn ProjectAccessChecker>>;

const PROJECT_ACCESS_DENIED: &str = "https://temps.sh/probs/project-access-denied";

/// What confines a caller to some projects; `None` from [`restriction`] when
/// nothing does.
pub(super) struct Restriction {
    credential_project: Option<i32>,
    granted: Option<Vec<i32>>,
    membership: Option<(Arc<dyn ProjectAccessChecker>, i32)>,
}

/// The limits the project guards apply to `auth`, or `None` when none does
/// (an administrator, or no team membership to check).
pub(super) fn restriction(auth: &AuthContext, checker: &Checker) -> Option<Restriction> {
    let credential_project = auth.project_id();
    let granted = auth.delegated_project_filter(&Permission::NotificationProvidersRead);
    let membership = match (checker, auth.user_id_opt()) {
        (Some(checker), Some(user_id))
            if !auth.is_deployment_token() && !auth.bypasses_project_membership() =>
        {
            Some((checker.clone(), user_id))
        }
        _ => None,
    };
    if credential_project.is_none() && granted.is_none() && membership.is_none() {
        None
    } else {
        Some(Restriction {
            credential_project,
            granted,
            membership,
        })
    }
}

impl Restriction {
    /// The ones of `project_ids` the caller may access. Fails closed (500)
    /// when team membership cannot be checked.
    pub(super) async fn accessible(&self, mut project_ids: Vec<i32>) -> Result<Vec<i32>, Problem> {
        project_ids.sort_unstable();
        project_ids.dedup();
        project_ids.retain(|project_id| {
            self.credential_project.is_none_or(|own| own == *project_id)
                && self
                    .granted
                    .as_ref()
                    .is_none_or(|granted| granted.contains(project_id))
        });
        if let Some((checker, user_id)) = &self.membership {
            let access = checker
                .user_can_access_projects(*user_id, &project_ids)
                .await
                .map_err(|error| {
                    error!(user_id, error = %error, "Could not check project access for notification routes; denying");
                    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .type_(super::NOTIFICATION_ROUTE_PROBLEM_TYPE)
                        .title("Notification route access check failed")
                        .detail("Could not check which projects' notifications you can access")
                        .build()
                })?;
            project_ids.retain(|project_id| access.get(project_id).copied().unwrap_or(false));
        }
        Ok(project_ids)
    }
}

/// Refuses a route project filter, or a coverage question, about a project
/// the caller cannot access: a route filtered to a project sends that
/// project's notifications to the route's destinations, so a caller confined
/// to some projects must not name another, nor edit a route that already
/// forwards one.
pub(super) async fn authorize_route_projects(
    auth: &AuthContext,
    checker: &Checker,
    project_ids: impl IntoIterator<Item = i32>,
) -> Result<(), Problem> {
    let mut project_ids: Vec<i32> = project_ids.into_iter().collect();
    project_ids.sort_unstable();
    project_ids.dedup();
    for project_id in project_ids {
        project_scope_guard!(auth, project_id);
        project_access_guard!(auth, project_id, *checker);
    }
    Ok(())
}

/// The refusal for a confined caller acting on something that forwards
/// every project's notifications.
fn every_project_refused(what: String) -> Problem {
    ErrorBuilder::new(StatusCode::FORBIDDEN)
        .type_(PROJECT_ACCESS_DENIED)
        .title("Project Access Denied")
        .detail(format!(
            "{what} forwards the notifications of every project, and your access is limited to some projects"
        ))
        .build()
}

/// Refuses a route project filter a confined caller may not save: a project
/// they cannot access, or none at all (every project).
pub(super) async fn authorize_requested_projects(
    auth: &AuthContext,
    checker: &Checker,
    requested: &[NotificationRouteProject],
) -> Result<(), Problem> {
    if requested.is_empty() && restriction(auth, checker).is_some() {
        return Err(every_project_refused(
            "A route without projects".to_string(),
        ));
    }
    authorize_route_projects(auth, checker, requested.iter().map(|row| row.project_id)).await
}

/// The projects a route read may show this caller.
pub(super) async fn route_visibility(
    auth: &AuthContext,
    checker: &Checker,
    routing: &NotificationRoutingService,
) -> Result<RouteVisibility, Problem> {
    let Some(restriction) = restriction(auth, checker) else {
        return Ok(RouteVisibility::All);
    };
    let referenced = routing
        .referenced_project_ids()
        .await
        .map_err(notification_route_problem)?;
    let visible = restriction.accessible(referenced).await?;
    Ok(RouteVisibility::Only(visible.into_iter().collect()))
}

/// The projects a route forwards now.
pub(super) fn route_project_ids(route: &NotificationRoute) -> Vec<i32> {
    let mut project_ids: Vec<i32> = route.projects.iter().map(|row| row.project_id).collect();
    project_ids.sort_unstable();
    project_ids.dedup();
    project_ids
}

/// Authorizes changing, deleting or testing route `route_id`, and returns
/// the projects it forwards, which the service compares again under its
/// lock. A route forwarding only projects the caller cannot see is not found
/// (as its detail is); one also forwarding such a project, or every project,
/// is refused.
pub(super) async fn authorize_route(
    auth: &AuthContext,
    checker: &Checker,
    routing: &NotificationRoutingService,
    route_id: i32,
) -> Result<Vec<i32>, Problem> {
    let route = routing
        .get(route_id)
        .await
        .map_err(notification_route_problem)?;
    let project_ids = route_project_ids(&route);
    let Some(restriction) = restriction(auth, checker) else {
        return Ok(project_ids);
    };
    if !route.project_filter {
        return Err(every_project_refused(format!(
            "Notification route {route_id}"
        )));
    }
    let accessible = restriction.accessible(project_ids.clone()).await?;
    if accessible.is_empty() && !project_ids.is_empty() {
        return Err(notification_route_problem(
            NotificationRouteError::RouteNotFound { route_id },
        ));
    }
    authorize_route_projects(auth, checker, project_ids.iter().copied()).await?;
    Ok(project_ids)
}

/// Authorizes changing or deleting provider `provider_id` (its destination,
/// its name, whether it is enabled): that changes where every route using it
/// delivers, so a confined caller needs access to every project those routes
/// forward, and none of them may forward every project.
pub(super) async fn authorize_provider_change(
    auth: &AuthContext,
    checker: &Checker,
    routing: &NotificationRoutingService,
    provider_id: i32,
) -> Result<(), Problem> {
    let Some(restriction) = restriction(auth, checker) else {
        return Ok(());
    };
    let routes = routing
        .routes_using_provider(provider_id)
        .await
        .map_err(notification_route_problem)?;
    if let Some(route) = routes.iter().find(|route| !route.project_filter) {
        return Err(every_project_refused(format!(
            "Notification route {} of provider {provider_id}",
            route.route_id
        )));
    }
    let forwarded: Vec<i32> = routes
        .iter()
        .flat_map(|route| route.project_ids.iter().copied())
        .collect();
    let accessible = restriction.accessible(forwarded.clone()).await?;
    if forwarded
        .iter()
        .any(|project_id| !accessible.contains(project_id))
    {
        return Err(ErrorBuilder::new(StatusCode::FORBIDDEN)
            .type_(PROJECT_ACCESS_DENIED)
            .title("Project Access Denied")
            .detail(format!(
                "Provider {provider_id} delivers the notifications of projects you cannot access"
            ))
            .build());
    }
    Ok(())
}

/// What the route created with a caller's new provider forwards: every
/// notification for a caller confined to nothing, otherwise exactly the
/// projects they may access.
pub(super) async fn catch_all_scope(
    auth: &AuthContext,
    checker: &Checker,
    routing: &NotificationRoutingService,
) -> Result<CatchAllScope, Problem> {
    let Some(restriction) = restriction(auth, checker) else {
        return Ok(CatchAllScope::Global);
    };
    let projects = routing
        .all_project_ids()
        .await
        .map_err(notification_route_problem)?;
    Ok(CatchAllScope::Projects(
        restriction.accessible(projects).await?,
    ))
}
