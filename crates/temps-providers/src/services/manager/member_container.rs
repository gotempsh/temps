// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing the container of a cluster member, with its data volume, from the
//! host it is on.
//!
//! A member's container is known by Docker's ID of it
//! (`service_members.container_id`), which no other container ever has. Its
//! name is not enough: a container created since may have taken it, and the
//! data volume with it. Where the ID is known the name's container is compared
//! with it first (see [`temps_service_protocol::removal`]).
//!
//! It is not known for a member whose create answer was lost, nor for a
//! clean-up recorded before the ID was. Those go by name, and what keeps that
//! safe is that nothing else takes the name meanwhile: a member's row holds it,
//! and so does a clean-up's record ([`ExternalServiceManager::next_member_ordinal`],
//! [`ExternalServiceManager::new_cluster_ordinals`]).
//!
//! An agent from before it reported a data volume it could not remove answers
//! only that the container is gone. The volume may still be there with the old
//! member's identity, so its name is not free yet: a record keeps it, with
//! [`GONE_CONTAINER_ID`], until an updated agent has cleared the volume. That
//! agent is asked by ID, and the older one never again: by then the name may be
//! another service's.

use temps_entities::orphaned_service_containers;
use temps_service_protocol::removal::{self, ContainerRemoval, GONE_CONTAINER_ID};
use tracing::warn;

use super::cluster_members::MemberStepError;
use crate::remote_service_client::{AgentSupport, Removed};
use crate::services::ExternalServiceManager;

/// What a removal left of a member's container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemovedContainer {
    /// Nothing, or the data volumes named here, each with the reason.
    Gone { volumes_left: Option<String> },
    /// The container is gone. Its node's agent is too old to say whether a data
    /// volume is left.
    VolumesNotReported,
    /// The member is on this host, and this process has no Docker daemon.
    NoLocalDaemon,
}

impl From<Removed> for RemovedContainer {
    fn from(removed: Removed) -> Self {
        match removed {
            Removed::Completely => Self::Gone { volumes_left: None },
            Removed::KeepingVolumes(volumes) => Self::Gone {
                volumes_left: Some(volumes),
            },
            Removed::VolumesUnchecked => Self::VolumesNotReported,
        }
    }
}

/// What a clean-up found of a recorded container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RecordedRemoval {
    Reported(ContainerRemoval),
    /// See [`RemovedContainer::VolumesNotReported`].
    VolumesNotReported,
}

/// `id`, unless it is empty, as a create that reported none stored it.
pub(super) fn known(id: Option<&str>) -> Option<&str> {
    id.filter(|id| !id.is_empty())
}

impl ExternalServiceManager {
    /// Remove container `name` of a member on worker `node_id`, or on this
    /// host, and its data volume. With a `container_id`, only while the name is
    /// still that container's: [`MemberStepError::Replaced`] otherwise, with
    /// nothing touched.
    ///
    /// An agent too old to compare is asked by name. This is for a member whose
    /// row holds the name, or did until this very request: an operator's removal
    /// has to work before every worker is updated. Not for one whose container
    /// is gone already ([`GONE_CONTAINER_ID`]).
    pub(crate) async fn remove_container_of_member(
        &self,
        node_id: Option<i32>,
        name: &str,
        container_id: Option<&str>,
    ) -> Result<RemovedContainer, MemberStepError> {
        let container_id = known(container_id);
        let (removed, place) = if let Some(node_id) = node_id {
            let client = self.get_remote_client(node_id).await?;
            let removed = match container_id {
                None => return Ok(client.remove_container_by_name(name).await?.into()),
                Some(id) => match client.remove_container_by_id(name, id).await? {
                    AgentSupport::Supported(removed) => removed,
                    // Its container is gone already, so the name is not its own.
                    AgentSupport::Unsupported if id == GONE_CONTAINER_ID => {
                        return Ok(RemovedContainer::VolumesNotReported)
                    }
                    AgentSupport::Unsupported => {
                        warn!(
                            node = %client.node_name(),
                            container = %name,
                            "The node's agent cannot check which container it removes: asking it \
                             by name. Update the node's agent"
                        );
                        return Ok(client.remove_container_by_name(name).await?.into());
                    }
                },
            };
            (removed, format!("node {node_id}"))
        } else {
            let Some(docker) = self.docker.get() else {
                return Ok(RemovedContainer::NoLocalDaemon);
            };
            let removed =
                removal::remove_service_container(docker, name, container_id, || {}).await?;
            (removed, "this server".to_string())
        };
        match removed {
            ContainerRemoval::Removed { volumes_left }
            | ContainerRemoval::Absent { volumes_left } => {
                Ok(RemovedContainer::Gone { volumes_left })
            }
            ContainerRemoval::Replaced { container_id } => Err(MemberStepError::Replaced {
                container_name: name.to_string(),
                place,
                container_id,
            }),
        }
    }

    /// Remove recorded container `orphan` and its data volume from its node.
    ///
    /// Nobody asked for this one just now and no member holds its name, so
    /// unlike [`Self::remove_container_of_member`] an agent too old to compare
    /// the ID is not asked by name: the record waits for its update. So does one
    /// of a container that such an agent removed already ([`GONE_CONTAINER_ID`]).
    pub(super) async fn remove_recorded_container(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<RecordedRemoval, MemberStepError> {
        let client = self.get_remote_client(orphan.node_id).await?;
        let name = &orphan.container_name;
        let Some(id) = known(orphan.container_id.as_deref()) else {
            return Ok(match client.remove_container_by_name(name).await? {
                Removed::Completely => {
                    RecordedRemoval::Reported(ContainerRemoval::Removed { volumes_left: None })
                }
                Removed::KeepingVolumes(volumes) => {
                    RecordedRemoval::Reported(ContainerRemoval::Removed {
                        volumes_left: Some(volumes),
                    })
                }
                Removed::VolumesUnchecked => RecordedRemoval::VolumesNotReported,
            });
        };
        match client.remove_container_by_id(name, id).await? {
            AgentSupport::Supported(removed) => Ok(RecordedRemoval::Reported(removed)),
            AgentSupport::Unsupported if id == GONE_CONTAINER_ID => {
                Ok(RecordedRemoval::VolumesNotReported)
            }
            AgentSupport::Unsupported => Err(MemberStepError::AgentCannotCompare {
                node: client.node_name().to_string(),
                container_name: name.clone(),
            }),
        }
    }
}

#[cfg(test)]
mod tests;
