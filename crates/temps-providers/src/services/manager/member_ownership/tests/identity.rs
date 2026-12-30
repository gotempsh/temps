// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Docker's ID says whose a container is. Labels count for a member that never
//! had one recorded, and a container that may be either's is left with a reason.

use super::*;

const REPLACEMENT: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"container_name":"x","container_id":"replacement-id","running":true,"health":null},"error":null}"#,
);
const NO_ANSWER: (&str, &str) = (
    "500 Internal Server Error",
    r#"{"success":false,"data":null,"error":"the daemon is restarting"}"#,
);

/// Somebody renamed the container of member 1 and made another one with its
/// name and labels. Neither is removed while the first is still there, and the
/// cluster keeps the row that knows its ID. Once it is gone the cluster can go,
/// and the replacement stays.
#[tokio::test]
async fn a_replacement_with_the_labels_is_not_the_members_container() {
    let Some(host) = Installation::new("a renamed container").await else {
        return;
    };
    host.service("orders-1", "standalone", "running").await;
    host.container(SHARED, "replacement-id", "postgres-cluster");
    host.container("postgres-orders-monitor", "monitor-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;
    host.know_container(SHARED, "recorded-id").await;
    host.docker.respond(
        Method::GET,
        "/containers/recorded-id/json",
        200,
        json!({ "Id": "recorded-id", "Name": format!("/{SHARED}-old") }),
    );
    host.docker.respond(
        Method::DELETE,
        "/containers/recorded-id",
        204,
        serde_json::Value::Null,
    );
    let members = host.members_of(cluster.id).await;

    let refused = host.manager.delete_service(cluster.id).await;

    assert_eq!(host.changes_to("recorded-id"), Vec::<String>::new());
    assert_eq!(host.changes_to("replacement-id"), Vec::<String>::new());
    let refused = refused.expect_err("its container has another name now");
    assert!(refused.to_string().contains("renamed"), "{refused}");
    host.assert_untouched(&cluster, &members).await;

    host.docker.respond(
        Method::GET,
        "/containers/recorded-id/json",
        404,
        json!({ "message": "no such container" }),
    );
    let deletion = host
        .manager
        .delete_service(cluster.id)
        .await
        .expect("the member's container is gone");
    assert_eq!(host.changes_to("replacement-id"), Vec::<String>::new());
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert_eq!(deletion.kept_volumes.len(), 1);
}

/// The same on a worker, whose agent finds a container by its ID too.
#[tokio::test]
async fn a_renamed_container_on_a_worker_is_not_forgotten() {
    for (by_id, deleted) in [(REMOTE_CONTAINER, false), (NOT_FOUND, true)] {
        let Some(host) = Installation::new("a renamed container on a worker").await else {
            return;
        };
        let worker = host
            .worker(move |path| match path {
                "/agent/services/postgres-orders-1/status" => REPLACEMENT,
                "/agent/services/standalone-id/status" => by_id,
                path => agent(path),
            })
            .await;
        let standalone = host.service("orders-1", "standalone", "running").await;
        let cluster = host.failed_cluster(1).await;
        host.place(&standalone, 3).await;
        host.place(&cluster, 3).await;
        host.know_container(SHARED, "standalone-id").await;

        let result = host.manager.delete_service(cluster.id).await;

        assert_eq!(result.is_ok(), deleted, "{:?}", result.err());
        assert_eq!(host.find(cluster.id).await.is_none(), deleted);
        assert_eq!(host.members_of(cluster.id).await.is_empty(), deleted);
        let of_member = |path: &String| path.contains(SHARED) && !path.ends_with("/status");
        assert!(
            !worker.asked().iter().any(of_member),
            "{:?}",
            worker.asked()
        );
    }
}

/// The container of a member that is known to be gone does not come back by its
/// labels.
#[tokio::test]
async fn a_member_whose_container_is_gone_claims_none_by_its_labels() {
    let Some(host) = Installation::new("a container after one that is gone").await else {
        return;
    };
    host.service("orders-1", "standalone", "running").await;
    host.container(SHARED, "replacement-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;
    host.know_container(SHARED, GONE_CONTAINER_ID).await;
    let member = host.members_of(cluster.id).await.pop().expect("member 1");

    let removed = host
        .manager
        .remove_member_container(&member, &DroppedFromMonitor::FOR_TESTS)
        .await;

    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert_eq!(host.changes_to("replacement-id"), Vec::<String>::new());
    assert!(
        matches!(removed, MemberContainer::VolumeLeft(_)),
        "{removed:?}"
    );

    host.manager
        .delete_service(cluster.id)
        .await
        .expect("the cluster is deleted");
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    assert_eq!(host.changes_to("replacement-id"), Vec::<String>::new());
}

/// A container that only its labels tell is removed by the ID it was looked at
/// with: another may take the name meanwhile.
#[tokio::test]
async fn a_container_known_by_its_labels_is_removed_by_its_id() {
    let Some(host) = Installation::new("a container without a recorded ID").await else {
        return;
    };
    host.service("orders-1", "standalone", "failed").await;
    host.container(SHARED, "lost-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;

    host.manager
        .delete_service(cluster.id)
        .await
        .expect("the cluster is deleted");

    assert!(host
        .changes_to("lost-id")
        .contains(&"DELETE /containers/lost-id".to_string()));
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
}

/// Worker 3 runs the service `orders-1` under its bare name, as older versions
/// did, and a container of member 1 whose create answer was lost. The worker
/// reports no labels, so the container may be either's: the cluster is neither
/// deleted nor rebuilt, and keeps the row. A service that never got a container,
/// as `status` says, is no owner either.
#[tokio::test]
async fn a_container_that_may_be_the_members_is_never_forgotten() {
    for (bare_name, status) in [(REPLACEMENT, "running"), (NOT_FOUND, "failed")] {
        let Some(host) = Installation::new("a container that may be either's").await else {
            return;
        };
        let worker = host
            .worker(move |path| match path {
                "/agent/services/orders-1/status" => bare_name,
                path => agent(path),
            })
            .await;
        let standalone = host.service("orders-1", "standalone", status).await;
        let cluster = host.failed_cluster(1).await;
        host.place(&standalone, 3).await;
        host.place(&cluster, 3).await;
        let members = host.members_of(cluster.id).await;

        let deleted = host.manager.delete_service(cluster.id).await;
        let rows = host.members_of(cluster.id).await;
        assert_eq!(rows, members, "{status}: the deletion forgot it");
        let refused = deleted.expect_err("nobody can tell whose it is");
        assert!(refused.to_string().contains(SHARED), "{refused}");
        assert!(!refused.to_string().contains("'orders-1'"), "{refused}");

        let retried = host.manager.retry_cluster(cluster.id, &[]).await;
        let retried = retried.map(|service| service.status);
        assert_eq!(host.members_of(cluster.id).await, members);
        retried.expect_err("the rebuild would forget it");
        let asked = worker.asked();
        assert!(
            asked.iter().all(|path| path.ends_with("/status")),
            "{asked:?}"
        );

        // Once its name is recorded, the container is the service's.
        host.record_container(&standalone, SHARED).await;
        host.manager
            .delete_service(cluster.id)
            .await
            .expect("the member has no container");
        let of_member = |path: &String| path.contains(SHARED) && !path.ends_with("/status");
        assert!(
            !worker.asked().iter().any(of_member),
            "{:?}",
            worker.asked()
        );
    }
}

/// A Retry takes the cluster away from worker 3, which does not answer. Another
/// service has the name on worker 4, another machine: that is no reason to ask
/// worker 3 first. What is left on it is recorded.
#[tokio::test]
async fn a_holder_on_another_worker_does_not_keep_a_cluster_on_an_offline_one() {
    let Some(host) = Installation::new("leaving an offline worker").await else {
        return;
    };
    let worker = host.worker(|_| NO_ANSWER).await;
    let mut other = nodes::ActiveModel::from(test_support::nodes_test_model(4)).reset_all();
    other.name = Set("worker-4".to_string());
    nodes::Entity::insert(other)
        .exec(host.db())
        .await
        .expect("insert worker 4");
    let standalone = host.service("orders-1", "standalone", "running").await;
    host.place(&standalone, 4).await;
    let cluster = host.failed_cluster(1).await;
    host.place(&cluster, 3).await;

    host.manager
        .retry_cluster(
            cluster.id,
            &[placed("monitor", None), placed("primary", None)],
        )
        .await
        .expect("the clean-up of worker 3 waits");
    host.settled(cluster.id).await;

    let recorded: Vec<(i32, String)> = orphaned_service_containers::Entity::find()
        .order_by_asc(orphaned_service_containers::Column::ContainerName)
        .all(host.db())
        .await
        .expect("read the records")
        .into_iter()
        .map(|record| (record.node_id, record.container_name))
        .collect();
    assert_eq!(
        recorded,
        [
            (3, SHARED.to_string()),
            (3, "postgres-orders-monitor".to_string()),
        ]
    );
    let asked = worker.asked();
    assert!(
        !asked.iter().any(|path| path.ends_with("/status")),
        "{asked:?}"
    );
}

/// The container is looked at, renamed, and another one takes its name before it
/// is removed: both stay, and the member is not taken for removed.
#[tokio::test]
async fn a_container_renamed_since_it_was_looked_at_stays() {
    let Some(host) = Installation::new("a container renamed meanwhile").await else {
        return;
    };
    host.container(SHARED, "replacement-id", "postgres");
    host.docker.respond(
        Method::GET,
        "/containers/member-id/json",
        200,
        json!({ "Id": "member-id", "Name": format!("/{SHARED}-old") }),
    );
    let cluster = host.failed_cluster(1).await;
    let member = host.members_of(cluster.id).await.pop().expect("member 1");
    let remains = MemberRemains::ContainerOnly {
        container_id: "member-id".to_string(),
    };

    host.manager
        .remove_remains(&member, &remains)
        .await
        .expect_err("it has another name now");

    assert_eq!(host.changes_to("member-id"), Vec::<String>::new());
    assert_eq!(host.changes_to("replacement-id"), Vec::<String>::new());
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
}

/// Worker 3 runs on this very server, so the labels its agent does not report
/// can be read here: they say whose the container is.
#[tokio::test]
async fn a_worker_on_this_server_has_its_labels_read_here() {
    let Some(host) = Installation::new("a worker on this server").await else {
        return;
    };
    let worker = host.worker(agent).await;
    host.service("orders-1", "standalone", "failed").await;
    host.container(SHARED, "standalone-id", "postgres");
    let cluster = host.failed_cluster(1).await;
    host.place(&cluster, 3).await;
    let member = host.members_of(cluster.id).await.pop().expect("member 1");

    let remains = host.manager.member_remains((&member).into()).await;
    assert!(
        matches!(remains, Ok(MemberRemains::NotTheMembers(_))),
        "{remains:?}"
    );

    // The member's own, but its volume may not be, and a worker removes both.
    host.container(SHARED, "standalone-id", "postgres-cluster");
    let refused = host
        .manager
        .member_remains((&member).into())
        .await
        .expect_err("the volume may be another service's");
    assert!(refused.to_string().contains("by hand"), "{refused}");
    assert!(worker.asked().iter().all(|path| path.ends_with("/status")));
}

/// A service that never got its container is deleted. The one under its name was
/// created for a cluster member, though it is not the one on that member's record,
/// so it is not the service's: it stays, with its data. The worker runs on this
/// very server, which has the labels its agent does not report.
#[tokio::test]
async fn deleting_a_service_leaves_a_container_with_a_members_labels() {
    for node_id in [None, Some(3)] {
        let Some(host) = Installation::new("deleting a service beside a replacement").await else {
            return;
        };
        let worker = host.worker(agent).await;
        let standalone = host.service("orders-1", "standalone", "failed").await;
        if let Some(node_id) = node_id {
            host.place(&standalone, node_id).await;
        }
        host.failed_cluster(1).await;
        host.know_container(SHARED, "lost-id").await;
        host.container(SHARED, "standalone-id", "postgres-cluster");

        host.manager
            .delete_service(standalone.id)
            .await
            .expect("the service is deleted");

        assert!(host.find(standalone.id).await.is_none());
        assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
        let of_member = |path: &String| path.contains(SHARED) && !path.ends_with("/status");
        assert!(
            !worker.asked().iter().any(of_member),
            "{node_id:?}: {:?}",
            worker.asked()
        );
    }
}

/// Nothing else has the name, and the container under it carries the labels of a
/// member whose create answer was lost. Another one takes the name between the
/// look and the removal: it and its data stay, and the member is not taken for
/// removed.
#[tokio::test]
async fn a_container_that_replaces_an_unrecorded_one_stays() {
    let Some(host) = Installation::new("an unrecorded container that is replaced").await else {
        return;
    };
    host.container(SHARED, "lost-id", "postgres-cluster");
    let cluster = host.failed_cluster(1).await;
    let mut member = host.members_of(cluster.id).await.pop().expect("member 1");
    let remains = host
        .manager
        .member_remains((&member).into())
        .await
        .expect("it is the member's");

    host.container(SHARED, "replacement-id", "postgres-cluster");
    let removed = host.manager.remove_remains(&member, &remains).await;

    assert!(
        matches!(removed, Err(MemberStepError::Replaced { .. })),
        "{removed:?}"
    );
    assert_eq!(host.changes_to("replacement-id"), Vec::<String>::new());
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());

    // A deletion and a Retry go by the same ID. A recorded one is never replaced.
    assert!(remains.is_all_of(&mut member));
    assert_eq!(member.container_id.as_deref(), Some("lost-id"));
    let mut remains = host.manager.member_remains((&member).into()).await;
    let recorded = remains.as_mut().expect("nobody else has the name");
    assert!(recorded.is_all_of(&mut member));
    assert_eq!(member.container_id.as_deref(), Some("lost-id"));
}

/// Somebody replaced the container of member 1 by hand, and no other service has
/// the name. An in-place restore would take the replacement down by its name: it
/// is refused with the cluster whole. The recorded one is torn down.
#[tokio::test]
async fn a_restore_leaves_a_container_that_replaced_a_members() {
    let Some(host) = Installation::new("restoring over a replacement").await else {
        return;
    };
    host.container(SHARED, "replacement-id", "postgres-cluster");
    let cluster = host.service("orders", "cluster", "running").await;
    host.member(&cluster, 0, "monitor", "postgres-orders-monitor")
        .await;
    host.member(&cluster, 1, "replica", SHARED).await;
    host.know_container(SHARED, "member-id").await;
    let members = host.members_of(cluster.id).await;

    let refused = host
        .restore_in_place(&cluster)
        .await
        .expect_err("it is not the member's");
    assert!(
        matches!(
            &refused,
            ExternalServiceError::ClusterRestoreFailed { outcome, reason, .. }
                if outcome == OUTCOME_UNTOUCHED && reason.contains("not the one that was created")
        ),
        "{refused:?}"
    );
    host.assert_untouched(&cluster, &members).await;

    // Replaced only after that was checked.
    let remains = host.manager.remains_by_member(cluster.id, &members).await;
    host.manager
        .tear_down_cluster_for_restore(
            &cluster,
            &host.docker.docker(),
            &members,
            &remains.expect("whose the containers are"),
        )
        .await
        .expect_err("the name is not the member's any more");
    assert_eq!(host.changes_to("replacement-id"), Vec::<String>::new());
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
}

/// Member 1 had no container and no recorded ID when the restore looked, and one
/// with another volume took the name before the teardown. It stays, with both
/// volumes, and the restore says why it stopped. Of a member that has its
/// container, only the volume of its own name goes.
#[tokio::test]
async fn a_restore_leaves_a_container_that_took_an_absent_members_name() {
    const MONITOR: &str = "postgres-orders-monitor";
    let Some(host) = Installation::new("restoring under a name that is taken").await else {
        return;
    };
    let with_more = |name: &str, id: &str| {
        host.container(name, id, "postgres-cluster");
        let path = format!("/containers/{name}/json");
        let volumes = [format!("{name}_data"), format!("{name}-reports")];
        let mounts = volumes.map(|volume| json!({ "Type": "volume", "Name": volume }));
        let labels = json!({
            "sh.temps.managed": "true",
            "sh.temps.service.type": "postgres-cluster",
            "sh.temps.service.name": name,
        });
        let container = json!({
            "Id": id, "Name": format!("/{name}"), "Mounts": mounts, "Config": { "Labels": labels },
        });
        let gone = format!("/containers/{id}");
        host.docker
            .respond_until_deleted(&path, container, &[&gone]);
    };
    with_more(MONITOR, "monitor-id");
    let cluster = host.failed_cluster(1).await;
    let members = host.members_of(cluster.id).await;
    let remains = host.manager.remains_by_member(cluster.id, &members).await;
    let remains = remains.expect("whose the containers are");

    with_more(SHARED, "late-id");
    let stopped = host
        .manager
        .tear_down_cluster_for_restore(&cluster, &host.docker.docker(), &members, &remains)
        .await
        .expect_err("the name is another container's");

    assert!(stopped.to_string().contains("late-id"), "{stopped}");
    assert_eq!(host.changes_to("late-id"), Vec::<String>::new());
    assert_eq!(host.changes_to(SHARED), Vec::<String>::new());
    host.assert_removed(MONITOR, "monitor-id");
    assert_eq!(host.changes_to("-reports"), Vec::<String>::new());
}
