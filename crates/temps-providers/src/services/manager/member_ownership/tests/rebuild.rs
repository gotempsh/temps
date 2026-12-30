// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a cluster that is built, or built again, may put its members on: a name
//! that nothing on the member's machine has, neither a container nor a volume.

use super::super::super::cluster_lifecycle::ClusterRetryClaim;
use super::super::super::cluster_restore::restore_seed_index;
use super::super::super::cluster_superuser::SuperuserGate;
use super::*;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

impl Installation {
    async fn initialize(
        &self,
        cluster: &external_services::Model,
        members: &[ClusterMemberRequest],
    ) -> ExternalServiceError {
        self.manager
            .initialize_cluster(cluster.id, members)
            .await
            .expect_err("the fake daemon creates no container")
    }

    /// Have `cluster` keep that `members` were asked for, as its creation does.
    async fn ask_for(&self, cluster: &external_services::Model, members: &[ClusterMemberRequest]) {
        let requested = asked_for(members).expect("a list");
        self.store_requested(cluster, requested).await;
    }

    async fn store_requested(&self, cluster: &external_services::Model, value: serde_json::Value) {
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::RequestedMembers,
                Expr::value(value),
            )
            .filter(external_services::Column::Id.eq(cluster.id))
            .exec(self.db())
            .await
            .expect("store the requested members");
    }

    async fn requested(&self, service_id: i32) -> Option<serde_json::Value> {
        let service = self.find(service_id).await.expect("the cluster");
        service.requested_members
    }

    /// Build `cluster` again as an in-place restore does, once its members are
    /// gone and the first data member's volume holds the backup.
    async fn rebuild_on_a_backup(
        &self,
        cluster: &external_services::Model,
    ) -> ExternalServiceError {
        let members = self.members_of(cluster.id).await;
        let specs: Vec<ClusterMemberRequest> = members
            .iter()
            .map(|member| placed(&member.role, member.node_id))
            .collect();
        let ordinals = rebuilt_ordinals(&members);
        let ordinal = ordinals[restore_seed_index(&specs).expect("a data member")];
        let seed = RestoreSeed {
            ordinal,
            ordinals,
            container_name: format!("postgres-orders-{ordinal}"),
            staged: StagedClusterBackup {
                volume: "staged".to_string(),
                system_identifier: "7400000000000000001".to_string(),
                databases: Vec::new(),
            },
        };
        self.manager
            .initialize_cluster_with_gate(
                cluster.id,
                &specs,
                SuperuserGate::BestEffort,
                Some(&seed),
            )
            .await
            .expect_err("the fake daemon creates no container")
    }
}

/// `members` as a service keeps them.
fn asked_for(members: &[ClusterMemberRequest]) -> Option<serde_json::Value> {
    let members = members
        .iter()
        .map(|member| json!({ "role": member.role, "node_id": member.node_id }));
    Some(serde_json::Value::Array(members.collect()))
}

/// A deleted cluster of the same name left a data volume. A new one does not
/// start on it.
#[tokio::test]
async fn a_new_member_does_not_get_a_volume_that_was_kept() {
    let Some(host) = Installation::new("a kept volume").await else {
        return;
    };
    host.volume(SHARED);
    let cluster = host.service("orders", "cluster", "creating").await;

    host.initialize(
        &cluster,
        &[placed("monitor", None), placed("primary", None)],
    )
    .await;

    assert_eq!(
        host.built(cluster.id).await,
        [
            ("postgres-orders-monitor".to_string(), None),
            ("postgres-orders-2".to_string(), None),
        ]
    );
}

/// Something that is not a service of Temps has the container name of the data
/// member. The rebuild leaves that name out, instead of failing on it every time.
#[tokio::test]
async fn a_retry_leaves_out_a_name_an_unmanaged_container_has() {
    let Some(host) = Installation::new("an unmanaged container").await else {
        return;
    };
    host.container(SHARED, "operators-id", "something-else");
    let cluster = host.failed_cluster(1).await;

    host.manager
        .retry_cluster(cluster.id, &[])
        .await
        .expect("another number is free");
    host.settled(cluster.id).await;

    assert_eq!(host.changes_to("operators-id"), Vec::<String>::new());
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert_eq!(
        host.built(cluster.id).await,
        [
            ("postgres-orders-monitor".to_string(), None),
            ("postgres-orders-2".to_string(), None),
        ]
    );
}

/// The monitor has one name only: the Retry is refused with the cluster as it is.
#[tokio::test]
async fn a_retry_whose_monitor_name_is_not_free_removes_nothing() {
    let Some(host) = Installation::new("an unmanaged monitor").await else {
        return;
    };
    host.container("postgres-orders-monitor", "operators-id", "something-else");
    host.container(SHARED, "member-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;
    let members = host.members_of(cluster.id).await;

    let refused = host
        .manager
        .retry_cluster(cluster.id, &[])
        .await
        .map(|service| service.status)
        .expect_err("the monitor cannot be built");

    let refused = refused.to_string();
    assert!(refused.contains("postgres-orders-monitor"), "{refused}");
    host.assert_untouched(&cluster, &members).await;
}

/// The same for a replica that is added later.
#[tokio::test]
async fn an_added_replica_does_not_get_a_volume_that_was_kept() {
    let Some(host) = Installation::new("a replica beside a kept volume").await else {
        return;
    };
    host.volume("postgres-orders-2");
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

/// The cluster was listed with a data member before its monitor while number 0
/// was taken, so its monitor is not its first member. A restore can build it
/// again: no two members get one port.
#[tokio::test]
async fn a_cluster_whose_monitor_is_not_first_can_be_built_again() {
    let Some(host) = Installation::new("restoring beside a later monitor").await else {
        return;
    };
    let cluster = host.service("orders", "cluster", "running").await;
    for (ordinal, role, name) in [
        (1, "replica", SHARED),
        (2, "monitor", "postgres-orders-monitor"),
        (3, "replica", "postgres-orders-3"),
    ] {
        host.member(&cluster, ordinal, role, name).await;
    }

    let error = host.rebuild_on_a_backup(&cluster).await;

    assert!(!error.to_string().contains("port"), "{error}");
    assert_eq!(
        host.built(cluster.id).await,
        [SHARED, "postgres-orders-monitor", "postgres-orders-3"]
            .map(|name| (name.to_string(), None))
    );
}

/// So does a Retry, or a creation, of a cluster listed that way.
#[tokio::test]
async fn a_cluster_can_be_listed_with_its_monitor_later() {
    let Some(host) = Installation::new("a monitor in the middle").await else {
        return;
    };
    let cluster = host.service("orders", "cluster", "creating").await;

    let error = host
        .initialize(
            &cluster,
            &[
                placed("primary", None),
                placed("monitor", None),
                placed("replica", None),
            ],
        )
        .await;

    assert!(!error.to_string().contains("port"), "{error}");
    assert_eq!(
        host.built(cluster.id).await,
        ["postgres-orders-monitor", SHARED, "postgres-orders-2"]
            .map(|name| (name.to_string(), None))
    );
}

const VOLUME_ONLY: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"container_name":"x","container_id":null,"running":false,"health":null,"data_volume":"present"},"error":null}"#,
);

const VOLUME_UNKNOWN: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"container_name":"x","container_id":null,"running":false,"health":null,"data_volume":"unknown"},"error":null}"#,
);

/// A worker's agent says that a volume is left, for a new cluster and for a
/// replica. One that is too old to say cannot stop either.
#[tokio::test]
async fn a_volume_kept_on_a_worker_is_not_given_to_a_new_member() {
    for (answer, number) in [(VOLUME_ONLY, 2), (NOT_FOUND, 1)] {
        let Some(host) = Installation::new("a volume kept on a worker").await else {
            return;
        };
        let _worker = host
            .worker(move |path| {
                if path.ends_with("/postgres-orders-1/status") {
                    answer
                } else {
                    NOT_FOUND
                }
            })
            .await;
        let cluster = host.service("orders", "cluster", "creating").await;

        let replica = host
            .manager
            .next_member_ordinal(cluster.id, "orders", Some(3), &[])
            .await
            .expect("an ordinal");
        assert_eq!(replica, number);

        let everywhere = ["monitor", "primary"].map(|role| placed(role, Some(3)));
        host.initialize(&cluster, &everywhere).await;
        assert_eq!(
            host.built(cluster.id).await,
            [
                ("postgres-orders-monitor".to_string(), Some(3)),
                (format!("postgres-orders-{number}"), Some(3)),
            ]
        );
    }
}

/// The agent knows the question, but its Docker does not answer: a volume may be
/// left, so nothing is built until it is known.
#[tokio::test]
async fn a_volume_a_worker_cannot_look_up_stops_a_new_member() {
    let Some(host) = Installation::new("a volume that cannot be looked up").await else {
        return;
    };
    let worker = host
        .worker(|path| {
            if path.ends_with("/postgres-orders-1/status") {
                VOLUME_UNKNOWN
            } else {
                NOT_FOUND
            }
        })
        .await;
    let cluster = host.service("orders", "cluster", "creating").await;

    let refused = host
        .manager
        .next_member_ordinal(cluster.id, "orders", Some(3), &[])
        .await
        .expect_err("a volume may be left");
    assert!(
        refused.to_string().contains("'postgres-orders-1_data'"),
        "{refused}"
    );

    let everywhere = ["monitor", "primary"].map(|role| placed(role, Some(3)));
    host.initialize(&cluster, &everywhere).await;
    let asked = worker.asked();
    assert!(
        asked.iter().all(|path| path.ends_with("/status")),
        "{asked:?}"
    );
}

/// The monitor has no other name to take: a new cluster is refused while it can
/// still be given another name, and nothing is stored.
#[tokio::test]
async fn a_cluster_is_not_created_on_a_monitor_volume_that_was_kept() {
    let Some(host) = Installation::new("a kept monitor volume").await else {
        return;
    };
    host.volume("postgres-orders-monitor");

    let refused = host
        .manager
        .create_service(creation("orders", "cluster"))
        .await
        .map(|service| service.status)
        .expect_err("the monitor would start on old data");

    let refused = refused.to_string();
    assert!(
        refused.contains("postgres-orders-monitor_data"),
        "{refused}"
    );
    assert!(refused.contains("another name"), "{refused}");
    let stored = external_services::Entity::find()
        .all(host.db())
        .await
        .expect("read the services");
    assert_eq!(stored, []);
    assert_eq!(host.changes_to("postgres-orders"), Vec::<String>::new());
}

/// A Retry clears the volumes of its own failed attempt, and uses the names again.
#[tokio::test]
async fn a_retry_uses_the_names_it_cleared() {
    let Some(host) = Installation::new("a Retry of its own members").await else {
        return;
    };
    for name in ["postgres-orders-monitor", SHARED] {
        host.volume(name);
        host.docker.respond(
            Method::DELETE,
            &format!("/volumes/{name}_data"),
            204,
            serde_json::Value::Null,
        );
    }
    let cluster = host.failed_cluster(1).await;

    host.manager
        .retry_cluster(cluster.id, &[])
        .await
        .expect("the names are its own");
    host.settled(cluster.id).await;

    assert_eq!(
        host.built(cluster.id).await,
        ["postgres-orders-monitor", SHARED].map(|name| (name.to_string(), None))
    );
}

/// The cluster left out number 2, which another service has. Restored, it leaves
/// it out again, instead of being refused for a name it does not need.
#[tokio::test]
async fn a_restore_keeps_the_numbers_of_the_cluster() {
    let Some(host) = Installation::new("restoring around a taken name").await else {
        return;
    };
    host.service("orders-2", "standalone", "running").await;
    host.container("postgres-orders-2", "standalone-id", "postgres");
    let cluster = host.failed_cluster(1).await;
    host.member(&cluster, 3, "replica", "postgres-orders-3")
        .await;

    let error = host
        .restore_in_place(&cluster)
        .await
        .expect_err("the fake daemon copies no backup");

    assert!(
        matches!(
            &error,
            ExternalServiceError::ClusterRestoreFailed { outcome, .. } if outcome != OUTCOME_UNTOUCHED
        ),
        "{error:?}"
    );
    assert_eq!(host.changes_to("postgres-orders-2"), Vec::<String>::new());
}

/// The rows give the monitor and a data member one port, so the restore has to
/// number the members afresh. Something has one of the new names: it is refused
/// with the cluster as it is.
#[tokio::test]
async fn a_restore_that_needs_a_name_in_use_removes_nothing() {
    let Some(host) = Installation::new("restoring onto a kept volume").await else {
        return;
    };
    host.volume("postgres-orders-2");
    let cluster = host.service("orders", "cluster", "running").await;
    for (ordinal, role, name) in [
        (0, "replica", "postgres-orders-0"),
        (1, "monitor", "postgres-orders-monitor"),
        (2, "replica", "postgres-orders-3"),
    ] {
        host.member(&cluster, ordinal, role, name).await;
    }
    let members = host.members_of(cluster.id).await;

    let refused = host
        .restore_in_place(&cluster)
        .await
        .expect_err("a member would start on the old data");

    assert!(
        matches!(
            &refused,
            ExternalServiceError::ClusterRestoreFailed { outcome, reason, .. }
                if outcome == OUTCOME_UNTOUCHED && reason.contains("postgres-orders-2_data")
        ),
        "{refused:?}"
    );
    host.assert_untouched(&cluster, &members).await;
}

/// The worker's Docker does not answer while a cluster is created. The members
/// that were asked for are kept on the service, so a Retry without a list goes to
/// the same worker. By then an old volume is seen under the name of member 1: it was never
/// the cluster's, so the Retry does not remove it.
#[tokio::test]
async fn a_retry_keeps_the_nodes_of_a_cluster_whose_names_could_not_be_checked() {
    let Some(host) = Installation::new("a creation that could not check its names").await else {
        return;
    };
    let answers = Arc::new(AtomicBool::new(false));
    let answering = answers.clone();
    let worker = host
        .worker(move |path| {
            if !path.ends_with("/postgres-orders-1/status") {
                agent_without_containers(path)
            } else if answering.load(Ordering::SeqCst) {
                VOLUME_ONLY
            } else {
                VOLUME_UNKNOWN
            }
        })
        .await;
    let requested = ["monitor", "primary", "replica"].map(|role| placed(role, Some(3)));
    let mut request = creation("orders", "cluster");
    request.members = requested.to_vec();
    let cluster = host.manager.create_service(request).await;
    let cluster = cluster.expect("it is built in the background");
    host.settled(cluster.id).await;
    // It has no members, so nothing takes one for the cluster's.
    assert_eq!(host.members_of(cluster.id).await, []);
    assert_eq!(host.requested(cluster.id).await, asked_for(&requested));

    answers.store(true, Ordering::SeqCst);
    host.manager
        .retry_cluster(cluster.id, &[])
        .await
        .expect("the worker answers again");
    host.settled(cluster.id).await;

    assert_eq!(
        host.built(cluster.id).await,
        [
            ("postgres-orders-monitor".to_string(), Some(3)),
            ("postgres-orders-2".to_string(), Some(3)),
            ("postgres-orders-3".to_string(), Some(3)),
        ]
    );
    assert_eq!(host.requested(cluster.id).await, None);
    let of_member = |path: &String| path.contains("/postgres-orders") && !path.ends_with("/status");
    let asked = worker.asked();
    assert!(!asked.iter().any(of_member), "{asked:?}");
}

/// A cluster that was only asked for has no members. It is not polled on the
/// worker it was meant for, with its credentials or without. It can be stopped and
/// deleted, a start says to retry it, and nobody is asked to remove anything.
#[tokio::test]
async fn a_cluster_that_was_only_asked_for_has_nothing_anywhere() {
    let Some(host) = Installation::new("a cluster without members").await else {
        return;
    };
    let worker = host.worker(agent).await;
    let cluster = host.service("orders", "cluster", "failed").await;
    let requested = ["monitor", "primary"].map(|role| placed(role, Some(3)));
    host.ask_for(&cluster, &requested).await;
    // What a standalone service of the name would have.
    host.container("postgres-orders", "operators-id", "something-else");

    let probed = host.manager.probe_cluster(&cluster).await;
    let reason = format!("{probed:?}");
    assert!(reason.contains("has no monitor member"), "{reason}");
    let report = host.manager.cluster_health(&cluster).await;
    let reason = report.monitor_error.expect("there is no monitor");
    assert!(reason.contains("has no monitor member"), "{reason}");

    let stopped = host.manager.stop_service(cluster.id).await;
    assert_eq!(stopped.expect("nothing to stop").status, "failed");
    let started = host.manager.start_service(cluster.id).await;
    let refused = started
        .map(|service| service.status)
        .expect_err("it has nothing to start");
    assert!(refused.to_string().contains("use Retry"), "{refused}");
    // Neither forgets what was asked for.
    assert_eq!(host.requested(cluster.id).await, asked_for(&requested));

    host.manager
        .delete_service(cluster.id)
        .await
        .expect("there is nothing to remove");
    assert!(host.find(cluster.id).await.is_none());
    assert_eq!(worker.asked(), Vec::<String>::new());
    for name in ["postgres-orders", "operators-id"] {
        assert_eq!(host.changes_to(name), Vec::<String>::new());
    }
    let recorded = orphaned_service_containers::Entity::find()
        .all(host.db())
        .await
        .expect("read the records");
    assert_eq!(recorded, []);
}

/// A Retry with a list clears the rows of the failed attempt and then fails before
/// it has new ones. The next one, without a list, still goes where that list said.
/// While there are rows, they say it, also if what is on the service cannot be
/// read.
#[tokio::test]
async fn a_retry_that_fails_early_keeps_its_list() {
    let Some(host) = Installation::new("a Retry that fails early").await else {
        return;
    };
    let _worker = host
        .worker(|path| {
            if path.ends_with("/postgres-orders-1/status") {
                VOLUME_UNKNOWN
            } else {
                agent_without_containers(path)
            }
        })
        .await;
    let cluster = host.failed_cluster(1).await;
    let requested = [
        placed("monitor", None),
        placed("replica", None),
        placed("primary", Some(3)),
    ];
    host.ask_for(&cluster, &[placed("monitor", Some(3))]).await;
    let claim = |list: Vec<ClusterMemberRequest>| {
        let host = &host;
        async move {
            let lock = host.db().begin().await.expect("a transaction");
            let claimed = host
                .manager
                .claim_cluster_retry(&lock, cluster.id, &list)
                .await;
            lock.commit().await.expect("the claim is stored");
            claimed.map(|(_, members)| asked_for(&members))
        }
    };

    // The rows come first.
    let of_the_rows = [placed("monitor", None), placed("replica", None)];
    let rebuilt = claim(Vec::new()).await.expect("a Retry");
    assert_eq!(rebuilt, asked_for(&of_the_rows));

    let rebuilt = claim(requested.to_vec()).await.expect("a Retry");
    assert_eq!(rebuilt, asked_for(&requested));
    service_members::Entity::delete_many()
        .exec(host.db())
        .await
        .expect("the clean-up clears the rows");
    let rebuilt = claim(Vec::new()).await.expect("a Retry");
    assert_eq!(rebuilt, asked_for(&requested));

    host.store_requested(&cluster, json!({ "monitor": 3 }))
        .await;
    let refused = claim(Vec::new()).await.expect_err("it says nothing");
    assert!(refused.to_string().contains("list of members"), "{refused}");
}

/// A monitor without a port on record was never created, so nothing is asked on
/// its host: whatever listens there is not it.
#[tokio::test]
async fn a_monitor_without_a_port_is_not_dialled() {
    let Some(host) = Installation::new("a monitor without a port").await else {
        return;
    };
    let cluster = host.failed_cluster(1).await;
    service_members::Entity::update_many()
        .col_expr(service_members::Column::Status, Expr::value("running"))
        .exec(host.db())
        .await
        .expect("the members run");

    let probed = format!("{:?}", host.manager.probe_cluster(&cluster).await);
    let report = host.manager.cluster_health(&cluster).await;
    let promoted = host
        .manager
        .promote_cluster_member(cluster.id, host.members_of(cluster.id).await[1].id)
        .await
        .map(|_| ())
        .expect_err("there is no monitor to ask");

    for reason in [
        probed,
        report.monitor_error.expect("no monitor"),
        promoted.to_string(),
    ] {
        assert!(reason.contains("no port is recorded"), "{reason}");
    }

    use crate::externalsvc::postgres_role_reconciler::{
        reconcile_once, ReconcilerError, WriteGuard,
    };
    let manager = &host.manager;
    let reconciled = reconcile_once(
        host.db(),
        &manager.encryption_service,
        &manager.dns_registry,
        &manager.primary_endpoints,
        &WriteGuard::new(Arc::new(manager.as_ref().clone())),
        cluster.id,
        "orders",
    )
    .await;
    assert!(
        matches!(reconciled, Err(ReconcilerError::MonitorNotReady { .. })),
        "{reconciled:?}"
    );
}

/// Another service has the name, or its container's. That is a conflict, also
/// while a container has the monitor's name: it is that service's, and nobody is
/// told to remove it.
#[tokio::test]
async fn a_name_on_record_is_a_conflict_before_docker_is_asked() {
    let Some(host) = Installation::new("creating a cluster twice").await else {
        return;
    };
    host.container("postgres-orders-monitor", "monitor-id", "postgres-cluster");
    let cluster = host.service("orders", "cluster", "running").await;
    let create = || async {
        host.manager
            .create_service(creation("orders", "cluster"))
            .await
            .map(|service| service.status)
            .expect_err("the name is taken")
    };

    let again = create().await;
    assert!(
        matches!(again, ExternalServiceError::ServiceNameConflict { .. }),
        "{again:?}"
    );

    external_services::Entity::delete_by_id(cluster.id)
        .exec(host.db())
        .await
        .expect("no cluster any more");
    host.service("orders-monitor", "standalone", "running")
        .await;
    let beside = create().await;
    assert_taken(&beside, "orders", "orders-monitor");
}

/// What an earlier cluster left under the monitor's name on a worker is Temps' to
/// remove, and the operator is not told to.
#[tokio::test]
async fn a_monitor_name_that_is_still_to_be_cleared_is_not_the_operators_to_clear() {
    let Some(host) = Installation::new("a monitor still to be cleared").await else {
        return;
    };
    let worker = host.worker(agent).await;
    orphaned_service_containers::ActiveModel {
        node_id: Set(3),
        container_name: Set("postgres-orders-monitor".to_string()),
        attempts: Set(0),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(host.db())
    .await
    .expect("record a container");
    let mut request = creation("orders", "cluster");
    request.members = ["monitor", "primary", "replica"]
        .map(|role| placed(role, Some(3)))
        .to_vec();

    let refused = host
        .manager
        .create_service(request)
        .await
        .map(|service| service.status)
        .expect_err("the name is not free yet");

    assert!(
        refused.to_string().contains("happens by itself"),
        "{refused}"
    );
    assert_eq!(worker.asked(), Vec::<String>::new());
}

/// A node that does not exist is the request's fault, whichever one it is, and
/// is found before anybody asks it anything.
#[tokio::test]
async fn a_member_on_a_node_that_does_not_exist_is_refused() {
    let Some(host) = Installation::new("a node that does not exist").await else {
        return;
    };
    let mut request = creation("orders", "cluster");
    let nowhere = ["monitor", "primary", "replica"].map(|role| placed(role, Some(99)));
    request.members = nowhere.to_vec();
    let created = host
        .manager
        .create_service(request)
        .await
        .map(|service| service.status)
        .expect_err("there is no such node");
    let stored = external_services::Entity::find().all(host.db()).await;
    assert_eq!(stored.expect("read the services"), []);

    let cluster = host.failed_cluster(1).await;
    let members = host.members_of(cluster.id).await;
    let retried = host
        .manager
        .retry_cluster(cluster.id, &nowhere)
        .await
        .map(|service| service.status)
        .expect_err("there is no such node");
    host.assert_untouched(&cluster, &members).await;

    for refused in [created, retried] {
        assert!(
            matches!(&refused, ExternalServiceError::ParameterValidationFailed { reason, .. }
                if reason.contains("99")),
            "{refused:?}"
        );
    }

    external_services::Entity::update_many()
        .col_expr(external_services::Column::Status, Expr::value("running"))
        .exec(host.db())
        .await
        .expect("the cluster runs");
    let added = host
        .manager
        .add_cluster_member(cluster.id, "replica", Some(99))
        .await
        .map(|member| member.container_name)
        .expect_err("there is no such node");
    assert!(
        matches!(
            added,
            ExternalServiceError::NodeNotFound { node_id: 99, .. }
        ),
        "{added:?}"
    );
}

/// A volume on worker 3 keeps number 1 from a member there, and not from one on
/// this server.
#[tokio::test]
async fn a_name_in_use_on_one_machine_is_free_on_another() {
    let Some(host) = Installation::new("a name in use elsewhere").await else {
        return;
    };
    let _worker = host
        .worker(|path| {
            if path.ends_with("/postgres-orders-1/status") {
                VOLUME_ONLY
            } else {
                NOT_FOUND
            }
        })
        .await;
    let cluster = host.service("orders", "cluster", "creating").await;

    let (ordinals, taken) = host
        .manager
        .free_cluster_ordinals(
            cluster.id,
            "orders",
            &[
                placed("monitor", None),
                placed("primary", Some(3)),
                placed("replica", None),
            ],
            &[],
        )
        .await
        .expect("there are free names");

    assert_eq!(ordinals, [0, 2, 1]);
    assert_eq!(taken, HashSet::from([(SHARED.to_string(), Some(3))]));
}

const VOLUME_ABSENT: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"container_name":"x","container_id":null,"running":false,"health":null,"data_volume":"absent"},"error":null}"#,
);

/// Worker 3 may run on this very server, and its agent is too old to say whether a
/// volume is left. The one this server has under number 1 keeps the number from
/// both, whichever member is listed first. It does not once the agent says that
/// the worker has none, nor where this server has a container of the name, which
/// the worker would then have reported.
#[tokio::test]
async fn a_volume_here_may_be_the_one_of_a_worker_that_does_not_say() {
    let here_first = [
        placed("monitor", None),
        placed("replica", None),
        placed("primary", Some(3)),
    ];
    let worker_first = [
        placed("monitor", None),
        placed("primary", Some(3)),
        placed("replica", None),
    ];
    for (members, agent_says, container_here, expected) in [
        (&here_first, NOT_FOUND, false, [0, 2, 3]),
        (&worker_first, NOT_FOUND, false, [0, 2, 3]),
        (&here_first, VOLUME_ABSENT, false, [0, 2, 1]),
        (&here_first, NOT_FOUND, true, [0, 2, 1]),
    ] {
        let Some(host) = Installation::new("a volume a worker may share").await else {
            return;
        };
        if container_here {
            host.container(SHARED, "operators-id", "something-else");
        } else {
            host.volume(SHARED);
        }
        let _worker = host.worker(move |_| agent_says).await;
        let cluster = host.service("orders", "cluster", "creating").await;

        let (ordinals, _) = host
            .manager
            .free_cluster_ordinals(cluster.id, "orders", members, &[])
            .await
            .expect("there are free names");

        assert_eq!(
            ordinals, expected,
            "{members:?}, {agent_says:?}, a container here: {container_here}"
        );
    }
}

/// The same for a replica that is added, and for a monitor, which has no other
/// name: the refusal says what would settle it.
#[tokio::test]
async fn a_worker_that_may_be_this_server_gets_no_member_on_a_volume_here() {
    let Some(host) = Installation::new("adding beside a volume a worker may share").await else {
        return;
    };
    host.volume(SHARED);
    host.volume("postgres-orders-monitor");
    let _worker = host.worker(|_| NOT_FOUND).await;
    let mut request = creation("orders", "cluster");
    request.members = ["monitor", "primary"]
        .map(|role| placed(role, Some(3)))
        .to_vec();

    let refused = host
        .manager
        .create_service(request)
        .await
        .map(|service| service.status)
        .expect_err("the monitor may start on old data");
    let refused = refused.to_string();
    for part in ["postgres-orders-monitor_data", "update that agent"] {
        assert!(refused.contains(part), "{refused}");
    }

    let cluster = host.service("orders", "cluster", "running").await;
    let ordinal = host
        .manager
        .next_member_ordinal(cluster.id, "orders", Some(3), &[])
        .await
        .expect("an ordinal");
    assert_eq!(ordinal, 2);
}

/// Docker on this server does not answer about the volume, and the worker's agent
/// cannot say: the name is not taken for free.
#[tokio::test]
async fn a_volume_neither_the_worker_nor_this_server_can_tell_stops_a_new_member() {
    let Some(host) = Installation::new("a volume nobody can tell").await else {
        return;
    };
    host.docker.respond(
        Method::GET,
        "/volumes/postgres-orders-1_data",
        500,
        json!({ "message": "the daemon is busy" }),
    );
    let _worker = host.worker(|_| NOT_FOUND).await;
    let cluster = host.service("orders", "cluster", "running").await;

    let refused = host
        .manager
        .next_member_ordinal(cluster.id, "orders", Some(3), &[])
        .await
        .expect_err("a volume may be left")
        .to_string();

    assert!(refused.contains("the daemon is busy"), "{refused}");
    assert!(refused.contains("update that agent"), "{refused}");
}

/// A Retry moves the cluster from this server to such a worker. What its failed
/// attempt left here goes first, so it does not keep the names from it.
#[tokio::test]
async fn a_retry_that_moves_to_a_worker_clears_its_own_volumes_here() {
    let Some(host) = Installation::new("a Retry that moves to a worker").await else {
        return;
    };
    for name in ["postgres-orders-monitor", SHARED] {
        host.volume(name);
        host.docker.respond(
            Method::DELETE,
            &format!("/volumes/{name}_data"),
            204,
            serde_json::Value::Null,
        );
    }
    let _worker = host.worker(agent_without_containers).await;
    let cluster = host.failed_cluster(1).await;

    let moved = ["monitor", "primary"].map(|role| placed(role, Some(3)));
    host.manager
        .retry_cluster(cluster.id, &moved)
        .await
        .expect("the names are its own");
    host.settled(cluster.id).await;

    assert_eq!(
        host.built(cluster.id).await,
        ["postgres-orders-monitor", SHARED].map(|name| (name.to_string(), Some(3)))
    );
}

/// Lets a worker's answer go on when it is dropped, also by a test that fails: the
/// runtime waits for the thread the answer blocks.
struct GoOn(Arc<AtomicBool>);

impl Drop for GoOn {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// While a cluster is created, a Retry is refused, and what the creation was asked
/// for stays: the creation would clear the list of the Retry with its own. Once it
/// has failed, the Retry gets the cluster.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_waits_for_the_creation_to_end() {
    let Some(host) = Installation::new("a Retry during the creation").await else {
        return;
    };
    let building = Arc::new(AtomicBool::new(false));
    let go_on = GoOn(Arc::new(AtomicBool::new(false)));
    let (is_building, may_go_on) = (building.clone(), go_on.0.clone());
    let _worker = host
        .worker(move |path| {
            if path.ends_with("/postgres-orders-1/status") {
                is_building.store(true, Ordering::SeqCst);
                tokio::task::block_in_place(|| {
                    while !may_go_on.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
            }
            agent_without_containers(path)
        })
        .await;
    let requested = ["monitor", "primary"].map(|role| placed(role, Some(3)));
    let mut request = creation("orders", "cluster");
    request.members = requested.to_vec();
    let cluster = host.manager.create_service(request).await;
    let cluster = cluster.expect("it is built in the background");
    let wait_for = |done: Box<dyn Fn() -> bool>| async move {
        for _ in 0..1000 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the creation did not get there");
    };
    wait_for(Box::new(move || building.load(Ordering::SeqCst))).await;

    let elsewhere = ["monitor", "primary"].map(|role| placed(role, None));
    let retried = host.manager.retry_cluster(cluster.id, &elsewhere).await;
    let kept = host.requested(cluster.id).await;
    drop(go_on);
    let refused = retried
        .map(|service| service.status)
        .expect_err("the creation still runs")
        .to_string();
    assert!(refused.contains("still being created"), "{refused}");
    assert_eq!(kept, asked_for(&requested));

    host.settled(cluster.id).await;
    let on = |node_id| ["postgres-orders-monitor", SHARED].map(|name| (name.to_string(), node_id));
    assert_eq!(host.built(cluster.id).await, on(Some(3)));
    // It is `failed` a moment before the creation has ended.
    let work = host.manager.cluster_work.clone();
    wait_for(Box::new(move || work.build_of(cluster.id).is_none())).await;
    host.manager
        .retry_cluster(cluster.id, &elsewhere)
        .await
        .expect("nothing builds it any more");
    host.settled(cluster.id).await;
    assert_eq!(host.built(cluster.id).await, on(None));
}

/// The server stopped in the middle of a creation. The next process finds the
/// cluster `creating`, and nothing there builds it: it can be retried, with the
/// members it was asked for.
#[tokio::test]
async fn a_creation_that_a_restart_cut_off_can_be_retried() {
    let Some(host) = Installation::new("a creation cut off by a restart").await else {
        return;
    };
    let cluster = host.service("orders", "cluster", "creating").await;
    let requested = [
        placed("monitor", None),
        placed("replica", None),
        placed("primary", None),
        placed("replica", None),
    ];
    host.ask_for(&cluster, &requested).await;
    let _creation = ClusterRetryClaim::for_creation(&host.manager.cluster_work, cluster.id)
        .expect("nothing else builds it");
    let refused = host.manager.retry_cluster(cluster.id, &[]).await;
    refused
        .map(|service| service.status)
        .expect_err("the creation still runs");

    let restarted = ExternalServiceManager::new_with_handle(
        host.manager.db.clone(),
        host.manager.encryption_service.clone(),
        host.manager.docker.clone(),
        true,
        host.manager.dns_registry.clone(),
    );
    restarted
        .fail_interrupted_creations()
        .await
        .expect("the start-up sweep");
    restarted
        .retry_cluster(cluster.id, &[])
        .await
        .expect("no creation runs in this process");
    host.settled(cluster.id).await;

    assert_eq!(
        host.built(cluster.id).await,
        ["monitor", "1", "2", "3"].map(|member| (format!("postgres-orders-{member}"), None))
    );
}

/// No member is the primary, and the monitor is listed second. It is created
/// first all the same: the others register with it.
#[tokio::test]
async fn the_monitor_is_created_first_wherever_it_is_listed() {
    let Some(host) = Installation::new("creating the monitor first").await else {
        return;
    };
    let cluster = host.service("orders", "cluster", "creating").await;

    let listed = ["replica", "monitor", "replica"].map(|role| placed(role, None));
    host.initialize(&cluster, &listed).await;

    let first = host.docker.creates().into_iter().next();
    assert_eq!(
        first.expect("a create").name.as_deref(),
        Some("postgres-orders-monitor")
    );
}

/// A control plane that runs nothing itself does not ask its Docker about a
/// name: the creation is refused for that reason, not for what Docker says.
#[tokio::test]
async fn a_control_plane_without_workloads_does_not_look_the_name_up() {
    let Some(host) = Installation::new("a control plane without workloads").await else {
        return;
    };
    let manager = ExternalServiceManager::new_with_handle(
        host.manager.db.clone(),
        host.manager.encryption_service.clone(),
        host.manager.docker.clone(),
        false,
        host.manager.dns_registry.clone(),
    );
    host.docker.respond(
        Method::GET,
        "/containers/postgres-orders",
        500,
        json!({ "message": "the daemon is busy" }),
    );
    let cluster = host.service("orders", "cluster", "creating").await;

    let refused = manager
        .initialize_cluster(
            cluster.id,
            &[placed("monitor", None), placed("primary", None)],
        )
        .await
        .expect_err("nothing may run here");

    assert!(
        matches!(refused, ExternalServiceError::LocalWorkloadsDisabled { .. }),
        "{refused}"
    );
}

fn agent_without_containers(path: &str) -> (&'static str, &'static str) {
    if path.ends_with("/status") {
        NOT_FOUND
    } else {
        agent(path)
    }
}
