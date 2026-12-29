// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing a service container by its identity, not only its name (see
//! [`temps_service_protocol::removal`]).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use std::sync::Arc;
use temps_service_protocol::removal::{self, ContainerRemoval, RemovalError};

use super::{error_response, ok_response, removal_to_its_end, CreateInProgress};
use crate::handlers::{AgentResponse, AgentState};

/// Remove a service container and its data volumes, only if the container that
/// has the name is still the one with the given ID.
///
/// The name's create claim is held from the comparison until the volumes are
/// gone, so no create on this node takes the name, and the volume with it,
/// in between, also when the caller hangs up halfway. Every step can be
/// repeated, so such a caller asks again.
#[utoipa::path(
    tag = "Services",
    delete,
    path = "/agent/services/{name}/containers/{container_id}",
    params(
        ("name" = String, Path, description = "Service container name"),
        ("container_id" = String, Path, description = "Docker's full ID of the container expected under that name")
    ),
    responses(
        (status = 200, description = "What became of the container: removed, already absent, or replaced by another one, in which case nothing was touched", body = AgentResponse<ContainerRemoval>),
        (status = 400, description = "Not a container ID"),
        (status = 401, description = "Unauthorized"),
        (status = 409, description = "A create or a removal for this name is running, or the container was renamed; nothing was touched"),
        (status = 500, description = "Remove failed")
    ),
    security(("bearer_auth" = []))
)]
pub async fn remove_service_container(
    State(state): State<Arc<AgentState>>,
    Path((name, container_id)): Path<(String, String)>,
) -> impl IntoResponse {
    let removal = remove_if_still_the_same(state, name.clone(), container_id);
    removal_to_its_end(name, removal).await
}

/// [`remove_service_container`], detached from its request.
async fn remove_if_still_the_same(
    state: Arc<AgentState>,
    name: String,
    container_id: String,
) -> axum::response::Response {
    if container_id.is_empty() || !container_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!("'{container_id}' is not a container ID, so service '{name}' was not removed"),
        )
        .into_response();
    }
    let Some(docker) = state.docker.as_ref() else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Docker client not available".to_string(),
        )
        .into_response();
    };
    let Some(_claim) = CreateInProgress::claim(&name) else {
        tracing::warn!(service = %name, %container_id, "Refusing to remove a service container: a create or removal for this name is running");
        return error_response(
            StatusCode::CONFLICT,
            format!(
                "A create or removal for service '{name}' is still running on this node, so its \
                 container was not removed; retry in a moment"
            ),
        )
        .into_response();
    };
    tracing::info!(service = %name, %container_id, "Removing service container by its ID");
    // Only once this request has removed the container, and at once: any other
    // stop on record under the name may be of the one that has it next.
    let forget = || state.lifecycle_fence.forget(&name);
    match removal::remove_service_container(docker, &name, Some(&container_id), forget).await {
        Ok(outcome) => {
            if let ContainerRemoval::Replaced {
                container_id: found,
            } = &outcome
            {
                tracing::warn!(
                    service = %name,
                    expected = %container_id,
                    found = %found,
                    "Service container was not removed: its name belongs to another container now"
                );
            }
            ok_response(outcome).into_response()
        }
        Err(error) => {
            tracing::error!(service = %name, %container_id, %error, "Failed to remove service container");
            let status = match &error {
                RemovalError::Renamed { .. } => StatusCode::CONFLICT,
                RemovalError::LookUp { .. }
                | RemovalError::NoId { .. }
                | RemovalError::Remove { .. } => StatusCode::INTERNAL_SERVER_ERROR,
            };
            error_response(status, error.to_string()).into_response()
        }
    }
}

/// Removals against a Docker daemon whose containers change under them.
#[cfg(test)]
mod tests {
    use super::super::CreateInProgress;
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{Method, Request, StatusCode, Uri};
    use axum::response::{IntoResponse, Response};
    use axum::routing::delete;
    use axum::{Json, Router};
    use serde_json::json;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};
    use temps_service_protocol::removal::{self, ContainerRemoval};
    use tower::ServiceExt;

    const OLD: &str = "01d0";
    const NEW: &str = "4e34";

    #[derive(Clone, Debug, PartialEq)]
    struct Container {
        id: &'static str,
        name: String,
        volume: String,
    }

    /// What the daemon does right after it answered the first look-up.
    type Then = Box<dyn FnOnce(&mut Host) + Send>;

    #[derive(Default)]
    struct Host {
        containers: Vec<Container>,
        volumes: BTreeSet<String>,
        asked: Vec<String>,
        after_look_up: Option<Then>,
        /// Every look-up fails, as while the daemon restarts.
        broken: bool,
        /// The answer to a container's look-up waits for this.
        hold_look_up: Option<Arc<tokio::sync::Notify>>,
        /// The answer to a container's removal waits for this.
        hold_removal: Option<Arc<tokio::sync::Notify>>,
        /// The same for a volume's removal.
        hold_volume: Option<Arc<tokio::sync::Notify>>,
        /// Whether a create could take this name while a volume was removed.
        watched_name: String,
        name_was_free: bool,
    }

    /// The daemon, which can keep the caller waiting for an answer to a look-up or a
    /// removal it has carried out.
    async fn docker(host: State<Arc<Mutex<Host>>>, method: Method, uri: Uri) -> Response {
        let hold = {
            let host = host.lock().unwrap();
            match uri.path() {
                _ if method == Method::GET => host.hold_look_up.clone(),
                _ if method != Method::DELETE => None,
                path if path.contains("/containers/") => host.hold_removal.clone(),
                _ => host.hold_volume.clone(),
            }
        };
        let answer = answer(&host, method, uri);
        if let Some(hold) = hold {
            hold.notified().await;
        }
        answer
    }

    /// Containers answer to their name and to their ID, and a volume that a
    /// container was created with cannot be removed, as in Docker.
    fn answer(host: &Mutex<Host>, method: Method, uri: Uri) -> Response {
        let mut host = host.lock().unwrap();
        let path: Vec<String> = uri
            .path()
            .split('/')
            .filter(|part| !part.is_empty() && !part.starts_with("v1."))
            .map(str::to_string)
            .collect();
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        host.asked.push(format!("{method} {}", path.join("/")));
        let failed = |status: StatusCode, message: &str| {
            (status, Json(json!({ "message": message }))).into_response()
        };
        let position = |host: &Host, reference: &str| {
            host.containers
                .iter()
                .position(|c| c.name == reference || c.id == reference)
        };
        match (method, path.as_slice()) {
            (Method::GET, ["containers", reference, "json"]) => {
                if host.broken {
                    return failed(StatusCode::INTERNAL_SERVER_ERROR, "daemon is restarting");
                }
                let answer = match position(&host, reference) {
                    Some(at) => {
                        let found = &host.containers[at];
                        Json(json!({
                            "Id": found.id,
                            "Name": (!found.name.is_empty()).then(|| format!("/{}", found.name)),
                            "Mounts": [{ "Type": "volume", "Name": found.volume }]
                        }))
                        .into_response()
                    }
                    None => failed(StatusCode::NOT_FOUND, "no such container"),
                };
                if let Some(then) = host.after_look_up.take() {
                    then(&mut host);
                }
                answer
            }
            (Method::POST, ["containers", reference, "stop"]) => match position(&host, reference) {
                Some(_) => StatusCode::NO_CONTENT.into_response(),
                None => failed(StatusCode::NOT_FOUND, "no such container"),
            },
            (Method::DELETE, ["containers", reference]) => match position(&host, reference) {
                Some(at) => {
                    host.containers.remove(at);
                    StatusCode::NO_CONTENT.into_response()
                }
                None => failed(StatusCode::NOT_FOUND, "no such container"),
            },
            (Method::DELETE, ["volumes", volume]) => {
                host.name_was_free |= CreateInProgress::claim(&host.watched_name).is_some();
                if host.containers.iter().any(|c| c.volume == *volume) {
                    failed(StatusCode::CONFLICT, "volume is in use")
                } else if host.volumes.remove(*volume) {
                    StatusCode::NO_CONTENT.into_response()
                } else {
                    failed(StatusCode::NOT_FOUND, "no such volume")
                }
            }
            _ => failed(StatusCode::NOT_FOUND, "not stubbed"),
        }
    }

    /// An agent whose Docker has container `id` under `name`, if any, and the data
    /// volume of that name.
    struct Agent {
        name: String,
        host: Arc<Mutex<Host>>,
        router: Router,
        state: Arc<crate::handlers::AgentState>,
        daemon: tokio::task::JoinHandle<()>,
    }

    impl Drop for Agent {
        fn drop(&mut self) {
            self.daemon.abort();
        }
    }

    fn container(id: &'static str, name: &str) -> Container {
        Container {
            id,
            name: name.to_string(),
            volume: format!("{name}_data"),
        }
    }

    impl Agent {
        /// `name` is unique per test: the create claims are one set per process.
        async fn with(name: &str, id: Option<&'static str>) -> Self {
            let host = Arc::new(Mutex::new(Host {
                containers: id.map(|id| container(id, name)).into_iter().collect(),
                volumes: [format!("{name}_data")].into(),
                watched_name: name.to_string(),
                ..Default::default()
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let app = Router::new().fallback(docker).with_state(host.clone());
            let daemon = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let client = bollard::Docker::connect_with_http(
                &format!("http://{address}"),
                5,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap();
            let state = crate::test_engines::agent_state_with_docker(
                crate::test_engines::service_runtime(),
                crate::test_engines::plugin_builder(),
                client,
            );
            let router = Router::new()
                .route(
                    "/agent/services/{name}",
                    delete(super::super::remove_service),
                )
                .route(
                    removal::SERVICE_CONTAINER_ROUTE,
                    delete(super::remove_service_container),
                )
                .with_state(state.clone());
            Self {
                name: name.to_string(),
                host,
                router,
                state,
                daemon,
            }
        }

        async fn delete(&self, path: &str) -> (StatusCode, serde_json::Value) {
            let request = Request::delete(path).body(Body::empty()).unwrap();
            let response = self.router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, serde_json::from_slice(&body).unwrap())
        }

        /// Ask for the removal of the container known as `id`.
        async fn remove(&self, id: &str) -> (StatusCode, serde_json::Value) {
            self.delete(&removal::service_container_path(&self.name, id))
                .await
        }

        /// [`Self::remove`], answered with an outcome.
        async fn outcome(&self, id: &str) -> ContainerRemoval {
            let (status, body) = self.remove(id).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            serde_json::from_value(body["data"].clone()).unwrap()
        }

        fn containers(&self) -> Vec<Container> {
            self.host.lock().unwrap().containers.clone()
        }

        fn has_volume(&self) -> bool {
            let volume = format!("{}_data", self.name);
            self.host.lock().unwrap().volumes.contains(&volume)
        }

        /// What the daemon was asked to change.
        fn changes(&self) -> Vec<String> {
            let host = self.host.lock().unwrap();
            let changes = host.asked.iter().filter(|asked| !asked.starts_with("GET"));
            changes.cloned().collect()
        }

        /// Replace the container right after the next look-up: gone, and another
        /// one created under its name, on the same volume.
        fn replaced_after_the_look_up(&self) {
            let new = container(NEW, &self.name);
            self.host.lock().unwrap().after_look_up =
                Some(Box::new(move |host| host.containers = vec![new]));
        }
    }

    /// The race: the name is given to a new container after it was looked up and
    /// before the delete. The new one and its data survive, on both routes.
    #[tokio::test]
    async fn a_container_that_takes_the_name_after_the_look_up_survives() {
        let by_id = Agent::with("race-by-id", Some(OLD)).await;
        by_id.replaced_after_the_look_up();
        // A stop of the new container, while the removal runs.
        let fence = &by_id.state.lifecycle_fence;
        fence.record_stop("race-by-id", Some(9)).await;
        assert!(
            matches!(by_id.outcome(OLD).await, ContainerRemoval::Absent { .. }),
            "this removal removed nothing"
        );
        assert!(
            fence.admit_start("race-by-id", Some(1)).await.is_err(),
            "a start from before that stop is still refused"
        );

        let by_name = Agent::with("race-by-name", Some(OLD)).await;
        by_name.replaced_after_the_look_up();
        let (status, body) = by_name.delete("/agent/services/race-by-name").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        for agent in [&by_id, &by_name] {
            assert_eq!(agent.containers(), [container(NEW, &agent.name)]);
            assert!(agent.has_volume(), "{}", agent.name);
            let by_its_name = format!("containers/{}", agent.name);
            assert!(
                agent.changes().iter().all(|c| !c.contains(&by_its_name)),
                "{:?}",
                agent.changes()
            );
        }
        // Asked again, the name is known to be another container's.
        assert_eq!(
            by_id.outcome(OLD).await,
            ContainerRemoval::Replaced {
                container_id: NEW.to_string()
            }
        );
    }

    #[tokio::test]
    async fn the_expected_container_goes_with_its_data() {
        let agent = Agent::with("same", Some(OLD)).await;
        agent
            .state
            .lifecycle_fence
            .record_stop("same", Some(9))
            .await;
        assert_eq!(
            agent.outcome(OLD).await,
            ContainerRemoval::Removed { volumes_left: None }
        );
        assert!(agent.containers().is_empty() && !agent.has_volume());
        assert_eq!(
            agent.changes(),
            [
                format!("POST containers/{OLD}/stop"),
                format!("DELETE containers/{OLD}"),
                "DELETE volumes/same_data".to_string()
            ]
        );
        let fence = &agent.state.lifecycle_fence;
        assert!(
            fence.admit_start("same", Some(1)).await.is_ok(),
            "forgotten"
        );
    }

    #[tokio::test]
    async fn another_container_under_the_name_is_not_touched() {
        let agent = Agent::with("other", Some(NEW)).await;
        assert_eq!(
            agent.outcome(OLD).await,
            ContainerRemoval::Replaced {
                container_id: NEW.to_string()
            }
        );
        assert_eq!(agent.containers(), [container(NEW, "other")]);
        assert!(agent.has_volume());
        assert_eq!(agent.changes(), Vec::<String>::new());
    }

    /// Its container went before: only the data volume is left to clear. A stop
    /// recorded for the name may be a coming container's, and stays.
    #[tokio::test]
    async fn an_absent_container_leaves_its_volume_to_clear() {
        let agent = Agent::with("absent", None).await;
        let fence = &agent.state.lifecycle_fence;
        fence.record_stop("absent", Some(9)).await;
        for _ in ["cleared", "nothing left to clear"] {
            assert_eq!(
                agent.outcome(OLD).await,
                ContainerRemoval::Absent { volumes_left: None }
            );
            assert!(!agent.has_volume());
        }
        assert!(fence.admit_start("absent", Some(1)).await.is_err());
    }

    /// A volume is not the removed container's just by its name.
    #[tokio::test]
    async fn a_volume_the_container_did_not_mount_is_kept() {
        let agent = Agent::with("unmounted", Some(OLD)).await;
        agent.host.lock().unwrap().containers[0].volume = "elsewhere".to_string();
        assert_eq!(
            agent.outcome(OLD).await,
            ContainerRemoval::Removed { volumes_left: None }
        );
        assert!(agent.containers().is_empty() && agent.has_volume());
    }

    /// Asked for a container that is known to be gone, whose ID is not: the volume
    /// it left is cleared while the name is free. A container that has the name now
    /// keeps its own.
    #[tokio::test]
    async fn what_a_gone_container_left_is_cleared_only_while_its_name_is_free() {
        let left = Agent::with("left-behind", None).await;
        assert_eq!(
            left.outcome(removal::GONE_CONTAINER_ID).await,
            ContainerRemoval::Absent { volumes_left: None }
        );
        assert!(!left.has_volume());

        let taken = Agent::with("left-and-taken", Some(NEW)).await;
        assert_eq!(
            taken.outcome(removal::GONE_CONTAINER_ID).await,
            ContainerRemoval::Replaced {
                container_id: NEW.to_string()
            }
        );
        assert!(taken.has_volume());
        assert_eq!(taken.changes(), Vec::<String>::new());
    }

    /// Something else was created with the volume: it is never forced.
    #[tokio::test]
    async fn a_volume_in_use_is_named_and_kept() {
        let agent = Agent::with("in-use", Some(OLD)).await;
        let mut user = container(NEW, "in-use");
        user.name = "a-debug-shell".to_string();
        agent.host.lock().unwrap().containers.push(user);
        for _ in ["removed", "absent"] {
            let left = match agent.outcome(OLD).await {
                ContainerRemoval::Removed { volumes_left }
                | ContainerRemoval::Absent { volumes_left } => volumes_left,
                other => panic!("{other:?}"),
            };
            assert!(left.is_some_and(|left| left.contains("in-use_data")));
            assert!(agent.has_volume());
        }
    }

    /// While a create holds the name nothing is looked up or deleted, and while a
    /// removal runs no create can take the name.
    #[tokio::test]
    async fn a_removal_and_a_create_never_share_the_name() {
        let agent = Agent::with("busy", Some(OLD)).await;
        let create = CreateInProgress::claim("busy").expect("free");
        let (status, body) = agent.remove(OLD).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(agent.host.lock().unwrap().asked.is_empty());
        assert!(!agent.containers().is_empty() && agent.has_volume());
        drop(create);

        agent.outcome(OLD).await;
        assert!(!agent.has_volume());
        assert!(!agent.host.lock().unwrap().name_was_free);

        let by_name = Agent::with("busy-by-name", Some(OLD)).await;
        let (status, _) = by_name.delete("/agent/services/busy-by-name").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!by_name.has_volume());
        assert!(!by_name.host.lock().unwrap().name_was_free);
        assert!(
            CreateInProgress::claim("busy").is_some(),
            "released at the end"
        );
    }

    /// A create that holds the name may be about to mount the volume, and Docker
    /// does not protect one that no container was created with yet. A removal by name
    /// takes the container, keeps the volume and says so. Asked again once the create
    /// has ended, it clears it.
    #[tokio::test]
    async fn a_removal_by_name_leaves_the_volume_to_a_create() {
        let agent = Agent::with("left-to-create", Some(OLD)).await;
        let path = "/agent/services/left-to-create";
        let create = CreateInProgress::claim("left-to-create").expect("free");
        let (status, body) = agent.delete(path).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let left = removal::volumes_kept(body["data"].as_str().unwrap());
        assert!(
            left.is_some_and(|left| left.contains("left-to-create_data")),
            "{body}"
        );
        assert!(agent.containers().is_empty() && agent.has_volume());
        assert!(
            CreateInProgress::claim("left-to-create").is_none(),
            "still the create's"
        );

        drop(create);
        let (status, body) = agent.delete(path).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!agent.has_volume());
    }

    /// A removal that began beside a create ends with its caller, so it could not hold
    /// the name until the volume is gone. It never takes the claim when the create
    /// ends first, whether or not it found a container: the volume is left to the
    /// next removal.
    #[tokio::test]
    async fn a_removal_that_began_beside_a_create_clears_no_volume() {
        for (name, id) in [("late-claim", Some(OLD)), ("late-claim-absent", None)] {
            let agent = Agent::with(name, id).await;
            let path = format!("/agent/services/{name}");
            let answered = Arc::new(tokio::sync::Notify::new());
            {
                let mut host = agent.host.lock().unwrap();
                // Its last answer before the volume's turn.
                if id.is_some() {
                    host.hold_removal = Some(answered.clone());
                } else {
                    host.hold_look_up = Some(answered.clone());
                }
            }
            let create = CreateInProgress::claim(name).expect("free");
            let request = Request::delete(&path).body(Body::empty()).unwrap();
            let removal = tokio::spawn(agent.router.clone().oneshot(request));
            let last = if id.is_some() { "DELETE" } else { "GET" };
            let reached = || {
                let host = agent.host.lock().unwrap();
                host.asked.iter().any(|asked| asked.starts_with(last))
            };
            for _ in 0..500 {
                if reached() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(reached(), "{name}");
            drop(create);
            agent.host.lock().unwrap().hold_look_up = None;
            answered.notify_one();

            let expected = if id.is_some() {
                StatusCode::OK
            } else {
                StatusCode::CONFLICT
            };
            assert_eq!(removal.await.unwrap().unwrap().status(), expected, "{name}");
            assert!(
                agent.containers().is_empty() && agent.has_volume(),
                "{name}"
            );
            let (status, body) = agent.delete(&path).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(!agent.has_volume(), "{name}");
        }
    }

    /// The container a removal finds beside a create may be the one that create just
    /// made. Such a removal ends with its caller: it does not go on to remove a
    /// container, and then its data, that a create has reported meanwhile.
    #[tokio::test]
    async fn a_removal_beside_a_create_ends_with_its_caller() {
        let agent = Agent::with("ends-with-caller", Some(NEW)).await;
        let looked_up = Arc::new(tokio::sync::Notify::new());
        agent.host.lock().unwrap().hold_look_up = Some(looked_up.clone());
        let create = CreateInProgress::claim("ends-with-caller").expect("free");
        let request = Request::delete("/agent/services/ends-with-caller")
            .body(Body::empty())
            .unwrap();
        let caller = tokio::spawn(agent.router.clone().oneshot(request));
        for _ in 0..500 {
            if !agent.host.lock().unwrap().asked.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!agent.host.lock().unwrap().asked.is_empty(), "looked up");
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());

        drop(create);
        looked_up.notify_one();
        // Long enough for a removal that went on to do so.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(agent.changes(), Vec::<String>::new());
        assert!(!agent.containers().is_empty() && agent.has_volume());
    }

    /// A caller that hangs up once the container is gone leaves no data volume behind
    /// under a free name: the removal keeps the name until it has cleared it.
    #[tokio::test]
    async fn a_removal_whose_caller_hangs_up_is_finished() {
        for (name, by_id) in [("hung-up-by-id", true), ("hung-up-by-name", false)] {
            let agent = Agent::with(name, Some(OLD)).await;
            let answered = Arc::new(tokio::sync::Notify::new());
            agent.host.lock().unwrap().hold_removal = Some(answered.clone());
            let path = if by_id {
                removal::service_container_path(name, OLD)
            } else {
                format!("/agent/services/{name}")
            };
            let request = Request::delete(path).body(Body::empty()).unwrap();
            let caller = tokio::spawn(agent.router.clone().oneshot(request));
            let until = |done: Box<dyn Fn() -> bool>| async move {
                for _ in 0..500 {
                    if done() {
                        return true;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                false
            };
            let host = agent.host.clone();
            assert!(until(Box::new(move || host.lock().unwrap().containers.is_empty())).await);
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
            assert!(agent.has_volume());
            assert!(CreateInProgress::claim(name).is_none(), "{name} is free");

            answered.notify_one();
            let held = name.to_string();
            assert!(
                until(Box::new(move || CreateInProgress::claim(&held).is_some())).await,
                "{name} is never given up"
            );
            assert!(!agent.has_volume(), "{name}");
        }
    }

    /// A stop that arrives while the volume is cleared is not of the container that
    /// was removed: it still refuses the starts from before it.
    #[tokio::test]
    async fn a_stop_during_the_volumes_removal_is_kept() {
        for (name, by_id) in [("stop-kept-by-id", true), ("stop-kept-by-name", false)] {
            let agent = Agent::with(name, Some(OLD)).await;
            let cleared = Arc::new(tokio::sync::Notify::new());
            agent.host.lock().unwrap().hold_volume = Some(cleared.clone());
            let path = if by_id {
                removal::service_container_path(name, OLD)
            } else {
                format!("/agent/services/{name}")
            };
            let request = Request::delete(path).body(Body::empty()).unwrap();
            let removal = tokio::spawn(agent.router.clone().oneshot(request));
            for _ in 0..500 {
                if !agent.has_volume() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(!agent.has_volume(), "{name}: the volume is being removed");
            let fence = &agent.state.lifecycle_fence;
            fence.record_stop(name, Some(9)).await;
            cleared.notify_one();
            assert_eq!(removal.await.unwrap().unwrap().status(), StatusCode::OK);
            assert!(fence.admit_start(name, Some(1)).await.is_err(), "{name}");
        }
    }

    /// A stop that names the container by its ID is ordered with the starts that
    /// name it by its name.
    #[tokio::test]
    async fn a_stop_by_id_refuses_an_older_start_by_name() {
        const ID: &str = "01d001d001d001d001d001d001d001d001d001d001d001d001d001d001d001d0";
        let agent = Agent::with("stopped-by-id", Some(ID)).await;
        let order = |issued_at_ms| {
            axum::extract::Query(super::super::LifecycleOrder {
                issued_at_ms: Some(issued_at_ms),
            })
        };
        let state = || State(agent.state.clone());
        let path = |reference: &str| axum::extract::Path(reference.to_string());
        let stopped = super::super::stop_service(state(), path(ID), order(9)).await;
        assert_eq!(stopped.into_response().status(), StatusCode::OK);
        let start = super::super::start_service(state(), path("stopped-by-id"), order(1)).await;
        assert_eq!(start.into_response().status(), StatusCode::CONFLICT);
    }

    /// A stop by ID that cannot be ordered with the starts, because Docker gives no
    /// name for the container, is not carried out and not answered as one that was.
    /// Asked again, it is both.
    #[tokio::test]
    async fn a_stop_by_id_needs_the_containers_name() {
        const ID: &str = "02d002d002d002d002d002d002d002d002d002d002d002d002d002d002d002d0";
        let agent = Agent::with("needs-name", Some(ID)).await;
        let stop = || async {
            let order = super::super::LifecycleOrder {
                issued_at_ms: Some(9),
            };
            let (state, path) = (State(agent.state.clone()), axum::extract::Path(ID.into()));
            super::super::stop_service(state, path, axum::extract::Query(order))
                .await
                .into_response()
                .status()
        };
        let docker = |look_up_fails: bool, name: &str| {
            let mut host = agent.host.lock().unwrap();
            host.broken = look_up_fails;
            host.containers[0].name = name.to_string();
        };

        for (look_up_fails, name) in [(true, "needs-name"), (false, "")] {
            docker(look_up_fails, name);
            assert_eq!(stop().await, StatusCode::INTERNAL_SERVER_ERROR, "{name:?}");
            assert_eq!(agent.changes(), Vec::<String>::new(), "{name:?}");
        }

        docker(false, "needs-name");
        assert_eq!(stop().await, StatusCode::OK);
        assert_eq!(agent.changes(), [format!("POST containers/{ID}/stop")]);
        let fence = &agent.state.lifecycle_fence;
        assert!(fence.admit_start("needs-name", Some(1)).await.is_err());
    }

    /// The expected container still exists under another name. It is not gone, so
    /// no answer may say so, whether or not something else has its old name.
    #[tokio::test]
    async fn a_renamed_container_is_reported_and_kept() {
        let agent = Agent::with("renamed", Some(OLD)).await;
        agent.host.lock().unwrap().containers[0].name = "kept-aside".to_string();
        for _ in ["the name is free", "the name is taken"] {
            let (status, body) = agent.remove(OLD).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert!(body["error"].as_str().unwrap().contains("kept-aside"));
            assert!(agent.has_volume());
            assert_eq!(agent.changes(), Vec::<String>::new());
            let taken = container(NEW, "renamed");
            agent.host.lock().unwrap().containers.push(taken);
        }
    }

    #[tokio::test]
    async fn nothing_is_deleted_without_an_answer_or_an_id() {
        let agent = Agent::with("unsure", Some(OLD)).await;
        agent.host.lock().unwrap().broken = true;
        let (status, body) = agent.remove(OLD).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(agent.changes(), Vec::<String>::new());

        agent.host.lock().unwrap().broken = false;
        let (status, body) = agent.remove("unsure").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(agent.changes(), Vec::<String>::new());
        assert!(agent.has_volume());
    }
}
