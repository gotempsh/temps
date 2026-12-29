// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a cluster that is built, or built again, may put its members on: a name
//! that nothing on the member's machine has, neither a container nor a volume.

use super::super::super::cluster_restore::restore_seed_index;
use super::super::super::cluster_superuser::SuperuserGate;
use super::*;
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
/// that were asked for are kept, so a Retry without a list goes to the same
/// worker. By then an old volume is seen under the name of member 1: it was never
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
    let cluster = host.service("orders", "cluster", "creating").await;
    let requested = ["monitor", "primary"].map(|role| placed(role, Some(3)));
    host.initialize(&cluster, &requested).await;
    let kept: Vec<_> = host
        .members_of(cluster.id)
        .await
        .into_iter()
        .map(|member| (member.role, member.node_id))
        .collect();
    let roles = ["monitor", "replica"].map(str::to_string);
    assert_eq!(
        kept,
        roles.into_iter().zip([Some(3); 2]).collect::<Vec<_>>()
    );

    answers.store(true, Ordering::SeqCst);
    external_services::Entity::update_many()
        .col_expr(external_services::Column::Status, Expr::value("failed"))
        .filter(external_services::Column::Id.eq(cluster.id))
        .exec(host.db())
        .await
        .expect("the creation has failed");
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
        ]
    );
    let of_member = |path: &String| path.contains("/postgres-orders") && !path.ends_with("/status");
    let asked = worker.asked();
    assert!(!asked.iter().any(of_member), "{asked:?}");
}

/// Nothing was created for a member that was only asked for: what has its
/// placeholder name is not its. It stays, and no worker is asked about it, when
/// the member or the cluster is deleted and when its node is lost.
#[tokio::test]
async fn a_member_that_was_only_asked_for_owns_nothing() {
    const PLACEHOLDER: &str = "postgres-orders-1-not-created";
    for (node_id, lost) in [(None, false), (Some(3), false), (Some(3), true)] {
        let Some(host) = Installation::new("a member that was only asked for").await else {
            return;
        };
        let worker = host.worker(agent).await;
        host.volume(PLACEHOLDER);
        let cluster = host.service("orders", "cluster", "failed").await;
        let requested = [
            placed("monitor", None),
            placed("primary", node_id),
            placed("replica", None),
            placed("replica", None),
        ];
        host.manager
            .record_requested_members(cluster.id, "orders", &requested)
            .await;
        if lost {
            nodes::Entity::update_many()
                .col_expr(nodes::Column::Status, Expr::value("offline"))
                .exec(host.db())
                .await
                .expect("the worker is lost");
        }
        let members = host.members_of(cluster.id).await;
        assert_eq!(members[1].container_name, PLACEHOLDER);
        let not_its = host.manager.not_the_members_container((&members[1]).into());
        assert!(not_its.await.expect("known without asking").is_some());

        let removed = host
            .manager
            .remove_cluster_member(cluster.id, members[1].id)
            .await;
        // Only one on a lost node goes without a monitor that can be asked.
        match (lost, removed) {
            (true, Ok(removal)) => {
                assert!(removal.orphaned_container.is_none(), "{removal:?}");
                assert!(removal.kept_volume.is_none(), "{removal:?}");
            }
            (false, Err(ExternalServiceError::ClusterMemberRemovalNeedsMonitor { .. })) => {}
            (_, removed) => panic!("{node_id:?}, lost {lost}: {removed:?}"),
        }
        host.manager
            .delete_service(cluster.id)
            .await
            .expect("there is nothing to remove");

        assert_eq!(host.changes_to(PLACEHOLDER), Vec::<String>::new());
        assert_eq!(worker.asked(), Vec::<String>::new(), "{node_id:?}");
        let recorded = orphaned_service_containers::Entity::find()
            .all(host.db())
            .await
            .expect("read the records");
        assert_eq!(recorded, [], "{node_id:?}");
    }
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
