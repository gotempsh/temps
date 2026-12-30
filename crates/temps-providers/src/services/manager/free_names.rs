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
//! [`data_volume`] also says whether a volume is there without a container; with an
//! older one that is not known, and the name counts as free, as it always did. One
//! whose Docker does not answer is not older: nothing is built then.
//!
//! [`data_volume`]: crate::remote_service_client::RemoteServiceStatus::data_volume

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use temps_service_protocol::LeftDataVolume;
use tracing::warn;

use super::cluster_members::{
    refuse_reserved_monitor, reserved_member_containers, within, MEMBER_CONTAINER_REMOVAL_TIMEOUT,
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

fn is_missing(error: &bollard::errors::Error) -> bool {
    matches!(
        error,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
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
                    Ok(None)
                }
            };
        }
        // Where nothing may run, or without a daemon, nothing is created either.
        let Some(docker) = self.docker.get().filter(|_| self.local_workloads_enabled) else {
            return Ok(None);
        };
        let container = docker
            .inspect_container(
                name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await;
        match container {
            Ok(_) => return Ok(Some(InTheWay::Container)),
            Err(error) if is_missing(&error) => {}
            Err(error) => return Err(unread(error.to_string())),
        }
        match docker.inspect_volume(&format!("{name}_data")).await {
            Ok(_) => Ok(Some(InTheWay::Volume)),
            Err(error) if is_missing(&error) => Ok(None),
            Err(error) => Err(unread(error.to_string())),
        }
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
        // What Temps itself is still to remove is not for the operator to.
        let reserved = reserved_member_containers(self.db.as_ref(), 0).await?;
        refuse_reserved_monitor(0, name, members, &reserved)?;
        let mut workers = WorkerClients::new();
        for (monitor, node_id) in planned_monitors(name, members) {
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
                let Some(what) = self.in_the_way(*node_id, name, &mut workers).await? else {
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
