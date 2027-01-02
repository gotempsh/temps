// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Claims, pools and states against a real database, with a made-up
//! workload kind: two environments whose adapter answers what a test set.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, DatabaseTransaction,
    EntityTrait, QueryFilter,
};
use temps_authz::{AuthContext, Role};
use temps_core::public_ports::PublicPortsHost;
use temps_entities::public_port_pools::PoolRange;
use temps_entities::workload_public_ports::{self as claims, PublicPortState, PublicPortTransport};
use temps_entities::{environments, nodes, projects};
use temps_host_policy::{ComposePins, HostCapability, HostPolicy, LocalHostPolicy};
use temps_test_utils::TestDatabase;
use temps_workload::{WorkloadKind, WorkloadRef};
use tower::ServiceExt;

use crate::adapter::{
    Blocker, PortsWorkload, Republish, ServerPin, WorkloadPortsAdapter, WorkloadService,
};
use crate::error::{PortHolder, PublicPortError};
use crate::handlers::{disclose_holder, router, PublicPortPoolsAppState};
use crate::service::{NewClaim, Outcome, PoolChange, PublicPortService, Removal};

const TCP: PublicPortTransport = PublicPortTransport::Tcp;
const UDP: PublicPortTransport = PublicPortTransport::Udp;

#[derive(Default)]
struct Answers {
    blockers: Vec<Blocker>,
    unprotected_by: Vec<String>,
    services: Vec<String>,
    server: Option<ServerPin>,
    nothing_running: bool,
    republish_fails: bool,
    pinned: Vec<(i64, Option<i32>)>,
    republished: Vec<i64>,
    /// A deployment that is under way.
    deploying: Option<i32>,
}

struct FakeEnvironments {
    db: Arc<DatabaseConnection>,
    answers: Mutex<Answers>,
}

#[async_trait]
impl WorkloadPortsAdapter for FakeEnvironments {
    fn kind(&self) -> WorkloadKind {
        WorkloadKind::Deployment
    }
    fn noun(&self) -> &'static str {
        "environment"
    }
    async fn load(&self, id: i64) -> Result<PortsWorkload, PublicPortError> {
        let environment = environments::Entity::find_by_id(id as i32)
            .one(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("reading a test environment"))?
            .ok_or(PublicPortError::WorkloadNotFound {
                noun: "environment",
                id,
            })?;
        let answers = self.answers.lock().unwrap();
        Ok(PortsWorkload {
            workload: WorkloadRef::new(WorkloadKind::Deployment, id),
            project_id: environment.project_id,
            environment_id: Some(environment.id),
            name: environment.name,
            server: answers.server.unwrap_or(ServerPin::Free { default: None }),
            blockers: answers.blockers.clone(),
            unprotected_by: answers.unprotected_by.clone(),
            stop_timeout_seconds: 60,
            compose: !answers.services.is_empty(),
            services: answers
                .services
                .iter()
                .map(|name| WorkloadService {
                    name: Some(name.clone()),
                    suggested_ports: Vec::new(),
                })
                .collect(),
        })
    }
    async fn pin(
        &self,
        _txn: &DatabaseTransaction,
        id: i64,
        node: Option<i32>,
    ) -> Result<(), PublicPortError> {
        self.answers.lock().unwrap().pinned.push((id, node));
        Ok(())
    }
    async fn is_deploying(
        &self,
        _txn: &DatabaseTransaction,
        _id: i64,
        deployment_id: i32,
    ) -> Result<bool, PublicPortError> {
        Ok(self.answers.lock().unwrap().deploying == Some(deployment_id))
    }
    async fn republish(&self, id: i64) -> Result<Republish, PublicPortError> {
        let mut answers = self.answers.lock().unwrap();
        if answers.republish_fails {
            return Err(PublicPortError::Blocked {
                noun: "environment",
                name: "production".into(),
                code: "workload",
                reason: "its image is gone".into(),
            });
        }
        if answers.nothing_running {
            return Ok(Republish::NothingRunning);
        }
        answers.republished.push(id);
        Ok(Republish::Started)
    }
}

struct Fixture {
    test_db: TestDatabase,
    service: Arc<PublicPortService>,
    adapter: Arc<FakeEnvironments>,
    /// Two environments of two projects.
    first: WorkloadRef,
    second: WorkloadRef,
    worker: i32,
}

fn host(enabled: bool) -> PublicPortsHost {
    PublicPortsHost {
        enabled,
        address: Some(Ipv4Addr::new(203, 0, 113, 7)),
        ephemeral: (32768, 60999),
        denied_by_host_policy: false,
    }
}

fn service_with(
    db: &Arc<DatabaseConnection>,
    adapter: &Arc<FakeEnvironments>,
    enabled: bool,
    denied: bool,
) -> Arc<PublicPortService> {
    let service = Arc::new(PublicPortService::new(
        db.clone(),
        host(enabled),
        LocalHostPolicy::control_plane(Arc::new(HostPolicy::from_denials(
            denied.then_some(HostCapability::PublicPorts),
            ComposePins::default(),
        ))),
    ));
    service.register(adapter.clone());
    service
}

async fn environment(db: &DatabaseConnection, slug: &str) -> WorkloadRef {
    let now = chrono::Utc::now();
    let project = projects::ActiveModel {
        name: Set(format!("Project {slug}")),
        slug: Set(slug.to_string()),
        repo_owner: Set("owner".to_string()),
        repo_name: Set("repo".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::Dockerfile),
        directory: Set("/".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        is_deleted: Set(false),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("production".to_string()),
        slug: Set(format!("{slug}-production")),
        host: Set(format!("{slug}.example.test")),
        subdomain: Set(format!("{slug}.example.test")),
        upstreams: Set(Default::default()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    WorkloadRef::new(WorkloadKind::Deployment, i64::from(environment.id))
}

async fn fixture() -> Option<Fixture> {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("skipping: no Docker and no TEMPS_TEST_DATABASE_URL");
        return None;
    }
    let test_db = TestDatabase::with_migrations().await.unwrap();
    let db = test_db.connection_arc();
    let first = environment(&db, "first").await;
    let second = environment(&db, "second").await;
    let worker = nodes::ActiveModel {
        name: Set("worker-1".to_string()),
        token_hash: Set("unused".to_string()),
        address: Set("https://10.100.0.9:20050".to_string()),
        private_address: Set("10.100.0.9".to_string()),
        role: Set("worker".to_string()),
        status: Set("active".to_string()),
        labels: Set(serde_json::json!({})),
        capacity: Set(serde_json::json!({
            "public_ports": {
                "enabled": true, "address": "198.51.100.4", "ephemeral": [40000, 50000],
            }
        })),
        dns_resolver_consecutive_failures: Set(0),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap()
    .id;
    let adapter = Arc::new(FakeEnvironments {
        db: db.clone(),
        answers: Mutex::default(),
    });
    Some(Fixture {
        service: service_with(&db, &adapter, true, false),
        test_db,
        adapter,
        first,
        second,
        worker,
    })
}

impl Fixture {
    fn db(&self) -> Arc<DatabaseConnection> {
        self.test_db.connection_arc()
    }

    async fn open(&self, node: Option<i32>, ranges: &[(u16, u16)]) {
        self.service.set_pool(node, pool(ranges)).await.unwrap();
    }

    async fn states(&self, workload: WorkloadRef) -> Vec<(i32, PublicPortState, Option<i32>)> {
        self.service
            .status(workload)
            .await
            .unwrap()
            .claims
            .into_iter()
            .map(|claim| (claim.public_port, claim.state, claim.deployment_id))
            .collect()
    }
}

fn pool(ranges: &[(u16, u16)]) -> PoolChange {
    PoolChange {
        ranges: ranges
            .iter()
            .map(|(start, end)| PoolRange {
                start: *start,
                end: *end,
            })
            .collect(),
        revision: None,
        publish_address: None,
        public_address: None,
    }
}

fn ask(transports: &[PublicPortTransport], container: u16, public: Option<u16>) -> NewClaim {
    NewClaim {
        name: "game".into(),
        service_name: None,
        transports: transports.to_vec(),
        container_port: container,
        public_port: public,
        node: None,
        acknowledge_unprotected: false,
    }
}

fn code(error: &PublicPortError) -> &'static str {
    match error {
        PublicPortError::Unavailable { refusal, .. } => refusal.code(),
        PublicPortError::Blocked { code, .. } => code,
        PublicPortError::PortTaken { .. } => "taken",
        PublicPortError::OutsidePool { .. } => "outside",
        PublicPortError::InvalidClaim { .. } => "invalid",
        PublicPortError::NotAcknowledged { .. } => "unacknowledged",
        PublicPortError::PoolInUse { .. } => "pool_in_use",
        PublicPortError::InvalidPool { .. } => "invalid_pool",
        PublicPortError::PoolExhausted { .. } => "exhausted",
        PublicPortError::RepublishFailed { .. } => "republish",
        PublicPortError::NotRedeployed { .. } => "not_redeployed",
        PublicPortError::PoolChanged { .. } => "pool_changed",
        PublicPortError::PublishAddressInUse { .. } => "address_in_use",
        PublicPortError::StillDeploying { .. } => "deploying",
        PublicPortError::WorkloadNotFound { .. }
        | PublicPortError::ClaimNotFound { .. }
        | PublicPortError::ServerNotFound { .. }
        | PublicPortError::KindNotSupported { .. } => "not_found",
        PublicPortError::Database { .. } => "database",
    }
}

#[tokio::test]
async fn nothing_opens_until_the_variable_the_policy_and_the_pool_agree() {
    let Some(f) = fixture().await else { return };
    let claim = || ask(&[UDP], 7777, None);

    // No pool, which is how every server starts.
    let error = f.service.claim(f.first, claim()).await.unwrap_err();
    assert_eq!(code(&error), "no_pool", "{error}");

    f.open(None, &[(7600, 7999)]).await;
    for (enabled, denied, expected) in [
        (false, false, "turned_off"),
        (false, true, "turned_off"),
        (true, true, "denied_by_host_policy"),
    ] {
        let service = service_with(&f.db(), &f.adapter, enabled, denied);
        let error = service.claim(f.first, claim()).await.unwrap_err();
        assert_eq!(code(&error), expected, "{error}");
        let status = service.status(f.first).await.unwrap();
        assert_eq!(status.refusal.map(|refusal| refusal.code()), Some(expected));
        // Nor does a pool open, but it can be closed.
        assert_eq!(
            code(
                &service
                    .set_pool(None, pool(&[(7600, 8000)]))
                    .await
                    .unwrap_err()
            ),
            expected
        );
    }
    assert!(claims::Entity::find()
        .all(f.db().as_ref())
        .await
        .unwrap()
        .is_empty());

    let made = f.service.claim(f.first, claim()).await.unwrap();
    assert_eq!(made.claims[0].public_port, 7777);
    assert_eq!(made.claims[0].state, PublicPortState::Pending);
    assert_eq!(
        f.adapter.answers.lock().unwrap().pinned.last(),
        Some(&(f.first.id, None))
    );
}

#[tokio::test]
async fn a_worker_answers_for_itself() {
    let Some(f) = fixture().await else { return };
    let node = Some(f.worker);
    f.open(node, &[(20000, 20010)]).await;
    let mut request = ask(&[TCP], 1883, None);
    request.node = Some(node);

    for (capacity, expected) in [
        // An agent from before the feature, and one whose operator left it off.
        (serde_json::json!({}), "turned_off"),
        (
            serde_json::json!({"public_ports": {"enabled": false}}),
            "turned_off",
        ),
        (
            serde_json::json!({
                "public_ports": {"enabled": true, "address": "198.51.100.4"},
                "host_policy": {
                    "denied_capabilities": ["public_ports"], "pinned_compose_checks": []
                },
            }),
            "denied_by_host_policy",
        ),
        (
            serde_json::json!({"public_ports": {"enabled": true}}),
            "no_address",
        ),
    ] {
        nodes::ActiveModel {
            id: Set(f.worker),
            capacity: Set(capacity.clone()),
            ..Default::default()
        }
        .update(f.db().as_ref())
        .await
        .unwrap();
        let error = f.service.claim(f.first, request.clone()).await.unwrap_err();
        assert_eq!(code(&error), expected, "{capacity}: {error}");
    }

    // The control plane's own policy says nothing about a worker.
    nodes::ActiveModel {
        id: Set(f.worker),
        capacity: Set(serde_json::json!({
            "public_ports": {"enabled": true, "address": "198.51.100.4"}
        })),
        ..Default::default()
    }
    .update(f.db().as_ref())
    .await
    .unwrap();
    let service = service_with(&f.db(), &f.adapter, true, true);
    let made = service.claim(f.first, request).await.unwrap();
    assert_eq!(
        (made.claims[0].node_id, made.claims[0].public_port),
        (node, 20000)
    );
    let published = service.take_up(f.first, 5).await.unwrap();
    assert_eq!(published[0].publish_address, Ipv4Addr::new(198, 51, 100, 4));

    // Its ports follow the first one.
    let mut elsewhere = ask(&[TCP], 1884, None);
    elsewhere.node = Some(None);
    assert_eq!(
        code(&f.service.claim(f.first, elsewhere).await.unwrap_err()),
        "invalid"
    );
}

#[tokio::test]
async fn one_port_has_one_holder_per_server_and_transport() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    f.open(Some(f.worker), &[(7777, 7777)]).await;

    // Two at once: one gets it.
    let (a, b) = tokio::join!(
        f.service.claim(f.first, ask(&[UDP], 7777, Some(7777))),
        f.service.claim(f.second, ask(&[UDP], 7777, Some(7777))),
    );
    let (winner, loser) = if a.is_ok() {
        (f.first, b.unwrap_err())
    } else {
        (f.second, a.unwrap_err())
    };
    let other = if winner == f.first { f.second } else { f.first };
    assert!(
        matches!(
            &loser,
            PublicPortError::PortTaken {
                port: 7777,
                transport: PublicPortTransport::Udp,
                holder: PortHolder::Project { .. },
                ..
            }
        ),
        "{loser:?}"
    );
    // The message alone does not say who has it.
    assert!(!loser.to_string().contains("Project"), "{loser}");
    let hidden = disclose_holder(loser, |_| false);
    assert_eq!(hidden.status_code, StatusCode::CONFLICT);
    assert!(
        !format!("{:?}", hidden.body).contains("Project "),
        "{:?}",
        hidden.body
    );
    let seen = f
        .service
        .claim(other, ask(&[UDP], 7777, Some(7777)))
        .await
        .unwrap_err();
    assert!(disclose_holder(seen, |_| true)
        .body
        .contains_key("held_by_project"));

    // The other transport and another server are free.
    f.service
        .claim(other, ask(&[TCP], 7777, Some(7777)))
        .await
        .unwrap();
    let count = claims::Entity::find()
        .all(f.db().as_ref())
        .await
        .unwrap()
        .len();
    // Both transports take one number or nothing: 7777 is half taken by the
    // other workload, so 7778 it is.
    let both = f
        .service
        .claim(winner, ask(&[TCP, UDP], 7777, None))
        .await
        .unwrap();
    assert_eq!(
        both.claims
            .iter()
            .map(|claim| claim.public_port)
            .collect::<Vec<_>>(),
        [7778, 7778]
    );
    let refused = f
        .service
        .claim(winner, ask(&[TCP, UDP], 9000, Some(7777)))
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "taken");
    assert_eq!(
        claims::Entity::find()
            .all(f.db().as_ref())
            .await
            .unwrap()
            .len(),
        count + 2,
        "a refused pair leaves no half"
    );

    f.service.claim(winner, ask(&[UDP], 1, None)).await.unwrap();
    assert_eq!(
        code(
            &f.service
                .claim(winner, ask(&[UDP], 1, None))
                .await
                .unwrap_err()
        ),
        "exhausted"
    );
    assert_eq!(
        code(
            &f.service
                .claim(winner, ask(&[UDP], 1, Some(9999)))
                .await
                .unwrap_err()
        ),
        "outside"
    );
}

#[tokio::test]
async fn automatic_ports_differ_when_claimed_at_once() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(20000, 20009)]).await;
    let (a, b, c) = tokio::join!(
        f.service.claim(f.first, ask(&[TCP], 1883, None)),
        f.service.claim(f.second, ask(&[TCP], 1883, None)),
        f.service.claim(f.first, ask(&[TCP], 1884, None)),
    );
    let ports: BTreeSet<i32> = [a, b, c]
        .into_iter()
        .map(|claimed| claimed.unwrap().claims[0].public_port)
        .collect();
    assert_eq!(ports, [20000, 20001, 20002].into());
}

#[tokio::test]
async fn a_claim_is_refused_with_what_is_in_the_way() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    f.adapter.answers.lock().unwrap().blockers = vec![Blocker {
        code: "replicas",
        reason: "it runs 3 replicas. Set replicas to 1".into(),
    }];
    let error = f
        .service
        .claim(f.first, ask(&[UDP], 7777, None))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "replicas");
    assert!(error.to_string().contains("3 replicas"), "{error}");

    {
        let mut answers = f.adapter.answers.lock().unwrap();
        answers.blockers.clear();
        answers.unprotected_by = vec!["Password protection".into()];
    }
    let mut request = ask(&[UDP], 7777, None);
    let error = f.service.claim(f.first, request.clone()).await.unwrap_err();
    assert_eq!(code(&error), "unacknowledged");
    assert!(error.to_string().contains("Password protection"), "{error}");
    request.acknowledge_unprotected = true;
    f.service.claim(f.first, request.clone()).await.unwrap();

    for (name, container) in [
        ("", 7777),
        ("a b", 7777),
        (&*"x".repeat(33), 7777),
        ("ok", 0),
    ] {
        let mut bad = request.clone();
        bad.name = name.into();
        bad.container_port = container;
        assert_eq!(
            code(&f.service.claim(f.first, bad).await.unwrap_err()),
            "invalid",
            "{name:?}"
        );
    }

    // A Compose claim names a service the stack has.
    let mut named = request.clone();
    named.service_name = Some("game".into());
    assert_eq!(
        code(&f.service.claim(f.first, named.clone()).await.unwrap_err()),
        "invalid"
    );
    f.adapter.answers.lock().unwrap().services = vec!["game".into(), "db".into()];
    assert_eq!(
        code(&f.service.claim(f.first, request.clone()).await.unwrap_err()),
        "invalid"
    );
    let mut wrong = named.clone();
    wrong.service_name = Some("gmae".into());
    let error = f.service.claim(f.first, wrong).await.unwrap_err();
    assert!(error.to_string().contains("game, db"), "{error}");
    assert_eq!(
        f.service.claim(f.first, named).await.unwrap().claims[0]
            .service_name
            .as_deref(),
        Some("game")
    );

    let nobody = WorkloadRef::new(WorkloadKind::Deployment, 999_999);
    assert_eq!(
        code(&f.service.claim(nobody, request.clone()).await.unwrap_err()),
        "not_found"
    );
    let sandbox = WorkloadRef::new(WorkloadKind::Sandbox, 1);
    assert_eq!(
        code(&f.service.claim(sandbox, request).await.unwrap_err()),
        "not_found"
    );
}

#[tokio::test]
async fn a_port_stays_held_until_nothing_publishes_it() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    let first = f
        .service
        .claim(f.first, ask(&[UDP], 7777, None))
        .await
        .unwrap()
        .claims[0]
        .id;
    let second = f
        .service
        .claim(f.first, ask(&[UDP], 7778, None))
        .await
        .unwrap()
        .claims[0]
        .id;

    // Never deployed: freed on the spot, and only by its own workload.
    assert_eq!(
        code(&f.service.remove(f.second, second).await.unwrap_err()),
        "not_found"
    );
    assert!(matches!(
        f.service.remove(f.first, second).await.unwrap(),
        Removal::Freed(_)
    ));
    assert!(f.adapter.answers.lock().unwrap().republished.is_empty());

    assert_eq!(f.service.take_up(f.first, 10).await.unwrap().len(), 1);
    f.service
        .settle(f.first, 10, &Outcome::Published)
        .await
        .unwrap();
    assert_eq!(
        f.states(f.first).await,
        [(7777, PublicPortState::Active, Some(10))]
    );

    // Published: held, and a redeploy is asked for.
    assert!(matches!(
        f.service.remove(f.first, first).await.unwrap(),
        Removal::Releasing(_)
    ));
    assert_eq!(f.adapter.answers.lock().unwrap().republished, [f.first.id]);
    assert_eq!(
        code(
            &f.service
                .claim(f.second, ask(&[UDP], 1, Some(7777)))
                .await
                .unwrap_err()
        ),
        "taken"
    );
    assert!(f.service.holds_any(f.first).await.unwrap());

    // That redeploy binds nothing, needs no gate, and frees it when it ends.
    let off = service_with(&f.db(), &f.adapter, false, true);
    assert!(off.take_up(f.first, 11).await.unwrap().is_empty());
    // Failing keeps it held: the old container is back.
    let failed = Outcome::Failed {
        reason: "no image".into(),
        serving: Some(10),
    };
    f.service.settle(f.first, 11, &failed).await.unwrap();
    assert_eq!(
        f.states(f.first).await,
        [(7777, PublicPortState::Releasing, Some(10))]
    );
    // And says so: nothing is closing it any more, until it is asked again.
    let reason = |claims: Vec<claims::Model>| claims[0].state_reason.clone();
    let status = f.service.status(f.first).await.unwrap();
    assert_eq!(
        reason(status.claims).as_deref(),
        Some("Still open: the deployment that was to close it failed. no image")
    );
    f.service.remove(f.first, first).await.unwrap();
    let status = f.service.status(f.first).await.unwrap();
    assert_eq!(reason(status.claims), None);
    f.service
        .settle(f.first, 12, &Outcome::Published)
        .await
        .unwrap();
    assert!(f.states(f.first).await.is_empty());
    f.service
        .claim(f.second, ask(&[UDP], 1, Some(7777)))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_port_its_own_deployment_is_opening_cannot_be_removed_yet() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    let id = f
        .service
        .claim(f.first, ask(&[UDP], 7777, None))
        .await
        .unwrap()
        .claims[0]
        .id;
    f.service.take_up(f.first, 10).await.unwrap();
    {
        // The first deployment ever: nothing serves, so nothing would be
        // redeployed, and its container has the port.
        let mut answers = f.adapter.answers.lock().unwrap();
        answers.deploying = Some(10);
        answers.nothing_running = true;
    }
    let error = f.service.remove(f.first, id).await.unwrap_err();
    assert_eq!(code(&error), "deploying");
    assert!(error.to_string().contains("deployment 10"), "{error}");
    assert_eq!(
        f.states(f.first).await,
        [(7777, PublicPortState::Pending, Some(10))],
        "still held, and by nothing but that deployment"
    );
    assert!(f.adapter.answers.lock().unwrap().republished.is_empty());

    // Live, it can go like any other.
    f.service
        .settle(f.first, 10, &Outcome::Published)
        .await
        .unwrap();
    {
        let mut answers = f.adapter.answers.lock().unwrap();
        answers.deploying = None;
        answers.nothing_running = false;
    }
    assert!(matches!(
        f.service.remove(f.first, id).await.unwrap(),
        Removal::Releasing(_)
    ));
}

#[tokio::test]
async fn a_deployment_knows_which_tcp_ports_it_closes() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    let mut ids = Vec::new();
    for (transport, container) in [(TCP, 25565), (UDP, 30000)] {
        let claimed = f.service.claim(f.first, ask(&[transport], container, None));
        ids.push(claimed.await.unwrap().claims[0].id);
    }
    f.service.take_up(f.first, 10).await.unwrap();
    f.service
        .settle(f.first, 10, &Outcome::Published)
        .await
        .unwrap();
    assert!(f.service.closing_tcp(f.first).await.unwrap().is_empty());
    for id in ids {
        f.service.remove(f.first, id).await.unwrap();
    }
    assert_eq!(f.service.closing_tcp(f.first).await.unwrap(), [25565]);
    assert_eq!(f.service.tcp_ports(f.first).await.unwrap(), [25565]);
    assert!(f.service.closing_tcp(f.second).await.unwrap().is_empty());
}

/// Freeing one port and failing on the other would leave it to a deployment
/// that no longer runs.
#[tokio::test]
async fn closing_a_workloads_ports_happens_as_a_whole() {
    use sea_orm::ConnectionTrait;
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    let mut ids = Vec::new();
    for port in [7777, 7778] {
        let claimed = f.service.claim(f.first, ask(&[UDP], port, Some(port)));
        ids.push(claimed.await.unwrap().claims[0].id);
    }
    f.service.take_up(f.first, 10).await.unwrap();
    f.service
        .settle(f.first, 10, &Outcome::Published)
        .await
        .unwrap();
    f.service.remove(f.first, ids[0]).await.unwrap();
    let before = f.states(f.first).await;

    let db = f.db();
    for statement in [
        "CREATE FUNCTION refuse_update() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$",
        "CREATE TRIGGER refuse_update BEFORE UPDATE ON workload_public_ports \
         FOR EACH ROW EXECUTE FUNCTION refuse_update()",
    ] {
        db.execute_unprepared(statement).await.unwrap();
    }
    let error = f.service.stopped(f.first).await.unwrap_err();
    assert_eq!(code(&error), "database", "{error}");
    assert_eq!(f.states(f.first).await, before);

    db.execute_unprepared("DROP TRIGGER refuse_update ON workload_public_ports")
        .await
        .unwrap();
    f.service.stopped(f.first).await.unwrap();
    assert_eq!(
        f.states(f.first).await,
        [(7778, PublicPortState::Pending, None)]
    );
}

#[tokio::test]
async fn a_port_removed_during_its_own_deployment_is_not_freed_by_it() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    let id = f
        .service
        .claim(f.first, ask(&[UDP], 7777, None))
        .await
        .unwrap()
        .claims[0]
        .id;
    f.service.take_up(f.first, 10).await.unwrap();
    f.service.remove(f.first, id).await.unwrap();
    f.service
        .settle(f.first, 10, &Outcome::Published)
        .await
        .unwrap();
    assert_eq!(
        f.states(f.first).await,
        [(7777, PublicPortState::Releasing, Some(10))],
        "deployment 10's container still publishes it"
    );
    f.service
        .settle(f.first, 11, &Outcome::Published)
        .await
        .unwrap();
    assert!(f.states(f.first).await.is_empty());
}

#[tokio::test]
async fn a_removal_that_cannot_redeploy_says_so_and_can_be_repeated() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    let id = f
        .service
        .claim(f.first, ask(&[UDP], 7777, None))
        .await
        .unwrap()
        .claims[0]
        .id;
    f.service.take_up(f.first, 10).await.unwrap();
    f.service
        .settle(f.first, 10, &Outcome::Published)
        .await
        .unwrap();

    f.adapter.answers.lock().unwrap().republish_fails = true;
    let Removal::Stuck { claim, error } = f.service.remove(f.first, id).await.unwrap() else {
        panic!("nothing was redeployed")
    };
    assert_eq!((claim.id, code(&error)), (id, "republish"));
    assert_eq!(
        error.to_string().matches("did not start").count(),
        1,
        "{error}"
    );
    let claim = f.service.status(f.first).await.unwrap().claims.remove(0);
    assert_eq!(claim.state, PublicPortState::Releasing);
    assert!(claim.state_reason.unwrap().contains("image is gone"));

    {
        let mut answers = f.adapter.answers.lock().unwrap();
        answers.republish_fails = false;
        answers.nothing_running = true;
    }
    assert!(matches!(
        f.service.remove(f.first, id).await.unwrap(),
        Removal::Freed(_)
    ));
    assert!(f.states(f.first).await.is_empty());
}

#[tokio::test]
async fn a_failed_deployment_leaves_states_that_match_what_runs() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    f.service
        .claim(f.first, ask(&[UDP], 7777, None))
        .await
        .unwrap();
    f.service.take_up(f.first, 10).await.unwrap();
    f.service
        .settle(f.first, 10, &Outcome::Published)
        .await
        .unwrap();
    f.service
        .claim(f.first, ask(&[UDP], 7778, None))
        .await
        .unwrap();
    f.service
        .claim(f.second, ask(&[UDP], 7779, None))
        .await
        .unwrap();

    // The old version is back with the port it had; the new port is not open.
    f.service.take_up(f.first, 11).await.unwrap();
    let back = Outcome::Failed {
        reason: "it exited with code 1".into(),
        serving: Some(10),
    };
    f.service.settle(f.first, 11, &back).await.unwrap();
    assert_eq!(
        f.states(f.first).await,
        [
            (7777, PublicPortState::Active, Some(10)),
            (7778, PublicPortState::Failed, None)
        ]
    );

    // Nothing is back: neither is open.
    f.service.take_up(f.first, 12).await.unwrap();
    let gone = Outcome::Failed {
        reason: "it exited with code 1".into(),
        serving: None,
    };
    f.service.settle(f.first, 12, &gone).await.unwrap();
    assert_eq!(
        f.states(f.first).await,
        [
            (7777, PublicPortState::Failed, None),
            (7778, PublicPortState::Failed, None)
        ]
    );
    // The next one can open them.
    f.service.take_up(f.first, 13).await.unwrap();
    f.service
        .settle(f.first, 13, &Outcome::Published)
        .await
        .unwrap();
    assert!(f
        .states(f.first)
        .await
        .iter()
        .all(|(_, state, _)| *state == PublicPortState::Active));

    // Torn down: kept for the next deployment, and closed.
    f.service.stopped(f.first).await.unwrap();
    assert!(f
        .states(f.first)
        .await
        .iter()
        .all(|(_, state, by)| *state == PublicPortState::Pending && by.is_none()));
    // None of it touched the other environment.
    assert_eq!(
        f.states(f.second).await,
        [(7779, PublicPortState::Pending, None)]
    );
}

#[tokio::test]
async fn turned_off_a_claimed_port_is_not_published_again() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    f.service
        .claim(f.first, ask(&[UDP], 7777, None))
        .await
        .unwrap();
    f.service.take_up(f.first, 10).await.unwrap();
    f.service
        .settle(f.first, 10, &Outcome::Published)
        .await
        .unwrap();

    let off = service_with(&f.db(), &f.adapter, false, false);
    assert_eq!(code(&off.check(f.first).await.unwrap_err()), "turned_off");
    assert_eq!(
        code(&off.take_up(f.first, 11).await.unwrap_err()),
        "turned_off"
    );
    // The refusal changed nothing, and the open port is reported.
    assert_eq!(
        f.states(f.first).await,
        [(7777, PublicPortState::Active, Some(10))]
    );
    assert_eq!(off.open_while_off().await.unwrap().len(), 1);
    assert!(f.service.open_while_off().await.unwrap().is_empty());
    // A closed pool keeps what was claimed from it.
    assert!(f.service.check(f.first).await.is_ok());
}

#[tokio::test]
async fn a_pool_keeps_the_ports_in_use_and_off_the_servers_own() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7770, 7779)]).await;
    f.service
        .claim(f.first, ask(&[UDP], 7777, None))
        .await
        .unwrap();

    let error = f
        .service
        .set_pool(None, pool(&[(7770, 7776)]))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "pool_in_use");
    assert!(error.to_string().contains("7777/udp"), "{error}");
    f.open(None, &[(7777, 7777), (8000, 8010)]).await;

    for (node, ranges) in [
        (None, (40000, 40010)),
        (None, (443, 443)),
        // The worker's agent listens on 20050, and its range differs.
        (Some(f.worker), (20000, 20099)),
        (Some(f.worker), (39999, 40000)),
    ] {
        let error = f.service.set_pool(node, pool(&[ranges])).await.unwrap_err();
        assert_eq!(code(&error), "invalid_pool", "{error}");
    }
    f.open(Some(f.worker), &[(33000, 33010)]).await;

    for (publish, public) in [
        (Some("0.0.0.0"), None),
        (None, Some("https://play.example.com")),
    ] {
        let mut change = pool(&[(7777, 7777)]);
        change.publish_address = publish.map(Into::into);
        change.public_address = public.map(Into::into);
        let error = f.service.set_pool(None, change).await.unwrap_err();
        assert_eq!(
            code(&error),
            "invalid_pool",
            "{publish:?} {public:?}: {error}"
        );
    }
    let mut change = pool(&[(7777, 7777)]);
    change.public_address = Some("play.example.com".into());
    f.service.set_pool(None, change).await.unwrap();
    let status = f.service.status(f.first).await.unwrap();
    assert_eq!(status.server.address_of(7777), "play.example.com:7777");

    assert_eq!(
        code(
            &f.service
                .set_pool(Some(987_654), pool(&[]))
                .await
                .unwrap_err()
        ),
        "not_found"
    );

    // Shown with who holds what.
    let servers = f.service.servers().await.unwrap();
    assert_eq!(
        servers
            .iter()
            .map(|(server, _)| server.name.as_str())
            .collect::<Vec<_>>(),
        ["control-plane", "worker-1"]
    );
    assert_eq!(servers[0].1[0].project_name, "Project first");
    assert_eq!(
        servers[0].1[0].environment_name.as_deref(),
        Some("production")
    );
    assert!(servers[1].1.is_empty());
}

#[tokio::test]
async fn a_pool_change_made_from_an_older_pool_is_refused() {
    let Some(f) = fixture().await else { return };
    let node = Some(f.worker);
    let read = |server: &crate::server::Server| server.pool_revision;
    let (server, _) = f.service.server(node).await.unwrap();
    assert_eq!(read(&server), 0, "never saved");

    // Two administrators opened the same page.
    let mut ranges = pool(&[(20000, 20010)]);
    ranges.revision = Some(read(&server));
    let mut address = pool(&[]);
    address.revision = Some(read(&server));
    address.public_address = Some("play.example.com".into());
    let (before, after) = f.service.set_pool(node, ranges).await.unwrap();
    assert_eq!((before.ranges.len(), after.ranges.len()), (0, 1));
    let error = f.service.set_pool(node, address.clone()).await.unwrap_err();
    assert_eq!(code(&error), "pool_changed", "{error}");
    let (now, _) = f.service.server(node).await.unwrap();
    assert_eq!(now.ranges, after.ranges, "the first change stands");

    // Loaded again, or without saying what it was made from.
    address.revision = Some(read(&now));
    f.service.set_pool(node, address).await.unwrap();
    f.open(node, &[(20000, 20020)]).await;
}

#[tokio::test]
async fn open_ports_keep_their_server_on_its_address() {
    let Some(f) = fixture().await else { return };
    let node = Some(f.worker);
    f.open(node, &[(20000, 20010)]).await;
    let mut request = ask(&[UDP], 20001, None);
    request.node = Some(node);
    let id = f.service.claim(f.first, request).await.unwrap().claims[0].id;
    let on = |address: &str| {
        let mut change = pool(&[(20000, 20010)]);
        change.publish_address = Some(address.into());
        change
    };
    // Nothing publishes it yet, so it can still go anywhere.
    f.service.set_pool(node, on("198.51.100.9")).await.unwrap();
    f.service.take_up(f.first, 10).await.unwrap();
    for elsewhere in [on("198.51.100.4"), pool(&[(20000, 20010)])] {
        let error = f.service.set_pool(node, elsewhere).await.unwrap_err();
        assert_eq!(code(&error), "address_in_use");
        assert!(
            error.to_string().contains("198.51.100.9") && error.to_string().contains("20001/udp"),
            "{error}"
        );
    }
    // What clients are told, and the same address, are no move.
    let mut named = on("198.51.100.9");
    named.public_address = Some("play.example.com".into());
    f.service.set_pool(node, named).await.unwrap();
    f.adapter.answers.lock().unwrap().nothing_running = true;
    f.service.remove(f.first, id).await.unwrap();
    f.service.set_pool(node, on("198.51.100.4")).await.unwrap();
}

#[tokio::test]
async fn a_server_that_runs_no_projects_opens_no_ports() {
    let Some(f) = fixture().await else { return };
    let node = Some(f.worker);
    f.open(node, &[(20000, 20010)]).await;
    let mut request = ask(&[UDP], 7777, None);
    request.node = Some(node);
    for role in ["builder", "edge"] {
        nodes::ActiveModel {
            id: Set(f.worker),
            labels: Set(serde_json::json!({ "temps.sh/role": role })),
            ..Default::default()
        }
        .update(f.db().as_ref())
        .await
        .unwrap();
        let error = f.service.claim(f.first, request.clone()).await.unwrap_err();
        assert_eq!(code(&error), "no_workloads", "{role}: {error}");
        let error = f
            .service
            .set_pool(node, pool(&[(20000, 20020)]))
            .await
            .unwrap_err();
        assert_eq!(code(&error), "no_workloads", "{role}: {error}");
        // Closing what it had is still possible.
        f.open(node, &[]).await;
        nodes::ActiveModel {
            id: Set(f.worker),
            labels: Set(serde_json::json!({})),
            ..Default::default()
        }
        .update(f.db().as_ref())
        .await
        .unwrap();
        f.open(node, &[(20000, 20010)]).await;
    }
    f.service.claim(f.first, request).await.unwrap();
}

/// A whole stretch of the pool can be in use by something else on the host.
#[tokio::test]
async fn an_automatic_port_is_found_past_many_that_other_processes_hold() {
    let Some(f) = fixture().await else { return };
    let service = PublicPortService::new(
        f.db(),
        PublicPortsHost {
            address: Some(Ipv4Addr::LOCALHOST),
            ..host(true)
        },
        LocalHostPolicy::control_plane(Arc::new(HostPolicy::from_denials(
            None,
            ComposePins::default(),
        ))),
    );
    service.register(f.adapter.clone());
    service
        .set_pool(None, pool(&[(21000, 21099)]))
        .await
        .unwrap();
    // Held by this test, or else already by another process: in use anyway.
    let _held: Vec<_> = (21000..21080)
        .filter_map(|port| std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).ok())
        .collect();
    let claimed = service
        .claim(f.first, ask(&[UDP], 7777, None))
        .await
        .unwrap();
    assert!(claimed.claims[0].public_port >= 21080);
}

/// Docker can run where this process does not see its addresses, in a virtual
/// machine for one. Only setting an address asks for it.
#[tokio::test]
async fn ports_are_added_next_to_an_address_that_is_set_already() {
    use temps_entities::public_port_pools;
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    let mut row: public_port_pools::ActiveModel = public_port_pools::Entity::find()
        .filter(public_port_pools::Column::NodeId.is_null())
        .one(f.db().as_ref())
        .await
        .unwrap()
        .unwrap()
        .into();
    row.publish_address = Set(Some("198.51.100.77".into()));
    row.update(f.db().as_ref()).await.unwrap();
    let mut more = pool(&[(7777, 7779), (30000, 30000)]);
    more.publish_address = Some("198.51.100.77".into());
    let (_, after) = f.service.set_pool(None, more).await.unwrap();
    assert_eq!(after.ranges.len(), 2);
}

/// A deployment reads the address while an administrator changes it.
#[tokio::test]
async fn a_deployment_publishes_on_the_address_that_was_saved() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    use temps_entities::public_port_pools;
    let Some(f) = fixture().await else { return };
    let node = Some(f.worker);
    let mut before = pool(&[(20000, 20010)]);
    before.publish_address = Some("198.51.100.9".into());
    f.service.set_pool(node, before).await.unwrap();
    let mut request = ask(&[UDP], 20001, None);
    request.node = Some(node);
    f.service.claim(f.first, request).await.unwrap();

    let db = f.db();
    let saving = db.begin().await.unwrap();
    saving
        .execute_unprepared(&format!(
            "SELECT pg_advisory_xact_lock({})",
            crate::service::POOL_LOCK_KEY
        ))
        .await
        .unwrap();
    let row = public_port_pools::Entity::find()
        .filter(public_port_pools::Column::NodeId.eq(f.worker))
        .one(&saving)
        .await
        .unwrap()
        .unwrap();
    let mut row: public_port_pools::ActiveModel = row.into();
    row.publish_address = Set(Some("198.51.100.4".into()));
    row.update(&saving).await.unwrap();
    let mut taken = Box::pin(f.service.take_up(f.first, 10));
    let waited = tokio::time::timeout(std::time::Duration::from_millis(500), &mut taken).await;
    assert!(waited.is_err(), "{waited:?}");
    saving.commit().await.unwrap();
    assert_eq!(
        taken.await.unwrap()[0].publish_address,
        Ipv4Addr::new(198, 51, 100, 4)
    );
}

/// Creating a database cluster picks TCP ports under a lock of its own, and
/// reads the claims there.
#[tokio::test]
async fn a_tcp_port_is_not_claimed_while_a_database_cluster_picks_its_own() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    let db = f.db();
    let picking = db.begin().await.unwrap();
    picking
        .execute_unprepared(&format!(
            "SELECT pg_advisory_xact_lock({})",
            temps_entities::service_members::PORT_LOCK_KEY
        ))
        .await
        .unwrap();
    f.service
        .claim(f.second, ask(&[UDP], 7777, None))
        .await
        .unwrap();
    let mut claim = Box::pin(f.service.claim(f.first, ask(&[TCP], 7777, None)));
    let waited = tokio::time::timeout(std::time::Duration::from_millis(500), &mut claim).await;
    assert!(waited.is_err(), "{waited:?}");
    picking.commit().await.unwrap();
    claim.await.unwrap();
}

/// The process can die between giving a port up and asking for the container
/// without it.
#[tokio::test]
async fn a_removal_that_was_cut_off_goes_on() {
    let Some(f) = fixture().await else { return };
    f.open(None, &[(7777, 7779)]).await;
    for (workload, port) in [(f.first, 7777), (f.second, 7778)] {
        f.service
            .claim(workload, ask(&[UDP], port, None))
            .await
            .unwrap();
        f.service.take_up(workload, 10).await.unwrap();
        f.service
            .settle(workload, 10, &Outcome::Published)
            .await
            .unwrap();
    }
    let given_up = chrono::Utc::now();
    use sea_orm::{ColumnTrait, QueryFilter};
    claims::Entity::update_many()
        .col_expr(
            claims::Column::State,
            sea_orm::sea_query::Expr::value(PublicPortState::Releasing.as_str()),
        )
        .col_expr(
            claims::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(given_up),
        )
        .filter(claims::Column::WorkloadId.eq(f.first.id))
        .exec(f.db().as_ref())
        .await
        .unwrap();
    // One that was just given up may still be on its way.
    let earlier = given_up - chrono::Duration::minutes(2);
    assert!(f.service.resume_removals(earlier).await.unwrap().is_empty());
    assert!(f.adapter.answers.lock().unwrap().republished.is_empty());

    let later = given_up + chrono::Duration::minutes(2);
    let resumed = f.service.resume_removals(later).await.unwrap();
    assert!(matches!(resumed.as_slice(), [Removal::Releasing(_)]));
    assert_eq!(f.adapter.answers.lock().unwrap().republished, [f.first.id]);

    // One that cannot go on says why, and is left to its owner.
    f.adapter.answers.lock().unwrap().republish_fails = true;
    let resumed = f.service.resume_removals(later).await.unwrap();
    assert!(matches!(resumed.as_slice(), [Removal::Stuck { .. }]));
    let claim = f.service.status(f.first).await.unwrap().claims.remove(0);
    assert!(claim.state_reason.unwrap().contains("image is gone"));
    assert!(f.service.resume_removals(later).await.unwrap().is_empty());
    assert_eq!(
        f.states(f.second).await,
        [(7778, PublicPortState::Active, Some(10))]
    );
}

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<(String, String)>>);

#[async_trait]
impl temps_core::AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.0
            .lock()
            .unwrap()
            .push((operation.operation_type(), operation.serialize()?));
        Ok(())
    }
}

fn user(role: Role) -> AuthContext {
    let now = chrono::Utc::now();
    AuthContext::new_session(
        temps_entities::users::Model {
            id: 41,
            name: "Someone".to_string(),
            email: "someone@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        },
        role,
    )
}

#[tokio::test]
async fn only_administrators_open_ports_and_every_change_is_audited() {
    let Some(f) = fixture().await else { return };
    let audit = Arc::new(RecordingAudit::default());
    let app = router(Arc::new(PublicPortPoolsAppState {
        service: f.service.clone(),
        audit: audit.clone(),
    }));
    let send = |auth: Option<AuthContext>, method: &str, path: &str, body: &str| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        request
            .extensions_mut()
            .insert(temps_core::RequestMetadata {
                ip_address: "192.0.2.1".to_string(),
                user_agent: "test".to_string(),
                headers: Default::default(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: String::new(),
                scheme: "https".to_string(),
                host: String::new(),
                is_secure: true,
            });
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            (status, body)
        }
    };
    let list = "/nodes/public-port-pools";
    let change = "/nodes/0/public-port-pool";
    let body = r#"{"ranges":[{"start":20000,"end":20009}],"public_address":"play.example.com"}"#;
    for (auth, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(user(Role::User)), StatusCode::FORBIDDEN),
    ] {
        assert_eq!(send(auth.clone(), "GET", list, "").await.0, expected);
        assert_eq!(send(auth, "PUT", change, body).await.0, expected);
    }
    assert!(audit.0.lock().unwrap().is_empty());

    let admin = || Some(user(Role::Admin));
    let (status, pool) = send(admin(), "PUT", change, body).await;
    assert_eq!(status, StatusCode::OK, "{pool}");
    assert_eq!(pool["capability"]["configured"], true);
    assert_eq!(pool["node_id"], 0);
    {
        let events = audit.0.lock().unwrap();
        assert_eq!(events[0].0, "PUBLIC_PORT_POOL_UPDATED");
        assert!(events[0].1.contains("20000-20009"), "{}", events[0].1);
    }
    let (status, problem) = send(
        admin(),
        "PUT",
        change,
        r#"{"ranges":[{"start":22,"end":22}]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        problem["detail"].as_str().unwrap().contains("SSH"),
        "{problem}"
    );
    assert_eq!(audit.0.lock().unwrap().len(), 1);

    let (status, all) = send(admin(), "GET", list, "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(all["servers"][0]["ranges"][0]["start"], 20000);
    assert_eq!(all["servers"][1]["capability"]["reason_code"], "no_pool");
    assert_eq!(
        all["servers"][1]["capability"]["setup_path"],
        format!("/settings/nodes/{}/networking#public-ports", f.worker)
    );
}
