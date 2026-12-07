// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! This worker's PostgreSQL HA primary endpoints
//! ([`temps_network::primary_endpoint`]).
//!
//! Runs the forwarder on this node's app network and, once it listens,
//! polls the control plane every [`SyncTiming::interval`] for where each
//! cluster's endpoint forwards to. Polling is also how the control plane
//! learns that this node serves the endpoints: a node that cannot (Docker in
//! a VM) never polls, so apps keep member addresses in their variables.
//!
//! A control plane that cannot be reached changes nothing: the endpoints
//! keep forwarding to the last primary they were given, which is still right
//! unless the cluster fails over while the control plane is down (apps'
//! `POSTGRES_URL` also lists the members for that case). Nor does one that
//! has just restarted: until it has loaded every cluster it says so, and a
//! cluster whose monitor has not answered it yet keeps its last target. A
//! control plane that predates the endpoints answers 404 and is asked again
//! only every [`SyncTiming::unsupported_retry`].
//!
//! Load: one small GET per interval; the answer is the control plane's
//! in-memory table.

use std::sync::Arc;
use std::time::Duration;

use temps_network::primary_endpoint::{
    EndpointState, NodeEndpointSlot, PrimaryEndpoint, WorkerEndpoints,
};
use thiserror::Error;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::AgentConfig;

/// How often the endpoints are read, and how failures back off.
#[derive(Debug, Clone, Copy)]
pub struct SyncTiming {
    /// Between two successful reads. With the control plane's 5 s monitor
    /// tick, a switchover reaches this node's endpoints within about 7 s.
    pub interval: Duration,
    /// The longest wait between attempts while the control plane fails.
    pub max_backoff: Duration,
    /// Between attempts against a control plane that predates the route.
    pub unsupported_retry: Duration,
}

impl Default for SyncTiming {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(2),
            max_backoff: Duration::from_secs(30),
            unsupported_retry: Duration::from_secs(60),
        }
    }
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PrimaryEndpointSyncError {
    #[error("could not read the primary endpoints from {url}: {reason}")]
    Request { url: String, reason: String },

    #[error("the control plane at {url} does not serve primary endpoints (it predates them)")]
    NotServed { url: String },

    #[error("the control plane answered {status} for {url}")]
    Status { url: String, status: u16 },

    #[error("the primary endpoints from {url} could not be read: {reason}")]
    Decode { url: String, reason: String },
}

/// Start syncing this node's endpoints and serving them on the app network.
pub fn start(config: &AgentConfig, docker: Arc<bollard::Docker>, slot: NodeEndpointSlot) {
    let http = match crate::control_plane_client_builder(config)
        .timeout(REQUEST_TIMEOUT)
        .build()
    {
        Ok(http) => http,
        Err(error) => {
            warn!(
                node_id = config.node_id,
                error = %error,
                "Cannot build the client for PostgreSQL HA primary endpoints; apps on this node \
                 reach cluster members directly"
            );
            return;
        }
    };
    let url = endpoints_url(&config.control_plane_url, config.node_id);
    let (endpoints, receiver) = watch::channel(Vec::new());
    let token = config.token.clone();
    let served = slot.clone();
    tokio::spawn(async move {
        if serves_endpoints(&served).await {
            poll(http, url, token, endpoints, served, SyncTiming::default()).await;
        }
    });
    temps_network::primary_endpoint::spawn_node_endpoints(
        docker,
        temps_core::NETWORK_NAME.clone(),
        slot,
        receiver,
        temps_network::resolver_access::ResolverAccessOwner::NodeEndpoints,
    );
}

/// Wait until this node knows whether it serves the endpoints.
async fn serves_endpoints(slot: &NodeEndpointSlot) -> bool {
    loop {
        match slot.settled(Duration::from_secs(60)).await {
            EndpointState::Served(_) => return true,
            EndpointState::NotServed => return false,
            EndpointState::Pending => continue,
        }
    }
}

/// The endpoints to serve after `answer`, or `None` to keep `known`: a
/// control plane that has not loaded every cluster yet changes nothing, and
/// a cluster it has not heard from yet keeps the target this node has.
fn merge(known: &[PrimaryEndpoint], answer: WorkerEndpoints) -> Option<Vec<PrimaryEndpoint>> {
    if !answer.loaded {
        return None;
    }
    let mut next = answer.endpoints;
    for service_id in answer.pending {
        if next
            .iter()
            .any(|endpoint| endpoint.service_id == service_id)
        {
            continue;
        }
        if let Some(endpoint) = known
            .iter()
            .find(|endpoint| endpoint.service_id == service_id)
        {
            next.push(endpoint.clone());
        }
    }
    next.sort_by_key(|endpoint| endpoint.service_id);
    Some(next)
}

fn endpoints_url(control_plane_url: &str, node_id: i32) -> String {
    format!(
        "{}/api/internal/nodes/{node_id}/postgres/primary-endpoints",
        control_plane_url.trim_end_matches('/')
    )
}

/// Read the endpoints, telling the control plane which ports this node
/// listens on: apps are given a cluster's endpoint only while every node
/// listens on its port.
async fn fetch(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    listening: &[u16],
) -> Result<WorkerEndpoints, PrimaryEndpointSyncError> {
    let listening = listening
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let response = http
        .get(url)
        .query(&[("listening", listening)])
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| PrimaryEndpointSyncError::Request {
            url: url.to_string(),
            reason: error.to_string(),
        })?;
    match response.status() {
        reqwest::StatusCode::OK => {}
        reqwest::StatusCode::NOT_FOUND => {
            return Err(PrimaryEndpointSyncError::NotServed {
                url: url.to_string(),
            })
        }
        status => {
            return Err(PrimaryEndpointSyncError::Status {
                url: url.to_string(),
                status: status.as_u16(),
            })
        }
    }
    response
        .json::<WorkerEndpoints>()
        .await
        .map_err(|error| PrimaryEndpointSyncError::Decode {
            url: url.to_string(),
            reason: error.to_string(),
        })
}

/// Read the endpoints until the forwarder stops listening, publishing each
/// change to `endpoints`.
async fn poll(
    http: reqwest::Client,
    url: String,
    token: String,
    endpoints: watch::Sender<Vec<PrimaryEndpoint>>,
    slot: NodeEndpointSlot,
    timing: SyncTiming,
) {
    let mut last_error: Option<PrimaryEndpointSyncError> = None;
    let mut backoff = timing.interval;
    while !endpoints.is_closed() {
        let wait = match fetch(&http, &url, &token, &slot.listening_ports()).await {
            Ok(answer) => {
                endpoints.send_if_modified(|known| {
                    let Some(current) = merge(known, answer) else {
                        return false;
                    };
                    let changed = *known != current;
                    if changed {
                        debug!(
                            clusters = current.len(),
                            "PostgreSQL HA primary endpoints changed"
                        );
                        *known = current;
                    }
                    changed
                });
                if last_error.take().is_some() {
                    info!(%url, "Reading PostgreSQL HA primary endpoints again");
                }
                backoff = timing.interval;
                timing.interval
            }
            Err(error @ PrimaryEndpointSyncError::NotServed { .. }) => {
                if last_error.as_ref() != Some(&error) {
                    info!(error = %error, "This node serves no PostgreSQL HA primary endpoints until the control plane is upgraded");
                    last_error = Some(error);
                }
                timing.unsupported_retry
            }
            Err(error) => {
                if last_error.as_ref() != Some(&error) {
                    warn!(
                        error = %error,
                        "PostgreSQL HA primary endpoints keep their last targets until the \
                         control plane answers"
                    );
                    last_error = Some(error);
                }
                let wait = backoff;
                backoff = (backoff * 2).min(timing.max_backoff);
                wait
            }
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use std::sync::Mutex;
    use temps_network::primary_endpoint::Upstream;

    /// What the fake control plane answers next, and the query strings it
    /// was sent.
    #[derive(Clone)]
    struct Answer(Arc<Mutex<(StatusCode, String)>>, Arc<Mutex<Vec<String>>>);

    impl Answer {
        fn set(&self, status: StatusCode, body: serde_json::Value) {
            *self.0.lock().unwrap() = (status, body.to_string());
        }
    }

    async fn respond(
        State(answer): State<Answer>,
        uri: axum::http::Uri,
        headers: HeaderMap,
    ) -> (StatusCode, String) {
        answer
            .1
            .lock()
            .unwrap()
            .push(uri.query().unwrap_or_default().to_string());
        if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer t0ken") {
            return (StatusCode::UNAUTHORIZED, String::new());
        }
        answer.0.lock().unwrap().clone()
    }

    async fn control_plane() -> (String, Answer) {
        let answer = Answer(
            Arc::new(Mutex::new((
                StatusCode::OK,
                r#"{"loaded":true,"endpoints":[],"pending":[]}"#.to_string(),
            ))),
            Arc::new(Mutex::new(Vec::new())),
        );
        let app = Router::new()
            .route(
                "/api/internal/nodes/{node_id}/postgres/primary-endpoints",
                get(respond),
            )
            .with_state(answer.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), answer)
    }

    fn serving_slot() -> NodeEndpointSlot {
        let slot = NodeEndpointSlot::new();
        slot.publish(EndpointState::Served("172.18.0.1".parse().unwrap()));
        slot
    }

    fn quick() -> SyncTiming {
        SyncTiming {
            interval: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
            unsupported_retry: Duration::from_millis(40),
        }
    }

    fn body(member: &str) -> serde_json::Value {
        serde_json::json!({"loaded": true, "pending": [], "endpoints": [{
            "service_id": 7,
            "listen_port": 6040,
            "upstream": {"member": member, "host": "10.0.0.2", "port": 6042}
        }]})
    }

    async fn next(receiver: &mut watch::Receiver<Vec<PrimaryEndpoint>>) -> Vec<PrimaryEndpoint> {
        tokio::time::timeout(Duration::from_secs(5), receiver.changed())
            .await
            .expect("a change within 5s")
            .unwrap();
        receiver.borrow_and_update().clone()
    }

    #[tokio::test]
    async fn changes_are_published_and_an_unreachable_control_plane_keeps_the_last_targets() {
        let (base, answer) = control_plane().await;
        answer.set(StatusCode::OK, body("postgres-orders-node-1"));
        let (endpoints, mut receiver) = watch::channel(Vec::new());
        let task = tokio::spawn(poll(
            reqwest::Client::new(),
            endpoints_url(&format!("{base}/"), 3),
            "t0ken".to_string(),
            endpoints,
            serving_slot(),
            quick(),
        ));

        let first = next(&mut receiver).await;
        assert_eq!(
            first[0].upstream,
            Some(Upstream {
                member: "postgres-orders-node-1".into(),
                host: "10.0.0.2".into(),
                port: 6042,
            })
        );

        // A switchover: the next read moves the endpoint.
        answer.set(StatusCode::OK, body("postgres-orders-node-2"));
        let second = next(&mut receiver).await;
        assert_eq!(
            second[0].upstream.as_ref().map(|u| u.member.as_str()),
            Some("postgres-orders-node-2")
        );

        // The control plane fails: nothing changes.
        answer.set(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({}));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!receiver.has_changed().unwrap());
        assert_eq!(*receiver.borrow(), second);

        // An older control plane: still nothing dropped.
        answer.set(StatusCode::NOT_FOUND, serde_json::json!({}));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!receiver.has_changed().unwrap());

        // The control plane restarted and has not loaded its clusters: the
        // empty table it holds must not close the endpoint.
        answer.set(
            StatusCode::OK,
            serde_json::json!({"loaded": false, "endpoints": [], "pending": []}),
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!receiver.has_changed().unwrap());

        // Loaded, but this cluster's monitor has not answered yet: kept.
        answer.set(
            StatusCode::OK,
            serde_json::json!({"loaded": true, "endpoints": [], "pending": [7]}),
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!receiver.has_changed().unwrap());
        assert_eq!(*receiver.borrow(), second);

        // Recovery: the cluster was removed meanwhile.
        answer.set(
            StatusCode::OK,
            serde_json::json!({"loaded": true, "endpoints": [], "pending": []}),
        );
        assert!(next(&mut receiver).await.is_empty());

        drop(receiver);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the poller stops once nothing listens")
            .unwrap();
    }

    #[test]
    fn a_pending_cluster_keeps_its_target_and_the_others_follow_the_answer() {
        let endpoint = |service_id: i32, member: &str| PrimaryEndpoint {
            service_id,
            listen_port: 6000 + service_id as u16 * 10,
            upstream: Some(Upstream {
                member: member.into(),
                host: "10.0.0.2".into(),
                port: 6001,
            }),
        };
        let known = vec![endpoint(3, "a-1"), endpoint(5, "b-1"), endpoint(9, "c-1")];
        let answer = WorkerEndpoints {
            loaded: true,
            endpoints: vec![endpoint(3, "a-2")],
            pending: vec![5, 6],
        };
        assert_eq!(
            merge(&known, answer),
            Some(vec![endpoint(3, "a-2"), endpoint(5, "b-1")]),
            "3 moved, 5 is kept while pending, 6 is pending but was never known, 9 is gone"
        );
        let unloaded = WorkerEndpoints {
            loaded: false,
            endpoints: Vec::new(),
            pending: Vec::new(),
        };
        assert_eq!(merge(&known, unloaded), None);
    }

    #[tokio::test]
    async fn a_node_polls_only_once_it_serves_the_endpoints() {
        let slot = NodeEndpointSlot::new();
        let publisher = slot.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            publisher.publish(EndpointState::Served("172.18.0.1".parse().unwrap()));
        });
        assert!(serves_endpoints(&slot).await);
        slot.publish(EndpointState::NotServed);
        assert!(
            !serves_endpoints(&slot).await,
            "a node in a Docker VM never polls, so the control plane keeps member URLs"
        );
    }

    /// The control plane hears which ports this node listens on with every
    /// read: a cluster whose port another process holds, or that the node
    /// has not bound yet, is left out.
    #[tokio::test]
    async fn each_read_names_the_ports_this_node_listens_on() {
        let (base, answer) = control_plane().await;
        let http = reqwest::Client::new();
        let url = endpoints_url(&base, 3);
        let slot = serving_slot();
        fetch(&http, &url, "t0ken", &slot.listening_ports())
            .await
            .unwrap();
        slot.set_listening([6040, 6050]);
        fetch(&http, &url, "t0ken", &slot.listening_ports())
            .await
            .unwrap();
        assert_eq!(
            *answer.1.lock().unwrap(),
            ["listening=", "listening=6040%2C6050"]
        );
    }

    #[tokio::test]
    async fn every_failure_says_what_and_where() {
        let (base, answer) = control_plane().await;
        let http = reqwest::Client::new();
        let url = endpoints_url(&base, 3);

        answer.set(StatusCode::NOT_FOUND, serde_json::json!({}));
        assert_eq!(
            fetch(&http, &url, "t0ken", &[]).await,
            Err(PrimaryEndpointSyncError::NotServed { url: url.clone() })
        );
        assert_eq!(
            fetch(&http, &url, "wrong", &[]).await,
            Err(PrimaryEndpointSyncError::Status {
                url: url.clone(),
                status: 401
            })
        );
        answer.set(StatusCode::OK, serde_json::json!({"nope": 1}));
        assert!(matches!(
            fetch(&http, &url, "t0ken", &[]).await,
            Err(PrimaryEndpointSyncError::Decode { .. })
        ));
        let unreachable = endpoints_url("http://127.0.0.1:1", 3);
        let error = fetch(&http, &unreachable, "t0ken", &[]).await.unwrap_err();
        assert!(error.to_string().contains("127.0.0.1:1"), "{error}");
    }
}
