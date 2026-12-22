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
    let (state, _) = instance.member(Some(Vec::new()));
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
