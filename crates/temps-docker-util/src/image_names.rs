// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The names of uploaded images, and removing single names from them.
//!
//! Temps imports an uploaded image under one name, its own
//! ([`crate::image_archive`]). An image imported by an older version can carry
//! further names. [`names_of_uploads`] lists them, the caller decides, and
//! [`remove_names`] takes away the ones it no longer wants. An image whose
//! deployments know it by such a name gets one of Temps' own for them first,
//! with [`give_upload_name`].
//!
//! Only names go, never an image: Docker deletes an image with its last name,
//! so an image gets a name of Temps' own before it loses its last other one.
//! A name is kept when it no longer names the image the caller looked at, and
//! when any container, running or stopped, was created from it. The containers
//! of the image's own deployments do not count: Docker runs and restarts them
//! by the image's ID, and their deployments have another name for it by now.
//!
//! Docker removes a name by its text, with no condition on the image behind
//! it. If something moves a name in the moment between the check and the
//! removal, the new name is lost and Docker fetches that image again when it
//! is next needed.

use std::collections::{HashMap, HashSet};

use bollard::errors::Error as DockerError;
use bollard::query_parameters::{
    InspectContainerOptions, ListContainersOptions, ListImagesOptions, RemoveImageOptions,
    TagImageOptions,
};
use bollard::Docker;
use serde::{Deserialize, Serialize};

use crate::error::DockerUtilError;
use crate::image_reference::canonical_image_reference;

/// Every name Temps gives a local image that did not come from a registry
/// starts with this. No registry answers to it.
pub const OWN_IMAGE_PREFIX: &str = "temps.internal/";

/// Label of a container Temps started for a deployment, with its ID.
pub const DEPLOYMENT_CONTAINER_LABEL: &str = "sh.temps.deploy_id";

/// Most images or names one call accepts. Callers with more split them.
pub const MAX_IMAGE_NAMES_BATCH: usize = 500;

/// An image and the names Docker has for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedImage {
    /// As the daemon that holds it reports it. Another daemon can have another
    /// ID for the same image.
    pub image_id: String,
    pub names: Vec<String>,
}

/// One name of one image.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImageName {
    pub name: String,
    pub image_id: String,
    /// Deployments that ran this image under this name and have another one
    /// for it now. Their containers run by the image's ID, so they do not keep
    /// the name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deployments: Vec<i32>,
}

/// What happened to one [`ImageName`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NameRemoval {
    /// The name is gone; the image is still there.
    Removed,
    /// The name was already gone.
    Absent,
    /// A container was created from this name.
    InUse { container: String },
    /// The name belongs to another image now.
    Moved,
    /// Docker did not do it.
    Failed { reason: String },
}

/// Whether `name` is one only Temps gives to an image.
pub fn is_own_name(name: &str) -> bool {
    name.starts_with(OWN_IMAGE_PREFIX)
}

/// Whether `name` is the one Temps gave to an uploaded image:
/// `temps.internal/project-<id>/environment-<id>/upload-<random>:<tag>`.
/// Nobody else can choose such a name, so it proves what the image is, even
/// where the daemon has another ID for it than the one that was recorded.
fn is_upload_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(OWN_IMAGE_PREFIX) else {
        return false;
    };
    let mut parts = rest.split('/');
    let numbered = |part: Option<&str>, prefix: &str| {
        part.and_then(|part| part.strip_prefix(prefix))
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    };
    numbered(parts.next(), "project-")
        && numbered(parts.next(), "environment-")
        && parts.next().is_some_and(|part| part.starts_with("upload-"))
        && parts.next().is_none()
}

/// Give an uploaded image the name Temps has for it in this environment, and
/// return it. The same image gets the same name each time.
pub async fn give_upload_name(
    docker: &Docker,
    image_id: &str,
    project_id: i32,
    environment_id: i32,
) -> Result<String, DockerUtilError> {
    let repository = format!(
        "{OWN_IMAGE_PREFIX}project-{project_id}/environment-{environment_id}/upload-{}",
        image_id.trim_start_matches("sha256:")
    );
    docker
        .tag_image(
            image_id,
            Some(TagImageOptions {
                repo: Some(repository.clone()),
                tag: Some("immutable".to_string()),
            }),
        )
        .await
        .map_err(|source| DockerUtilError::ImageInventory {
            operation: "name an uploaded image",
            source,
        })?;
    Ok(format!("{repository}:immutable"))
}

/// The images on this daemon that were uploaded to Temps, with their names:
/// those with one of `image_ids`, and those with a name Temps gives only to
/// an uploaded image.
pub async fn names_of_uploads(
    docker: &Docker,
    image_ids: &[String],
) -> Result<Vec<NamedImage>, DockerUtilError> {
    check_batch(image_ids.len())?;
    let wanted: HashSet<&str> = image_ids.iter().map(String::as_str).collect();
    let images = docker
        .list_images(None::<ListImagesOptions>)
        .await
        .map_err(|source| DockerUtilError::ImageInventory {
            operation: "list the images of the Docker daemon",
            source,
        })?;
    Ok(images
        .into_iter()
        .filter(|image| {
            wanted.contains(image.id.as_str())
                || image.repo_tags.iter().any(|name| is_upload_name(name))
        })
        .map(|image| NamedImage {
            image_id: image.id,
            names: image
                .repo_tags
                .into_iter()
                .filter(|name| !name.contains("<none>"))
                .collect(),
        })
        .collect())
}

/// Remove each of `names` from its image, and answer for each in order.
///
/// Nothing is removed when the containers cannot be read.
pub async fn remove_names(
    docker: &Docker,
    names: &[ImageName],
) -> Result<Vec<NameRemoval>, DockerUtilError> {
    check_batch(names.len())?;
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let used = names_containers_use(docker).await?;
    let mut answers = Vec::with_capacity(names.len());
    for name in names {
        answers.push(match remove_name(docker, name, &used).await {
            Ok(answer) => answer,
            Err(error) => NameRemoval::Failed {
                reason: error.to_string(),
            },
        });
    }
    Ok(answers)
}

fn check_batch(requested: usize) -> Result<(), DockerUtilError> {
    if requested > MAX_IMAGE_NAMES_BATCH {
        return Err(DockerUtilError::ImageBatchTooLarge {
            requested,
            max: MAX_IMAGE_NAMES_BATCH,
        });
    }
    Ok(())
}

/// A container that was created from an image name.
struct NameUser {
    container: String,
    /// The image it runs, whatever the name stands for now.
    image_id: Option<String>,
    deployment: Option<i32>,
}

/// The image name each container, running or stopped, was created from. The
/// container list is not enough: it shows an ID once the name has moved.
async fn names_containers_use(
    docker: &Docker,
) -> Result<HashMap<String, Vec<NameUser>>, DockerUtilError> {
    let failed = |operation| move |source| DockerUtilError::ImageInventory { operation, source };
    let containers = docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            ..Default::default()
        }))
        .await
        .map_err(failed("list the containers of the Docker daemon"))?;
    let mut used: HashMap<String, Vec<NameUser>> = HashMap::new();
    for id in containers.into_iter().filter_map(|container| container.id) {
        let container = match docker
            .inspect_container(&id, None::<InspectContainerOptions>)
            .await
        {
            Ok(container) => container,
            Err(error) if is_not_found(&error) => continue,
            Err(error) => {
                return Err(failed("read which image a container was created from")(
                    error,
                ))
            }
        };
        let Some(config) = container.config else {
            continue;
        };
        if let Some(image) = config.image {
            let user = NameUser {
                container: container
                    .name
                    .map(|name| name.trim_start_matches('/').to_string())
                    .unwrap_or(id),
                image_id: container.image,
                deployment: config
                    .labels
                    .and_then(|labels| labels.get(DEPLOYMENT_CONTAINER_LABEL)?.parse().ok()),
            };
            used.entry(canonical_image_reference(&image))
                .or_default()
                .push(user);
        }
    }
    Ok(used)
}

async fn remove_name(
    docker: &Docker,
    name: &ImageName,
    used: &HashMap<String, Vec<NameUser>>,
) -> Result<NameRemoval, DockerError> {
    if is_own_name(&name.name) {
        return Ok(NameRemoval::Failed {
            reason: "it is a name Temps itself gave".to_string(),
        });
    }
    let its_own = |user: &&NameUser| {
        user.image_id.as_deref() == Some(name.image_id.as_str())
            && user
                .deployment
                .is_some_and(|deployment| name.deployments.contains(&deployment))
    };
    if let Some(user) = used
        .get(&canonical_image_reference(&name.name))
        .and_then(|users| users.iter().find(|user| !its_own(user)))
    {
        return Ok(NameRemoval::InUse {
            container: user.container.clone(),
        });
    }
    let image = match docker.inspect_image(&name.name).await {
        Ok(image) => image,
        Err(error) if is_not_found(&error) => return Ok(NameRemoval::Absent),
        Err(error) => return Err(error),
    };
    if image.id.as_deref() != Some(name.image_id.as_str()) {
        return Ok(NameRemoval::Moved);
    }
    if !image
        .repo_tags
        .unwrap_or_default()
        .iter()
        .any(|other| *other != name.name)
    {
        docker
            .tag_image(
                &name.image_id,
                Some(TagImageOptions {
                    repo: Some(format!(
                        "{OWN_IMAGE_PREFIX}uploaded/{}",
                        name.image_id.trim_start_matches("sha256:")
                    )),
                    tag: Some("kept".to_string()),
                }),
            )
            .await?;
    }
    match docker
        .remove_image(
            &name.name,
            Some(RemoveImageOptions {
                force: false,
                noprune: true,
                ..Default::default()
            }),
            None,
        )
        .await
    {
        Ok(_) => Ok(NameRemoval::Removed),
        Err(error) if is_not_found(&error) => Ok(NameRemoval::Absent),
        Err(error) => Err(error),
    }
}

fn is_not_found(error: &DockerError) -> bool {
    matches!(
        error,
        DockerError::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

#[cfg(test)]
mod tests;
