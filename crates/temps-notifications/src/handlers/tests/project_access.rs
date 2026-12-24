// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a caller confined to some projects may read and change when routes
//! and providers are shared with other projects, through the handlers.

use super::*;
use std::future::Future;
use std::pin::Pin;

type CheckError = Box<dyn std::error::Error + Send + Sync>;

/// Grants `allowed`, names `hidden` when it can, and records every project it
/// is asked about.
struct RecordingAccess {
    allowed: Vec<i32>,
    hidden: Option<Vec<i32>>,
    asked: Arc<Mutex<Vec<i32>>>,
}

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for RecordingAccess {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, CheckError> {
        self.asked.lock().expect("recorder").push(project_id);
        Ok(self.allowed.contains(&project_id))
    }

    async fn hidden_project_ids(&self, _user_id: i32) -> Result<Option<Vec<i32>>, CheckError> {
        Ok(self.hidden.clone())
    }
}

/// Four routes: one of the caller's project `own[0]`, one shared by `own[1]`
/// and `other[0]`, one of `other[1]` only, and one of `own[1]`.
struct SharedInstance {
    state: Arc<NotificationState>,
    own: [i32; 2],
    other: [i32; 2],
    routes: [i32; 4],
}

impl SharedInstance {
    async fn new(test_db: &TestDatabase, state: Arc<NotificationState>) -> Self {
        let db = test_db.db.as_ref();
        let mut projects = [0; 4];
        for (project, slug) in projects
            .iter_mut()
            .zip(["own-a", "own-b", "other-a", "other-b"])
        {
            *project = crate::routing::tests::insert_project(db, slug).await.0;
        }
        let [own_a, own_b, other_a, other_b] = projects;
        let provider = routeless_provider(&state, "shared-instance").await;
        let mut routes = [0; 4];
        for (route, (name, forwards)) in routes.iter_mut().zip([
            ("1 own", vec![whole(own_a)]),
            ("2 shared", vec![whole(own_b), whole(other_a)]),
            ("3 hidden", vec![whole(other_b)]),
            ("4 own", vec![whole(own_b)]),
        ]) {
            *route = admin_route(&state, name, provider, forwards).await;
        }
        Self {
            state,
            own: [own_a, own_b],
            other: [other_a, other_b],
            routes,
        }
    }

    /// The state for a member of the `own` projects, and what its checker is
    /// asked about.
    fn member(&self, hidden: Option<Vec<i32>>) -> (Arc<NotificationState>, Arc<Mutex<Vec<i32>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let checker = RecordingAccess {
            allowed: self.own.to_vec(),
            hidden,
            asked: asked.clone(),
        };
        let state = self
            .state
            .as_ref()
            .clone()
            .with_project_access_checker(Some(Arc::new(checker)));
        (Arc::new(state), asked)
    }

    /// The state for a member the checker hides exactly `hidden` from: it
    /// names them, and grants every other project.
    fn member_hidden_from(&self, hidden: Vec<i32>) -> Arc<NotificationState> {
        let checker = RecordingAccess {
            allowed: self
                .own
                .iter()
                .chain(&self.other)
                .copied()
                .filter(|project_id| !hidden.contains(project_id))
                .collect(),
            hidden: Some(hidden),
            asked: Arc::new(Mutex::new(Vec::new())),
        };
        Arc::new(
            self.state
                .as_ref()
                .clone()
                .with_project_access_checker(Some(Arc::new(checker))),
        )
    }
}

/// The projects asked about since the last call, sorted, each once.
fn take_asked(asked: &Mutex<Vec<i32>>) -> Vec<i32> {
    let mut asked = std::mem::take(&mut *asked.lock().expect("recorder"));
    asked.sort_unstable();
    asked.dedup();
    asked
}

fn sorted(mut ids: Vec<i32>) -> Vec<i32> {
    ids.sort_unstable();
    ids
}

async fn list_page(
    state: &Arc<NotificationState>,
    auth: temps_authz::AuthContext,
    page: u64,
    page_size: u64,
) -> serde_json::Value {
    let pagination: temps_core::PaginationParams =
        serde_json::from_value(serde_json::json!({"page": page, "page_size": page_size}))
            .expect("pagination parses");
    let (status, body) = outcome(
        list_notification_routes(State(state.clone()), RequireAuth(auth), Query(pagination)).await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn detail(state: &Arc<NotificationState>, id: i32) -> (StatusCode, serde_json::Value) {
    outcome(
        get_notification_route(
            State(state.clone()),
            Path(id),
            RequireAuth(member_auth_context()),
        )
        .await,
    )
    .await
}

fn listed_ids(page: &serde_json::Value) -> Vec<i64> {
    page["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|route| route["id"].as_i64())
        .collect()
}

/// Reading a page of routes, or one route, checks access to the projects of
/// those routes: the rest of the instance is neither loaded nor asked about,
/// and what the member sees, and how many routes are counted, stays the same.
#[tokio::test]
async fn route_reads_check_access_only_to_the_projects_of_the_routes_read() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let instance = SharedInstance::new(&test_db, state).await;
    let (state, asked) = instance.member(Some(instance.other.to_vec()));
    let [own_a, own_b] = instance.own;
    let [other_a, other_b] = instance.other;
    let [first, shared, hidden, last] = instance.routes;

    let page = list_page(&state, member_auth_context(), 1, 1).await;
    assert_eq!(take_asked(&asked), vec![own_a], "{page}");
    assert_eq!(page["total"], 3, "{page}");
    assert_eq!(listed_ids(&page), vec![i64::from(first)]);

    let page = list_page(&state, member_auth_context(), 2, 1).await;
    assert_eq!(take_asked(&asked), sorted(vec![own_b, other_a]), "{page}");
    assert_eq!(listed_ids(&page), vec![i64::from(shared)]);
    assert_eq!(page["items"][0]["has_hidden_projects"], true, "{page}");
    assert_eq!(
        page["items"][0]["projects"],
        serde_json::json!([{"project_id": own_b, "environment_id": null}])
    );

    let page = list_page(&state, member_auth_context(), 3, 1).await;
    assert_eq!(take_asked(&asked), vec![own_b], "{page}");
    assert_eq!(listed_ids(&page), vec![i64::from(last)]);

    let (status, body) = detail(&state, first).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(take_asked(&asked), vec![own_a]);
    let (status, body) = detail(&state, hidden).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(take_asked(&asked), vec![other_b]);

    test_db.cleanup_all_tables().await.ok();
}

/// A checker that decides single projects but cannot name the hidden ones,
/// and one that names too few, never get a hidden route shown.
#[tokio::test]
async fn hidden_routes_stay_hidden_whatever_the_checker_can_name() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let instance = SharedInstance::new(&test_db, state).await;
    let [first, shared, hidden, last] = instance.routes.map(i64::from);

    let (state, _) = instance.member(None);
    let page = list_page(&state, member_auth_context(), 1, 100).await;
    assert_eq!(listed_ids(&page), vec![first, shared, last], "{page}");
    assert_eq!(page["total"], 3, "hidden routes are not counted: {page}");
    let page = list_page(&state, member_auth_context(), 3, 1).await;
    assert_eq!(listed_ids(&page), vec![last], "{page}");

    // Access is decided per project on the page read, so a list of hidden
    // projects that misses one does not show its route.
    let (state, _) = instance.member(Some(vec![instance.other[0]]));
    let page = list_page(&state, member_auth_context(), 1, 100).await;
    assert_eq!(listed_ids(&page), vec![first, shared, last], "{page}");
    for other in instance.other {
        assert!(
            !page
                .to_string()
                .contains(&format!("\"project_id\":{other},"))
                && !page
                    .to_string()
                    .contains(&format!("\"project_id\":{other}}}")),
            "{page}"
        );
    }

    // An administrator still sees them all.
    let page = list_page(&state, test_auth_context(), 1, 100).await;
    assert_eq!(listed_ids(&page), vec![first, shared, hidden, last]);

    test_db.cleanup_all_tables().await.ok();
}

type RouteChange = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Grants `allowed`, then lets another operator's `change` commit before the
/// handler that asked goes on: exactly between its access check and its write.
struct ChangesAfterTheCheck {
    allowed: Vec<i32>,
    change: Mutex<Option<RouteChange>>,
}

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for ChangesAfterTheCheck {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, CheckError> {
        let allowed = self.allowed.contains(&project_id);
        let change = self.change.lock().expect("change").take();
        if let Some(change) = change {
            change.await;
        }
        Ok(allowed)
    }
}

/// What a member does to a provider.
#[derive(Debug, Clone, Copy)]
enum ProviderAction {
    Repoint,
    RepointTyped,
    Disable,
    Enable,
    Delete,
}

/// What another operator does to its routes in the meantime.
#[derive(Debug, Clone, Copy)]
enum RouteAction {
    AddProject,
    RemoveFilter,
    AssignRoute,
}

async fn act_on_provider(
    state: &Arc<NotificationState>,
    provider_id: i32,
    action: ProviderAction,
) -> (StatusCode, serde_json::Value) {
    let user = test_auth_context().user.expect("a session user");
    let auth = temps_authz::AuthContext::new_api_key(
        user,
        None,
        Some(vec![
            temps_authz::Permission::NotificationProvidersWrite,
            temps_authz::Permission::NotificationProvidersDelete,
        ]),
        "provider key".to_string(),
        1,
    );
    let repoint = serde_json::json!({"config": {"url": "https://hooks.example.com/member"}});
    let body = match action {
        ProviderAction::Repoint | ProviderAction::RepointTyped | ProviderAction::Delete => repoint,
        ProviderAction::Disable => serde_json::json!({"enabled": false}),
        ProviderAction::Enable => serde_json::json!({"enabled": true}),
    };
    match action {
        ProviderAction::Delete => {
            outcome(
                delete_notification_provider(
                    State(state.clone()),
                    Path(provider_id),
                    RequireAuth(auth),
                    Extension(test_request_metadata()),
                    None,
                )
                .await,
            )
            .await
        }
        ProviderAction::RepointTyped => {
            outcome(
                update_webhook_provider(
                    State(state.clone()),
                    Path(provider_id),
                    RequireAuth(auth),
                    Extension(test_request_metadata()),
                    None,
                    Json(serde_json::from_value(body).expect("typed update parses")),
                )
                .await,
            )
            .await
        }
        ProviderAction::Repoint | ProviderAction::Disable | ProviderAction::Enable => {
            outcome(
                update_notification_provider(
                    State(state.clone()),
                    Path(provider_id),
                    RequireAuth(auth),
                    Extension(test_request_metadata()),
                    None,
                    Json(serde_json::from_value(body).expect("update parses")),
                )
                .await,
            )
            .await
        }
    }
}

/// A member passes the access check while a provider serves only their
/// project, and a route then gains one they cannot access before the change is
/// written: the change is refused with a conflict and writes nothing, for
/// every kind of change, and the other project's route and provider are left
/// as they were.
#[tokio::test]
async fn a_provider_change_is_refused_when_its_routes_gain_a_project_after_the_check() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let (_, _, own_project, other_project) =
        member_state(&test_db, &state, "late-own", "late-other").await;
    let neighbour = routeless_provider(&state, "late-neighbour").await;
    let neighbour_route = admin_route(
        &state,
        "Other project only",
        neighbour,
        vec![whole(other_project)],
    )
    .await;
    let neighbours = || async {
        let route = state
            .notification_routing_service
            .get(neighbour_route)
            .await
            .expect("the other project's route loads");
        (
            read_back_provider(&state, neighbour).await,
            serde_json::to_value(route).expect("a route serializes"),
        )
    };

    for (case, (action, route_action)) in [
        (ProviderAction::Repoint, RouteAction::AddProject),
        (ProviderAction::RepointTyped, RouteAction::AddProject),
        (ProviderAction::Disable, RouteAction::AddProject),
        (ProviderAction::Enable, RouteAction::AddProject),
        (ProviderAction::Delete, RouteAction::AddProject),
        (ProviderAction::Repoint, RouteAction::RemoveFilter),
        (ProviderAction::Repoint, RouteAction::AssignRoute),
        (ProviderAction::Delete, RouteAction::AssignRoute),
    ]
    .into_iter()
    .enumerate()
    {
        let what = format!("{action:?} while {route_action:?}");
        let name = format!("late-hook-{case}");
        let provider = routeless_provider(&state, &name).await;
        if matches!(action, ProviderAction::Enable) {
            let (status, body) = outcome(
                update_notification_provider(
                    State(state.clone()),
                    Path(provider),
                    RequireAuth(test_auth_context()),
                    Extension(test_request_metadata()),
                    None,
                    Json(
                        serde_json::from_value(serde_json::json!({"enabled": false}))
                            .expect("update parses"),
                    ),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        // A second provider keeps the route served, so a delete is not
        // refused for leaving it with none.
        let route = state
            .notification_routing_service
            .create(CreateNotificationRoute {
                name: format!("Late route {case}"),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![provider, neighbour],
                projects: vec![whole(own_project)],
                ..Default::default()
            })
            .await
            .expect("route should create")
            .id;
        let before = read_back_provider(&state, provider).await;
        let neighbours_before = neighbours().await;

        let routing = state.notification_routing_service.clone();
        let change: RouteChange = Box::pin(async move {
            let (add, projects) = match route_action {
                RouteAction::AddProject => (false, vec![whole(own_project), whole(other_project)]),
                RouteAction::RemoveFilter => (false, Vec::new()),
                RouteAction::AssignRoute => (true, vec![whole(other_project)]),
            };
            if add {
                routing
                    .create(CreateNotificationRoute {
                        name: format!("Late assigned route {case}"),
                        enabled: true,
                        min_severity: "debug".to_string(),
                        max_severity: "emergency".to_string(),
                        provider_ids: vec![provider, neighbour],
                        projects,
                        ..Default::default()
                    })
                    .await
                    .expect("the operator's route creates");
            } else {
                routing
                    .update(
                        route,
                        UpdateNotificationRoute {
                            projects: Some(projects),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("the operator's route saves");
            }
        });
        let recorder = RecordingAuditLogger::default();
        let mut member = state
            .as_ref()
            .clone()
            .with_project_access_checker(Some(Arc::new(ChangesAfterTheCheck {
                allowed: vec![own_project],
                change: Mutex::new(Some(change)),
            })));
        member.audit_service = Arc::new(recorder.clone());
        let member = Arc::new(member);

        let (status, problem) = act_on_provider(&member, provider, action).await;
        assert_eq!(status, StatusCode::CONFLICT, "{what}: {problem}");
        assert_eq!(
            problem["type"], "https://temps.sh/probs/notification-provider-projects-changed",
            "{what}"
        );
        assert_eq!(problem["provider_id"], provider, "{what}");
        assert_eq!(
            read_back_provider(&state, provider).await,
            before,
            "{what}: a refused change writes nothing"
        );
        assert!(
            recorder.operations.lock().expect("recorder").is_empty(),
            "{what}: a refused change is not audited as made"
        );
        assert_eq!(neighbours().await, neighbours_before, "{what}");

        // Tried again, the check itself finds the other project.
        let (status, problem) = act_on_provider(&member, provider, action).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{what}: {problem}");
    }

    test_db.cleanup_all_tables().await.ok();
}

/// The route a provider was created with is deleted with it, wherever it
/// delivers by then. An administrator gave a member's starting route to
/// another project and another provider: the member's provider has no route
/// left, but deleting it would delete the other project's.
#[tokio::test]
async fn deleting_a_provider_keeps_a_starting_route_given_to_another_project() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let (member, _, own_project, other_project) =
        member_state(&test_db, &state, "given-own", "given-other").await;
    let (_, created) = create_webhook(
        &state,
        serde_json::json!({"name": "given hook", "config": {"url": "https://hooks.example.com/g"}}),
    )
    .await;
    let provider = created["id"].as_i64().expect("an id") as i32;
    let starting = state
        .notification_routing_service
        .routes_using_provider(provider)
        .await
        .expect("routes load")[0]
        .route_id;
    let elsewhere = routeless_provider(&state, "given-elsewhere").await;
    let give = |projects: Vec<NotificationRouteProject>| {
        let routing = state.notification_routing_service.clone();
        async move {
            routing
                .update(
                    starting,
                    UpdateNotificationRoute {
                        provider_ids: Some(vec![elsewhere]),
                        projects: Some(projects),
                        ..Default::default()
                    },
                )
                .await
                .expect("the administrator's save")
        }
    };
    let given = give(vec![whole(other_project)]).await;

    let (status, body) = act_on_provider(&member, provider, ProviderAction::Delete).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let kept = state
        .notification_routing_service
        .get(starting)
        .await
        .expect("the other project's route survives");
    assert_eq!(kept.provider_ids, given.provider_ids);
    assert_eq!(kept.projects, given.projects);
    assert_eq!(kept.name, given.name);

    // Forwarding only their project, it goes with their provider.
    give(vec![whole(own_project)]).await;
    let (status, body) = act_on_provider(&member, provider, ProviderAction::Delete).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    test_db.cleanup_all_tables().await.ok();
}

async fn create_webhook_as_member(
    state: &Arc<NotificationState>,
    name: &str,
) -> (StatusCode, serde_json::Value) {
    let request: CreateWebhookProviderRequest = serde_json::from_value(serde_json::json!({
        "name": name,
        "config": {"url": format!("https://hooks.example.com/{name}")},
    }))
    .expect("create request should parse");
    outcome(
        create_webhook_provider(
            State(state.clone()),
            RequireAuth(member_auth_context()),
            Extension(test_request_metadata()),
            Json(request),
        )
        .await,
    )
    .await
}

/// A registered access checker alone confines nobody. A member no project is
/// hidden from acts on the routes and providers of every project, as an
/// administrator does and as every member did before a route could name
/// projects; with one project hidden from them they are confined again.
#[tokio::test]
async fn a_member_no_project_is_hidden_from_is_confined_to_nothing() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let instance = SharedInstance::new(&test_db, state).await;
    let (_, global) = create_webhook(
        &instance.state,
        serde_json::json!({"name": "everyone", "config": {"url": "https://hooks.example.com/e"}}),
    )
    .await;
    let global = global["id"].as_i64().expect("an id") as i32;
    let every_project = |name: &str, provider_id: i32| {
        serde_json::json!({
            "name": name,
            "min_severity": "debug",
            "max_severity": "emergency",
            "provider_ids": [provider_id],
        })
    };
    let starting_route = |provider_id: i32| {
        let routing = instance.state.notification_routing_service.clone();
        async move {
            routing
                .routes_using_provider(provider_id)
                .await
                .expect("routes load")
        }
    };

    let free = instance.member_hidden_from(Vec::new());
    let page = list_page(&free, member_auth_context(), 1, 100).await;
    assert_eq!(page["total"], 5, "{page}");
    assert!(
        listed_ids(&page).contains(&i64::from(instance.routes[2])),
        "{page}"
    );
    let (status, body) = create_webhook_as_member(&free, "free-hook").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(body.get("route_notice").is_none(), "{body}");
    let own_provider = body["id"].as_i64().expect("an id") as i32;
    let routes = starting_route(own_provider).await;
    assert_eq!(routes.len(), 1);
    assert!(
        !routes[0].project_filter,
        "their provider starts with a route for every notification"
    );
    let (status, body) = create_route(
        &free,
        member_auth_context(),
        every_project("Everything", global),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let route_id = body["id"].as_i64().expect("an id") as i32;
    let (status, body) = outcome(
        update_notification_route(
            State(free.clone()),
            Path(route_id),
            RequireAuth(member_auth_context()),
            Extension(test_request_metadata()),
            Json(
                serde_json::from_value(serde_json::json!({"name": "Everything, renamed"}))
                    .expect("update request should parse"),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for action in [ProviderAction::Repoint, ProviderAction::Disable] {
        let (status, body) = act_on_provider(&free, global, action).await;
        assert_eq!(status, StatusCode::OK, "{action:?}: {body}");
    }
    let (status, body) = act_on_provider(&free, own_provider, ProviderAction::Delete).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // One hidden project confines them to the others.
    let hidden = instance.other[1];
    let confined = instance.member_hidden_from(vec![hidden]);
    let page = list_page(&confined, member_auth_context(), 1, 100).await;
    assert_eq!(
        page["total"], 5,
        "the hidden project's route is gone: {page}"
    );
    assert!(
        !listed_ids(&page).contains(&i64::from(instance.routes[2])),
        "{page}"
    );
    let (status, problem) = create_route(
        &confined,
        member_auth_context(),
        every_project("Everything again", global),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(
        problem["type"],
        "https://temps.sh/probs/project-access-denied"
    );
    let (status, problem) = act_on_provider(&confined, global, ProviderAction::Repoint).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    let (status, body) = create_webhook_as_member(&confined, "confined-hook").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["route_notice"],
        "Its route forwards only the notifications of the 3 projects you can access"
    );
    let routes = starting_route(body["id"].as_i64().expect("an id") as i32).await;
    assert!(routes[0].project_filter);
    assert!(!routes[0].project_ids.contains(&hidden), "{routes:?}");
    assert_eq!(routes[0].project_ids.len(), 3);

    test_db.cleanup_all_tables().await.ok();
}

/// A route whose projects were all deleted forwards nothing, and a route
/// without a project filter forwards every project; both list no project. A
/// caller checked against the first must not change, test or delete the
/// second, so the filter is compared under the route's lock too.
#[tokio::test]
async fn a_route_that_lost_its_project_filter_after_the_check_is_refused() {
    use sea_orm::EntityTrait;
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let (project, _) = crate::routing::tests::insert_project(test_db.db.as_ref(), "emptied").await;
    let provider = routeless_provider(&state, "emptied-hook").await;
    let route = admin_route(&state, "Emptied route", provider, vec![whole(project)]).await;
    temps_entities::projects::Entity::delete_by_id(project)
        .exec(test_db.db.as_ref())
        .await
        .expect("project should delete");
    let routing = &state.notification_routing_service;
    let checked = routing
        .read_route(route)
        .await
        .expect("the emptied route loads")
        .authorized();
    assert_eq!(
        checked,
        crate::routing::AuthorizedRouteProjects::new(true, Vec::new())
    );
    let rename = |name: &str| UpdateNotificationRoute {
        name: Some(name.to_string()),
        ..Default::default()
    };
    routing
        .update_authorized(route, rename("Still emptied"), &checked)
        .await
        .expect("a save checked for what it forwards goes through");

    // An administrator makes it a route for every project.
    let widened = routing
        .update(
            route,
            UpdateNotificationRoute {
                projects: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await
        .expect("the administrator's save");
    assert!(!widened.project_filter);

    let changed = |result: Result<(), NotificationRouteError>| {
        assert!(
            matches!(result, Err(NotificationRouteError::ProjectsChanged { route_id }) if route_id == route),
            "{result:?}"
        );
    };
    changed(
        routing
            .update_authorized(route, rename("Taken over"), &checked)
            .await
            .map(|_| ()),
    );
    changed(
        state
            .notification_service
            .test_route_authorized(route, &checked)
            .await
            .map(|_| ()),
    );
    changed(routing.delete_authorized(route, &checked).await);
    let kept = routing.get(route).await.expect("the route survives");
    assert_eq!(kept.name, "Still emptied");
    assert!(!kept.project_filter);

    // Checked for what it forwards now, it goes.
    let forwarded = routing
        .read_route(route)
        .await
        .expect("the route loads")
        .authorized();
    routing
        .delete_authorized(route, &forwarded)
        .await
        .expect("a delete checked for every project goes through");

    test_db.cleanup_all_tables().await.ok();
}

/// A member's starting route names the projects they can access, and a route
/// names at most `MAX_PROJECTS`: with more, none is created and the response
/// says why.
#[tokio::test]
async fn a_starting_route_never_names_more_projects_than_a_route_may() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let max = NotificationRoutingService::MAX_PROJECTS;
    let mut projects = Vec::with_capacity(max + 1);
    for number in 0..max {
        projects.push(
            crate::routing::tests::insert_project(test_db.db.as_ref(), &format!("many-{number}"))
                .await
                .0,
        );
    }
    let member_of = |projects: Vec<i32>| {
        Arc::new(
            state
                .as_ref()
                .clone()
                .with_project_access_checker(Some(Arc::new(AllowedProjects(projects)))),
        )
    };
    let routes_of = |body: &serde_json::Value| {
        let routing = state.notification_routing_service.clone();
        let provider_id = body["id"].as_i64().expect("an id") as i32;
        async move {
            routing
                .routes_using_provider(provider_id)
                .await
                .expect("routes load")
        }
    };

    let (status, body) = create_webhook_as_member(&member_of(projects.clone()), "at-limit").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["route_notice"],
        format!("Its route forwards only the notifications of the {max} projects you can access")
    );
    let routes = routes_of(&body).await;
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].project_ids.len(), max);

    projects.push(
        crate::routing::tests::insert_project(test_db.db.as_ref(), "many-more")
            .await
            .0,
    );
    let (status, body) = create_webhook_as_member(&member_of(projects), "over-limit").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["route_notice"],
        format!(
            "No route was created for this provider: you can access {} projects and a route names at most {max}, so it receives no notifications until a route sends it some",
            max + 1
        )
    );
    assert!(routes_of(&body).await.is_empty());

    test_db.cleanup_all_tables().await.ok();
}

/// A route names at most `MAX_PROJECTS`. A longer list is refused before the
/// access checker is asked about any of its projects, on create and on update:
/// the limit bounds the access checks of one request too.
#[tokio::test]
async fn a_project_list_over_the_limit_is_refused_before_access_is_asked() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let instance = SharedInstance::new(&test_db, state).await;
    let (member, asked) = instance.member(None);
    let provider = routeless_provider(&instance.state, "over-limit-hook").await;
    let too_many: Vec<serde_json::Value> = (0..=NotificationRoutingService::MAX_PROJECTS)
        .map(|offset| serde_json::json!({"project_id": 1_000_000 + offset as i32}))
        .collect();

    let (status, problem) = create_route(
        &member,
        member_auth_context(),
        serde_json::json!({
            "name": "Too many projects",
            "min_severity": "debug",
            "max_severity": "emergency",
            "provider_ids": [provider],
            "projects": too_many,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert!(
        problem["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("101 projects; the maximum is 100")),
        "{problem}"
    );
    assert!(take_asked(&asked).is_empty(), "no project is asked about");

    let own_route = instance.routes[0];
    let (status, problem) = outcome(
        update_notification_route(
            State(member.clone()),
            Path(own_route),
            RequireAuth(member_auth_context()),
            Extension(test_request_metadata()),
            Json(
                serde_json::from_value(serde_json::json!({"projects": too_many}))
                    .expect("update request should parse"),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    // Only the route's own project, checked to authorize the route itself.
    assert_eq!(take_asked(&asked), vec![instance.own[0]]);

    test_db.cleanup_all_tables().await.ok();
}

async fn update_route_as_member(
    state: &Arc<NotificationState>,
    route_id: i32,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    outcome(
        update_notification_route(
            State(state.clone()),
            Path(route_id),
            RequireAuth(member_auth_context()),
            Extension(test_request_metadata()),
            Json(serde_json::from_value(body).expect("update request should parse")),
        )
        .await,
    )
    .await
}

async fn set_environment_deleted(test_db: &TestDatabase, environment_id: i32, deleted: bool) {
    use sea_orm::ConnectionTrait;
    let deleted_at = if deleted { "NOW()" } else { "NULL" };
    test_db
        .db
        .execute_unprepared(&format!(
            "UPDATE environments SET deleted_at = {deleted_at} WHERE id = {environment_id}"
        ))
        .await
        .expect("environment should update");
}

/// A route keeps the row of an environment that is deleted for now: no read
/// shows it, and the environment comes back under the same id when it is
/// created again. A member without access to that row's project must not
/// change the route, its destinations or the provider it delivers to while
/// the row is out of sight, or the restored environment's notifications would
/// go where they chose.
#[tokio::test]
async fn a_row_of_a_deleted_environment_still_decides_who_may_change_the_route() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let (own_project, _) = crate::routing::tests::insert_project(db, "dormant-own").await;
    let (other_project, other_environment) =
        crate::routing::tests::insert_project(db, "dormant-other").await;
    let member = Arc::new(
        state
            .as_ref()
            .clone()
            .with_project_access_checker(Some(Arc::new(RecordingAccess {
                allowed: vec![own_project],
                hidden: Some(vec![other_project]),
                asked: Arc::new(Mutex::new(Vec::new())),
            }))),
    );
    let provider = routeless_provider(&state, "dormant-shared").await;
    let members_provider = routeless_provider(&state, "dormant-member").await;
    let route = admin_route(
        &state,
        "Own and one environment of the other",
        provider,
        vec![
            whole(own_project),
            NotificationRouteProject {
                project_id: other_project,
                environment_id: Some(other_environment),
            },
        ],
    )
    .await;
    set_environment_deleted(&test_db, other_environment, true).await;

    // The row is shown to nobody, and the member is told they cannot save.
    let (status, shown) = detail(&member, route).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        shown["projects"],
        serde_json::json!([{"project_id": own_project, "environment_id": null}])
    );
    assert_eq!(shown["has_hidden_projects"], true, "{shown}");

    // Destinations changed, `projects` left out: what the console sends.
    let (status, problem) = update_route_as_member(
        &member,
        route,
        serde_json::json!({"provider_ids": [members_provider]}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    let (status, problem) = update_route_as_member(
        &member,
        route,
        serde_json::json!({"provider_ids": [members_provider], "projects": [{"project_id": own_project}]}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    for action in [
        ProviderAction::Repoint,
        ProviderAction::RepointTyped,
        ProviderAction::Disable,
        ProviderAction::Delete,
    ] {
        let (status, problem) = act_on_provider(&member, provider, action).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{action:?}: {problem}");
    }
    let (status, problem) = outcome(
        delete_notification_route(
            State(member.clone()),
            Path(route),
            RequireAuth(member_auth_context()),
            Extension(test_request_metadata()),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");

    // Restored, the environment's notifications still go where they went.
    set_environment_deleted(&test_db, other_environment, false).await;
    let restored = state
        .notification_routing_service
        .get(route)
        .await
        .expect("the route loads");
    assert_eq!(restored.provider_ids, vec![provider]);
    assert_eq!(restored.projects.len(), 2, "{restored:?}");

    test_db.cleanup_all_tables().await.ok();
}

/// A route seen only through a row whose environment is deleted is the other
/// project's: not found for the member, and not counted in their list.
#[tokio::test]
async fn a_route_of_a_hidden_projects_deleted_environment_stays_hidden() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let (own_project, _) = crate::routing::tests::insert_project(db, "dormant-seen").await;
    let (other_project, other_environment) =
        crate::routing::tests::insert_project(db, "dormant-unseen").await;
    let member = Arc::new(
        state
            .as_ref()
            .clone()
            .with_project_access_checker(Some(Arc::new(RecordingAccess {
                allowed: vec![own_project],
                hidden: Some(vec![other_project]),
                asked: Arc::new(Mutex::new(Vec::new())),
            }))),
    );
    let provider = routeless_provider(&state, "dormant-unseen").await;
    let route = admin_route(
        &state,
        "One environment of the other",
        provider,
        vec![NotificationRouteProject {
            project_id: other_project,
            environment_id: Some(other_environment),
        }],
    )
    .await;
    set_environment_deleted(&test_db, other_environment, true).await;

    let (status, problem) = detail(&member, route).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
    let page = list_page(&member, member_auth_context(), 1, 100).await;
    assert_eq!(page["total"], 0, "{page}");
    assert!(listed_ids(&page).is_empty(), "{page}");
    let (status, problem) =
        update_route_as_member(&member, route, serde_json::json!({"name": "Taken"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");

    test_db.cleanup_all_tables().await.ok();
}

/// A checker may answer about one project from a cache that outlives a
/// removal from a team made on another node, while the projects it names as
/// hidden are read for the request. What a route stores outlives that cache,
/// so the hidden answer wins: the project is left out of a new provider's
/// starting route and refused in a route's projects.
#[tokio::test]
async fn a_project_named_hidden_is_never_stored_on_a_cached_grant() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let (own_project, _) = crate::routing::tests::insert_project(db, "stale-own").await;
    let (removed_project, _) = crate::routing::tests::insert_project(db, "stale-removed").await;
    // Still granted by the per-project answer, already named hidden.
    let member = Arc::new(
        state
            .as_ref()
            .clone()
            .with_project_access_checker(Some(Arc::new(RecordingAccess {
                allowed: vec![own_project, removed_project],
                hidden: Some(vec![removed_project]),
                asked: Arc::new(Mutex::new(Vec::new())),
            }))),
    );

    let (status, created) = create_webhook_as_member(&member, "stale-hook").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let provider = created["id"].as_i64().expect("an id") as i32;
    let routes = state
        .notification_routing_service
        .routes_using_provider(provider)
        .await
        .expect("routes load");
    assert_eq!(routes.len(), 1, "{routes:?}");
    assert_eq!(routes[0].project_ids, vec![own_project], "{routes:?}");

    let (status, problem) = create_route(
        &member,
        member_auth_context(),
        serde_json::json!({
            "name": "Removed project",
            "min_severity": "debug",
            "max_severity": "emergency",
            "provider_ids": [provider],
            "projects": [{"project_id": removed_project}],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(
        problem["type"],
        "https://temps.sh/probs/project-access-denied"
    );
    let (status, problem) = update_route_as_member(
        &member,
        routes[0].route_id,
        serde_json::json!({"projects": [{"project_id": own_project}, {"project_id": removed_project}]}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    let kept = state
        .notification_routing_service
        .routes_using_provider(provider)
        .await
        .expect("routes load");
    assert_eq!(kept[0].project_ids, vec![own_project], "{kept:?}");

    // A route that already forwards the removed project is no longer theirs
    // to change either.
    let shared = admin_route(
        &state,
        "Own and removed",
        provider,
        vec![whole(own_project), whole(removed_project)],
    )
    .await;
    let (status, problem) =
        update_route_as_member(&member, shared, serde_json::json!({"name": "Taken"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");

    test_db.cleanup_all_tables().await.ok();
}

/// Counts how a checker is asked: about one project at a time, or about
/// several at once.
struct CountingAccess {
    single: Arc<Mutex<usize>>,
    batches: Arc<Mutex<usize>>,
}

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for CountingAccess {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, CheckError> {
        *self.single.lock().expect("counter") += 1;
        Ok(true)
    }

    async fn user_can_access_projects(
        &self,
        _user_id: i32,
        project_ids: &[i32],
    ) -> Result<std::collections::BTreeMap<i32, bool>, CheckError> {
        *self.batches.lock().expect("counter") += 1;
        Ok(project_ids.iter().map(|id| (*id, true)).collect())
    }
}

/// Saving a route for several projects asks about team membership once for
/// all of them, not once per project.
#[tokio::test]
async fn the_projects_of_a_saved_route_are_checked_in_one_batch() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let mut projects = Vec::new();
    for slug in ["batch-a", "batch-b", "batch-c", "batch-d"] {
        projects.push(crate::routing::tests::insert_project(db, slug).await.0);
    }
    let single = Arc::new(Mutex::new(0));
    let batches = Arc::new(Mutex::new(0));
    let member = Arc::new(
        state
            .as_ref()
            .clone()
            .with_project_access_checker(Some(Arc::new(CountingAccess {
                single: single.clone(),
                batches: batches.clone(),
            }))),
    );
    let provider = routeless_provider(&state, "batch-hook").await;
    let rows: Vec<serde_json::Value> = projects
        .iter()
        .map(|project_id| serde_json::json!({"project_id": project_id}))
        .collect();

    let (status, created) = create_route(
        &member,
        member_auth_context(),
        serde_json::json!({
            "name": "Four projects",
            "min_severity": "debug",
            "max_severity": "emergency",
            "provider_ids": [provider],
            "projects": rows,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(*single.lock().expect("counter"), 0);
    assert_eq!(*batches.lock().expect("counter"), 1);

    test_db.cleanup_all_tables().await.ok();
}

/// A save names the `updated_at` it was made from. Made from an older read,
/// it is refused with a conflict and writes nothing, so a list built before
/// someone else's save never puts back what they removed.
#[tokio::test]
async fn a_route_save_made_from_an_older_read_is_refused() {
    let Some((test_db, state)) = console_flow_state().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let (kept_project, _) = crate::routing::tests::insert_project(db, "stale-kept").await;
    let (removed_project, _) = crate::routing::tests::insert_project(db, "stale-dropped").await;
    let (added_project, _) = crate::routing::tests::insert_project(db, "stale-added").await;
    let provider = routeless_provider(&state, "stale-save").await;
    let (status, created) = create_route(
        &state,
        test_auth_context(),
        serde_json::json!({
            "name": "Two operators",
            "min_severity": "debug",
            "max_severity": "emergency",
            "provider_ids": [provider],
            "projects": [{"project_id": kept_project}, {"project_id": removed_project}],
            "sources": ["uptime", "platform"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let route = created["id"].as_i64().expect("an id") as i32;
    let opened = created["updated_at"].clone();
    let update = |body: serde_json::Value| {
        let state = state.clone();
        async move {
            outcome(
                update_notification_route(
                    State(state),
                    Path(route),
                    RequireAuth(test_auth_context()),
                    Extension(test_request_metadata()),
                    Json(serde_json::from_value(body).expect("update request should parse")),
                )
                .await,
            )
            .await
        }
    };

    // The first operator removes a project and a type.
    let (status, first) = update(serde_json::json!({
        "projects": [{"project_id": kept_project}],
        "sources": ["uptime"],
        "expected_updated_at": opened,
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_ne!(first["updated_at"], opened, "a save moves `updated_at`");

    // The second, from the same page as it was opened, adds one of each.
    let (status, problem) = update(serde_json::json!({
        "projects": [
            {"project_id": kept_project},
            {"project_id": removed_project},
            {"project_id": added_project},
        ],
        "sources": ["uptime", "platform", "cron_monitor"],
        "expected_updated_at": opened,
    }))
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(problem["title"], "Notification route changed");
    let stored = state
        .notification_routing_service
        .get(route)
        .await
        .expect("the route loads");
    assert_eq!(stored.projects, vec![whole(kept_project)]);
    assert_eq!(
        stored.sources,
        vec![crate::types::NotificationSource::Uptime]
    );

    // Made again from what the first one saved, it goes through.
    let (status, second) = update(serde_json::json!({
        "projects": [{"project_id": kept_project}, {"project_id": added_project}],
        "sources": ["uptime", "cron_monitor"],
        "expected_updated_at": first["updated_at"],
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["projects"].as_array().map(Vec::len), Some(2));

    test_db.cleanup_all_tables().await.ok();
}

/// Testing a route is refused with a conflict when the route changed projects
/// after the access check; the API description lists that answer.
#[test]
fn the_route_test_endpoint_documents_its_conflict() {
    use utoipa::OpenApi;
    let spec = serde_json::to_value(NotificationProvidersApiDoc::openapi())
        .expect("the API description serializes");
    let responses = &spec["paths"]["/notification-routes/{id}/test"]["post"]["responses"];
    for status in ["200", "401", "403", "404", "409", "500"] {
        assert!(responses.get(status).is_some(), "{status}: {responses}");
    }
}
