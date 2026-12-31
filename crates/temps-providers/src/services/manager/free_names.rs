// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a name is free on the machine a new cluster member goes to.
//!
//! Temps' own records do not know everything that has one. An operator's
//! container may, and so may a data volume that a clean-up had to leave because
//! it could have been another service's. A new member would fail on the first,
//! every time, and start on the old data in the second: Docker mounts a volume
//! that exists as it is. So a name is free only if Docker has neither.
//!
//! A data member takes another number instead ([`ExternalServiceManager::free_cluster_ordinals`]).
//! The monitor has one name, and is refused.
//!
//! A worker's agent says whether a container has the name. Only one that reports
//! [`data_volume`] also says whether a volume is there without a container. An
//! older one may run on this very server and share its Docker, so a volume that
//! this server has under the name counts as the worker's too. Otherwise the name
//! counts as free, as it always did. One whose Docker does not answer is not older:
//! nothing is built then.
//!
//! [`data_volume`]: crate::remote_service_client::RemoteServiceStatus::data_volume

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::future::Future;

use temps_service_protocol::LeftDataVolume;
use tracing::warn;

use super::cluster_members::{
    left_by_a_gone_cluster, monitor_still_reserved, within, MEMBER_CONTAINER_REMOVAL_TIMEOUT,
};
use super::member_ownership::{machine, planned_containers, planned_monitors, PlannedContainer};
use crate::remote_service_client::RemoteServiceClient;
use crate::services::{
    is_role_monitor, ClusterMemberRequest, ExternalServiceError, ExternalServiceManager,
};

/// The clients of the workers that one plan asks about names.
pub(super) type WorkerClients = HashMap<i32, RemoteServiceClient>;

/// What has a name that a new member would take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InTheWay {
    Container,
    Volume,
    /// A volume on this server, where the worker may be too: its agent does not
    /// say whether it has one.
    VolumeOnThisServer,
}

impl InTheWay {
    /// What it is, for the name `name`, and what to do about it.
    pub(super) fn describe(self, name: &str, node_id: Option<i32>) -> String {
        let machine = machine(node_id);
        match self {
            Self::Container => format!(
                "a container '{name}' that is not the cluster's is already on {machine}; rename \
                 or remove it there"
            ),
            Self::Volume => format!(
                "the data volume '{name}_data' is still on {machine}, and a new member would \
                 start on the old data in it; remove it there once that data is not needed"
            ),
            Self::VolumeOnThisServer => format!(
                "the data volume '{name}_data' is still on this server, and the agent on {machine} \
                 is too old to say whether it has the same one, which a new member would start on; \
                 update that agent or remove the volume once its data is not needed"
            ),
        }
    }
}

/// The error for a monitor `name` of cluster `cluster` on `node_id`, where
/// `what` has its name.
fn monitor_refused(
    service_id: i32,
    cluster: &str,
    what: InTheWay,
    name: &str,
    node_id: Option<i32>,
) -> ExternalServiceError {
    ExternalServiceError::ParameterValidationFailed {
        service_id,
        reason: format!(
            "the monitor of cluster '{cluster}' cannot be created: {}, place the monitor on \
             another node, or give the cluster another name",
            what.describe(name, node_id)
        ),
    }
}

/// What this server's Docker says to the look-up `asked`, or `None` if there is no
/// such object. `Err` says why that is not known, also when it does not answer in
/// the time a worker has.
pub(super) async fn looked_up<T>(
    asked: impl Future<Output = Result<T, bollard::errors::Error>>,
) -> Result<Option<T>, String> {
    match tokio::time::timeout(MEMBER_CONTAINER_REMOVAL_TIMEOUT, asked).await {
        Ok(Ok(found)) => Ok(Some(found)),
        Ok(Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        })) => Ok(None),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err(format!(
            "Docker did not answer within {}s",
            MEMBER_CONTAINER_REMOVAL_TIMEOUT.as_secs()
        )),
    }
}

impl ExternalServiceManager {
    /// What has the container name `name`, or its data volume's, on worker
    /// `node_id`, or on this server. `workers` keeps the client of each worker
    /// between the names of one plan.
    pub(super) async fn in_the_way(
        &self,
        node_id: Option<i32>,
        name: &str,
        workers: &mut WorkerClients,
    ) -> Result<Option<InTheWay>, ExternalServiceError> {
        let unread = |reason: String| ExternalServiceError::InternalError {
            reason: format!(
                "cannot tell whether the container name '{name}' is free on {}: {reason}",
                machine(node_id)
            ),
        };
        if let Some(node_id) = node_id {
            let status = within(
                MEMBER_CONTAINER_REMOVAL_TIMEOUT,
                "looking up the name on the worker",
                async {
                    let client = match workers.entry(node_id) {
                        Entry::Occupied(known) => known.into_mut(),
                        Entry::Vacant(new) => new.insert(self.get_remote_client(node_id).await?),
                    };
                    Ok(client.service_status(name).await?)
                },
            )
            .await
            .map_err(|error| unread(error.to_string()))?;
            if status.running || status.container_id.is_some() {
                return Ok(Some(InTheWay::Container));
            }
            return match status.data_volume {
                Some(LeftDataVolume::Present) => Ok(Some(InTheWay::Volume)),
                Some(LeftDataVolume::Absent) => Ok(None),
                Some(LeftDataVolume::Unknown) => Err(unread(format!(
                    "Docker there does not say whether the data volume '{name}_data' is left"
                ))),
                None => {
                    warn!(
                        node_id,
                        container = %name,
                        "The node's agent does not say whether a data volume is left under a new \
                         member's name; update the agent"
                    );
                    let here = self.volume_beside_silent_worker(name).await;
                    let here = here.map_err(|reason| {
                        unread(format!(
                            "its agent is too old to say whether the data volume '{name}_data' is \
                             left, and Docker on this server, which may be the same one, does not \
                             either ({reason}); update that agent"
                        ))
                    })?;
                    Ok(here.then_some(InTheWay::VolumeOnThisServer))
                }
            };
        }
        // Where nothing may run, or without a daemon, nothing is created either.
        let Some(docker) = self.docker.get().filter(|_| self.local_workloads_enabled) else {
            return Ok(None);
        };
        let container = docker.inspect_container(
            name,
            None::<bollard::query_parameters::InspectContainerOptions>,
        );
        if looked_up(container).await.map_err(unread)?.is_some() {
            return Ok(Some(InTheWay::Container));
        }
        let volume = format!("{name}_data");
        let volume = looked_up(docker.inspect_volume(&volume)).await;
        Ok(volume.map_err(unread)?.map(|_| InTheWay::Volume))
    }

    /// Whether this server has a data volume under `name` that may be a worker's
    /// too. The worker has no container of that name, and its agent does not say
    /// whether it has the volume. With a container here, it is another machine.
    async fn volume_beside_silent_worker(&self, name: &str) -> Result<bool, String> {
        // Asked also where nothing of Temps may run: the worker's containers may.
        let Some(docker) = self.docker.get() else {
            return Ok(false);
        };
        let volume = format!("{name}_data");
        if looked_up(docker.inspect_volume(&volume)).await?.is_none() {
            return Ok(false);
        }
        let container = docker.inspect_container(
            name,
            None::<bollard::query_parameters::InspectContainerOptions>,
        );
        Ok(looked_up(container).await?.is_none())
    }

    /// Refuse a new cluster `name` whose monitor's name is not free, while its
    /// `members` can still be asked for differently. One that cannot be looked up
    /// now is looked up again when the cluster is built. `members` are
    /// [resolved](Self::resolve_member_placement).
    pub(super) async fn refuse_monitor_in_the_way(
        &self,
        name: &str,
        members: &[ClusterMemberRequest],
    ) -> Result<(), ExternalServiceError> {
        let mut workers = WorkerClients::new();
        for (monitor, node_id) in planned_monitors(name, members) {
            // What Temps itself is still to remove is not for the operator to.
            if let Some(node_id) = node_id {
                if left_by_a_gone_cluster(self.db.as_ref(), node_id, &monitor).await? {
                    return Err(monitor_still_reserved(0, &monitor, node_id));
                }
            }
            match self.in_the_way(node_id, &monitor, &mut workers).await {
                Ok(None) => {}
                Ok(Some(what)) => return Err(monitor_refused(0, name, what, &monitor, node_id)),
                Err(error) => warn!(
                    cluster = %name,
                    container = %monitor,
                    %error,
                    "Creating a cluster before its monitor's name could be checked"
                ),
            }
        }
        Ok(())
    }

    /// [`Self::new_cluster_ordinals`] of `members` whose names are free where they
    /// go, with the names that are not. What is under a name in `cleared` is the
    /// cluster's own, and goes before it is built.
    ///
    /// Asks Docker and the workers, so no transaction may be open.
    pub(super) async fn free_cluster_ordinals(
        &self,
        service_id: i32,
        service_name: &str,
        members: &[ClusterMemberRequest],
        cleared: &[PlannedContainer],
    ) -> Result<(Vec<i32>, HashSet<PlannedContainer>), ExternalServiceError> {
        let mut taken = HashSet::new();
        let mut free: Vec<PlannedContainer> = cleared.to_vec();
        let mut workers = WorkerClients::new();
        loop {
            let ordinals = self
                .new_cluster_ordinals(self.db.as_ref(), service_id, service_name, members, &taken)
                .await?;
            let planned = planned_containers(service_name, members, &ordinals);
            let mut all_free = true;
            for (member, container) in members.iter().zip(planned) {
                if free.contains(&container) {
                    continue;
                }
                let (name, node_id) = &container;
                let what = self.in_the_way(*node_id, name, &mut workers).await?;
                // One of the cluster's own on this server goes before it is built.
                let what = what.filter(|what| {
                    *what != InTheWay::VolumeOnThisServer
                        || !cleared.contains(&(name.clone(), None))
                });
                let Some(what) = what else {
                    free.push(container);
                    continue;
                };
                if is_role_monitor(&member.role) {
                    let refused = monitor_refused(service_id, service_name, what, name, *node_id);
                    return Err(refused);
                }
                warn!(
                    service_id,
                    "Not using a cluster member number: {}",
                    what.describe(name, *node_id)
                );
                all_free = false;
                taken.insert(container);
            }
            if all_free {
                return Ok((ordinals, taken));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Arc;
    use temps_entities::orphaned_service_containers;

    /// Only the record of that name on that worker is read, however many others
    /// there are, and none for a monitor on this server.
    #[tokio::test]
    async fn only_the_record_of_the_monitors_name_on_its_worker_is_read() {
        // Has neither a container nor a volume of any name.
        let docker = temps_docker_capture::FakeDocker::start()
            .await
            .expect("a fake Docker daemon");
        for (node_id, asked) in [(None, 0), (Some(3), 1)] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([Vec::<orphaned_service_containers::Model>::new()])
                    .into_connection(),
            );
            let manager = ExternalServiceManager::new(
                db.clone(),
                Arc::new(temps_core::EncryptionService::new_from_password("a-test")),
                Arc::new(docker.docker()),
                Arc::new(temps_dns::DnsRegistry::new(db.clone())),
            );
            let monitor = ClusterMemberRequest {
                role: "monitor".to_string(),
                node_id,
            };
            // The worker cannot be asked here, which is no refusal.
            manager
                .refuse_monitor_in_the_way("orders", &[monitor])
                .await
                .expect("nothing has the name");
            drop(manager);

            let read: Vec<String> = Arc::try_unwrap(db)
                .expect("the manager is gone")
                .into_transaction_log()
                .iter()
                .flat_map(|transaction| transaction.statements())
                .map(ToString::to_string)
                .filter(|sql| sql.contains(r#"FROM "orphaned_service_containers""#))
                .collect();
            assert_eq!(read.len(), asked, "{read:?}");
            for sql in read {
                for part in [
                    r#""service_id" IS NULL"#,
                    r#""node_id" = 3"#,
                    "'postgres-orders-monitor'",
                ] {
                    assert!(sql.contains(part), "no {part} in: {sql}");
                }
            }
        }
    }

    /// A daemon that hangs must not hold a creation, a Retry or a restore.
    #[tokio::test(start_paused = true)]
    async fn a_docker_that_does_not_answer_is_not_waited_for() {
        let asked = tokio::time::Instant::now();

        let hangs = std::future::pending::<Result<(), bollard::errors::Error>>();
        let reason = looked_up(hangs).await.expect_err("there is no answer");

        assert!(reason.contains("did not answer within 30s"), "{reason}");
        assert_eq!(asked.elapsed(), MEMBER_CONTAINER_REMOVAL_TIMEOUT);
    }
}
