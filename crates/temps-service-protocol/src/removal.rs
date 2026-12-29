// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing a service container and its data volumes, and what a node agent
//! answers to it.
//!
//! # By name
//!
//! `DELETE /agent/services/{name}` removes whatever container has the name. Its
//! answer is one text. An agent whose Docker removed the container and not
//! its data volumes says so in it, and still answers success: the container is
//! gone, and only a caller that keeps a record of the service can come back for
//! the volumes. A control plane that does not know the text reads a removal, as
//! it always did.
//!
//! # By identity
//!
//! A name can belong to another container by the time a removal arrives, and
//! that container's data volume has the same name as the old one's. Docker
//! never gives an ID twice, so [`remove_service_container`] compares it first
//! and then stops and removes by the ID alone. An agent serves it at
//! [`SERVICE_CONTAINER_ROUTE`], a route of its own: an older agent refuses it,
//! where it would ignore an ID sent with the removal by name.

use bollard::query_parameters::{
    InspectContainerOptions, RemoveContainerOptions, RemoveVolumeOptions, StopContainerOptions,
};
use bollard::Docker;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use utoipa::ToSchema;

use crate::is_container_missing;

/// The ID to give for a container that is known to be gone while the ID it had
/// is not: Docker gives this one to none. The removal then touches no container.
/// It clears the data volume while the name is free, and leaves it alone once
/// another container has the name.
pub const GONE_CONTAINER_ID: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// The agent's route that removes a service container by its identity.
pub const SERVICE_CONTAINER_ROUTE: &str = "/agent/services/{name}/containers/{container_id}";

/// [`SERVICE_CONTAINER_ROUTE`] of container `container_id`, named
/// `container_name`.
pub fn service_container_path(container_name: &str, container_id: &str) -> String {
    format!("/agent/services/{container_name}/containers/{container_id}")
}

/// What became of a container that was to be removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ContainerRemoval {
    /// It was removed. `volumes_left` names the data volumes that Docker did
    /// not remove, and why.
    Removed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        volumes_left: Option<String>,
    },
    /// There was no such container to remove: none has the name, or something
    /// else removed it first, in which case another may have the name by now.
    /// `volumes_left` as above.
    Absent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        volumes_left: Option<String>,
    },
    /// The container is gone and its name belongs to `container_id` now.
    /// Nothing was touched: neither that container nor the volumes, which are
    /// its own by name.
    Replaced { container_id: String },
}

/// Why a container was not removed.
#[derive(Debug, thiserror::Error)]
pub enum RemovalError {
    #[error("could not look up container '{container}': {source}")]
    LookUp {
        container: String,
        source: bollard::errors::Error,
    },
    #[error("Docker gave no ID for container '{container}'")]
    NoId { container: String },
    #[error(
        "container {container_id} is not called '{container_name}' any more but '{found_name}': \
         someone renamed it, so it and its data are kept. Remove it by hand once it is not needed"
    )]
    Renamed {
        container_name: String,
        container_id: String,
        found_name: String,
    },
    #[error("could not remove container '{container_name}' ({container_id}): {source}")]
    Remove {
        container_name: String,
        container_id: String,
        source: bollard::errors::Error,
    },
}

/// A container as Docker has it now.
struct Found {
    id: String,
    name: String,
    volumes: BTreeSet<String>,
}

/// The container Docker finds by `reference`, a name or an ID.
async fn look_up(docker: &Docker, reference: &str) -> Result<Option<Found>, RemovalError> {
    let info = match docker
        .inspect_container(reference, None::<InspectContainerOptions>)
        .await
    {
        Ok(info) => info,
        Err(error) if is_container_missing(&error) => return Ok(None),
        Err(source) => {
            return Err(RemovalError::LookUp {
                container: reference.to_string(),
                source,
            })
        }
    };
    Ok(Some(Found {
        id: info.id.ok_or_else(|| RemovalError::NoId {
            container: reference.to_string(),
        })?,
        name: info
            .name
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_string(),
        volumes: info
            .mounts
            .unwrap_or_default()
            .into_iter()
            .filter_map(|mount| mount.name)
            .collect(),
    }))
}

/// Remove service container `container_name` and its data volumes from this
/// host, only if it is still container `expected_id`.
///
/// The name is looked up once. Everything after that names the container by its
/// ID, so one that takes the name meanwhile is never stopped or removed. A
/// volume has no ID, only a name that a replacement uses too: it is removed only
/// when the container that matched had it mounted, or when no container has the
/// name. It is never forced, so Docker keeps one that any container, running or
/// not, was created with. The caller must keep a create from taking the name
/// until this returns.
///
/// Without `expected_id` (Temps never learned it) the container that has the
/// name now is the one removed.
///
/// `container_removed` is called once this has removed the container, before it
/// clears the volumes.
///
/// Can be repeated: one that stopped halfway finds no container the next time
/// and clears the volume.
pub async fn remove_service_container(
    docker: &Docker,
    container_name: &str,
    expected_id: Option<&str>,
    container_removed: impl FnOnce(),
) -> Result<ContainerRemoval, RemovalError> {
    let data = DataVolumes::Remove;
    remove(docker, container_name, expected_id, data, container_removed).await
}

/// [`remove_service_container`] of container `expected_id`, leaving every
/// volume: they may be another service's.
pub async fn remove_service_container_only(
    docker: &Docker,
    container_name: &str,
    expected_id: &str,
) -> Result<ContainerRemoval, RemovalError> {
    let data = DataVolumes::Keep;
    remove(docker, container_name, Some(expected_id), data, || {}).await
}

/// What a removal does with the container's data volumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataVolumes {
    Remove,
    Keep,
}

async fn remove(
    docker: &Docker,
    container_name: &str,
    expected_id: Option<&str>,
    data: DataVolumes,
    container_removed: impl FnOnce(),
) -> Result<ContainerRemoval, RemovalError> {
    let data_volume = format!("{container_name}_data");
    let found = look_up(docker, container_name).await?;
    let matches = |found: &Found| expected_id.is_none_or(|expected| expected == found.id);
    match found {
        Some(mut found) if matches(&found) => {
            // Its own shutdown first; the removal below is forced either way.
            if let Err(error) = docker
                .stop_container(&found.id, None::<StopContainerOptions>)
                .await
            {
                tracing::debug!(container = %container_name, container_id = %found.id, %error, "Could not stop a service container before removing it");
            }
            let removed = docker
                .remove_container(
                    &found.id,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
            let already_gone = match removed {
                Ok(()) => false,
                Err(error) if is_container_missing(&error) => true,
                Err(source) => {
                    return Err(RemovalError::Remove {
                        container_name: container_name.to_string(),
                        container_id: found.id,
                        source,
                    })
                }
            };
            if !already_gone {
                container_removed();
            }
            if data == DataVolumes::Keep {
                found.volumes.clear();
            } else if expected_id.is_none() {
                found.volumes.insert(data_volume);
            }
            let volumes_left = volumes_left(docker, container_name, found.volumes).await;
            Ok(if already_gone {
                ContainerRemoval::Absent { volumes_left }
            } else {
                ContainerRemoval::Removed { volumes_left }
            })
        }
        found => {
            // Not under its name, but is it gone? One that was renamed is not.
            if let Some(expected) = expected_id {
                if let Some(renamed) = look_up(docker, expected)
                    .await?
                    .filter(|renamed| renamed.id == expected)
                {
                    return Err(RemovalError::Renamed {
                        container_name: container_name.to_string(),
                        container_id: renamed.id,
                        found_name: renamed.name,
                    });
                }
            }
            match found {
                Some(other) => Ok(ContainerRemoval::Replaced {
                    container_id: other.id,
                }),
                None if data == DataVolumes::Keep => {
                    Ok(ContainerRemoval::Absent { volumes_left: None })
                }
                None => Ok(ContainerRemoval::Absent {
                    volumes_left: volumes_left(docker, container_name, [data_volume]).await,
                }),
            }
        }
    }
}

async fn volumes_left(
    docker: &Docker,
    container_name: &str,
    volumes: impl IntoIterator<Item = String>,
) -> Option<String> {
    clear_volumes(docker, container_name, volumes)
        .await
        .err()
        .map(|left| left.to_string())
}

/// A data volume Docker did not remove.
#[derive(Debug, thiserror::Error)]
#[error("'{volume}' ({source})")]
pub struct VolumeLeft {
    volume: String,
    source: bollard::errors::Error,
}

/// The data volumes that are still there after a service's removal, by name.
#[derive(Debug, thiserror::Error)]
#[error("{}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "))]
pub struct VolumesLeft(Vec<VolumeLeft>);

/// Remove the data volumes of service `name`, whose container is gone. `Err`
/// names the ones that are still there and why; a volume that was not there is
/// none of them. Every volume is tried, and none is forced.
pub async fn clear_volumes(
    docker: &Docker,
    name: &str,
    volume_names: impl IntoIterator<Item = String>,
) -> Result<(), VolumesLeft> {
    let mut left = Vec::new();
    for volume_name in volume_names {
        match docker
            .remove_volume(&volume_name, None::<RemoveVolumeOptions>)
            .await
        {
            Ok(()) => {
                tracing::info!(service = %name, volume = %volume_name, "Service data volume removed");
            }
            Err(error) if is_container_missing(&error) => {}
            Err(source) => {
                tracing::error!(service = %name, volume = %volume_name, "Failed to remove a service's data volume: {}", source);
                left.push(VolumeLeft {
                    volume: volume_name,
                    source,
                });
            }
        }
    }
    if left.is_empty() {
        Ok(())
    } else {
        left.sort_by(|a, b| a.volume.cmp(&b.volume));
        Err(VolumesLeft(left))
    }
}

/// The answer to a removal that left nothing behind.
pub const REMOVED: &str = "removed with its data volumes";

/// The answer of an agent from before it told the two apart: the container is
/// gone, and a volume it could not remove is only in its own log. It counts as a
/// removal, and nothing more is asked: the container's name is free from then
/// on, so another request for it could find another service's container.
const REMOVED_UNCHECKED: &str = "removed";

const REMOVED_KEEPING_VOLUMES: &str = "removed, but data volumes are left: ";

/// The answer to a removal of the container that left `volumes`, each with the
/// reason.
pub fn removed_keeping_volumes(volumes: &str) -> String {
    format!("{REMOVED_KEEPING_VOLUMES}{volumes}")
}

/// The volumes a removal answered with `answer` left behind, if any.
pub fn volumes_kept(answer: &str) -> Option<&str> {
    answer.strip_prefix(REMOVED_KEEPING_VOLUMES)
}

/// Whether `answer` leaves open that a data volume is still there, because the
/// agent is too old to say. Only updating the agent changes that. Never ask it
/// to remove the same name again to find out: that name may be another service's
/// by then.
pub fn volumes_unchecked(answer: &str) -> bool {
    answer == REMOVED_UNCHECKED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_answer_that_names_volumes_left_some() {
        let left = "'orders_data' (volume is in use)";
        assert_eq!(volumes_kept(&removed_keeping_volumes(left)), Some(left));
        for answer in [REMOVED, "already absent", ""] {
            assert_eq!(volumes_kept(answer), None, "{answer}");
        }
    }

    #[test]
    fn only_an_older_agents_answer_leaves_the_volumes_open() {
        assert!(volumes_unchecked("removed"));
        let kept = removed_keeping_volumes("'orders_data' (volume is in use)");
        for answer in [REMOVED, "already absent", kept.as_str()] {
            assert!(!volumes_unchecked(answer), "{answer}");
        }
    }
}
