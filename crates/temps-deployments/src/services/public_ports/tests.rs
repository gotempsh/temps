// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The environment side of public ports, through its API, on a real,
//! migrated database. The rules every kind shares are tested in
//! `temps-workload-ports`.

use std::net::Ipv4Addr;
use std::sync::Mutex;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use sea_orm::ActiveModelTrait;
use temps_auth::{AuthContext, Role};
use temps_core::public_ports::PublicPortsHost;
use temps_entities::deployment_config::DeploymentConfig;
use temps_entities::workload_public_ports;
use temps_host_policy::LocalHostPolicy;
use temps_workload_ports::service::PoolChange;
use tower::ServiceExt;

use super::*;
use crate::handlers::public_ports::{routes, EnvironmentPublicPortsAppState};
use crate::jobs::node_image::fake::FakeImageStore;
use crate::services::egress_recording::tests as seeds;
use seeds::{ELSEWHERE, OTHER_PROJECT, PRODUCTION, PROJECT, STAGING};

mod rollout;

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<(String, serde_json::Value)>>);

#[async_trait]
impl temps_core::AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::audit::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        let body = serde_json::from_str(&operation.serialize()?).unwrap();
        self.0
            .lock()
            .unwrap()
            .push((operation.operation_type(), body));
        Ok(())
    }
}

const IMAGE: &str = "registry.example.com/game:1";

struct Fixture {
    // Dropped last: its schema goes with it.
    seeded: seeds::Fixture,
    ports: Arc<PublicPortService>,
    adapter: Arc<EnvironmentPortsAdapter>,
    audit: Arc<RecordingAudit>,
    images: Arc<FakeImageStore>,
    /// What was asked of the job processor; dropping it closes the queue.
    jobs: tokio::sync::broadcast::Receiver<temps_core::Job>,
    app: Router,
}

/// STAGING never ran (its one container is gone), PRODUCTION runs on the
/// control plane and the worker, ELSEWHERE belongs to another project.
async fn fixture() -> Option<Fixture> {
    let seeded = seeds::fixture().await?;
    let db = seeded.db.connection_arc();
    let ports = Arc::new(PublicPortService::new(
        db.clone(),
        PublicPortsHost {
            enabled: true,
            address: Some(Ipv4Addr::new(203, 0, 113, 7)),
            ephemeral: (32768, 60999),
            denied_by_host_policy: false,
        },
        LocalHostPolicy::unrestricted(),
    ));
    let (queue, jobs) = temps_queue::BroadcastQueueService::create_job_queue_arc_with_receiver(8);
    let deployments = crate::services::services::tests::create_cleanup_service_with_queue(
        db.clone(),
        Arc::new(crate::services::services::tests::MockContainerDeployer::new()),
        queue,
    );
    let adapter = Arc::new(EnvironmentPortsAdapter::new(
        db.clone(),
        Arc::new(deployments),
        true,
    ));
    ports.register(adapter.clone());
    ports.set_pool(None, pool(20000, 20010)).await.unwrap();
    let audit = Arc::new(RecordingAudit::default());
    let images = Arc::new(FakeImageStore {
        config: Some(temps_deployer::ImageConfig::from_raw(
            &["8080/tcp".into(), "7777/udp".into(), "7777/tcp".into()],
            None,
            &[],
            &[],
        )),
        ..Default::default()
    });
    let app = routes().with_state(Arc::new(EnvironmentPublicPortsAppState {
        service: Arc::new(EnvironmentPublicPorts::new(
            db,
            ports.clone(),
            images.clone(),
        )),
        audit_service: audit.clone(),
        project_access_checker: None,
    }));
    Some(Fixture {
        seeded,
        ports,
        adapter,
        audit,
        images,
        jobs,
        app,
    })
}

fn pool(start: u16, end: u16) -> PoolChange {
    PoolChange {
        ranges: vec![temps_entities::public_port_pools::PoolRange { start, end }],
        publish_address: None,
        public_address: None,
        revision: None,
    }
}

fn as_role(role: Role) -> Option<AuthContext> {
    Some(AuthContext::new_session(
        crate::handlers::egress_recording::tests::member(),
        role,
    ))
}

impl Fixture {
    fn db(&self) -> Arc<DatabaseConnection> {
        self.seeded.db.connection_arc()
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
        auth: Option<AuthContext>,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(
                body.map(|body| Body::from(body.to_string()))
                    .unwrap_or_default(),
            )
            .unwrap();
        request
            .extensions_mut()
            .insert(temps_core::RequestMetadata {
                ip_address: "198.51.100.20".to_string(),
                user_agent: "public-ports-test".to_string(),
                headers: HeaderMap::new(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: "http://localhost".to_string(),
                scheme: "http".to_string(),
                host: "localhost".to_string(),
                is_secure: false,
            });
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// Make the deployment of PRODUCTION's seeded container the current one,
    /// with no other under way.
    async fn run_production(&self) -> deployment_containers::Model {
        deployments::Entity::update_many()
            .col_expr(
                deployments::Column::State,
                sea_orm::sea_query::Expr::value("completed"),
            )
            .filter(deployments::Column::EnvironmentId.eq(PRODUCTION))
            .exec(self.db().as_ref())
            .await
            .unwrap();
        let container = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::ContainerId.eq("container-0"))
            .one(self.db().as_ref())
            .await
            .unwrap()
            .unwrap();
        environments::ActiveModel {
            id: Set(PRODUCTION),
            current_deployment_id: Set(Some(container.deployment_id)),
            ..Default::default()
        }
        .update(self.db().as_ref())
        .await
        .unwrap();
        deployment_containers::ActiveModel {
            id: Set(container.id),
            image_name: Set(Some(IMAGE.to_string())),
            container_port: Set(Some(8080)),
            ..Default::default()
        }
        .update(self.db().as_ref())
        .await
        .unwrap()
    }

    async fn configure(&self, environment_id: i32, config: DeploymentConfig) {
        environments::ActiveModel {
            id: Set(environment_id),
            deployment_config: Set(Some(config)),
            ..Default::default()
        }
        .update(self.db().as_ref())
        .await
        .unwrap();
    }

    async fn config(&self, environment_id: i32) -> DeploymentConfig {
        environments::Entity::find_by_id(environment_id)
            .one(self.db().as_ref())
            .await
            .unwrap()
            .unwrap()
            .deployment_config
            .unwrap_or_default()
    }
}

fn url(project_id: i32, environment_id: i32) -> String {
    format!("/projects/{project_id}/environments/{environment_id}/public-ports")
}

fn game() -> Option<serde_json::Value> {
    Some(serde_json::json!({
        "name": "game", "transport": "both", "container_port": 7777, "public_port": 20007
    }))
}

#[tokio::test]
async fn a_port_is_claimed_shown_and_given_up() {
    let Some(f) = fixture().await else { return };
    let path = url(PROJECT, STAGING);

    for (method, body) in [("GET", None), ("POST", game())] {
        let (status, _) = f.send(method, &path, body, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}");
    }
    let (status, body) = f.send("POST", &path, game(), as_role(Role::Reader)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // The right environment under the wrong project is not found.
    let (status, body) = f
        .send(
            "POST",
            &url(OTHER_PROJECT, STAGING),
            game(),
            as_role(Role::User),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = f.send("GET", &path, None, as_role(Role::Reader)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["capability"]["configured"], true, "{body}");
    assert_eq!(body["can_choose_server"], true);
    assert_eq!(body["stop_timeout_seconds"], 60);
    assert!(f.audit.0.lock().unwrap().is_empty());

    let (status, body) = f.send("POST", &path, game(), as_role(Role::User)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["ports"].as_array().unwrap().len(), 2, "{body}");
    assert_eq!(body["ports"][0]["address"], "203.0.113.7:20007");
    assert_eq!(body["ports"][0]["state"], "pending");
    let config = f.config(STAGING).await;
    assert_eq!(config.target_nodes, Some(vec![0]), "pinned to its server");
    assert_eq!(config.replicas, 1);

    // Another project hears that it is taken, and by whom only if it may
    // read that project, which every user here can.
    let (status, taken) = f
        .send(
            "POST",
            &url(OTHER_PROJECT, ELSEWHERE),
            Some(serde_json::json!({
                "name": "game", "transport": "udp", "container_port": 1, "public_port": 20007,
                "node_id": 0
            })),
            as_role(Role::User),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{taken}");
    assert_eq!(taken["held_by_project_id"], PROJECT, "{taken}");

    // Nothing publishes it yet, so it is free at once.
    let id = body["ports"][0]["id"].as_i64().unwrap();
    let (status, body) = f
        .send(
            "DELETE",
            &format!("{path}/{id}"),
            None,
            as_role(Role::Reader),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = f
        .send("DELETE", &format!("{path}/{id}"), None, as_role(Role::User))
        .await;
    assert_eq!(
        (status, body["freed"].clone()),
        (StatusCode::OK, true.into())
    );
    let (status, _) = f
        .send("DELETE", &format!("{path}/{id}"), None, as_role(Role::User))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let audited: Vec<String> = f
        .audit
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|(operation, _)| operation.clone())
        .collect();
    assert_eq!(audited, ["PUBLIC_PORTS_CLAIMED", "PUBLIC_PORT_REMOVED"]);
}

#[tokio::test]
async fn settings_a_port_does_not_work_with_are_named() {
    let Some(f) = fixture().await else { return };
    for (config, code) in [
        (
            DeploymentConfig {
                replicas: 3,
                ..Default::default()
            },
            "replicas",
        ),
        (
            DeploymentConfig {
                on_demand: true,
                ..Default::default()
            },
            "on_demand",
        ),
    ] {
        f.configure(STAGING, config).await;
        let (status, body) = f
            .send("POST", &url(PROJECT, STAGING), game(), as_role(Role::User))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["reason_code"], code, "{body}");
    }
    // Checked again under the lock: a setting saved after the claim was read.
    let txn = sea_orm::TransactionTrait::begin(f.db().as_ref())
        .await
        .unwrap();
    let error = f
        .adapter
        .pin(&txn, i64::from(STAGING), None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            PublicPortError::Blocked {
                code: "on_demand",
                ..
            }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn a_port_goes_to_a_server_the_environment_may_run_on() {
    let Some(f) = fixture().await else { return };
    let worker = f.seeded.worker;
    let target = |nodes: &[i32], labels: Option<serde_json::Value>| DeploymentConfig {
        target_nodes: Some(nodes.to_vec()),
        target_labels: labels,
        ..Default::default()
    };
    let server = |f: &Fixture| {
        let adapter = f.adapter.clone();
        async move { adapter.load(i64::from(STAGING)).await.unwrap().server }
    };
    assert_eq!(server(&f).await, ServerPin::Free { default: None });
    f.configure(STAGING, target(&[worker], None)).await;
    assert_eq!(server(&f).await, ServerPin::Fixed(Some(worker)));
    f.configure(STAGING, target(&[worker, f.seeded.mac], None))
        .await;
    assert_eq!(
        server(&f).await,
        ServerPin::Free {
            default: Some(worker)
        }
    );

    let pin = |node| {
        let (db, adapter) = (f.db(), f.adapter.clone());
        async move {
            let txn = sea_orm::TransactionTrait::begin(db.as_ref()).await.unwrap();
            let result = adapter.pin(&txn, i64::from(STAGING), node).await;
            txn.commit().await.unwrap();
            result
        }
    };
    let error = pin(None).await.unwrap_err();
    assert!(error.to_string().contains("target nodes"), "{error}");
    f.configure(STAGING, target(&[], Some(serde_json::json!({"zone": "a"}))))
        .await;
    let error = pin(Some(worker)).await.unwrap_err();
    assert!(error.to_string().contains("target labels"), "{error}");
    f.configure(STAGING, target(&[], None)).await;
    pin(Some(worker)).await.unwrap();
    assert_eq!(f.config(STAGING).await.target_nodes, Some(vec![worker]));
}

/// A deployment or a move can say where the stack lives after the claim
/// looked at it, so the pin looks again.
#[tokio::test]
async fn a_port_is_not_pinned_away_from_the_stack_it_is_for() {
    let Some(f) = fixture().await else { return };
    let worker = f.seeded.worker;
    let db = f.db();
    projects::ActiveModel {
        id: Set(PROJECT),
        preset: Set(temps_entities::preset::Preset::DockerCompose),
        ..Default::default()
    }
    .update(db.as_ref())
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let home = temps_entities::compose_placements::ActiveModel {
        environment_id: Set(STAGING),
        node_id: Set(Some(worker)),
        pinned_at: Set(now),
        vacate_pending: Set(false),
        vacate_node_id: Set(None),
        updated_at: Set(now),
    };
    home.insert(db.as_ref()).await.unwrap();

    let pin = |node| {
        let (db, adapter) = (f.db(), f.adapter.clone());
        async move {
            let txn = sea_orm::TransactionTrait::begin(db.as_ref()).await.unwrap();
            let result = adapter.pin(&txn, i64::from(STAGING), node).await;
            txn.commit().await.unwrap();
            result
        }
    };
    let error = pin(None).await.unwrap_err();
    assert!(
        error.to_string().contains(&format!("server {worker}")),
        "{error}"
    );
    assert_eq!(f.config(STAGING).await.target_nodes, None, "not pinned");
    pin(Some(worker)).await.unwrap();

    temps_entities::compose_placements::ActiveModel {
        environment_id: Set(STAGING),
        vacate_pending: Set(true),
        ..Default::default()
    }
    .update(db.as_ref())
    .await
    .unwrap();
    let error = pin(Some(worker)).await.unwrap_err();
    assert!(error.to_string().contains("moving"), "{error}");
}

#[tokio::test]
async fn protections_a_port_bypasses_have_to_be_acknowledged() {
    let Some(f) = fixture().await else { return };
    let security = serde_json::from_value(serde_json::json!({
        "rateLimiting": { "enabled": true, "maxRequestsPerMinute": 60 }
    }))
    .unwrap();
    f.configure(
        STAGING,
        DeploymentConfig {
            security: Some(security),
            ..Default::default()
        },
    )
    .await;
    let path = url(PROJECT, STAGING);
    let (_, body) = f.send("GET", &path, None, as_role(Role::Reader)).await;
    assert_eq!(
        body["unprotected_by"],
        serde_json::json!(["Rate limits"]),
        "{body}"
    );
    let (status, body) = f.send("POST", &path, game(), as_role(Role::User)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let mut request = game().unwrap();
    request["acknowledge_unprotected"] = true.into();
    let (status, body) = f
        .send("POST", &path, Some(request), as_role(Role::User))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn a_port_makes_the_process_wait_for_its_save() {
    let Some(f) = fixture().await else { return };
    let db = f.db();
    let grace = |id| {
        let db = db.clone();
        async move {
            let one =
                crate::jobs::mark_deployment_complete::environment_stop_grace(db.as_ref(), id)
                    .await;
            let many = crate::jobs::mark_deployment_complete::stop_graces(db.as_ref(), &[id]).await;
            assert_eq!(many.get(&id), Some(&one));
            one.as_secs()
        }
    };
    assert_eq!(grace(STAGING).await, 10);
    f.ports
        .claim(
            workload(STAGING),
            NewClaim {
                name: "game".into(),
                service_name: None,
                transports: vec![PublicPortTransport::Udp],
                container_port: 7777,
                public_port: None,
                node: None,
                acknowledge_unprotected: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(grace(STAGING).await, 60);
    assert_eq!(grace(PRODUCTION).await, 10, "others keep the default");
    let mut config = f.config(STAGING).await;
    config.stop_timeout_seconds = Some(5);
    f.configure(STAGING, config).await;
    assert_eq!(grace(STAGING).await, 5, "what the owner set wins");
}

#[tokio::test]
async fn what_an_image_exposes_is_suggested_until_it_is_open() {
    let Some(f) = fixture().await else { return };
    let suggested = |body: &serde_json::Value| body["services"][0]["suggested_ports"].clone();
    let path = url(PROJECT, PRODUCTION);
    // No deployment yet, so there is no image to read.
    let (status, body) = f.send("GET", &path, None, as_role(Role::Reader)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(suggested(&body), serde_json::json!([]));

    f.run_production().await;
    // The image is gone from this server: nothing to suggest, and no error.
    let (status, body) = f.send("GET", &path, None, as_role(Role::Reader)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(suggested(&body), serde_json::json!([]));

    f.images
        .images
        .lock()
        .unwrap()
        .insert(IMAGE.into(), "sha256:game".into());
    // Not 8080, where the app answers the proxy.
    let (_, body) = f.send("GET", &path, None, as_role(Role::Reader)).await;
    assert_eq!(
        suggested(&body),
        serde_json::json!([
            { "container_port": 7777, "transport": "udp" },
            { "container_port": 7777, "transport": "tcp" },
        ]),
        "{body}"
    );

    let (status, body) = f.send("POST", &path, game(), as_role(Role::User)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (_, body) = f.send("GET", &path, None, as_role(Role::Reader)).await;
    assert_eq!(suggested(&body), serde_json::json!([]), "{body}");
}

#[tokio::test]
async fn removing_an_open_port_redeploys_what_runs() {
    let Some(f) = fixture().await else { return };
    assert_eq!(
        f.adapter.republish(i64::from(STAGING)).await.unwrap(),
        Republish::NothingRunning
    );
    f.run_production().await;
    let mut jobs = f.jobs.resubscribe();
    assert_eq!(
        f.adapter.republish(i64::from(PRODUCTION)).await.unwrap(),
        Republish::Started
    );
    jobs.try_recv().expect("a deployment was asked for");
}

/// The port is given up before its container is replaced, so the log says so
/// also when the replacement does not start.
#[tokio::test]
async fn a_removal_whose_redeploy_did_not_start_is_audited() {
    let Some(f) = fixture().await else { return };
    let serving = f.run_production().await.deployment_id;
    let path = url(PROJECT, PRODUCTION);
    let (status, body) = f.send("POST", &path, game(), as_role(Role::User)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let of = workload(PRODUCTION);
    f.ports.take_up(of, serving).await.unwrap();
    let published = temps_workload_ports::Outcome::Published;
    f.ports.settle(of, serving, &published).await.unwrap();
    // Nothing to build it from again.
    projects::ActiveModel {
        id: Set(PROJECT),
        repo_owner: Set(String::new()),
        ..Default::default()
    }
    .update(f.db().as_ref())
    .await
    .unwrap();

    let before = f.audit.0.lock().unwrap().len();
    let id = body["ports"][0]["id"].as_i64().unwrap();
    let (status, body) = f
        .send("DELETE", &format!("{path}/{id}"), None, as_role(Role::User))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(f.audit.0.lock().unwrap().len(), before + 1, "audited once");
    let claims = f.ports.status(of).await.unwrap().claims;
    let claim = claims.iter().find(|claim| claim.id == id).unwrap();
    assert!(claim.state_reason.is_some(), "and the port says it is open");
}

impl Fixture {
    /// Another deployment of PRODUCTION, in `state`.
    async fn another(&self, state: &str) -> i32 {
        let now = chrono::Utc::now();
        deployments::ActiveModel {
            project_id: Set(PROJECT),
            environment_id: Set(PRODUCTION),
            slug: Set(format!("another-{}", uuid::Uuid::new_v4().simple())),
            state: Set(state.to_string()),
            metadata: Set(Some(Default::default())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(self.db().as_ref())
        .await
        .unwrap()
        .id
    }
}

/// Redeploying what runs would cancel the push that is being built, and put
/// the version before it live.
#[tokio::test]
async fn removing_a_port_leaves_a_newer_deployment_alone() {
    let Some(f) = fixture().await else { return };
    let serving = f.run_production().await.deployment_id;
    let path = url(PROJECT, PRODUCTION);
    let (status, body) = f.send("POST", &path, game(), as_role(Role::User)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let of = workload(PRODUCTION);
    f.ports.take_up(of, serving).await.unwrap();
    let published = temps_workload_ports::Outcome::Published;
    f.ports.settle(of, serving, &published).await.unwrap();

    let pushed = f.another("running").await;
    let mut jobs = f.jobs.resubscribe();
    let id = body["ports"][0]["id"].as_i64().unwrap();
    let port = format!("{path}/{id}");
    let (status, body) = f.send("DELETE", &port, None, as_role(Role::User)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["freed"], false, "what runs still publishes it");
    assert!(jobs.try_recv().is_err(), "nothing else may be deployed");

    // The newer deployment does not take it up, and closes it.
    let taken = f.ports.take_up(of, pushed).await.unwrap();
    assert!(taken.iter().all(|taken| taken.claim_id != id));
    f.ports.settle(of, pushed, &published).await.unwrap();
    let left = f.ports.status(of).await.unwrap().claims;
    assert!(left.iter().all(|claim| claim.id != id), "{left:?}");
}

/// The first deployment has created its container, and nothing serves yet:
/// nothing would be redeployed, and the port would stay open unclaimed.
#[tokio::test]
async fn a_port_its_deployment_is_opening_cannot_be_removed() {
    let Some(f) = fixture().await else { return };
    let path = url(PROJECT, PRODUCTION);
    let (status, body) = f.send("POST", &path, game(), as_role(Role::User)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["ports"][0]["id"].as_i64().unwrap();
    let first = f.another("running").await;
    f.ports.take_up(workload(PRODUCTION), first).await.unwrap();

    let port = format!("{path}/{id}");
    let (status, body) = f.send("DELETE", &port, None, as_role(Role::User)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let detail = body["detail"].as_str().unwrap();
    assert!(detail.contains(&format!("deployment {first}")), "{detail}");
    let claims = f.ports.status(workload(PRODUCTION)).await.unwrap().claims;
    assert_eq!(claims.len(), 2, "still held");

    // Just failed: its container may still be there. Long ago: it is not.
    let ended = |ago: i64| {
        let db = f.db();
        async move {
            deployments::ActiveModel {
                id: Set(first),
                state: Set("failed".to_string()),
                finished_at: Set(Some(chrono::Utc::now() - chrono::Duration::seconds(ago))),
                ..Default::default()
            }
            .update(db.as_ref())
            .await
            .unwrap();
        }
    };
    ended(1).await;
    let (status, body) = f.send("DELETE", &port, None, as_role(Role::User)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    ended(3600).await;
    let (status, body) = f.send("DELETE", &port, None, as_role(Role::User)).await;
    assert_eq!((status, &body["freed"]), (StatusCode::OK, &true.into()));
}

#[test]
fn a_deployment_that_cannot_publish_its_ports_is_refused_before_the_stop() {
    use EnvironmentWorkloadMode::{Enforce, Legacy, Shadow};
    assert_eq!(publishing_blocker(Legacy, 1), None);
    assert_eq!(publishing_blocker(Shadow, 1), None);
    let says = |mode, replicas| publishing_blocker(mode, replicas).unwrap();
    assert!(says(Legacy, 2).contains("2 replicas"));
    assert!(says(Enforce, 1).contains("workload_mode"));
}
