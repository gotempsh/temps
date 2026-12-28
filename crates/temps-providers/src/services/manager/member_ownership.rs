// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether what is under a cluster member's container name is the member's.
//!
//! A member that never got its container has a row all the same, with the name
//! it was to have. When it failed because another service has that name
//! (`container_names`, before such names were refused), the name is the
//! other service's container, and the volume named after it that service's
//! data. A Retry, the cluster's deletion and the member's removal all clean up
//! by name, so each asks here first.
//!
//! A create request whose answer was lost leaves a container that no row knows
//! the id of. It is still cleaned up: no other service has its name, and on
//! this server it carries the label every member's container is created with.

use temps_entities::{external_services, service_members};
use temps_providers_core::externalsvc::naming::{
    postgres_cluster_member_container_name, postgres_cluster_monitor_container_name,
};
use tracing::{info, warn};

use crate::externalsvc::ServiceType;
use crate::services::*;

/// The label values a cluster member's container is created with on this
/// server (`create_local_cluster_member`).
const TYPE_LABEL: &str = "sh.temps.service.type";
const NAME_LABEL: &str = "sh.temps.service.name";
const MEMBER_TYPE: &str = "postgres-cluster";

/// What a clean-up of a member may remove by the member's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MemberRemains {
    /// The container, if there is one, and the volume.
    ContainerAndVolume,
    /// The container only: the volume may be another service's. Says why.
    ContainerOnly(String),
    /// Nothing: the member has no container, and the name is not its. Says
    /// why.
    NotTheMembers(String),
}

/// A container found under a name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    id: Option<String>,
    /// Whether its labels say it was created for the member of that name.
    /// Unknown on a worker, whose agent does not report them.
    labelled_as_member: Option<bool>,
}

/// Where a member's container is, and what its row knows of it.
#[derive(Debug, Clone, Copy)]
pub(super) struct MemberName<'a> {
    /// `None` for a member of a cluster that is gone.
    pub service_id: Option<i32>,
    pub node_id: Option<i32>,
    pub container_name: &'a str,
    pub container_id: Option<&'a str>,
}

impl<'a> From<&'a service_members::Model> for MemberName<'a> {
    fn from(member: &'a service_members::Model) -> Self {
        Self {
            service_id: Some(member.service_id),
            node_id: member.node_id,
            container_name: &member.container_name,
            container_id: member.container_id.as_deref().filter(|id| !id.is_empty()),
        }
    }
}

fn machine(node_id: Option<i32>) -> String {
    match node_id {
        Some(node_id) => format!("node {node_id}"),
        None => "this server".to_string(),
    }
}

fn holders_named(holders: &[ContainerNameHolder]) -> String {
    let mut names: Vec<String> = holders.iter().map(|h| h.owner.to_string()).collect();
    names.dedup();
    names.join(" and ")
}

/// Decide from what was `found` under the name of `member` and the `holders`
/// of that name on the same machine.
fn remains(
    member: MemberName<'_>,
    found: Option<&Found>,
    holders: &[ContainerNameHolder],
) -> MemberRemains {
    let name = member.container_name;
    let Some(found) = found else {
        return if holders.is_empty() {
            MemberRemains::ContainerAndVolume
        } else {
            MemberRemains::NotTheMembers(format!(
                "the container name '{name}' belongs to {}, and the member has no container",
                holders_named(holders)
            ))
        };
    };
    let known_by_id = member.container_id.is_some() && member.container_id == found.id.as_deref();
    if holders.is_empty() {
        return if known_by_id || found.labelled_as_member != Some(false) {
            MemberRemains::ContainerAndVolume
        } else {
            MemberRemains::NotTheMembers(format!(
                "the container '{name}' was not created for a cluster member"
            ))
        };
    }
    // Another cluster's member has the same labels.
    let known_by_label = found.labelled_as_member == Some(true)
        && !holders.iter().any(|h| h.held_as == HeldAs::Member);
    if known_by_id || known_by_label {
        MemberRemains::ContainerOnly(format!(
            "its data volume '{name}_data' may be the one of {}",
            holders_named(holders)
        ))
    } else {
        MemberRemains::NotTheMembers(format!(
            "the container '{name}' belongs to {}",
            holders_named(holders)
        ))
    }
}

impl ExternalServiceManager {
    /// The container under `name` on worker `node_id`, or on this server.
    async fn container_under(
        &self,
        node_id: Option<i32>,
        name: &str,
    ) -> Result<Option<Found>, ExternalServiceError> {
        let unread = |reason: String| ExternalServiceError::InternalError {
            reason: format!(
                "cannot tell whose container '{name}' on {} is: {reason}. Nothing was removed",
                machine(node_id)
            ),
        };
        if let Some(node_id) = node_id {
            let status = super::cluster_members::within(
                super::cluster_members::MEMBER_CONTAINER_REMOVAL_TIMEOUT,
                "reading the container on its worker",
                async {
                    Ok(self
                        .get_remote_client(node_id)
                        .await?
                        .service_status(name)
                        .await?)
                },
            )
            .await
            .map_err(|error| unread(error.to_string()))?;
            let exists = status.running || status.container_id.is_some();
            return Ok(exists.then_some(Found {
                id: status.container_id,
                labelled_as_member: None,
            }));
        }
        // Without a daemon there is no container here, and nothing to remove.
        let Some(docker) = self.docker.get() else {
            return Ok(None);
        };
        match docker
            .inspect_container(
                name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(container) => {
                let labels = container
                    .config
                    .and_then(|config| config.labels)
                    .unwrap_or_default();
                let label = |key: &str| labels.get(key).map(String::as_str);
                Ok(Some(Found {
                    id: container.id,
                    labelled_as_member: Some(
                        label(TYPE_LABEL) == Some(MEMBER_TYPE) && label(NAME_LABEL) == Some(name),
                    ),
                }))
            }
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(error) => Err(unread(error.to_string())),
        }
    }

    /// Those of `holders` whose container under `name` is on the machine of
    /// `node_id`, where `found` is.
    ///
    /// A worker's agent may run on this very server, so a service here and one
    /// on a worker can mean the same container. They do unless the other side
    /// finds another one there, or only one side finds any.
    async fn on_the_same_machine(
        &self,
        holders: Vec<ContainerNameHolder>,
        node_id: Option<i32>,
        name: &str,
        found: Option<&Found>,
    ) -> Vec<ContainerNameHolder> {
        let mut same = Vec::new();
        for holder in holders {
            let shared = match (holder.node_id, node_id) {
                (theirs, ours) if theirs == ours => true,
                (Some(_), Some(_)) => false,
                _ => match self.container_under(holder.node_id, name).await {
                    Ok(theirs) => {
                        theirs.as_ref().map(|theirs| &theirs.id) == found.map(|found| &found.id)
                    }
                    Err(error) => {
                        warn!(
                            container = %name,
                            owner = %holder.owner,
                            %error,
                            "Could not tell whether two services' containers are one; taking them \
                             for one"
                        );
                        true
                    }
                },
            };
            if shared {
                same.push(holder);
            }
        }
        same
    }

    /// The services, other than `own_service_id`, that can have a container
    /// under `name` on some machine.
    async fn others_with_container(
        &self,
        name: &str,
        own_service_id: Option<i32>,
    ) -> Result<Vec<ContainerNameHolder>, ExternalServiceError> {
        let mut holders =
            container_name_holders(self.db.as_ref(), &[name.to_string()], own_service_id, None)
                .await?;
        holders.retain(ContainerNameHolder::may_have_a_container);
        Ok(holders)
    }

    /// What of `member` may be removed by its name. `Err` while that cannot be
    /// told: nothing may then.
    pub(super) async fn member_remains(
        &self,
        member: MemberName<'_>,
    ) -> Result<MemberRemains, ExternalServiceError> {
        let MemberName {
            service_id,
            node_id,
            container_name: name,
            ..
        } = member;
        let others = self.others_with_container(name, service_id).await?;
        // A worker does not report labels, so without another service that has
        // the name there is nothing to ask it.
        if node_id.is_some() && others.is_empty() {
            return Ok(MemberRemains::ContainerAndVolume);
        }
        let found = self.container_under(node_id, name).await?;
        let holders = self
            .on_the_same_machine(others, node_id, name, found.as_ref())
            .await;
        let remains = remains(member, found.as_ref(), &holders);
        match (&remains, node_id) {
            (MemberRemains::NotTheMembers(reason), _) => {
                info!(
                    ?service_id,
                    container = %name,
                    machine = %machine(node_id),
                    %reason,
                    "Leaving the container and volume under a cluster member's name alone"
                );
            }
            // A worker removes a container and its volume in one request.
            (MemberRemains::ContainerOnly(reason), Some(_)) => {
                return Err(ExternalServiceError::InternalError {
                    reason: format!(
                        "the container '{name}' on {} was left in place: {reason}. Remove it on \
                         that node by hand",
                        machine(node_id)
                    ),
                });
            }
            (MemberRemains::ContainerOnly(_) | MemberRemains::ContainerAndVolume, _) => {}
        }
        Ok(remains)
    }

    /// The service that has the name of `member` on its lost node, if the
    /// member is not known to have had a container there.
    pub(super) async fn others_name_on_same_node(
        &self,
        member: MemberName<'_>,
    ) -> Result<Option<ContainerNameOwner>, ExternalServiceError> {
        if member.container_id.is_some() {
            return Ok(None);
        }
        Ok(self
            .others_with_container(member.container_name, member.service_id)
            .await?
            .into_iter()
            .find(|holder| holder.node_id == member.node_id)
            .map(|holder| holder.owner))
    }

    /// The cluster whose member the container `name` of standalone service
    /// `service` really is. The other way round: a cluster that was there
    /// first, and a service that never got its container.
    pub(super) async fn cluster_with_container_of(
        &self,
        service: &external_services::Model,
        name: &str,
    ) -> Result<Option<ContainerNameOwner>, ExternalServiceError> {
        let mut members = self.others_with_container(name, Some(service.id)).await?;
        members.retain(|holder| holder.held_as == HeldAs::Member);
        if members.is_empty() {
            return Ok(None);
        }
        let Some(found) = self.container_under(service.node_id, name).await? else {
            return Ok(None);
        };
        Ok(self
            .on_the_same_machine(members, service.node_id, name, Some(&found))
            .await
            .into_iter()
            .find(|member| {
                found.labelled_as_member == Some(true)
                    || (member.container_id.is_some() && member.container_id == found.id)
            })
            .map(|member| member.owner))
    }

    /// Whether another service on this server may have a container of an
    /// instance of `service_type` named `instance`.
    pub(super) async fn local_instance_is_anothers(
        &self,
        service_type: ServiceType,
        instance: &str,
        own_service_id: i32,
    ) -> Result<bool, ExternalServiceError> {
        let names = container_names_of(&service_type.to_string(), "standalone", instance);
        Ok(
            container_name_holders(self.db.as_ref(), &names, Some(own_service_id), None)
                .await?
                .iter()
                .any(|holder| holder.node_id.is_none() && holder.may_have_a_container()),
        )
    }

    /// Refuse to rebuild cluster `service` with `members`, in this order,
    /// where another service on a member's machine has the member's container
    /// name. Asked before anything of the cluster is removed. No service takes
    /// a name of a cluster that exists, so nothing has to be locked.
    pub(super) async fn refuse_taken_member_names<C: sea_orm::ConnectionTrait>(
        db: &C,
        service: &external_services::Model,
        members: &[ClusterMemberRequest],
    ) -> Result<(), ExternalServiceError> {
        let members: Vec<(String, Option<i32>)> = members
            .iter()
            .zip(0i32..)
            .map(|(member, ordinal)| {
                let name = if is_role_monitor(&member.role) {
                    postgres_cluster_monitor_container_name(&service.name)
                } else {
                    postgres_cluster_member_container_name(&service.name, ordinal)
                };
                (name, member.node_id)
            })
            .collect();
        let names: Vec<String> = members.iter().map(|(name, _)| name.clone()).collect();
        let taken = container_name_holders(db, &names, Some(service.id), None)
            .await?
            .into_iter()
            .find(|holder| {
                holder.may_have_a_container()
                    && members.iter().any(|(name, node_id)| {
                        *name == holder.container && *node_id == holder.node_id
                    })
            });
        match taken {
            None => Ok(()),
            Some(holder) => Err(ExternalServiceError::ServiceContainerNameConflict {
                name: service.name.clone(),
                container: holder.container,
                owner: Box::new(holder.owner),
                advice: RECREATE_WITH_ANOTHER_NAME,
            }),
        }
    }
}

#[cfg(test)]
mod tests;
