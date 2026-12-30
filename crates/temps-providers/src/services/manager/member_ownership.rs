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
//!
//! One rule tells them apart ([`whose`]): Docker's ID decides where one was ever
//! recorded, labels only where none was, and a container that may be either's is
//! neither removed nor forgotten: the clean-up is refused, with the reason.

use std::collections::HashMap;

use temps_entities::{external_services, service_members};
use temps_providers_core::externalsvc::naming::{
    postgres_cluster_member_container_name, postgres_cluster_monitor_container_name,
};
use temps_service_protocol::removal::{remove_service_container_only, GONE_CONTAINER_ID};
use tracing::{info, warn};

use super::cluster_members::MemberStepError;
use super::member_container::{known, RemovedContainer};
use crate::externalsvc::ServiceType;
use crate::services::*;

const TYPE_LABEL: &str = "sh.temps.service.type";
const NAME_LABEL: &str = "sh.temps.service.name";
const MEMBER_TYPE: &str = "postgres-cluster";

/// The labels a cluster member's container is created with on this server.
/// Every version that has clusters has set them.
pub(crate) fn member_labels(container_name: &str) -> HashMap<String, String> {
    [
        ("sh.temps.managed", "true"),
        ("sh.temps.service", "true"),
        (TYPE_LABEL, MEMBER_TYPE),
        (NAME_LABEL, container_name),
    ]
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .into()
}

/// What a clean-up of a member may remove by the member's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MemberRemains {
    /// The container, if there is one, and the volume. What was `found` under the
    /// name stands in for an ID the row does not know: the name can be another
    /// container's by the time it is removed. The ID on record decides, also when
    /// it is another one.
    ContainerAndVolume { found: UnderName },
    /// The container only, by Docker's ID: the volume may be another
    /// service's.
    ContainerOnly { container_id: String },
    /// Nothing: the member has no container, and the name is not its. Says
    /// why.
    NotTheMembers(String),
}

/// What Docker had under a member's name when that was looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UnderName {
    /// Not looked at, or nothing on a worker: a create whose answer was lost can
    /// still put the member's container there.
    Unknown,
    /// Nothing. What is there later is not the member's.
    Nothing,
    /// The container with this ID.
    Container(String),
}

impl UnderName {
    /// The ID a removal goes by.
    fn container_id(&self) -> Option<&str> {
        match self {
            Self::Unknown => None,
            Self::Nothing => Some(GONE_CONTAINER_ID),
            Self::Container(id) => Some(id),
        }
    }
}

impl MemberRemains {
    /// The ID that the removal of `member` goes by, if anything tells one.
    pub(super) fn container_id<'a>(
        &'a self,
        member: &'a service_members::Model,
    ) -> Option<&'a str> {
        match self {
            Self::ContainerAndVolume { found } => {
                known(member.container_id.as_deref()).or_else(|| found.container_id())
            }
            Self::ContainerOnly { container_id } => Some(container_id),
            Self::NotTheMembers(_) => None,
        }
    }

    /// Whether all under the name of `member` is its, and may be removed. If so,
    /// `member` learns the ID its container was found with.
    pub(super) fn is_all_of(&self, member: &mut service_members::Model) -> bool {
        if !matches!(self, Self::ContainerAndVolume { .. }) {
            return false;
        }
        member.container_id = self.container_id(member).map(str::to_string);
        true
    }

    /// Why the container that is under the name of `member` now is not its, though
    /// no other service has the name.
    pub(super) fn replaced(&self, member: &service_members::Model) -> Option<String> {
        let recorded = known(member.container_id.as_deref())?;
        match self {
            Self::ContainerAndVolume {
                found: UnderName::Container(found),
            } if found != recorded => Some(format!(
                "the container '{}' is not the one that was created for the member",
                member.container_name
            )),
            _ => None,
        }
    }

    /// The volume of `member` that a removal of these remains leaves.
    pub(super) fn kept_volume(&self, member: MemberName<'_>) -> Option<KeptVolume> {
        match self {
            Self::ContainerAndVolume { .. } => None,
            Self::ContainerOnly { .. } => Some(member.volume()),
            Self::NotTheMembers(_) => member.volume_without_container(),
        }
    }
}

/// The members of a cluster that is being deleted, by what goes with them.
#[derive(Debug, Default)]
pub(super) struct MembersToDelete {
    /// Whose container is removed.
    pub own: Vec<service_members::Model>,
    /// What remains of those of `own` that keep something, by the member's ID.
    remains: HashMap<i32, MemberRemains>,
    /// Those with nothing under their name.
    without: Vec<service_members::Model>,
    pub kept_volumes: Vec<KeptVolume>,
}

impl MembersToDelete {
    fn add(&mut self, mut member: service_members::Model, remains: MemberRemains) {
        self.kept_volumes
            .extend(remains.kept_volume((&member).into()));
        if matches!(remains, MemberRemains::NotTheMembers(_)) {
            self.without.push(member);
            return;
        }
        if remains.is_all_of(&mut member) {
            self.own.push(member);
            return;
        }
        self.remains.insert(member.id, remains);
        self.own.push(member);
    }

    pub fn all(&self) -> Vec<service_members::Model> {
        [&self.own[..], &self.without[..]].concat()
    }

    /// Those of `now`, the cluster's members as its deletion finds them, that
    /// have a container of their own: not one that had none and still has none.
    pub fn with_a_container(
        &self,
        mut now: Vec<service_members::Model>,
    ) -> Vec<service_members::Model> {
        let had_none = |member: &service_members::Model| {
            self.without
                .iter()
                .any(|had| had.id == member.id && had.container_id == member.container_id)
        };
        now.retain(|member| !had_none(member));
        now
    }

    /// Take those out of `members` that keep something, with what may go.
    pub fn take_partial(
        &self,
        members: &mut Vec<service_members::Model>,
    ) -> Vec<(service_members::Model, MemberRemains)> {
        let mut partial = Vec::new();
        members.retain(|member| match self.remains.get(&member.id) {
            Some(remains) => {
                partial.push((member.clone(), remains.clone()));
                false
            }
            None => true,
        });
        partial
    }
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
    /// Docker's ID of its container, unless that is known to be gone.
    pub container_id: Option<&'a str>,
    /// Whether it ever had a container, and with it a volume.
    had_container: bool,
}

impl<'a> From<&'a service_members::Model> for MemberName<'a> {
    fn from(member: &'a service_members::Model) -> Self {
        let recorded = known(member.container_id.as_deref());
        Self {
            service_id: Some(member.service_id),
            node_id: member.node_id,
            container_name: &member.container_name,
            container_id: recorded.filter(|id| *id != GONE_CONTAINER_ID),
            had_container: recorded.is_some(),
        }
    }
}

impl MemberName<'_> {
    fn volume(&self) -> KeptVolume {
        KeptVolume {
            volume_name: format!("{}_data", self.container_name),
            node_id: self.node_id,
        }
    }

    /// Whether it had a container that is known to be gone. What has its name
    /// now is not the member's.
    pub(super) fn container_is_gone(&self) -> bool {
        self.had_container && self.container_id.is_none()
    }

    /// The volume that may be left of a member whose name is another service's
    /// and whose container, if it had one, is gone.
    pub(super) fn volume_without_container(&self) -> Option<KeptVolume> {
        self.had_container.then(|| self.volume())
    }
}

pub(super) fn machine(node_id: Option<i32>) -> String {
    match node_id {
        Some(node_id) => format!("node {node_id}"),
        None => "this server".to_string(),
    }
}

/// For the log. An error's reader may not be allowed to see these services.
fn holders_named(holders: &[ContainerNameHolder]) -> String {
    let mut names: Vec<String> = holders.iter().map(|h| h.owner.to_string()).collect();
    names.dedup();
    names.join(" and ")
}

/// Whether nodes `a` and `b` can be one machine: a worker's agent may run on this
/// very server, but two workers are two machines.
fn may_be_one_machine(a: Option<i32>, b: Option<i32>) -> bool {
    a == b || a.is_none() || b.is_none()
}

/// Those of `holders` that have the name `container` where `node_id` may be.
fn holders_of(
    holders: &[ContainerNameHolder],
    container: &str,
    node_id: Option<i32>,
) -> Vec<ContainerNameHolder> {
    holders
        .iter()
        .filter(|holder| holder.container == container)
        .filter(|holder| may_be_one_machine(holder.node_id, node_id))
        .cloned()
        .collect()
}

/// The one of `others` that has the name of `member` on its node, if the member
/// is not known to have had a container there.
fn owner_on_node<'a>(
    member: MemberName<'_>,
    others: &'a [ContainerNameHolder],
) -> Option<&'a ContainerNameOwner> {
    if member.container_id.is_some() {
        return None;
    }
    others
        .iter()
        .find(|holder| holder.node_id == member.node_id)
        .map(|holder| &holder.owner)
}

/// Whose the container under a member's name is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Whose {
    /// The member's, if there is one.
    Members,
    /// Not the member's. Says why.
    NotTheMembers(String),
    /// Nothing tells: it may be the member's or another service's.
    Unclear,
}

/// Tell from what was `found` under the name of `member` and the `holders` of
/// that name on the same machine.
///
/// Docker's ID decides for a member that ever had one recorded: another
/// container that has the labels, or the name, is not its. Labels, where they
/// are reported, decide for one that never had. Otherwise it is the only one
/// that has the name, or whoever is on record as having the container.
fn whose(member: MemberName<'_>, found: Option<&Found>, holders: &[ContainerNameHolder]) -> Whose {
    let name = member.container_name;
    let anothers = || Whose::NotTheMembers(format!("the container '{name}' is another service's"));
    let Some(found) = found else {
        return if holders.is_empty() {
            Whose::Members
        } else {
            Whose::NotTheMembers(format!(
                "the container name '{name}' is another service's, and the member has no container"
            ))
        };
    };
    if member.container_id.is_some() && member.container_id == found.id.as_deref() {
        return Whose::Members;
    }
    if found.labelled_as_member == Some(false) {
        return if holders.is_empty() {
            Whose::NotTheMembers(format!(
                "the container '{name}' was not created for a cluster member"
            ))
        } else {
            anothers()
        };
    }
    if holders.is_empty() {
        // One with another ID is told apart by its removal, which goes by ID.
        return Whose::Members;
    }
    if member.had_container {
        return Whose::NotTheMembers(format!(
            "the container '{name}' is not the one that was created for the member"
        ));
    }
    // Another cluster's member has the same labels.
    let beside_member = holders.iter().any(|h| h.held_as == HeldAs::Member);
    if found.labelled_as_member == Some(true) && !beside_member {
        return Whose::Members;
    }
    let on_record = |holder: &ContainerNameHolder| {
        holder.evidence == ContainerEvidence::Recorded
            || (holder.container_id.is_some() && holder.container_id == found.id)
    };
    if holders.iter().any(on_record) {
        anothers()
    } else {
        Whose::Unclear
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
    /// `node_id`, where `found` is. If that is this server, it also learns the
    /// labels of `found`, which a worker does not report.
    ///
    /// A worker's agent may run on this very server, so a service here and one
    /// on a worker can mean the same container. They do unless the other side
    /// finds another one there, or only one side finds any.
    async fn on_the_same_machine(
        &self,
        holders: Vec<ContainerNameHolder>,
        node_id: Option<i32>,
        name: &str,
        found: &mut Option<Found>,
    ) -> Vec<ContainerNameHolder> {
        let mut same = Vec::new();
        for holder in holders {
            let shared = match (holder.node_id, node_id) {
                (theirs, ours) if theirs == ours => true,
                (Some(_), Some(_)) => false,
                _ => match self.container_under(holder.node_id, name).await {
                    Ok(theirs) => match (theirs, found.as_mut()) {
                        (Some(theirs), Some(found)) if theirs.id == found.id => {
                            found.labelled_as_member =
                                found.labelled_as_member.or(theirs.labelled_as_member);
                            true
                        }
                        (None, None) => true,
                        _ => false,
                    },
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
    /// under `name` where `node_id` may be.
    async fn others_with_container(
        &self,
        name: &str,
        node_id: Option<i32>,
        own_service_id: Option<i32>,
    ) -> Result<Vec<ContainerNameHolder>, ExternalServiceError> {
        let mut holders = container_name_holders(
            self.db.as_ref(),
            &self.encryption_service,
            &[name.to_string()],
            own_service_id,
            None,
        )
        .await?;
        holders.retain(|holder| {
            holder.may_have_a_container() && may_be_one_machine(holder.node_id, node_id)
        });
        Ok(holders)
    }

    /// Whose container `found` under the name of `member` is, asking the
    /// member's node where the rows and `found` do not tell.
    async fn whose_container(
        &self,
        member: MemberName<'_>,
        found: Option<&Found>,
        holders: &[ContainerNameHolder],
    ) -> Result<Whose, ExternalServiceError> {
        let whose = whose(member, found, holders);
        let (Whose::Unclear, Some(found)) = (&whose, found) else {
            return Ok(whose);
        };
        for holder in holders {
            let ContainerEvidence::RunsAsOneOf { others } = &holder.evidence else {
                continue;
            };
            let mut elsewhere = false;
            for name in others {
                let other = self.container_under(holder.node_id, name).await?;
                elsewhere |= other.is_some_and(|other| other.id != found.id);
            }
            if !elsewhere {
                return Ok(Whose::NotTheMembers(format!(
                    "the container '{}' is another service's",
                    member.container_name
                )));
            }
        }
        Ok(whose)
    }

    /// `Err` if the container of `member` that Docker knows by ID is still there:
    /// not under the member's name, so somebody renamed it.
    async fn refuse_renamed(&self, member: MemberName<'_>) -> Result<(), ExternalServiceError> {
        let Some(id) = member.container_id else {
            return Ok(());
        };
        let found = self.container_under(member.node_id, id).await?;
        if found.is_none_or(|found| found.id.as_deref() != Some(id)) {
            return Ok(());
        }
        Err(ExternalServiceError::InternalError {
            reason: format!(
                "container {id} of the member '{}' is still on {} under another name: somebody \
                 renamed it. Nothing was removed. Remove it there by hand once it is not needed",
                member.container_name,
                machine(member.node_id)
            ),
        })
    }

    /// What of `member` may be removed by its name. `Err` while that cannot be
    /// told: nothing may then.
    pub(super) async fn member_remains(
        &self,
        member: MemberName<'_>,
    ) -> Result<MemberRemains, ExternalServiceError> {
        let others = self
            .others_with_container(member.container_name, member.node_id, member.service_id)
            .await?;
        self.remains_beside(member, others).await
    }

    /// Why the container under the name of `member` is not the member's, if it
    /// is not: nothing may be stopped or started by that name then.
    pub(super) async fn not_the_members_container(
        &self,
        member: MemberName<'_>,
    ) -> Result<Option<String>, ExternalServiceError> {
        let MemberName {
            node_id,
            container_name: name,
            ..
        } = member;
        if member.container_is_gone() {
            return Ok(Some(format!("its container '{name}' no longer exists")));
        }
        let others = self
            .others_with_container(name, node_id, member.service_id)
            .await?;
        // Nobody else has the name. Only labels could tell more, which a worker
        // does not report, and a recorded container needs none.
        if others.is_empty() && (node_id.is_some() || member.container_id.is_some()) {
            return Ok(None);
        }
        let mut found = self.container_under(node_id, name).await?;
        let holders = self
            .on_the_same_machine(others, node_id, name, &mut found)
            .await;
        let whose = self
            .whose_container(member, found.as_ref(), &holders)
            .await?;
        Ok(match whose {
            Whose::Members => None,
            Whose::NotTheMembers(reason) => Some(reason),
            Whose::Unclear => Some(format!(
                "the container '{name}' may be another service's, and Temps has no ID of the \
                 member's"
            )),
        })
    }

    /// [`Self::member_remains`] of all `members` of cluster `service_id`, by the
    /// member's id, with one query for all of them. `Err` while it cannot be
    /// told of one of them.
    pub(super) async fn remains_by_member(
        &self,
        service_id: i32,
        members: &[service_members::Model],
    ) -> Result<HashMap<i32, MemberRemains>, ExternalServiceError> {
        let others = self.others_with_members_names(service_id, members).await?;
        let mut remains = HashMap::with_capacity(members.len());
        for member in members {
            let others = holders_of(&others, &member.container_name, member.node_id);
            remains.insert(member.id, self.remains_beside(member.into(), others).await?);
        }
        Ok(remains)
    }

    /// What the deletion of cluster `service_id` may remove of each of its
    /// `members`. Asked while the cluster still has its rows:
    /// `Err` refuses the deletion, which can then be repeated.
    ///
    /// Nothing can be asked on a node that `is_lost`. There a member without a
    /// known container has none, if another service has its name.
    pub(super) async fn members_to_delete(
        &self,
        service_id: i32,
        members: Vec<service_members::Model>,
        is_lost: impl Fn(i32) -> bool,
    ) -> Result<MembersToDelete, ExternalServiceError> {
        let others = self.others_with_members_names(service_id, &members).await?;
        let mut to_delete = MembersToDelete::default();
        for member in members {
            let others = holders_of(&others, &member.container_name, member.node_id);
            let of_member = if member.node_id.is_some_and(&is_lost) {
                match owner_on_node((&member).into(), &others) {
                    None => MemberRemains::ContainerAndVolume {
                        found: UnderName::Unknown,
                    },
                    Some(owner) => {
                        info!(
                            service_id,
                            member_id = member.id,
                            container = %member.container_name,
                            %owner,
                            "The member has no container on its lost node: the name is another \
                             service's"
                        );
                        MemberRemains::NotTheMembers("the name is another service's".to_string())
                    }
                }
            } else {
                self.remains_beside((&member).into(), others)
                    .await
                    .map_err(|error| ExternalServiceError::DeletionFailed {
                        id: service_id,
                        reason: format!("{error}. The cluster was not deleted; delete it again"),
                    })?
            };
            to_delete.add(member, of_member);
        }
        Ok(to_delete)
    }

    async fn others_with_members_names(
        &self,
        service_id: i32,
        members: &[service_members::Model],
    ) -> Result<Vec<ContainerNameHolder>, ExternalServiceError> {
        let members: Vec<(String, Option<i32>)> = members
            .iter()
            .map(|m| (m.container_name.clone(), m.node_id))
            .collect();
        containers_of_others(
            self.db.as_ref(),
            &self.encryption_service,
            service_id,
            &members,
        )
        .await
    }

    /// What of `member` may be removed by its name, beside the `others` that can
    /// have a container of that name on its machine.
    async fn remains_beside(
        &self,
        member: MemberName<'_>,
        others: Vec<ContainerNameHolder>,
    ) -> Result<MemberRemains, ExternalServiceError> {
        let MemberName {
            service_id,
            node_id,
            container_name: name,
            ..
        } = member;
        // A worker does not report labels, so without another service that has
        // the name there is nothing to ask it.
        if node_id.is_some() && others.is_empty() {
            return Ok(MemberRemains::ContainerAndVolume {
                found: UnderName::Unknown,
            });
        }
        let mut found = self.container_under(node_id, name).await?;
        let holders = self
            .on_the_same_machine(others, node_id, name, &mut found)
            .await;
        let whose = self
            .whose_container(member, found.as_ref(), &holders)
            .await?;
        match whose {
            Whose::Members if holders.is_empty() => Ok(MemberRemains::ContainerAndVolume {
                found: match found {
                    Some(found) => found.id.map_or(UnderName::Unknown, UnderName::Container),
                    None if node_id.is_none() => UnderName::Nothing,
                    None => UnderName::Unknown,
                },
            }),
            Whose::NotTheMembers(reason) => {
                self.refuse_renamed(member).await?;
                info!(
                    ?service_id,
                    container = %name,
                    machine = %machine(node_id),
                    owners = %holders_named(&holders),
                    %reason,
                    "Leaving the container and volume under a cluster member's name alone"
                );
                Ok(MemberRemains::NotTheMembers(reason))
            }
            Whose::Unclear => {
                warn!(
                    ?service_id,
                    container = %name,
                    machine = %machine(node_id),
                    owners = %holders_named(&holders),
                    "Cannot tell whether a container is a cluster member's"
                );
                Err(ExternalServiceError::InternalError {
                    reason: format!(
                        "the container '{name}' on {machine} may be this member's, whose creation \
                         was never confirmed, or another service's. Nothing was removed. If the \
                         other service does not use it, remove it on {machine} by hand",
                        machine = machine(node_id)
                    ),
                })
            }
            Whose::Members => {
                let reason = format!("its data volume '{name}_data' may be another service's");
                // A worker removes a container and its volume in one request.
                if let (None, Some(container_id)) = (node_id, found.and_then(|found| found.id)) {
                    info!(
                        ?service_id,
                        container = %name,
                        owners = %holders_named(&holders),
                        %reason,
                        "Leaving the volume under a cluster member's name alone"
                    );
                    return Ok(MemberRemains::ContainerOnly { container_id });
                }
                warn!(
                    ?service_id,
                    container = %name,
                    machine = %machine(node_id),
                    owners = %holders_named(&holders),
                    "Another service may have the data volume of a cluster member"
                );
                Err(ExternalServiceError::InternalError {
                    reason: format!(
                        "the container '{name}' on {} was left in place: {reason}. Remove it on \
                         that node by hand",
                        machine(node_id)
                    ),
                })
            }
        }
    }

    /// The service that has the name of `member` on its lost node, if the
    /// member is not known to have had a container there.
    pub(super) async fn others_name_on_same_node(
        &self,
        member: MemberName<'_>,
    ) -> Result<Option<ContainerNameOwner>, ExternalServiceError> {
        let others = self
            .others_with_container(member.container_name, member.node_id, member.service_id)
            .await?;
        Ok(owner_on_node(member, &others).cloned())
    }

    /// The service that has the container `name` a removed member of
    /// `service_id` left on worker `node_id`, which can be asked again.
    pub(super) async fn owner_of_left_container(
        &self,
        service_id: Option<i32>,
        node_id: i32,
        name: &str,
    ) -> Result<Option<ContainerNameOwner>, ExternalServiceError> {
        let node_id = Some(node_id);
        let others = self
            .others_with_container(name, node_id, service_id)
            .await?;
        if others.is_empty() {
            return Ok(None);
        }
        let mut found = self.container_under(node_id, name).await?;
        Ok(self
            .on_the_same_machine(others, node_id, name, &mut found)
            .await
            .into_iter()
            .next()
            .map(|holder| holder.owner))
    }

    /// The cluster whose member the container `name` of standalone service
    /// `service` really is. The other way round: a cluster that was there
    /// first, and a service that never got its container. The data of a member
    /// whose container is gone for now is still the member's.
    ///
    /// Here the labels count beside a recorded ID: a container that was created
    /// for a member is not `service`'s to remove, whichever member it is.
    pub(super) async fn cluster_with_container_of(
        &self,
        service: &external_services::Model,
        name: &str,
    ) -> Result<Option<ContainerNameOwner>, ExternalServiceError> {
        let mut members = self
            .others_with_container(name, service.node_id, Some(service.id))
            .await?;
        members.retain(|holder| holder.held_as == HeldAs::Member);
        if members.is_empty() {
            return Ok(None);
        }
        let mut found = self.container_under(service.node_id, name).await?;
        let members = self
            .on_the_same_machine(members, service.node_id, name, &mut found)
            .await;
        Ok(members
            .into_iter()
            .find(|member| match &found {
                None => member.container_id.is_some(),
                Some(found) => {
                    found.labelled_as_member == Some(true)
                        || (member.container_id.is_some() && member.container_id == found.id)
                }
            })
            .map(|member| member.owner))
    }

    /// Whether another service may have a container of an instance of
    /// `service_type` named `instance` on this server: one that runs here, or
    /// on a worker whose agent shares this server's Docker.
    pub(super) async fn local_instance_is_anothers(
        &self,
        service_type: ServiceType,
        instance: &str,
        own_service_id: i32,
    ) -> Result<bool, ExternalServiceError> {
        let names = container_names_of(&service_type.to_string(), "standalone", instance);
        let mut others = container_name_holders(
            self.db.as_ref(),
            &self.encryption_service,
            &names,
            Some(own_service_id),
            None,
        )
        .await?;
        others.retain(ContainerNameHolder::may_have_a_container);
        if others.iter().any(|holder| holder.node_id.is_none()) {
            return Ok(true);
        }
        for name in &names {
            let on_workers = holders_of(&others, name, None);
            if on_workers.is_empty() {
                continue;
            }
            let mut found = self.container_under(None, name).await?;
            let here = self
                .on_the_same_machine(on_workers, None, name, &mut found)
                .await;
            if !here.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Remove what `remains` of `member`: its container, and its volume unless
    /// that is to be kept.
    pub(super) async fn remove_remains(
        &self,
        member: &service_members::Model,
        remains: &MemberRemains,
    ) -> Result<RemovedContainer, MemberStepError> {
        let name = &member.container_name;
        let nothing_left = RemovedContainer::Gone { volumes_left: None };
        // Never on a worker, see `remains_beside`.
        let container_id = match remains {
            MemberRemains::NotTheMembers(_) => return Ok(nothing_left),
            MemberRemains::ContainerAndVolume { .. } => {
                return self
                    .remove_container_of_member(member.node_id, name, remains.container_id(member))
                    .await;
            }
            MemberRemains::ContainerOnly { container_id } => container_id,
        };
        let Some(docker) = self.docker.get() else {
            return Ok(RemovedContainer::NoLocalDaemon);
        };
        // One that was replaced meanwhile is gone, and its name is not the
        // member's any more. One that was renamed stays, and is an error.
        remove_service_container_only(docker, name, container_id).await?;
        Ok(nothing_left)
    }

    /// Refuse to build cluster `service` with the containers `planned`, where
    /// another service on a container's node has its name. Asked before
    /// anything of the cluster is removed. No service takes a name of a cluster
    /// that exists, so nothing has to be locked.
    ///
    /// Reads the database only, so it can run in a transaction. What it cannot
    /// tell, [`Self::refuse_names_on_shared_machines`] does.
    pub(super) async fn refuse_taken_member_names<C: sea_orm::ConnectionTrait>(
        &self,
        db: &C,
        service: &external_services::Model,
        planned: &[PlannedContainer],
    ) -> Result<(), ExternalServiceError> {
        let others =
            containers_of_others(db, &self.encryption_service, service.id, planned).await?;
        refuse_taken_names(service.id, &service.name, planned, &others)
    }

    /// [`Self::refuse_taken_member_names`], also where the other service is
    /// on another node of the same machine: a worker's agent may run on this
    /// very server. Asks Docker and the workers, so no transaction may be open.
    pub(super) async fn refuse_names_on_shared_machines(
        &self,
        service: &external_services::Model,
        planned: &[PlannedContainer],
    ) -> Result<(), ExternalServiceError> {
        let others = containers_of_others(
            self.db.as_ref(),
            &self.encryption_service,
            service.id,
            planned,
        )
        .await?;
        for (name, node_id) in planned {
            let others = holders_of(&others, name, *node_id);
            if others.is_empty() {
                continue;
            }
            let mut found = self.container_under(*node_id, name).await?;
            let holder = self
                .on_the_same_machine(others, *node_id, name, &mut found)
                .await
                .into_iter()
                .next();
            if let Some(holder) = holder {
                return Err(name_taken(service.id, &service.name, &holder));
            }
        }
        Ok(())
    }
}

/// Why the volume of one of `members` cannot be removed, by what `remains`.
pub(super) fn volume_to_keep(
    members: &[service_members::Model],
    remains: &HashMap<i32, MemberRemains>,
) -> Option<String> {
    members.iter().find_map(|member| {
        let kept = remains.get(&member.id)?.kept_volume(member.into())?;
        Some(format!(
            "the data volume {kept} may be another service's and cannot be cleared"
        ))
    })
}

/// The name of a container a cluster is to have, and the node it goes to.
pub(super) type PlannedContainer = (String, Option<i32>);

/// The containers of `members` in a cluster named `cluster`, whose `ordinals`
/// are in the same order.
pub(super) fn planned_containers(
    cluster: &str,
    members: &[ClusterMemberRequest],
    ordinals: &[i32],
) -> Vec<PlannedContainer> {
    members
        .iter()
        .zip(ordinals)
        .map(|(member, &ordinal)| {
            let name = if is_role_monitor(&member.role) {
                postgres_cluster_monitor_container_name(cluster)
            } else {
                postgres_cluster_member_container_name(cluster, ordinal)
            };
            (name, member.node_id)
        })
        .collect()
}

/// The services, other than `service_id`, that can have a container under the
/// name of one of `containers` on some machine.
async fn containers_of_others<C: sea_orm::ConnectionTrait>(
    db: &C,
    encryption: &temps_core::EncryptionService,
    service_id: i32,
    containers: &[PlannedContainer],
) -> Result<Vec<ContainerNameHolder>, ExternalServiceError> {
    let names: Vec<String> = containers.iter().map(|(name, _)| name.clone()).collect();
    let mut holders =
        container_name_holders(db, encryption, &names, Some(service_id), None).await?;
    holders.retain(ContainerNameHolder::may_have_a_container);
    Ok(holders)
}

/// The containers of the monitors among `members`, whose name has no number.
pub(super) fn planned_monitors(
    cluster: &str,
    members: &[ClusterMemberRequest],
) -> Vec<PlannedContainer> {
    members
        .iter()
        .filter(|member| is_role_monitor(&member.role))
        .map(|member| {
            (
                postgres_cluster_monitor_container_name(cluster),
                member.node_id,
            )
        })
        .collect()
}

/// Refuse the `planned` containers of cluster `service_id` if one of `holders`
/// can have a container of the name on the same node.
pub(super) fn refuse_taken_names<'a>(
    service_id: i32,
    service_name: &str,
    planned: impl IntoIterator<Item = &'a PlannedContainer>,
    holders: &[ContainerNameHolder],
) -> Result<(), ExternalServiceError> {
    for (name, node_id) in planned {
        let taken = holders.iter().find(|holder| {
            holder.may_have_a_container() && holder.container == *name && holder.node_id == *node_id
        });
        if let Some(holder) = taken {
            return Err(name_taken(service_id, service_name, holder));
        }
    }
    Ok(())
}

fn name_taken(
    service_id: i32,
    service_name: &str,
    holder: &ContainerNameHolder,
) -> ExternalServiceError {
    info!(
        service_id,
        container = %holder.container,
        owner = %holder.owner,
        "Refusing to rebuild a cluster: another service has a member's container name"
    );
    ExternalServiceError::ServiceContainerNameConflict {
        name: service_name.to_string(),
        container: holder.container.clone(),
        owner: Box::new(holder.owner.clone()),
        advice: RECREATE_WITH_ANOTHER_NAME,
    }
}

#[cfg(test)]
mod tests;
