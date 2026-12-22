// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use super::*;
use sea_orm::{DatabaseConnection, MockDatabase};
use temps_test_utils::TestDatabase;
use temps_workload_netpol::{
    L4Protocol, NodePolicyReport, Origin, PolicySource, PortRange, POLICY_PROTOCOL,
};

fn env(id: i64) -> WorkloadRef {
    WorkloadRef::new(WorkloadKind::Deployment, id)
}
fn database(id: i64) -> WorkloadRef {
    WorkloadRef::new(WorkloadKind::Service, id)
}
fn ip(value: &str) -> std::net::IpAddr {
    value.parse().unwrap()
}

fn unused_service() -> NetworkPolicyService {
    NetworkPolicyService::new(Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
    ))
}

fn node(id: i32, mode: NodeMode) -> NodeModeEntry {
    NodeModeEntry {
        node_id: id,
        name: format!("worker-{id}"),
        role: "worker".into(),
        status: "active".into(),
        mode,
        supports_enforcement: true,
        enforcement_unavailable_reason: None,
        backend: None,
    }
}

fn applied(applied: SegmentationMode) -> SegmentationReport {
    SegmentationReport {
        applied,
        ..Default::default()
    }
}

/// Where `node` stands after it reported `report` while asked for `asked`.
fn after(
    setting: SegmentationMode,
    node: &NodeModeEntry,
    report: Option<Option<SegmentationReport>>,
) -> NodeIsolation {
    let service = unused_service();
    if let Some(report) = report {
        service.record_isolation(node.node_id, report, setting.on_node(node.mode));
    }
    let live = service.live_isolation();
    assess_node(setting, node, live.get(&node.node_id))
}

#[test]
fn a_node_enforces_only_once_it_confirmed_the_rules() {
    use NodeIsolationState as State;
    use SegmentationMode::*;
    let enforcing = node(1, NodeMode::Enforce);
    assert_eq!(after(Enforce, &enforcing, None).state, State::Pending);
    assert_eq!(
        after(Enforce, &enforcing, Some(Some(applied(Off)))).state,
        State::Pending
    );
    assert_eq!(
        after(Enforce, &enforcing, Some(Some(applied(Observe)))).state,
        State::Pending,
        "it still observes"
    );
    let confirmed = after(Enforce, &enforcing, Some(Some(applied(Enforce))));
    assert_eq!(confirmed.state, State::Enforcing);
    assert_eq!(confirmed.reason, None);

    let shadow = node(1, NodeMode::Shadow);
    let observing = after(Enforce, &shadow, Some(Some(applied(Observe))));
    assert_eq!(observing.state, State::Observing);
    assert!(observing.reason.unwrap().contains("Shadow"));
    assert_eq!(
        after(Observe, &enforcing, Some(Some(applied(Observe)))).reason,
        None
    );

    let idle = after(Enforce, &node(1, NodeMode::Off), Some(Some(applied(Off))));
    assert_eq!(idle.state, State::Off);
    assert!(idle.reason.unwrap().contains("mode is off"));
    assert_eq!(after(Off, &enforcing, None).state, State::Off);
}

#[test]
fn a_node_that_cannot_isolate_says_why() {
    use NodeIsolationState as State;
    let enforcing = node(1, NodeMode::Enforce);
    let failed = after(
        SegmentationMode::Enforce,
        &enforcing,
        Some(Some(SegmentationReport {
            problem: Some("nft rejected the ruleset".into()),
            ..applied(SegmentationMode::Enforce)
        })),
    );
    assert_eq!(failed.state, State::Failed, "whatever else it says");
    assert_eq!(failed.reason.as_deref(), Some("nft rejected the ruleset"));

    let mac = after(
        SegmentationMode::Enforce,
        &enforcing,
        Some(Some(SegmentationReport {
            unsupported: true,
            problem: Some("needs a Linux node".into()),
            ..Default::default()
        })),
    );
    assert_eq!(mac.state, State::Unsupported);
    assert_eq!(mac.reason.as_deref(), Some("needs a Linux node"));

    let old = after(SegmentationMode::Enforce, &enforcing, Some(None));
    assert_eq!(old.state, State::Unsupported);
    assert!(old.reason.unwrap().contains("Upgrade"));

    let gone = NodeModeEntry {
        supports_enforcement: false,
        enforcement_unavailable_reason: Some("agent offline".into()),
        ..enforcing
    };
    let gone = after(
        SegmentationMode::Enforce,
        &gone,
        Some(Some(applied(SegmentationMode::Enforce))),
    );
    assert_eq!(gone.state, State::Unreachable);
    assert_eq!(gone.reason.as_deref(), Some("agent offline"));
}

/// Enforce, off and enforce again within one poll interval: the node was
/// told to stop in between, so what it said before it stopped is worth
/// nothing until it says it again.
#[test]
fn an_answer_that_changes_the_order_voids_the_confirmation() {
    let service = unused_service();
    let enforcing = node(1, NodeMode::Enforce);
    let state = || {
        let live = service.live_isolation();
        assess_node(SegmentationMode::Enforce, &enforcing, live.get(&1)).state
    };
    let says = || Some(applied(SegmentationMode::Enforce));
    service.record_isolation(1, says(), SegmentationMode::Enforce);
    assert_eq!(state(), NodeIsolationState::Enforcing);
    service.record_isolation(1, says(), SegmentationMode::Off);
    assert_eq!(state(), NodeIsolationState::Pending);
    service.record_isolation(1, says(), SegmentationMode::Enforce);
    assert_eq!(state(), NodeIsolationState::Enforcing);
}

#[test]
fn the_instance_is_isolated_only_if_every_node_is() {
    let service = unused_service();
    let nodes = [node(0, NodeMode::Enforce), node(1, NodeMode::Enforce)];
    let assessed = |setting| assess(setting, nodes.iter(), &service.live_isolation(), Vec::new());
    service.record_isolation(
        0,
        Some(applied(SegmentationMode::Enforce)),
        SegmentationMode::Enforce,
    );
    let half = assessed(SegmentationMode::Enforce);
    assert!(!half.isolated);
    assert!(half
        .reason
        .unwrap()
        .contains("1 of 2 nodes do not isolate projects: worker-1 (pending)"));
    assert_eq!(half.setup_path.as_deref(), Some(NODE_MODE_SETUP_PATH));

    service.record_isolation(
        1,
        Some(applied(SegmentationMode::Enforce)),
        SegmentationMode::Enforce,
    );
    let all = assessed(SegmentationMode::Enforce);
    assert!(all.isolated);
    assert_eq!((all.reason, all.setup_path), (None, None));

    for setting in [SegmentationMode::Off, SegmentationMode::Observe] {
        assert!(!assessed(setting).isolated, "{setting}");
    }
    assert!(
        !assess(
            SegmentationMode::Enforce,
            [].iter(),
            &HashMap::new(),
            Vec::new()
        )
        .isolated,
        "no node is not a protected instance"
    );
}

#[test]
fn a_report_is_bounded_whatever_a_node_sends() {
    let service = unused_service();
    let flow = |port| CrossProjectFlow {
        from: env(1),
        to: env(2),
        protocol: "tcp".into(),
        port,
    };
    service.record_isolation(
        1,
        Some(SegmentationReport {
            problem: Some("x".repeat(5000)),
            flows: (0..1000).map(flow).collect(),
            ..Default::default()
        }),
        SegmentationMode::Enforce,
    );
    let live = service.live_isolation();
    let report = live[&1].report.as_ref().unwrap();
    assert_eq!(report.flows.len(), MAX_FLOWS);
    assert_eq!(report.problem.as_ref().unwrap().len(), MAX_PROBLEM);

    let crowd = (0..=MAX_REPORTED_ADDRESSES as u32)
        .map(|n| std::net::IpAddr::V4((0x0aca_0000 + n).into()))
        .collect();
    service.record_isolation(
        1,
        Some(SegmentationReport {
            platform: crowd,
            ..applied(SegmentationMode::Enforce)
        }),
        SegmentationMode::Enforce,
    );
    let live = service.live_isolation();
    let report = live[&1].report.as_ref().unwrap();
    assert!(report.platform.is_empty() && report.problem.is_some());
    assert_eq!(live[&1].confirmed, None);
}

#[test]
fn a_node_names_only_addresses_of_its_own_subnet() {
    let subnets = HashMap::from([
        (0, "10.202.0.0/24".parse().unwrap()),
        (1, "10.202.1.0/24".parse().unwrap()),
        (2, "10.202.2.0/24".parse().unwrap()),
    ]);
    let mut segmentation = Segmentation::default();
    place(
        &mut segmentation,
        0,
        &subnets,
        vec![
            Elsewhere {
                node_id: 1,
                workloads: IdentityMap::new()
                    .with(env(3), ip("10.202.1.5"))
                    .with(env(3), ip("10.202.2.5"))
                    .with(env(3), ip("172.30.0.5")),
                platform: vec![ip("10.202.1.9"), ip("10.202.2.9"), ip("172.30.0.9")],
                attributed: true,
            },
            Elsewhere {
                node_id: 7,
                workloads: IdentityMap::new().with(env(4), ip("10.202.1.6")),
                platform: vec![ip("10.202.1.7")],
                attributed: true,
            },
        ],
    );
    assert_eq!(segmentation.subnet, Some("10.202.0.0/24".parse().unwrap()));
    assert_eq!(
        segmentation.remote,
        IdentityMap::new().with(env(3), ip("10.202.1.5"))
    );
    assert_eq!(segmentation.remote_platform, [ip("10.202.1.9")]);
    assert_eq!(
        segmentation.overlay,
        [("10.202.1.0/24", true), ("10.202.2.0/24", false)].map(|(cidr, attributed)| {
            OverlaySubnet {
                cidr: cidr.parse().unwrap(),
                attributed,
            }
        })
    );
}

#[test]
fn allow_rules_between_workloads_open_the_pair_they_name() {
    let rule = |direction, peer, action| ParsedRule {
        id: 1,
        subject: env(1),
        direction,
        peer,
        ports: Some(PortRange::single(5432)),
        protocol: L4Protocol::Tcp,
        action,
        origin: Origin::Operator,
    };
    let allow = |from, to| SegmentAllow {
        from,
        to,
        ports: Some(PortRange::single(5432)),
        protocol: L4Protocol::Tcp,
    };
    assert_eq!(
        allows(&[
            rule(Direction::Egress, PeerSpec::Service(9), Action::Allow),
            rule(
                Direction::Ingress,
                PeerSpec::Workload(env(2)),
                Action::Allow
            ),
            rule(Direction::Egress, PeerSpec::Service(8), Action::Deny),
            rule(
                Direction::Egress,
                PeerSpec::Cidr("10.0.0.0/8".parse().unwrap()),
                Action::Allow
            ),
        ]),
        [allow(env(1), database(9)), allow(env(2), env(1))]
    );
}

// --------------------------------------------------- against a database

async fn migrated() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
            eprintln!("Docker unavailable, skipping: {e}");
            None
        }
        Err(e) => panic!("could not set up the migrated test database: {e:#}"),
    }
}

async fn id(db: &DatabaseConnection, sql: String) -> i64 {
    let row = db
        .query_one(Statement::from_string(DatabaseBackend::Postgres, &sql))
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .unwrap_or_else(|| panic!("{sql}: no row"));
    i64::from(row.try_get_by_index::<i32>(0).unwrap())
}

async fn project_with_environment(db: &DatabaseConnection, slug: &str) -> (i64, WorkloadRef) {
    let project = id(
        db,
        format!(
            "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
                 created_at, updated_at, slug, is_deleted, is_public_repo, attack_mode, \
                 enable_preview_environments, source_type) \
             VALUES ('{slug}', 'r', 'o', '.', 'main', 'nextjs', NOW(), NOW(), '{slug}', FALSE, \
                 TRUE, FALSE, FALSE, 'git') RETURNING id"
        ),
    )
    .await;
    let environment = id(
        db,
        format!(
            "INSERT INTO environments (name, slug, subdomain, host, upstreams, project_id, \
                 is_preview, created_at, updated_at) \
             VALUES ('production', 'production', '{slug}', '{slug}', '[]'::json, {project}, \
                 FALSE, NOW(), NOW()) RETURNING id"
        ),
    )
    .await;
    (project, env(environment))
}

async fn worker(db: &DatabaseConnection, name: &str, subnet: &str, mode: &str) -> i32 {
    id(
        db,
        format!(
            "INSERT INTO nodes (name, token_hash, address, private_address, compute_cidr, \
                 network_policy_mode) \
             VALUES ('{name}', '{name}', 'https://192.0.2.1:3100', '192.0.2.1', '{subnet}', \
                 '{mode}') RETURNING id"
        ),
    )
    .await as i32
}

/// The whole exchange: what two workers are sent, what they answer, and
/// what the operator reads.
#[tokio::test]
async fn nodes_are_told_who_belongs_together_and_confirm_it() {
    let Some(db) = migrated().await else { return };
    let conn = db.connection_arc();
    let c = conn.as_ref();
    let service = Arc::new(NetworkPolicyService::new(conn.clone()));
    let (shop, shop_env) = project_with_environment(c, "shop").await;
    let (blog, blog_env) = project_with_environment(c, "blog").await;
    let orders = id(
        c,
        "INSERT INTO external_services (name, service_type, status, created_at, updated_at) \
         VALUES ('orders', 'postgres', 'running', NOW(), NOW()) RETURNING id"
            .into(),
    )
    .await;
    for project in [shop, blog] {
        id(
            c,
            format!(
                "INSERT INTO project_services (project_id, service_id, created_at, updated_at) \
                 VALUES ({project}, {orders}, NOW(), NOW()) RETURNING id"
            ),
        )
        .await;
    }
    let a = worker(c, "a", "10.202.1.0/24", "enforce").await;
    let b = worker(c, "b", "10.202.2.0/24", "enforce").await;
    c.execute_unprepared("UPDATE control_plane_node_settings SET network_policy_mode = 'enforce'")
        .await
        .unwrap();

    let report = |segmentation| NodePolicyReport {
        backend: "nftables".into(),
        protocol: POLICY_PROTOCOL,
        segmentation: Some(segmentation),
        ..Default::default()
    };
    let quiet = service
        .node_policy(a, report(SegmentationReport::default()))
        .await
        .unwrap();
    assert_eq!(
        quiet.snapshot.unwrap().segmentation,
        None,
        "an upgraded instance is told nothing"
    );
    assert_eq!(
        service.project_isolation().await.unwrap().mode,
        SegmentationMode::Off
    );

    let (previous, now) = service
        .set_project_isolation(SegmentationMode::Enforce, None)
        .await
        .unwrap();
    assert_eq!(
        (previous, now.project_isolation),
        (SegmentationMode::Off, SegmentationMode::Enforce)
    );
    assert_eq!(
        now.default_environment_egress,
        temps_workload_netpol::Profile::Open,
        "the setting next to it is left alone"
    );

    let from_a = || {
        report(SegmentationReport {
            workloads: IdentityMap::new().with(shop_env, ip("10.202.1.5")),
            platform: vec![ip("10.202.1.9")],
            flows: vec![CrossProjectFlow {
                from: shop_env,
                to: blog_env,
                protocol: "tcp".into(),
                port: 8080,
            }],
            ..applied(SegmentationMode::Enforce)
        })
    };
    service.node_policy(a, from_a()).await.unwrap();
    let told = service
        .node_policy(b, report(applied(SegmentationMode::Enforce)))
        .await
        .unwrap()
        .snapshot
        .unwrap()
        .segmentation
        .expect("isolation is on");
    assert_eq!(told.mode, SegmentationMode::Enforce);
    assert_eq!(told.subnet, Some("10.202.2.0/24".parse().unwrap()));
    let projects = |workload| {
        told.members
            .iter()
            .find(|m| m.workload == workload)
            .map(|m| m.projects.iter().copied().collect::<Vec<_>>())
    };
    assert_eq!(projects(shop_env), Some(vec![shop as i32]));
    assert_eq!(projects(blog_env), Some(vec![blog as i32]));
    assert_eq!(
        projects(database(orders)),
        Some(vec![shop as i32, blog as i32])
    );
    assert_eq!(told.remote.owner_of(ip("10.202.1.5")), Some(shop_env));
    assert_eq!(told.remote_platform, [ip("10.202.1.9")]);
    assert!(told.overlay.contains(&OverlaySubnet {
        cidr: "10.202.1.0/24".parse().unwrap(),
        attributed: true
    }));

    // Node 0 has not made a pass yet.
    let status = service.project_isolation().await.unwrap();
    assert!(!status.isolated);
    assert_eq!(status.nodes[0].state, NodeIsolationState::Pending);
    let source = crate::source::DbPolicySource::new(service.clone(), CONTROL_PLANE_NODE_ID);
    source.segmented(&applied(SegmentationMode::Enforce));
    let status = service.project_isolation().await.unwrap();
    assert!(status.isolated, "{status:?}");
    assert_eq!(status.flows.len(), 1);
    assert_eq!(status.flows[0].from_name, "shop / production");
    assert_eq!(status.flows[0].to_name, "blog / production");

    // Taking a node out of enforcement takes the claim back at once.
    c.execute_unprepared(&format!(
        "UPDATE nodes SET network_policy_mode = 'legacy' WHERE id = {a}"
    ))
    .await
    .unwrap();
    service.node_policy(a, from_a()).await.unwrap();
    let status = service.project_isolation().await.unwrap();
    assert!(!status.isolated);
    assert!(status.reason.unwrap().contains("a (off)"));
}
