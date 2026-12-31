// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A cluster that failed because another service already has the container
//! name of one of its members: whatever removes the cluster, or that member,
//! leaves the other service's container and volume alone.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder, Set,
    TransactionTrait,
};
use serde_json::json;
use temps_docker_capture::{FakeDocker, Method};
use temps_entities::{
    external_services, nodes, orphaned_service_containers, restore_runs, service_members, settings,
    users,
};

use super::super::cluster_members::{
    DropSteps, DroppedFromMonitor, HeldRemoval, MemberContainer, MemberDrop,
};
use super::super::cluster_restore::{rebuilt_ordinals, RestoreSeed, OUTCOME_UNTOUCHED};
use super::*;
use crate::externalsvc::postgres_cluster_walg_restore::StagedClusterBackup;
use crate::externalsvc::ServiceType;
use crate::services::test_support::worker::TestWorker;

/// The name member 1 of the cluster `orders` and the service `orders-1` share.
const SHARED: &str = "postgres-orders-1";

/// A manager on a real database and a fake Docker daemon.
struct Installation {
    manager: Arc<ExternalServiceManager>,
    docker: FakeDocker,
    _database: temps_test_utils::TestDatabase,
}

impl Installation {
    async fn new(test: &str) -> Option<Self> {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping {test}: no test database: {error}");
                return None;
            }
            Err(error) => panic!("{test}: test database setup failed: {error}"),
        };
        let db = database.connection_arc();
        let docker = FakeDocker::start().await.expect("a fake Docker daemon");
        let manager = ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "service-parameter-reveal-test",
            )),
            Arc::new(docker.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        );
        Some(Self {
            manager: Arc::new(manager),
            docker,
            _database: database,
        })
    }

    fn db(&self) -> &sea_orm::DatabaseConnection {
        self.manager.db.as_ref()
    }

    async fn service(&self, name: &str, topology: &str, status: &str) -> external_services::Model {
        let config = self
            .manager
            .encrypt_parameters(&HashMap::from([
                ("username".to_string(), json!("app")),
                ("password".to_string(), json!("secret")),
                ("database".to_string(), json!("app")),
                ("port".to_string(), json!("5432")),
            ]))
            .expect("encrypt the parameters");
        external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("postgres".to_string()),
            status: Set(status.to_string()),
            topology: Set(topology.to_string()),
            config: Set(Some(config)),
            ..Default::default()
        }
        .insert(self.db())
        .await
        .expect("insert a service")
    }

    /// The failed cluster `orders`, with a monitor and `data` data members, as
    /// a creation leaves it that never got a container.
    async fn failed_cluster(&self, data: i32) -> external_services::Model {
        let cluster = self.service("orders", "cluster", "failed").await;
        for ordinal in 0..=data {
            let (role, container) = match ordinal {
                0 => ("monitor", "postgres-orders-monitor".to_string()),
                _ => ("replica", format!("postgres-orders-{ordinal}")),
            };
            self.member(&cluster, ordinal, role, &container).await;
        }
        cluster
    }

    async fn member(
        &self,
        cluster: &external_services::Model,
        ordinal: i32,
        role: &str,
        container: &str,
    ) -> service_members::Model {
        service_members::ActiveModel {
            service_id: Set(cluster.id),
            role: Set(role.to_string()),
            container_name: Set(container.to_string()),
            status: Set("failed".to_string()),
            ordinal: Set(ordinal),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(self.db())
        .await
        .expect("insert a member")
    }

    /// Volume `{name}_data` is there until it is removed.
    fn volume(&self, name: &str) {
        let path = format!("/volumes/{name}_data");
        self.docker.respond_until_deleted(
            &path,
            json!({
                "Name": format!("{name}_data"), "Driver": "local", "Mountpoint": "/fake",
                "Labels": {}, "Scope": "local", "Options": {}
            }),
            &[&path],
        );
    }

    /// Container `name` exists with `id`, labelled as Temps labels the service
    /// type `service_type`, and so does its volume. Removing them succeeds.
    fn container(&self, name: &str, id: &str, service_type: &str) {
        self.volume(name);
        let deletes = [format!("/containers/{name}"), format!("/containers/{id}")];
        self.docker.respond_until_deleted(
            &format!("/containers/{name}/json"),
            json!({
                "Id": id,
                "Name": format!("/{name}"),
                "Mounts": [{
                    "Type": "volume", "Name": format!("{name}_data"), "Destination": "/data",
                }],
                "Config": { "Labels": {
                    "sh.temps.managed": "true",
                    "sh.temps.service.type": service_type,
                    "sh.temps.service.name": name,
                } },
            }),
            &deletes.each_ref().map(String::as_str),
        );
        for path in [
            format!("/containers/{name}"),
            format!("/containers/{id}"),
            format!("/volumes/{name}_data"),
        ] {
            self.docker
                .respond(Method::DELETE, &path, 204, serde_json::Value::Null);
        }
    }

    /// Worker node 3, whose agent answers a path with `answer` of it.
    async fn worker(
        &self,
        answer: impl Fn(&str) -> (&'static str, &'static str) + Send + 'static,
    ) -> TestWorker {
        let worker = TestWorker::answering(answer).await;
        settings::Entity::delete_by_id(worker.settings.id)
            .exec(self.db())
            .await
            .expect("clear the settings");
        nodes::Entity::insert(worker.node.clone().into_active_model().reset_all())
            .exec(self.db())
            .await
            .expect("insert the worker");
        settings::Entity::insert(worker.settings.clone().into_active_model().reset_all())
            .exec(self.db())
            .await
            .expect("insert the settings");
        worker
    }

    async fn place(&self, service: &external_services::Model, node_id: i32) {
        external_services::Entity::update_many()
            .col_expr(external_services::Column::NodeId, Expr::value(node_id))
            .filter(external_services::Column::Id.eq(service.id))
            .exec(self.db())
            .await
            .expect("place the service");
        service_members::Entity::update_many()
            .col_expr(service_members::Column::NodeId, Expr::value(node_id))
            .filter(service_members::Column::ServiceId.eq(service.id))
            .exec(self.db())
            .await
            .expect("place its members");
    }

    async fn know_container(&self, name: &str, id: &str) {
        service_members::Entity::update_many()
            .col_expr(service_members::Column::ContainerId, Expr::value(id))
            .filter(service_members::Column::ContainerName.eq(name))
            .exec(self.db())
            .await
            .expect("record the container");
    }

    /// The encrypted parameters of `service` say its container is `name`.
    async fn record_container(&self, service: &external_services::Model, name: &str) {
        let config = self
            .manager
            .encrypt_parameters(&HashMap::from([(
                "container_name".to_string(),
                json!(name),
            )]))
            .expect("encrypt the parameters");
        external_services::Entity::update_many()
            .col_expr(external_services::Column::Config, Expr::value(config))
            .filter(external_services::Column::Id.eq(service.id))
            .exec(self.db())
            .await
            .expect("record the container");
    }

    /// Node 3, which is offline.
    async fn lost_node(&self) {
        let mut node = nodes::ActiveModel::from(test_support::nodes_test_model(3)).reset_all();
        node.status = Set("offline".to_string());
        nodes::Entity::insert(node)
            .exec(self.db())
            .await
            .expect("insert the lost node");
    }

    /// What Docker was asked to do to `name` and its volume, other than read.
    fn changes_to(&self, name: &str) -> Vec<String> {
        self.docker
            .calls()
            .into_iter()
            .filter(|call| call.method != "GET" && call.path.contains(name))
            .map(|call| format!("{} {}", call.method, call.path))
            .collect()
    }

    async fn members_of(&self, service_id: i32) -> Vec<service_members::Model> {
        service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .order_by_asc(service_members::Column::Ordinal)
            .all(self.db())
            .await
            .expect("read the members")
    }

    /// Replace `cluster` with a staged backup, its data in member 1.
    async fn restore_in_place(
        &self,
        cluster: &external_services::Model,
    ) -> Result<(), ExternalServiceError> {
        let members = self.members_of(cluster.id).await;
        let specs: Vec<ClusterMemberRequest> = members
            .iter()
            .map(|member| placed(&member.role, member.node_id))
            .collect();
        let seed = RestoreSeed {
            ordinal: 1,
            ordinals: rebuilt_ordinals(&members),
            container_name: SHARED.to_string(),
            staged: StagedClusterBackup {
                volume: "staged".to_string(),
                system_identifier: "7400000000000000001".to_string(),
                databases: Vec::new(),
            },
        };
        self.manager
            .replace_cluster_with_staged(
                cluster,
                &self.docker.docker(),
                &members,
                &specs,
                seed,
                &HashMap::new(),
                &crate::externalsvc::NoopRestoreGate,
            )
            .await
    }

    /// Container `id` and the volume of the member `name` were removed.
    fn assert_removed(&self, name: &str, id: &str) {
        for (what, change) in [
            (id, format!("DELETE /containers/{id}")),
            (name, format!("DELETE /volumes/{name}_data")),
        ] {
            let changes = self.changes_to(what);
            assert!(changes.contains(&change), "no {change}: {changes:?}");
        }
    }

    /// Cluster `before` is as it was, and nothing named like its members was
    /// touched on this server.
    async fn assert_untouched(
        &self,
        before: &external_services::Model,
        members: &[service_members::Model],
    ) {
        let kept = self.find(before.id).await.expect("the cluster");
        assert_eq!(kept.status, before.status);
        assert_eq!(self.members_of(before.id).await, members);
        assert_eq!(self.changes_to("postgres-orders"), Vec::<String>::new());
    }

    /// The names and nodes of the members of `service_id`.
    async fn built(&self, service_id: i32) -> Vec<(String, Option<i32>)> {
        let members = self.members_of(service_id).await;
        members
            .into_iter()
            .map(|member| (member.container_name, member.node_id))
            .collect()
    }

    async fn find(&self, service_id: i32) -> Option<external_services::Model> {
        external_services::Entity::find_by_id(service_id)
            .one(self.db())
            .await
            .expect("read the service")
    }

    /// Wait for a Retry's background rebuild to end.
    async fn settled(&self, service_id: i32) {
        for _ in 0..600 {
            let status = self.find(service_id).await.expect("the cluster").status;
            if status != "creating" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the rebuild of cluster {service_id} did not end");
    }
}

fn placed(role: &str, node_id: Option<i32>) -> ClusterMemberRequest {
    ClusterMemberRequest {
        role: role.to_string(),
        node_id,
    }
}

/// Deleting the failed cluster leaves the other service's container and data,
/// and does get rid of the cluster.
#[tokio::test]
async fn deleting_a_failed_cluster_leaves_the_service_with_its_members_name_alone() {
    let Some(host) = Installation::new("deleting a failed cluster").await else {
        return;
    };
    let standalone = host.service("orders-1", "standalone", "running").await;
    host.container(SHARED, "standalone-id", "postgres");
    host.container("postgres-orders-monitor", "monitor-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;

    host.manager
        .delete_service(cluster.id)
        .await
        .expect("the failed cluster can be deleted");

    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert!(host.find(cluster.id).await.is_none());
    assert!(host.members_of(cluster.id).await.is_empty());
    assert!(host.find(standalone.id).await.is_some());
    assert!(
        !host.changes_to("postgres-orders-monitor").is_empty(),
        "the cluster's own container is removed"
    );
}

/// Retry leaves them too: the cluster is built with the next free number.
#[tokio::test]
async fn retrying_a_failed_cluster_leaves_the_service_with_its_members_name_alone() {
    let Some(host) = Installation::new("retrying a failed cluster").await else {
        return;
    };
    host.service("orders-1", "standalone", "running").await;
    host.container(SHARED, "standalone-id", "postgres");
    let cluster = host.failed_cluster(1).await;

    host.manager
        .retry_cluster(cluster.id, &[])
        .await
        .expect("another number is free");
    host.settled(cluster.id).await;

    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert_eq!(
        host.built(cluster.id).await,
        [
            ("postgres-orders-monitor".to_string(), None),
            ("postgres-orders-2".to_string(), None),
        ]
    );
}

/// A Retry that leaves out the member whose name is taken goes ahead, and
/// cleans up what is the cluster's.
#[tokio::test]
async fn a_retry_without_the_taken_name_cleans_up_only_what_is_the_clusters() {
    let Some(host) = Installation::new("retrying without the taken name").await else {
        return;
    };
    host.service("orders-2", "standalone", "running").await;
    host.container("postgres-orders-2", "standalone-id", "postgres");
    for name in ["postgres-orders-monitor", "postgres-orders-1"] {
        host.container(name, name, "postgres-cluster");
    }
    let cluster = host.failed_cluster(2).await;

    let members = ["monitor", "primary"].map(|role| ClusterMemberRequest {
        role: role.to_string(),
        node_id: None,
    });
    host.manager
        .retry_cluster(cluster.id, &members)
        .await
        .expect("no member would have the taken name");
    host.settled(cluster.id).await;

    assert_eq!(host.changes_to("postgres-orders-2"), Vec::<String>::new());
    for name in ["postgres-orders-monitor", "postgres-orders-1"] {
        host.assert_removed(name, name);
    }
}

/// The control plane is node 0 in a request and has no number in the database.
/// The monitor's name, the only one it can have, is as taken there, and nothing
/// of the cluster is removed.
#[tokio::test]
async fn a_retry_on_the_control_plane_by_number_finds_the_taken_name() {
    let Some(host) = Installation::new("retrying on node 0").await else {
        return;
    };
    host.service("orders-monitor", "standalone", "running")
        .await;
    host.container("postgres-orders-monitor", "standalone-id", "postgres");
    host.container(SHARED, "member-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;
    let members = host.members_of(cluster.id).await;

    let refused = host
        .manager
        .retry_cluster(
            cluster.id,
            &[placed("monitor", Some(0)), placed("primary", Some(0))],
        )
        .await
        .map(|service| service.status)
        .expect_err("the name is taken");

    assert_taken(&refused, "orders", "orders-monitor");
    assert!(refused.to_string().contains("Nothing was changed"));
    host.assert_untouched(&cluster, &members).await;
}

/// A node that is not there, or whose network is down, is refused before
/// anything is removed, whether the request names it or the members were on it.
#[tokio::test]
async fn a_retry_on_a_node_that_cannot_have_it_removes_nothing() {
    let Some(host) = Installation::new("retrying on an unknown node").await else {
        return;
    };
    let worker = host.worker(agent).await;
    let mut node = nodes::ActiveModel::from(worker.node.clone());
    node.overlay_status = Set(Some("unavailable".to_string()));
    node.update(host.db()).await.expect("the worker's network");
    for name in ["postgres-orders-monitor", SHARED] {
        host.container(name, name, "postgres-cluster");
    }
    let cluster = host.failed_cluster(1).await;
    let mut member = host.members_of(cluster.id).await[1]
        .clone()
        .into_active_model();
    member.node_id = Set(Some(3));
    member.update(host.db()).await.expect("place the member");
    let members = host.members_of(cluster.id).await;

    for (requested, why) in [
        (
            vec![placed("monitor", None), placed("primary", Some(99))],
            "[99]",
        ),
        (Vec::new(), "no cause reported"),
    ] {
        let refused = host
            .manager
            .retry_cluster(cluster.id, &requested)
            .await
            .map(|service| service.status)
            .expect_err("a member has nowhere to go");
        assert!(
            matches!(
                &refused,
                ExternalServiceError::ParameterValidationFailed { reason, .. }
                    if reason.contains(why) && reason.contains("Nothing was changed")
            ),
            "{refused:?}"
        );
        host.assert_untouched(&cluster, &members).await;
    }
    assert!(worker.asked().is_empty());
}

/// The other service is on a worker whose agent runs on this very server: a
/// Retry and an in-place restore are refused before a member is removed. On
/// another machine the name is free here.
#[tokio::test]
async fn a_rebuild_beside_a_worker_on_the_same_host_removes_nothing() {
    let Some(host) = Installation::new("a rebuild beside a worker").await else {
        return;
    };
    let worker = host.worker(agent).await;
    let standalone = host
        .service("orders-monitor", "standalone", "running")
        .await;
    host.place(&standalone, 3).await;
    host.container("postgres-orders-monitor", "standalone-id", "postgres");
    host.container(SHARED, "member-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;
    let members = host.members_of(cluster.id).await;

    let refused = host
        .restore_in_place(&cluster)
        .await
        .expect_err("the name is taken on this machine");
    assert!(
        matches!(
            &refused,
            ExternalServiceError::ClusterRestoreFailed { outcome, .. } if outcome == OUTCOME_UNTOUCHED
        ),
        "{refused:?}"
    );
    host.assert_untouched(&cluster, &members).await;

    let refused = host
        .manager
        .retry_cluster(cluster.id, &[])
        .await
        .map(|service| service.status)
        .expect_err("the name is taken on this machine");
    assert_taken(&refused, "orders", "orders-monitor");
    host.assert_untouched(&cluster, &members).await;
    let kept = host.find(cluster.id).await.expect("the cluster");
    assert_eq!(kept.error_message, Some(refused.to_string()));
    assert!(worker.asked().iter().all(|path| path.ends_with("/status")));

    host.container("postgres-orders-monitor", "monitor-id", "postgres-cluster");
    host.manager
        .retry_cluster(cluster.id, &[])
        .await
        .expect("the worker is another machine");
    host.settled(cluster.id).await;
    assert!(!host.changes_to("postgres-orders-monitor").is_empty());
}

/// A member keeps the place it is asked for at, wherever the primary is in the
/// list, and leaves out a number whose name another service has.
#[tokio::test]
async fn a_retry_with_a_replica_before_the_primary_keeps_each_members_node() {
    let Some(host) = Installation::new("a replica before the primary").await else {
        return;
    };
    let worker = host.worker(|_| NOT_FOUND).await;
    let mut reachable = worker.settings.clone().into_active_model();
    let mut data = worker.settings.data.clone();
    data["multi_node"]["private_address"] = json!("10.52.0.10");
    reachable.data = Set(data);
    reachable
        .update(host.db())
        .await
        .expect("this server's address");
    host.service("orders-2", "standalone", "running").await;
    host.container("postgres-orders-2", "standalone-id", "postgres");
    for name in ["postgres-orders-monitor", SHARED] {
        host.container(name, name, "postgres-cluster");
    }
    let cluster = host.failed_cluster(1).await;

    host.manager
        .retry_cluster(
            cluster.id,
            &[
                placed("monitor", None),
                placed("replica", Some(3)),
                placed("primary", None),
            ],
        )
        .await
        .expect("the primary takes another number");
    host.settled(cluster.id).await;

    assert_eq!(
        host.built(cluster.id).await,
        [
            ("postgres-orders-monitor".to_string(), None),
            (SHARED.to_string(), Some(3)),
            ("postgres-orders-3".to_string(), None),
        ]
    );
    assert_eq!(host.changes_to("postgres-orders-2"), Vec::<String>::new());
}

/// The member's container is its own, but the volume may be the data of the
/// service with the same name. The cluster cannot be rebuilt on that volume,
/// and would lose track of it: it stays whole.
#[tokio::test]
async fn a_rebuild_that_must_keep_a_volume_removes_nothing() {
    let Some(host) = Installation::new("a volume that must be kept").await else {
        return;
    };
    host.service("orders-1", "standalone", "running").await;
    host.container(SHARED, "member-id", "postgres-cluster");
    host.container("postgres-orders-monitor", "monitor-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;
    host.know_container(SHARED, "member-id").await;
    let members = host.members_of(cluster.id).await;

    let refused = host
        .restore_in_place(&cluster)
        .await
        .expect_err("the volume cannot be cleared");
    assert!(
        matches!(
            &refused,
            ExternalServiceError::ClusterRestoreFailed { outcome, reason, .. }
                if outcome == OUTCOME_UNTOUCHED && reason.contains("postgres-orders-1_data")
        ),
        "{refused:?}"
    );
    host.assert_untouched(&cluster, &members).await;

    // Even though the new member would have another name.
    host.manager
        .retry_cluster(cluster.id, &[])
        .await
        .map(|service| service.status)
        .expect_err("the volume would be lost track of");
    host.assert_untouched(&cluster, &members).await;
}

/// The other service's worker is gone for good, so nobody can tell whether its
/// container is the one here. The cluster can still be deleted, and the
/// deletion says which volume it left.
#[tokio::test]
async fn a_volume_a_deletion_leaves_is_reported() {
    let Some(host) = Installation::new("a volume that is left").await else {
        return;
    };
    let standalone = host.service("orders-1", "standalone", "unavailable").await;
    host.lost_node().await;
    host.place(&standalone, 3).await;
    host.container(SHARED, "member-id", "postgres-cluster");
    host.container("postgres-orders-monitor", "monitor-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;
    host.know_container(SHARED, "member-id").await;

    let deletion = host
        .manager
        .delete_service(cluster.id)
        .await
        .expect("the cluster can be deleted");

    assert!(host.find(cluster.id).await.is_none());
    assert_eq!(
        host.changes_to("member-id"),
        [
            "POST /containers/member-id/stop",
            "DELETE /containers/member-id"
        ]
    );
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert_eq!(
        deletion.kept_volumes,
        [KeptVolume {
            volume_name: format!("{SHARED}_data"),
            node_id: None,
        }]
    );
}

/// The same for the removal of one member, also when its container is gone.
#[tokio::test]
async fn a_volume_a_members_removal_leaves_is_reported() {
    let Some(host) = Installation::new("a member's volume that is left").await else {
        return;
    };
    host.service("orders-1", "standalone", "running").await;
    let cluster = host.failed_cluster(1).await;
    host.know_container(SHARED, "member-id").await;
    let member = host.members_of(cluster.id).await.pop().expect("member 1");
    let left = MemberContainer::VolumeLeft(KeptVolume {
        volume_name: format!("{SHARED}_data"),
        node_id: None,
    });

    host.docker.respond(
        Method::GET,
        &format!("/containers/{SHARED}/json"),
        404,
        json!({ "message": "no such container" }),
    );
    let removed = host
        .manager
        .remove_member_container(&member, &DroppedFromMonitor::FOR_TESTS)
        .await;
    assert_eq!(removed, left);
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());

    host.container(SHARED, "member-id", "postgres-cluster");
    let removed = host
        .manager
        .remove_member_container(&member, &DroppedFromMonitor::FOR_TESTS)
        .await;
    assert_eq!(removed, left);
    assert_eq!(
        host.changes_to("member-id"),
        [
            "POST /containers/member-id/stop",
            "DELETE /containers/member-id"
        ]
    );
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
}

/// So does removing the member that failed.
#[tokio::test]
async fn removing_the_failed_member_leaves_the_service_with_its_name_alone() {
    let Some(host) = Installation::new("removing a failed member").await else {
        return;
    };
    host.service("orders-1", "standalone", "running").await;
    host.container(SHARED, "standalone-id", "postgres");
    let cluster = host.failed_cluster(1).await;
    let member = host.members_of(cluster.id).await.pop().expect("a member");
    assert_eq!(member.container_name, SHARED);

    let removed = host
        .manager
        .remove_member_container(&member, &DroppedFromMonitor::FOR_TESTS)
        .await;

    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert_eq!(removed, MemberContainer::Gone, "its row can go");
}

/// Stopping the cluster does not stop the other service, and starting it does
/// not claim that service's container runs a member.
#[tokio::test]
async fn stopping_a_failed_member_leaves_the_service_with_its_name_running() {
    let Some(host) = Installation::new("stopping a failed member").await else {
        return;
    };
    host.service("orders-1", "standalone", "running").await;
    host.container(SHARED, "standalone-id", "postgres");
    let cluster = host.failed_cluster(1).await;
    let member = host.members_of(cluster.id).await.pop().expect("a member");

    host.manager
        .set_cluster_member_running(&member, ClusterLifecycleAction::Stop)
        .await
        .expect("nothing of it runs");
    let reason = host
        .manager
        .set_cluster_member_running(&member, ClusterLifecycleAction::Start)
        .await
        .expect_err("it has no container to start");

    assert!(reason.contains("another service's"), "{reason}");
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
}

/// A member's row can name a container that is not its any more: its own is
/// known to be gone, or another service's has replaced it. Stopping the cluster
/// leaves that one running, here and on a worker. The member's own container is
/// stopped, whoever else has the name.
#[tokio::test]
async fn only_a_members_own_container_is_stopped() {
    let Some(host) = Installation::new("stopping a replaced container").await else {
        return;
    };
    let worker = host.worker(agent).await;
    host.container(SHARED, "standalone-id", "postgres");
    host.docker.respond(
        Method::POST,
        &format!("/containers/{SHARED}/stop"),
        204,
        serde_json::Value::Null,
    );
    let cluster = host.failed_cluster(1).await;
    let mut member = host.members_of(cluster.id).await.pop().expect("a member");

    for (node_id, recorded, taken, stopped) in [
        (None, GONE_CONTAINER_ID, false, false),
        (Some(3), GONE_CONTAINER_ID, false, false),
        (None, "member-id", true, false),
        (Some(3), "member-id", true, false),
        (None, "standalone-id", true, true),
        (Some(3), "standalone-id", true, true),
    ] {
        let case = format!("{node_id:?} {recorded} {taken}");
        external_services::Entity::delete_many()
            .filter(external_services::Column::Name.eq("orders-1"))
            .exec(host.db())
            .await
            .expect("free the name");
        if taken {
            let other = host.service("orders-1", "standalone", "running").await;
            if let Some(node_id) = node_id {
                host.place(&other, node_id).await;
            }
        }
        member.node_id = node_id;
        member.container_id = Some(recorded.to_string());
        let before = (host.changes_to(SHARED).len(), worker.asked().len());

        host.manager
            .set_cluster_member_running(&member, ClusterLifecycleAction::Stop)
            .await
            .unwrap_or_else(|reason| panic!("{case}: {reason}"));

        let here = host.changes_to(SHARED).len() - before.0;
        let there = worker.asked()[before.1..]
            .iter()
            .filter(|path| path.contains("/stop"))
            .count();
        assert_eq!(here + there, usize::from(stopped), "{case}");
    }
}

/// Removing a member stops its container first. One that is known to be gone is
/// not looked for by its name, which a worker cannot say whose it is now.
#[tokio::test]
async fn removing_a_member_without_its_container_stops_nothing() {
    let Some(host) = Installation::new("removing a member whose container is gone").await else {
        return;
    };
    let worker = host.worker(agent).await;
    let cluster = host.failed_cluster(1).await;
    host.place(&cluster, 3).await;
    host.know_container(SHARED, GONE_CONTAINER_ID).await;
    let member = host.members_of(cluster.id).await.pop().expect("a member");

    MemberDrop::of_member(&host.manager, &cluster, &member)
        .stop_container()
        .await
        .expect("there is nothing to stop");

    assert_eq!(worker.asked(), Vec::<String>::new());
}

/// The create request of a member got through and its answer was lost: no row
/// knows the container's id. Its label does, and it is cleaned up. A container
/// without the label is somebody else's.
#[tokio::test]
async fn a_member_container_whose_create_answer_was_lost_is_still_removed() {
    let Some(host) = Installation::new("removing an unrecorded container").await else {
        return;
    };
    host.container("postgres-orders-monitor", "lost-id", "postgres-cluster");
    host.container(SHARED, "operators-id", "postgres");
    let cluster = host.failed_cluster(1).await;

    host.manager
        .delete_service(cluster.id)
        .await
        .expect("the cluster is deleted");

    host.assert_removed("postgres-orders-monitor", "lost-id");
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
}

/// The service that has the name can be deleted as before, whatever failed
/// cluster lists it.
#[tokio::test]
async fn deleting_the_service_with_the_name_removes_its_own_container() {
    let Some(host) = Installation::new("deleting the standalone service").await else {
        return;
    };
    let standalone = host.service("orders-1", "standalone", "running").await;
    host.container(SHARED, "standalone-id", "postgres");
    host.docker.respond(
        Method::GET,
        "/containers/json",
        200,
        json!([{ "Id": "standalone-id", "Names": [format!("/{SHARED}")] }]),
    );
    host.docker.respond(
        Method::POST,
        &format!("/containers/{SHARED}/stop"),
        204,
        serde_json::Value::Null,
    );
    host.failed_cluster(1).await;

    host.manager
        .delete_service(standalone.id)
        .await
        .expect("the service is deleted");

    assert!(host
        .changes_to(SHARED)
        .contains(&format!("DELETE /containers/{SHARED}")));
}

/// The other way round: the container is the cluster's member, and a service
/// that never got its container has the name.
#[tokio::test]
async fn deleting_a_service_leaves_the_cluster_member_with_its_name_alone() {
    let Some(host) = Installation::new("deleting a service without a container").await else {
        return;
    };
    let standalone = host.service("orders-1", "standalone", "failed").await;
    let cluster = host.failed_cluster(1).await;
    host.container(SHARED, "member-id", "postgres-cluster");
    host.know_container(SHARED, "member-id").await;

    host.manager
        .delete_service(standalone.id)
        .await
        .expect("the service is deleted");

    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert!(host.find(standalone.id).await.is_none());
    assert_eq!(host.members_of(cluster.id).await.len(), 2);
}

/// Nor its data, while its container is gone for now.
#[tokio::test]
async fn deleting_a_service_leaves_the_data_of_a_member_without_its_container() {
    let Some(host) = Installation::new("deleting a service beside a member's data").await else {
        return;
    };
    let standalone = host.service("orders-1", "standalone", "failed").await;
    host.failed_cluster(1).await;
    host.know_container(SHARED, "member-id").await;
    host.docker
        .respond(Method::GET, "/containers/json", 200, json!([]));
    host.docker.respond(
        Method::DELETE,
        &format!("/volumes/{SHARED}_data"),
        204,
        serde_json::Value::Null,
    );

    host.manager
        .delete_service(standalone.id)
        .await
        .expect("the service is deleted");

    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
}

/// While it cannot be told whose a container is, a cluster is neither deleted
/// nor torn down: both can be repeated.
#[tokio::test]
async fn a_cluster_stays_whole_while_a_containers_owner_cannot_be_read() {
    let Some(host) = Installation::new("an unreadable container").await else {
        return;
    };
    host.container("postgres-orders-monitor", "monitor-id", "postgres-cluster");
    host.docker.respond(
        Method::GET,
        &format!("/containers/{SHARED}/json"),
        500,
        json!({ "message": "the daemon is busy" }),
    );
    let cluster = host.failed_cluster(1).await;
    let members = host.members_of(cluster.id).await;

    let refused = host
        .manager
        .delete_service(cluster.id)
        .await
        .expect_err("the owner is not known");
    assert!(refused.to_string().contains("was not deleted"), "{refused}");
    let refused = host
        .restore_in_place(&cluster)
        .await
        .expect_err("the owner is not known");
    assert!(
        matches!(
            &refused,
            ExternalServiceError::ClusterRestoreFailed { outcome, .. } if outcome == OUTCOME_UNTOUCHED
        ),
        "{refused:?}"
    );

    let kept = host.find(cluster.id).await.expect("the cluster");
    assert_eq!(kept.updated_at, cluster.updated_at);
    assert_eq!(host.members_of(cluster.id).await.len(), 2);
    assert_eq!(host.changes_to("postgres-orders"), Vec::<String>::new());

    // Retry would forget the member, and with it the container.
    let refused = host
        .manager
        .retry_cluster(cluster.id, &[])
        .await
        .map(|service| service.status)
        .expect_err("the owner is not known");
    assert!(refused.to_string().contains("was not rebuilt"), "{refused}");
    let kept = host.find(cluster.id).await.expect("the cluster");
    assert_eq!(kept.status, "failed", "it can be retried again");
    assert_eq!(kept.error_message, Some(refused.to_string()));
    assert_eq!(host.members_of(cluster.id).await, members);
    assert_eq!(host.changes_to("postgres-orders"), Vec::<String>::new());

    host.container(SHARED, "member-id", "postgres-cluster");
    host.manager
        .delete_service(cluster.id)
        .await
        .expect("deleting it again works");
    assert!(host.find(cluster.id).await.is_none());
    host.assert_removed(SHARED, "member-id");
}

/// Nor is a service deleted while its container may be a cluster's: its row is
/// all that knows of the container.
#[tokio::test]
async fn a_service_stays_while_its_containers_owner_cannot_be_read() {
    let Some(host) = Installation::new("an unreadable container of a service").await else {
        return;
    };
    let standalone = host.service("orders-1", "standalone", "running").await;
    let cluster = host.failed_cluster(1).await;
    host.docker.respond(
        Method::GET,
        &format!("/containers/{SHARED}/json"),
        500,
        json!({ "message": "the daemon is busy" }),
    );

    let refused = host
        .manager
        .delete_service(standalone.id)
        .await
        .expect_err("the owner is not known");

    assert!(refused.to_string().contains("was not deleted"), "{refused}");
    assert!(host.find(standalone.id).await.is_some());
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());

    // The cluster's own container, once it can be read.
    host.container(SHARED, "member-id", "postgres-cluster");
    host.manager
        .delete_service(standalone.id)
        .await
        .expect("deleting it again works");
    assert!(host.find(standalone.id).await.is_none());
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert_eq!(host.members_of(cluster.id).await.len(), 2);
}

const REMOTE_CONTAINER: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"container_name":"x","container_id":"standalone-id","running":true,"health":null},"error":null}"#,
);
/// No container has the name, and the agent does not say whether a volume does.
const NOT_FOUND: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"container_name":"x","container_id":null,"running":false,"health":null},"error":null}"#,
);
const REMOTE_REMOVED: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":"removed with its data volumes","error":null}"#,
);
const REMOTE_REMOVED_BY_ID: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"outcome":"removed"},"error":null}"#,
);

fn agent(path: &str) -> (&'static str, &'static str) {
    if path.ends_with("/status") {
        REMOTE_CONTAINER
    } else if path.contains("/containers/") {
        REMOTE_REMOVED_BY_ID
    } else {
        REMOTE_REMOVED
    }
}

/// On a worker the agent is not asked to remove the other service's container.
/// The container of a name nobody else has is removed.
#[tokio::test]
async fn a_worker_is_not_asked_to_remove_another_services_container() {
    let Some(host) = Installation::new("deleting a failed cluster on a worker").await else {
        return;
    };
    let worker = host.worker(agent).await;
    let standalone = host.service("orders-1", "standalone", "running").await;
    let cluster = host.failed_cluster(1).await;
    host.place(&standalone, 3).await;
    host.place(&cluster, 3).await;

    host.manager
        .delete_service(cluster.id)
        .await
        .expect("the failed cluster can be deleted");

    let mut asked = worker.asked();
    asked.sort();
    assert_eq!(
        asked,
        [
            // Older versions ran it under its bare name.
            "/agent/services/orders-1/status",
            "/agent/services/postgres-orders-1/status",
            "/agent/services/postgres-orders-monitor/containers/standalone-id",
            "/agent/services/postgres-orders-monitor/status",
        ]
    );
}

/// A worker's agent may run on the control plane's own host. The container is
/// then the other service's if both find the same one, and the member's if the
/// worker is another machine.
#[tokio::test]
async fn a_name_on_a_worker_counts_here_only_if_it_is_the_same_container() {
    let Some(host) = Installation::new("a worker on the same host").await else {
        return;
    };
    let _worker = host.worker(agent).await;
    let standalone = host.service("orders-1", "standalone", "running").await;
    host.place(&standalone, 3).await;
    let cluster = host.failed_cluster(1).await;
    let member = host.members_of(cluster.id).await.pop().expect("a member");

    host.container(SHARED, "standalone-id", "postgres");
    assert!(matches!(
        host.manager.member_remains((&member).into()).await,
        Ok(MemberRemains::NotTheMembers(_))
    ));

    host.container(SHARED, "member-id", "postgres-cluster");
    assert_eq!(
        host.manager.member_remains((&member).into()).await.ok(),
        Some(MemberRemains::ContainerAndVolume {
            found: UnderName::Container("member-id".to_string())
        })
    );
}

/// The node is offline, so nothing can be asked: the other service's container
/// is not reported as one the cluster left there.
#[tokio::test]
async fn another_services_container_on_a_lost_node_is_not_reported_as_left() {
    let Some(host) = Installation::new("deleting a cluster on a lost node").await else {
        return;
    };
    host.lost_node().await;
    let standalone = host.service("orders-1", "standalone", "running").await;
    let cluster = host.failed_cluster(1).await;
    host.place(&standalone, 3).await;
    host.place(&cluster, 3).await;

    let deletion = host
        .manager
        .delete_service(cluster.id)
        .await
        .expect("the cluster is deleted");

    let left: Vec<&str> = deletion
        .orphaned_containers
        .iter()
        .map(|orphan| orphan.container_name.as_str())
        .collect();
    assert_eq!(left, ["postgres-orders-monitor"]);
}

/// An in-place restore removes the cluster's members, and only them.
#[tokio::test]
async fn a_restores_teardown_leaves_the_service_with_a_members_name_alone() {
    let Some(host) = Installation::new("tearing a cluster down").await else {
        return;
    };
    host.service("orders-1", "standalone", "running").await;
    host.container(SHARED, "standalone-id", "postgres");
    host.container("postgres-orders-monitor", "monitor-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;
    let members = host.members_of(cluster.id).await;

    let remains = host
        .manager
        .remains_by_member(cluster.id, &members)
        .await
        .expect("whose the containers are");
    host.manager
        .tear_down_cluster_for_restore(&cluster, &host.docker.docker(), &members, &remains)
        .await
        .expect("the cluster is torn down");

    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    host.assert_removed("postgres-orders-monitor", "monitor-id");
}

/// A removed member's container was recorded on a node that was lost. Another
/// service has the name there now that the node is back: nothing is removed.
#[tokio::test]
async fn a_recorded_clean_up_leaves_the_service_with_the_name_alone() {
    let Some(host) = Installation::new("cleaning up a returned node").await else {
        return;
    };
    let worker = host.worker(agent).await;
    let standalone = host.service("orders-1", "standalone", "running").await;
    host.place(&standalone, 3).await;
    let orphan = orphaned_service_containers::ActiveModel {
        node_id: Set(3),
        container_name: Set(SHARED.to_string()),
        attempts: Set(0),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(host.db())
    .await
    .expect("record a container");

    let kept = host
        .manager
        .remove_orphaned_container(&orphan)
        .await
        .expect_err("the name is another service's");

    let message = kept.to_string();
    assert!(message.contains("belongs to another service"), "{message}");
    assert!(!message.contains("'orders-1'"), "{message}");
    let only_read = ["/agent/services/postgres-orders-1/status"];
    assert_eq!(worker.asked(), only_read);

    // Nor if the service runs here, and the worker is this very machine.
    external_services::Entity::update_many()
        .col_expr(
            external_services::Column::NodeId,
            Expr::value(Option::<i32>::None),
        )
        .exec(host.db())
        .await
        .expect("place the service here");
    host.container(SHARED, "standalone-id", "postgres");
    host.manager
        .remove_orphaned_container(&orphan)
        .await
        .expect_err("it is the same container");
    assert_eq!(worker.asked().len(), 2);

    // A container of the same name on another machine is no reason to keep it.
    host.container(SHARED, "another-id", "postgres");
    host.manager
        .remove_orphaned_container(&orphan)
        .await
        .expect("the removed member's container is removed");
    assert_eq!(worker.asked()[3], "/agent/services/postgres-orders-1");
}

/// Deleting a built-in service also removes the container it had under an
/// older name, unless that is another service's: one here, or on a worker that
/// is this very host.
#[tokio::test]
async fn the_older_name_of_a_built_in_service_may_be_another_services() {
    // The worker finds the container `standalone-id` under every name.
    for (node_id, here, removed) in [
        (None, "kv-id", false),
        (Some(3), "standalone-id", false),
        (Some(3), "kv-id", true),
    ] {
        let Some(host) = Installation::new("deleting a built-in service").await else {
            return;
        };
        let _worker = host.worker(agent).await;
        for (name, service_type, id, node_id) in [
            ("temps-kv", "kv", "temps-kv", None),
            ("kv-temps-kv", "redis", here, node_id),
        ] {
            let mut service = host
                .service(name, "standalone", "running")
                .await
                .into_active_model();
            service.service_type = Set(service_type.to_string());
            service.node_id = Set(node_id);
            service.update(host.db()).await.expect("set the type");
            host.container(&format!("redis-{name}"), id, service_type);
            host.docker.respond(
                Method::POST,
                &format!("/containers/redis-{name}/stop"),
                204,
                serde_json::Value::Null,
            );
        }
        host.docker.respond(
            Method::GET,
            "/containers/json",
            200,
            json!([
                { "Id": "temps-kv", "Names": ["/redis-temps-kv"] },
                { "Id": here, "Names": ["/redis-kv-temps-kv"] },
            ]),
        );
        let built_in = external_services::Entity::find()
            .filter(external_services::Column::Name.eq("temps-kv"))
            .one(host.db())
            .await
            .expect("read the service")
            .expect("the built-in service");

        host.manager
            .delete_service(built_in.id)
            .await
            .expect("the service is deleted");

        assert!(!host.changes_to("/redis-temps-kv").is_empty());
        let older = host.changes_to("redis-kv-temps-kv");
        assert_eq!(!older.is_empty(), removed, "{node_id:?} {here}: {older:?}");
    }
}

fn creation(name: &str, topology: &str) -> CreateExternalServiceRequest {
    CreateExternalServiceRequest {
        name: name.to_string(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: HashMap::new(),
        node_id: None,
        topology: topology.to_string(),
        members: Vec::new(),
    }
}

/// `error` refuses `name` because of `owner`. Its message does not say whose
/// the container is: who asks may not be allowed to see that service.
fn assert_taken(error: &ExternalServiceError, name: &str, owner: &str) {
    assert!(
        matches!(
            error,
            ExternalServiceError::ServiceContainerNameConflict { name: refused, owner: by, .. }
                if refused == name && by.to_string().contains(&format!("'{owner}'"))
        ),
        "{error:?}"
    );
    let message = error.to_string();
    for part in [&format!("'{name}'"), "another service", "another name"] {
        assert!(message.contains(part), "{part} is not in: {message}");
    }
    for secret in [&format!("'{owner}'"), "(id ", "restore run"] {
        assert!(!message.contains(secret), "{secret} is in: {message}");
    }
}

/// A cluster is refused while a service has the container name of one of its
/// members, and a service while a cluster has its name. Nothing is written.
#[tokio::test]
async fn neither_a_cluster_nor_a_service_takes_the_others_container_name() {
    let Some(host) = Installation::new("creating services with one container name").await else {
        return;
    };
    host.service("orders-1", "standalone", "running").await;
    host.service("metrics-monitor", "standalone", "running")
        .await;
    host.service("billing", "cluster", "running").await;
    for (name, topology, owner) in [
        ("orders", "cluster", "orders-1"),
        ("metrics", "cluster", "metrics-monitor"),
        ("billing-2", "standalone", "billing"),
        ("billing-monitor", "standalone", "billing"),
    ] {
        let refused = host
            .manager
            .create_service(creation(name, topology))
            .await
            .map(|service| service.name)
            .expect_err("the name is refused");
        assert_taken(&refused, name, owner);
    }
    let services = external_services::Entity::find()
        .all(host.db())
        .await
        .expect("read the services");
    assert_eq!(services.len(), 3);
}

/// Another engine's containers have another prefix.
#[tokio::test]
async fn another_engine_may_have_the_name_of_a_cluster_member() {
    let Some(host) = Installation::new("another engine").await else {
        return;
    };
    host.service("billing", "cluster", "running").await;
    let error = host
        .manager
        .create_service(CreateExternalServiceRequest {
            service_type: ServiceType::Redis,
            ..creation("billing-2", "standalone")
        })
        .await
        .map(|service| service.name)
        .expect_err("the fake daemon creates nothing");
    assert!(
        matches!(error, ExternalServiceError::InitializationFailed { .. }),
        "{error:?}"
    );
}

/// A service on a worker may run under its bare name if it is from before
/// container names were recorded. One whose container is recorded under another
/// name does not have the name it is called.
#[tokio::test]
async fn a_worker_service_has_its_bare_name_only_if_no_other_is_recorded() {
    let Some(host) = Installation::new("a worker service's bare name").await else {
        return;
    };
    let _worker = host.worker(agent).await;
    let service = host.service(SHARED, "standalone", "running").await;
    host.place(&service, 3).await;
    let encryption = host.manager.encryption_service.clone();
    let holders = || async {
        let names = container_names_of("postgres", "cluster", "orders");
        container_name_holders(host.db(), &encryption, &names, None, None)
            .await
            .expect("who has the names")
            .into_iter()
            .map(|holder| (holder.container, holder.held_as))
            .collect::<Vec<_>>()
    };
    let bare = [(SHARED.to_string(), HeldAs::ItsContainer)];
    assert_eq!(holders().await, bare);

    for (recorded, expected) in [
        (format!("postgres-{SHARED}"), &bare[..0]),
        (SHARED.to_string(), &bare[..]),
    ] {
        host.record_container(&service, &recorded).await;
        assert_eq!(holders().await, expected, "{recorded}");
    }
}

/// A rename takes the container names of the new name. Saving a service under
/// the name it has does not, so two services that clash since before stay
/// editable.
#[tokio::test]
async fn a_rename_is_refused_but_an_existing_clash_stays_editable() {
    let Some(host) = Installation::new("renaming a service").await else {
        return;
    };
    host.service("billing", "cluster", "running").await;
    let clashing = host.service("billing-1", "standalone", "running").await;

    let refused = host
        .manager
        .ensure_service_name_available(&clashing, "billing-2")
        .await
        .expect_err("the cluster has the name");
    assert_taken(&refused, "billing-2", "billing");
    host.manager
        .ensure_service_name_available(&clashing, "billing-1")
        .await
        .expect("its own name");

    for (name, allowed) in [("billing-1", true), ("billing-2", false)] {
        let mut update = clashing.clone().into_active_model();
        update.name = Set(name.to_string());
        let saved = host
            .manager
            .persist_service_config(clashing.id, update)
            .await;
        match saved {
            Ok(_) => assert!(allowed, "{name}"),
            Err(error) => {
                assert!(!allowed, "{error}");
                assert_taken(&error, name, "billing");
            }
        }
    }
}

/// An import takes the names derived from its service's name, and its
/// container's own.
#[tokio::test]
async fn an_import_is_refused_a_name_of_a_cluster() {
    let Some(host) = Installation::new("importing a container").await else {
        return;
    };
    host.service("billing", "cluster", "running").await;
    host.container("legacy-db", "legacy-id", "none");
    host.container("postgres-billing-3", "third-id", "none");
    for (name, container) in [
        ("billing-2", "legacy-db"),
        ("imported", "postgres-billing-3"),
    ] {
        let refused = host
            .manager
            .import_service(ImportExternalServiceRequest {
                name: name.to_string(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: HashMap::new(),
                container_id: container.to_string(),
            })
            .await
            .map(|service| service.name)
            .expect_err("the name is refused");
        if name == "imported" {
            // Another service name would change nothing.
            let message = refused.to_string();
            assert!(message.contains("rename that container"), "{message}");
            assert!(!message.contains("another name"), "{message}");
            assert!(!message.contains("'billing'"), "{message}");
            assert!(matches!(
                refused,
                ExternalServiceError::ServiceContainerNameConflict { .. }
            ));
        } else {
            assert_taken(&refused, name, "billing");
        }
    }

    // And the other way round: an imported container has a member's name.
    let imported = host.service("archive", "standalone", "running").await;
    let mut imported = imported.into_active_model();
    imported.container_name = Set(Some("postgres-shop-2".to_string()));
    imported.update(host.db()).await.expect("an import");
    let refused = host
        .manager
        .create_service(creation("shop", "cluster"))
        .await
        .map(|service| service.name)
        .expect_err("the name is refused");
    assert_taken(&refused, "shop", "archive");
}

/// A restore that is creating a new service has its container names before the
/// service has a row.
#[tokio::test]
async fn a_cluster_is_refused_a_name_a_restore_is_creating() {
    let Some(host) = Installation::new("a restore into a new service").await else {
        return;
    };
    let source = host.service("source", "standalone", "running").await;
    let user = users::ActiveModel {
        name: Set("Operator".to_string()),
        email: Set("operator@example.test".to_string()),
        ..Default::default()
    }
    .insert(host.db())
    .await
    .expect("insert a user");
    let run = restore_runs::ActiveModel {
        source_service_id: Set(source.id),
        target_service_name: Set(Some("orders-2".to_string())),
        mode: Set("new_service".to_string()),
        status: Set("running".to_string()),
        phase: Set("prepare".to_string()),
        log_id: Set("log".to_string()),
        attempt: Set(1),
        created_by: Set(user.id),
        ..Default::default()
    }
    .insert(host.db())
    .await
    .expect("insert a restore run");
    let refused = host
        .manager
        .create_service(creation("orders", "cluster"))
        .await
        .map(|service| service.name)
        .expect_err("the name is refused");
    assert_taken(&refused, "orders", "orders-2");
    assert!(
        matches!(
            &refused,
            ExternalServiceError::ServiceContainerNameConflict { owner, .. }
                if matches!(**owner, ContainerNameOwner::Restore { restore_run_id, .. } if restore_run_id == run.id)
        ),
        "{refused:?}"
    );

    // The run's own service is no conflict, a cluster that exists is.
    let txn = host.db().begin().await.expect("a transaction");
    reserve_restored_service_containers(
        &txn,
        &host.manager.encryption_service,
        "postgres",
        "orders-2",
        Some(run.id),
    )
    .await
    .expect("its own name");
    host.service("orders", "cluster", "running").await;
    let refused = reserve_restored_service_containers(
        &txn,
        &host.manager.encryption_service,
        "postgres",
        "orders-2",
        Some(run.id),
    )
    .await
    .expect_err("the cluster has the name");
    assert_taken(&refused.into(), "orders-2", "orders");
    txn.rollback().await.expect("roll back");
}

/// A replica skips the ordinal whose name another service has.
#[tokio::test]
async fn a_replica_takes_the_next_name_no_service_has() {
    let Some(host) = Installation::new("adding a replica").await else {
        return;
    };
    host.service("orders-2", "standalone", "running").await;
    let cluster = host.failed_cluster(1).await;
    let ordinal = host
        .manager
        .next_member_ordinal(
            cluster.id,
            "orders",
            None,
            &host.members_of(cluster.id).await,
        )
        .await
        .expect("an ordinal");
    assert_eq!(ordinal, 3);
}

/// Two requests with different names that share a container name wait for each
/// other: only one of them gets it.
#[tokio::test]
async fn two_requests_at_once_do_not_both_take_a_container_name() {
    let Some(host) = Installation::new("two requests at once").await else {
        return;
    };
    let host = Arc::new(host);
    let take = |name: &'static str, topology: &'static str| {
        let host = host.clone();
        async move {
            let txn = host.db().begin().await.expect("a transaction");
            reserve_service_name(&txn, name, None).await?;
            let containers = container_names_of("postgres", topology, name);
            reserve_container_names(
                &txn,
                &host.manager.encryption_service,
                name,
                containers,
                None,
                None,
            )
            .await?;
            // Long enough for the other request to have read what is taken.
            tokio::time::sleep(Duration::from_millis(400)).await;
            external_services::ActiveModel {
                name: Set(name.to_string()),
                service_type: Set("postgres".to_string()),
                status: Set("creating".to_string()),
                topology: Set(topology.to_string()),
                ..Default::default()
            }
            .insert(&txn)
            .await?;
            txn.commit().await?;
            Ok::<_, ExternalServiceError>(())
        }
    };
    let (standalone, cluster) = tokio::join!(
        tokio::spawn(take("orders-1", "standalone")),
        tokio::spawn(take("orders", "cluster")),
    );
    let outcomes = [
        standalone.expect("the first request"),
        cluster.expect("the second request"),
    ];
    match &outcomes {
        [Ok(()), Err(refused)] => assert_taken(refused, "orders", "orders-1"),
        [Err(refused), Ok(())] => assert_taken(refused, "orders-1", "orders"),
        _ => panic!("exactly one of them gets the name: {outcomes:?}"),
    }
}

/// A service whose container is recorded under another name keeps the one that
/// goes with its own from new services, but has no container there: a cluster
/// member that has the name can be removed.
#[tokio::test]
async fn a_service_recorded_under_another_name_has_no_container_under_its_derived_one() {
    let Some(host) = Installation::new("a derived name that is not used").await else {
        return;
    };
    let worker = host.worker(agent).await;
    let standalone = host.service("orders-1", "standalone", "running").await;
    let cluster = host.failed_cluster(1).await;
    let holder = || async {
        let encryption = &host.manager.encryption_service;
        let wanted = [SHARED.to_string()];
        let mut holders =
            container_name_holders(host.db(), encryption, &wanted, Some(cluster.id), None)
                .await
                .expect("who has the name");
        assert_eq!(holders.len(), 1, "{holders:?}");
        holders.remove(0).held_as
    };
    assert_eq!(holder().await, HeldAs::ItsName);
    host.record_container(&standalone, SHARED).await;
    assert_eq!(holder().await, HeldAs::ItsName);
    // Imported here, before that had a column of its own.
    host.record_container(&standalone, "legacy-db").await;
    assert_eq!(holder().await, HeldAs::ItsNameOnly);
    // On a worker, from before containers there had the engine's name.
    host.record_container(&standalone, "orders-1").await;
    host.place(&standalone, 3).await;
    assert_eq!(holder().await, HeldAs::ItsNameOnly);

    host.place(&cluster, 3).await;
    host.know_container(SHARED, "member-id").await;
    host.manager
        .delete_service(cluster.id)
        .await
        .expect("the member's container is only its own");
    let by_id = format!("/agent/services/{SHARED}/containers/member-id");
    assert!(worker.asked().contains(&by_id), "{:?}", worker.asked());
}

/// A Retry that was refused may have removed a member's container and not its
/// volume. If another service has the name by the time the cluster is deleted,
/// the volume is left, and named.
#[tokio::test]
async fn a_volume_without_its_container_is_reported_too() {
    let Some(host) = Installation::new("a volume whose container is gone").await else {
        return;
    };
    host.service("orders-1", "standalone", "running").await;
    host.container(SHARED, "standalone-id", "postgres");
    let cluster = host.failed_cluster(1).await;
    host.know_container(SHARED, GONE_CONTAINER_ID).await;

    let deletion = host
        .manager
        .delete_service(cluster.id)
        .await
        .expect("the cluster can be deleted");

    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert_eq!(
        deletion.kept_volumes,
        [KeptVolume {
            volume_name: format!("{SHARED}_data"),
            node_id: None,
        }]
    );
}

/// A member on a lost node can be removed while the monitor does not answer
/// either. That another service has its name there changes nothing: there is only
/// nothing to record. On a node that is not lost the member stays.
#[tokio::test]
async fn a_member_leaves_a_lost_node_where_another_service_has_its_name() {
    let Some(host) = Installation::new("removing a member of a lost node").await else {
        return;
    };
    host.lost_node().await;
    let standalone = host.service("orders-1", "standalone", "running").await;
    host.place(&standalone, 3).await;
    let volume = KeptVolume {
        volume_name: format!("{SHARED}_data"),
        node_id: Some(3),
    };
    for (node_id, container_id, left) in [
        (Some(3), None, Some(None)),
        (Some(3), Some(GONE_CONTAINER_ID), Some(Some(volume))),
        (None, None, None),
    ] {
        let cluster = host.failed_cluster(1).await;
        let mut member = host.members_of(cluster.id).await[1]
            .clone()
            .into_active_model();
        member.node_id = Set(node_id);
        member.container_id = Set(container_id.map(str::to_string));
        let member = member.update(host.db()).await.expect("place the member");
        let held = HeldRemoval {
            standing: None,
            monitor_readable: Some(false),
            already_admitted: false,
            status_before: member.status.clone(),
            marked_at: chrono::Utc::now(),
        };

        let removed = host
            .manager
            .carry_out_removal(&cluster, &member, &held, node_id.is_some(), false)
            .await;

        let rows = host.members_of(cluster.id).await.len();
        match left {
            Some(kept_volume) => {
                let removal = removed.expect("the member is removed");
                assert_eq!(removal.kept_volume, kept_volume);
                assert_eq!(removal.orphaned_container, None);
                assert_eq!(rows, 1);
            }
            None => {
                let kept = removed.expect_err("it may still run");
                assert!(
                    matches!(
                        kept,
                        ExternalServiceError::ClusterMemberRemovalIncomplete { .. }
                    ),
                    "{kept:?}"
                );
                assert_eq!(rows, 2);
            }
        }
        assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
        external_services::Entity::delete_by_id(cluster.id)
            .exec(host.db())
            .await
            .expect("make room for the next one");
    }
}

mod identity;
mod rebuild;
