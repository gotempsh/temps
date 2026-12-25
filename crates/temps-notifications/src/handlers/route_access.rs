// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which projects a caller may act on through notification routes and
//! providers.
//!
//! A route forwards its projects' notifications to its providers, so a caller
//! confined to some projects (a project-scoped credential, a plugin's grant,
//! a team membership that hides some project) must never read, test, redirect
//! or create delivery for a route whose projects they cannot all access. A
//! route without a project filter forwards every project's notifications, and
//! platform ones, so only a caller confined to nothing may change it: an
//! administrator, or a member no project is hidden from. Every route and
//! provider handler decides through this module.

use super::notification_route_problem;
use crate::routing::{
    AuthorizedRouteProjects, CatchAllScope, NotificationRoute, NotificationRouteError,
    NotificationRoutePage, NotificationRouteProject, NotificationRoutingService, RouteListFilter,
    RouteVisibility,
};
use crate::services::ProviderChangeApproval;
use axum::http::StatusCode;
use std::sync::Arc;
use temps_authz::{project_access_guard, project_scope_guard, AuthContext, Permission};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::ProjectAccessChecker;
use tracing::error;

type Checker = Option<Arc<dyn ProjectAccessChecker>>;

const PROJECT_ACCESS_DENIED: &str = "https://temps.sh/probs/project-access-denied";

/// How many projects are asked about at once: when a project access checker
/// cannot name the ones it hides, and when a new provider's starting route is
/// given the projects its creator may access. Small under test, so a test
/// instance with a few dozen projects is read in several batches.
const ACCESS_CHECK_BATCH: u64 = if cfg!(test) { 40 } else { 500 };

/// What confines a caller to some projects; `None` from [`restriction`] when
/// nothing does.
pub(super) struct Restriction {
    credential_project: Option<i32>,
    granted: Option<Vec<i32>>,
    membership: Option<Membership>,
}

/// A member whose projects an access checker decides, with the projects it
/// names as hidden from them, in id order: `None` when it cannot name them.
///
/// The hidden projects are read for this request, while the checker may
/// answer about one project from a cache that outlives a removal from a team
/// made on another node. What is decided here is stored (a route's projects,
/// where a provider's routes deliver), so a project named hidden stays denied
/// whatever the cached answer says.
struct Membership {
    checker: Arc<dyn ProjectAccessChecker>,
    user_id: i32,
    hidden: Option<Vec<i32>>,
}

impl Membership {
    fn hides(&self, project_id: i32) -> bool {
        self.hidden
            .as_ref()
            .is_some_and(|hidden| hidden.binary_search(&project_id).is_ok())
    }
}

/// The limits the project guards apply to `auth`, or `None` when none does:
/// an administrator, no team membership to check, or a member the access
/// checker hides no project from. That member may access every project, so
/// they are confined to nothing, as before routes had a project filter; a
/// registered checker alone confines nobody. A checker that cannot name the
/// projects it hides is asked about each project instead, so its members stay
/// confined. Fails closed (500) when the checker cannot be asked.
pub(super) async fn restriction(
    auth: &AuthContext,
    checker: &Checker,
) -> Result<Option<Restriction>, Problem> {
    let credential_project = auth.project_id();
    let granted = auth.delegated_project_filter(&Permission::NotificationProvidersRead);
    let membership = match (checker, auth.user_id_opt()) {
        (Some(checker), Some(user_id))
            if !auth.is_deployment_token() && !auth.bypasses_project_membership() =>
        {
            let hidden = checker
                .hidden_project_ids(user_id)
                .await
                .map_err(|error| access_check_failed(user_id, error.as_ref()))?
                .map(|mut hidden| {
                    hidden.sort_unstable();
                    hidden.dedup();
                    hidden
                });
            if hidden.as_ref().is_some_and(Vec::is_empty) {
                None
            } else {
                Some(Membership {
                    checker: checker.clone(),
                    user_id,
                    hidden,
                })
            }
        }
        _ => None,
    };
    if credential_project.is_none() && granted.is_none() && membership.is_none() {
        Ok(None)
    } else {
        Ok(Some(Restriction {
            credential_project,
            granted,
            membership,
        }))
    }
}

impl Restriction {
    /// The ones of `project_ids` the caller may access, in id order. A
    /// project the checker named hidden for this request is never one of
    /// them, even when its answer about that project alone (possibly cached)
    /// allows it. Fails closed (500) when team membership cannot be checked.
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
        if let Some(membership) = &self.membership {
            let access = membership
                .checker
                .user_can_access_projects(membership.user_id, &project_ids)
                .await
                .map_err(|error| access_check_failed(membership.user_id, error.as_ref()))?;
            project_ids.retain(|project_id| {
                access.get(project_id).copied().unwrap_or(false) && !membership.hides(*project_id)
            });
        }
        Ok(project_ids)
    }

    /// Refuses unless the caller may access every one of `project_ids`
    /// (sorted, each once), asking about team membership once for all of them.
    async fn require_access(
        &self,
        auth: &AuthContext,
        checker: &Checker,
        project_ids: &[i32],
    ) -> Result<(), Problem> {
        let accessible = self.accessible(project_ids.to_vec()).await?;
        match project_ids
            .iter()
            .find(|project_id| accessible.binary_search(project_id).is_err())
        {
            None => Ok(()),
            Some(denied) => Err(project_refusal(auth, checker, *denied).await),
        }
    }

    /// The projects a credential or a plugin's grant names, when one does;
    /// team membership may narrow them further.
    fn named_projects(&self) -> Option<Vec<i32>> {
        match (self.credential_project, &self.granted) {
            (Some(own), Some(granted)) => {
                Some(granted.iter().copied().filter(|id| *id == own).collect())
            }
            (Some(own), None) => Some(vec![own]),
            (None, Some(granted)) => Some(granted.clone()),
            (None, None) => None,
        }
    }

    /// The routes a list counts and pages through for this caller. It only
    /// selects them: the caller's access to the projects of the page read is
    /// checked by [`Self::visible`] before any is shown.
    async fn list_filter(
        &self,
        routing: &NotificationRoutingService,
    ) -> Result<RouteListFilter, Problem> {
        if let Some(named) = self.named_projects() {
            return Ok(RouteListFilter::Only(self.accessible(named).await?));
        }
        let Some(membership) = &self.membership else {
            return Ok(RouteListFilter::All);
        };
        if let Some(hidden) = &membership.hidden {
            return Ok(RouteListFilter::Hiding(hidden.clone()));
        }
        // A checker that decides single projects but cannot name the hidden
        // ones: counting every route would tell the caller how many exist.
        let mut hidden = Vec::new();
        let mut after = None;
        loop {
            let batch = routing
                .referenced_project_ids_after(after, ACCESS_CHECK_BATCH)
                .await
                .map_err(notification_route_problem)?;
            let Some(last) = batch.last().copied() else {
                break;
            };
            after = Some(last);
            let accessible = self.accessible(batch.clone()).await?;
            hidden.extend(
                batch
                    .into_iter()
                    .filter(|project_id| accessible.binary_search(project_id).is_err()),
            );
        }
        Ok(RouteListFilter::Hiding(hidden))
    }

    /// The ones of `project_ids` a route read may show this caller.
    async fn visible(&self, project_ids: Vec<i32>) -> Result<RouteVisibility, Problem> {
        Ok(RouteVisibility::Only(
            self.accessible(project_ids).await?.into_iter().collect(),
        ))
    }
}

/// The refusal when a caller's project access could not be checked.
fn access_check_failed(user_id: i32, error: &(dyn std::error::Error + Send + Sync)) -> Problem {
    error!(user_id, error = %error, "Could not check project access for notification routes; denying");
    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
        .type_(super::NOTIFICATION_ROUTE_PROBLEM_TYPE)
        .title("Notification route access check failed")
        .detail("Could not check which projects' notifications you can access")
        .build()
}

/// Refuses a coverage question about a project the caller cannot access. It
/// is a read of one project, so the project guards answer it as they do for
/// any other read; what is stored goes through [`authorize_stored_projects`].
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

/// Refuses projects a route would store, or already stores, unless the caller
/// may access each: a route filtered to a project sends that project's
/// notifications to the route's destinations, so a caller confined to some
/// projects must not name another, nor change a route that forwards one.
///
/// The credential's and a plugin's own limits are checked per project, as the
/// project guards do, without a query. Team membership is asked once for all
/// of them, and a project the checker names hidden for this request is
/// refused whatever a cached answer about it says ([`Membership`]).
async fn authorize_stored_projects(
    auth: &AuthContext,
    checker: &Checker,
    restriction: Option<&Restriction>,
    project_ids: &[i32],
) -> Result<(), Problem> {
    for project_id in project_ids {
        project_scope_guard!(auth, *project_id);
        if let Some(refused) = auth.refuse_delegated_project(*project_id) {
            return Err(refused);
        }
    }
    match restriction {
        Some(restriction) => restriction.require_access(auth, checker, project_ids).await,
        None => Ok(()),
    }
}

/// The refusal for `project_id`, which the caller may not access: the one the
/// project guards give, so a refused save reads like any other refused
/// project. They can let it through when the answer they are given is an
/// older cached one; the refusal then says the same as theirs.
async fn project_refusal(auth: &AuthContext, checker: &Checker, project_id: i32) -> Problem {
    async fn guards(auth: &AuthContext, checker: &Checker, project_id: i32) -> Result<(), Problem> {
        project_scope_guard!(auth, project_id);
        project_access_guard!(auth, project_id, *checker);
        Ok(())
    }
    match guards(auth, checker, project_id).await {
        Err(refused) => refused,
        Ok(()) => ErrorBuilder::new(StatusCode::FORBIDDEN)
            .type_(PROJECT_ACCESS_DENIED)
            .title("Project Access Denied")
            .detail("Your team membership does not include access to this project")
            .permission_denial(
                temps_core::problemdetails::PermissionDenialKind::ProjectAccess,
                None,
            )
            .build(),
    }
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
/// they cannot access, or none at all (every project). A filter naming more
/// projects than a route may is refused for anyone, before access is asked.
pub(super) async fn authorize_requested_projects(
    auth: &AuthContext,
    checker: &Checker,
    requested: &[NotificationRouteProject],
) -> Result<(), Problem> {
    let restriction = restriction(auth, checker).await?;
    if requested.is_empty() && restriction.is_some() {
        return Err(every_project_refused(
            "A route without projects".to_string(),
        ));
    }
    // Before any project is asked about: a route names at most
    // `MAX_PROJECTS`, so a longer list is refused as the service would
    // refuse it, without one access check per listed project first.
    let mut project_ids: Vec<i32> = requested.iter().map(|row| row.project_id).collect();
    project_ids.sort_unstable();
    project_ids.dedup();
    let max = NotificationRoutingService::MAX_PROJECTS;
    if project_ids.len() > max {
        return Err(notification_route_problem(
            NotificationRouteError::TooManyProjects {
                count: project_ids.len(),
                max,
            },
        ));
    }
    authorize_stored_projects(auth, checker, restriction.as_ref(), &project_ids).await
}

/// One page of the routes this caller may see. Access is checked for the
/// projects of the routes on the page, not for every project some route of
/// the instance forwards.
pub(super) async fn list_routes(
    auth: &AuthContext,
    checker: &Checker,
    routing: &NotificationRoutingService,
    page: u64,
    page_size: u64,
) -> Result<NotificationRoutePage, Problem> {
    let Some(restriction) = restriction(auth, checker).await? else {
        return routing
            .list(page, page_size)
            .await
            .map_err(notification_route_problem);
    };
    let filter = restriction.list_filter(routing).await?;
    let read = routing
        .read_page(page, page_size, &filter)
        .await
        .map_err(notification_route_problem)?;
    let visibility = restriction.visible(read.project_ids()).await?;
    Ok(read.show(&visibility))
}

/// Route `route_id` as this caller may see it, checking access to the
/// projects of that route only; not found when it forwards only projects
/// they cannot see.
pub(super) async fn read_route(
    auth: &AuthContext,
    checker: &Checker,
    routing: &NotificationRoutingService,
    route_id: i32,
) -> Result<NotificationRoute, Problem> {
    let read = routing
        .read_route(route_id)
        .await
        .map_err(notification_route_problem)?;
    let visibility = match restriction(auth, checker).await? {
        Some(restriction) => restriction.visible(read.project_ids()).await?,
        None => RouteVisibility::All,
    };
    read.show(&visibility).map_err(notification_route_problem)
}

/// Authorizes changing, deleting or testing route `route_id`, and returns
/// what it forwards (its projects, and whether it has a project filter),
/// which the service compares again under its lock. A route forwarding only
/// projects the caller cannot see is not found (as its detail is); one also
/// forwarding such a project, or every project, is refused.
///
/// Its projects are those of every stored row. A row whose environment is
/// deleted is shown to nobody, yet forwards again once the environment is
/// restored: a caller without access to its project must not choose where
/// that project's notifications then go.
pub(super) async fn authorize_route(
    auth: &AuthContext,
    checker: &Checker,
    routing: &NotificationRoutingService,
    route_id: i32,
) -> Result<AuthorizedRouteProjects, Problem> {
    let route = routing
        .read_route(route_id)
        .await
        .map_err(notification_route_problem)?;
    let authorized = route.authorized();
    let project_ids = authorized.project_ids().to_vec();
    let Some(restriction) = restriction(auth, checker).await? else {
        return Ok(authorized);
    };
    if !route.project_filter() {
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
    authorize_stored_projects(auth, checker, Some(&restriction), &project_ids).await?;
    Ok(authorized)
}

/// Authorizes changing or deleting provider `provider_id` (its destination,
/// its name, whether it is enabled): that changes where every route using it
/// delivers, so a confined caller needs access to every project those routes
/// forward, and none of them may forward every project. The same holds for the
/// route the provider was created with, which is renamed and deleted with it.
///
/// Returns what was approved, which the service compares with the routes again
/// under its locks: one can gain a project between this check and the write.
pub(super) async fn authorize_provider_change(
    auth: &AuthContext,
    checker: &Checker,
    routing: &NotificationRoutingService,
    provider_id: i32,
) -> Result<ProviderChangeApproval, Problem> {
    let Some(restriction) = restriction(auth, checker).await? else {
        return Ok(ProviderChangeApproval::EveryProject);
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
    Ok(ProviderChangeApproval::Projects(accessible))
}

/// What the route created with a caller's new provider forwards: every
/// notification for a caller confined to nothing, otherwise exactly the
/// projects they may access.
///
/// The projects are read and asked about in batches, and only as many are
/// kept as a route may name: an instance with many projects costs this
/// request a count, not a list of them all.
pub(super) async fn catch_all_scope(
    auth: &AuthContext,
    checker: &Checker,
    routing: &NotificationRoutingService,
) -> Result<CatchAllScope, Problem> {
    let Some(restriction) = restriction(auth, checker).await? else {
        return Ok(CatchAllScope::Global);
    };
    let named = restriction.named_projects();
    let max = NotificationRoutingService::MAX_PROJECTS;
    let mut kept = Vec::new();
    let mut count = 0usize;
    let mut after = None;
    loop {
        let batch = routing
            .live_project_ids_after(after, named.as_deref(), ACCESS_CHECK_BATCH)
            .await
            .map_err(notification_route_problem)?;
        let Some(last) = batch.last().copied() else {
            break;
        };
        after = Some(last);
        let accessible = restriction.accessible(batch).await?;
        count += accessible.len();
        let room = max.saturating_sub(kept.len());
        kept.extend(accessible.into_iter().take(room));
    }
    Ok(if count > max {
        CatchAllScope::TooManyProjects { count }
    } else {
        CatchAllScope::Projects(kept)
    })
}

/// What the response to a new provider says about its starting route: nothing
/// when it forwards every notification, which projects it forwards when the
/// creator is confined to some, and why there is none when they can access no
/// project or more than one route may name.
pub(super) fn catch_all_notice(scope: &CatchAllScope, route_created: bool) -> Option<String> {
    let accessible = match scope {
        CatchAllScope::Global => return None,
        CatchAllScope::Projects(projects) => projects.len(),
        CatchAllScope::TooManyProjects { count } => *count,
    };
    let max = NotificationRoutingService::MAX_PROJECTS;
    Some(match (route_created, accessible) {
        (true, 1) => {
            "Its route forwards only the notifications of the 1 project you can access".to_string()
        }
        (true, count) => format!(
            "Its route forwards only the notifications of the {count} projects you can access"
        ),
        (false, 0) => "No route was created for this provider: you can access no project, so it receives no notifications until a route sends it some".to_string(),
        (false, count) => format!(
            "No route was created for this provider: you can access {count} projects and a route names at most {max}, so it receives no notifications until a route sends it some"
        ),
    })
}
