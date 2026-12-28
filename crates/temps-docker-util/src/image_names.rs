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
//! it, and does not say when a container is created. Both are therefore looked
//! at again right before each removal. What remains is the time of one request:
//! a container created from the name just then runs on without it, and a name
//! moved to another image just then is taken from that image, which Docker
//! deletes if it has no other name and no container.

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
        .map_err(|source| DockerUtilError::ImageNaming {
            operation: "give an uploaded image the name",
            name: repository.clone(),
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
    let mut used = NamesInUse::default();
    used.refresh(docker).await?;
    let mut answers = Vec::with_capacity(names.len());
    for name in names {
        answers.push(match remove_name(docker, name, &mut used).await {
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
#[derive(Default)]
struct NamesInUse {
    users: HashMap<String, Vec<NameUser>>,
    /// A container keeps what it was created from, so each is read once.
    read: HashSet<String>,
}

impl NamesInUse {
    /// Read the containers that were created since the last time.
    async fn refresh(&mut self, docker: &Docker) -> Result<(), DockerUtilError> {
        let failed =
            |operation| move |source| DockerUtilError::ImageInventory { operation, source };
        let containers = docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                ..Default::default()
            }))
            .await
            .map_err(failed("list the containers of the Docker daemon"))?;
        for id in containers.into_iter().filter_map(|container| container.id) {
            if self.read.contains(&id) {
                continue;
            }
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
            self.read.insert(id.clone());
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
                self.users
                    .entry(canonical_image_reference(&image))
                    .or_default()
                    .push(user);
            }
        }
        Ok(())
    }

    /// The answer when a container needs `name`. Those of the deployments that
    /// have another name for the image do not.
    fn answer(&self, name: &ImageName) -> Option<NameRemoval> {
        let its_own = |user: &NameUser| {
            user.image_id.as_deref() == Some(name.image_id.as_str())
                && user
                    .deployment
                    .is_some_and(|deployment| name.deployments.contains(&deployment))
        };
        self.users
            .get(&canonical_image_reference(&name.name))
            .and_then(|users| users.iter().find(|user| !its_own(user)))
            .map(|user| NameRemoval::InUse {
                container: user.container.clone(),
            })
    }
}

/// The names of the image `name` is a name of, that one first as Docker spells
/// it; or why there is nothing to remove. An ID or a digest is not a name.
async fn names_with(
    docker: &Docker,
    name: &ImageName,
) -> Result<Result<Vec<String>, NameRemoval>, DockerUtilError> {
    let image = match docker.inspect_image(&name.name).await {
        Ok(image) => image,
        Err(error) if is_not_found(&error) => return Ok(Err(NameRemoval::Absent)),
        Err(source) => {
            return Err(DockerUtilError::ImageNaming {
                operation: "read the image named",
                name: name.name.clone(),
                source,
            })
        }
    };
    if image.id.as_deref() != Some(name.image_id.as_str()) {
        return Ok(Err(NameRemoval::Moved));
    }
    let asked = canonical_image_reference(&name.name);
    let (mut names, others): (Vec<_>, Vec<_>) = image
        .repo_tags
        .unwrap_or_default()
        .into_iter()
        .partition(|other| canonical_image_reference(other) == asked);
    if names.is_empty() {
        return Ok(Err(NameRemoval::Absent));
    }
    names.extend(others);
    Ok(Ok(names))
}

async fn remove_name(
    docker: &Docker,
    name: &ImageName,
    used: &mut NamesInUse,
) -> Result<NameRemoval, DockerUtilError> {
    if is_own_name(&name.name) {
        return Ok(NameRemoval::Failed {
            reason: "it is a name Temps itself gave".to_string(),
        });
    }
    if let Some(answer) = used.answer(name) {
        return Ok(answer);
    }
    match names_with(docker, name).await? {
        Err(nothing) => return Ok(nothing),
        Ok(names) if names.len() == 1 => {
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
                .await
                .map_err(|source| DockerUtilError::ImageNaming {
                    operation: "give one of Temps' names to the image named",
                    name: name.name.clone(),
                    source,
                })?;
        }
        Ok(_) => {}
    }
    used.refresh(docker).await?;
    if let Some(answer) = used.answer(name) {
        return Ok(answer);
    }
    // Last, so that as little as possible can happen before the removal.
    let names = match names_with(docker, name).await? {
        Ok(names) if names.len() > 1 => names,
        Ok(_) => {
            return Ok(NameRemoval::Failed {
                reason: "it is the only name of the image".to_string(),
            })
        }
        Err(nothing) => return Ok(nothing),
    };
    match docker
        .remove_image(
            &names[0],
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
        Err(source) => Err(DockerUtilError::ImageNaming {
            operation: "remove the image name",
            name: name.name.clone(),
            source,
        }),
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
mod tests {
    use super::*;
    use crate::pull::{pull_image, PullSpec};
    use crate::test_support::{
        commit_unique_image, docker_or_skip, force_remove_image, remove_container, unique_name,
        TEST_IMAGE,
    };

    #[test]
    fn only_temps_names_of_uploads_prove_an_upload() {
        for name in [
            "temps.internal/project-7/environment-11/upload-0ab1:immutable",
            "temps.internal/project-7/environment-11/upload-0ab1:other",
        ] {
            assert!(is_upload_name(name), "{name}");
        }
        for name in [
            "temps.internal/project-7/environment-11/claim-0ab1:immutable",
            "temps.internal/project-/environment-11/upload-0ab1:immutable",
            "temps.internal/project-7/environment-x/upload-0ab1:immutable",
            "temps.internal/project-7/environment-11/upload-0ab1/more:1",
            "temps.internal/uploaded/0ab1:kept",
            "registry.example.com/project-7/environment-11/upload-0ab1:1",
            "node:22",
        ] {
            assert!(!is_upload_name(name), "{name}");
        }
    }

    /// The daemon, with the test image on it, or `None` when there is none.
    async fn daemon(test: &str) -> Option<Docker> {
        let docker = docker_or_skip(test).await?;
        if let Err(error) = pull_image(&docker, PullSpec::new(TEST_IMAGE)).await {
            println!("Could not pull the test image, skipping {test}: {error}");
            return None;
        }
        Some(docker)
    }

    async fn tag(docker: &Docker, image: &str, name: &str) {
        let (repository, tag) = name.rsplit_once(':').expect("a tag");
        docker
            .tag_image(
                image,
                Some(TagImageOptions {
                    repo: Some(repository.to_string()),
                    tag: Some(tag.to_string()),
                }),
            )
            .await
            .expect("name the test image");
    }

    async fn names_of(docker: &Docker, image: &str) -> Vec<String> {
        let mut names = docker
            .inspect_image(image)
            .await
            .expect("the image is still there")
            .repo_tags
            .unwrap_or_default();
        names.sort();
        names
    }

    async fn create_from(docker: &Docker, container: &str, image: &str) {
        docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(container)
                        .build(),
                ),
                bollard::models::ContainerCreateBody {
                    image: Some(image.to_string()),
                    cmd: Some(vec!["true".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .expect("create the test container");
    }

    /// Of an uploaded image's names, only the ones asked for go: not Temps' own,
    /// not one a container was created from, not one that names another image by
    /// now. Images and containers stay.
    #[tokio::test]
    async fn only_the_names_asked_for_go() {
        let Some(docker) = daemon("only_the_names_asked_for_go").await else {
            return;
        };
        let unique = unique_name("names");
        let own = format!("temps.internal/project-1/environment-2/upload-{unique}:immutable");
        let [spare, second, used, moved] =
            ["spare", "second", "used", "moved"].map(|name| format!("{unique}-{name}:1"));
        let other = format!("{unique}-other:1");
        let [container, former] = ["container", "former"].map(|name| format!("{unique}-{name}"));

        commit_unique_image(&docker, &own, [])
            .await
            .expect("an uploaded image");
        commit_unique_image(&docker, &other, [])
            .await
            .expect("another image");
        for name in [&spare, &second, &used] {
            tag(&docker, &own, name).await;
        }
        // Created from this name while it named the other image. The container
        // list shows only an ID for it once the name has moved.
        tag(&docker, &other, &moved).await;
        create_from(&docker, &former, &moved).await;
        tag(&docker, &own, &moved).await;
        create_from(&docker, &container, &used).await;
        let id = |image: String| {
            let docker = docker.clone();
            async move {
                let image = docker.inspect_image(&image).await.expect("an image");
                image.id.expect("an image ID")
            }
        };
        let (uploaded, others) = (id(own.clone()).await, id(other.clone()).await);

        let by_id = names_of_uploads(&docker, std::slice::from_ref(&others)).await;
        let asked = |name: &str, image_id: &str| ImageName {
            name: name.to_string(),
            image_id: image_id.to_string(),
            deployments: Vec::new(),
        };
        let answers = remove_names(
            &docker,
            &[
                asked(&spare, &uploaded),
                asked(&second, &others),
                asked(&used, &uploaded),
                asked(&moved, &uploaded),
                asked(&format!("{unique}-absent:1"), &uploaded),
                asked(&own, &uploaded),
                asked(&uploaded, &uploaded),
            ],
        )
        .await;
        let left = names_of(&docker, &uploaded).await;
        let others_left = names_of(&docker, &others).await;

        for name in [&container, &former] {
            remove_container(&docker, name).await;
        }
        for name in [&spare, &second, &used, &moved, &other, &own] {
            force_remove_image(&docker, name).await;
        }

        // Found by its ID, and the upload by its name alone.
        let by_id = by_id.expect("list the images");
        let names = |image: &str| {
            let mut names = by_id
                .iter()
                .find(|listed| listed.image_id == image)
                .expect("the image is listed")
                .names
                .clone();
            names.sort();
            names
        };
        assert_eq!(names(&others), std::slice::from_ref(&other));
        let mut all = vec![
            spare.clone(),
            second.clone(),
            used.clone(),
            moved.clone(),
            own.clone(),
        ];
        all.sort();
        assert_eq!(names(&uploaded), all);

        let answers = answers.expect("remove the names");
        assert_eq!(answers[0], NameRemoval::Removed);
        assert_eq!(answers[1], NameRemoval::Moved);
        assert_eq!(answers[2], NameRemoval::InUse { container });
        assert_eq!(answers[3], NameRemoval::InUse { container: former });
        assert_eq!(answers[4], NameRemoval::Absent);
        assert!(matches!(answers[5], NameRemoval::Failed { .. }));
        assert_eq!(answers[6], NameRemoval::Absent, "an ID is not a name");
        all.retain(|name| *name != spare);
        assert_eq!(left, all);
        assert_eq!(others_left, [other]);
    }

    /// Docker deletes an image with its last name, so an image gets one of Temps'
    /// names before that goes, however the name is spelled. A name a container was
    /// created from after the first look stays.
    #[tokio::test]
    async fn an_image_never_loses_its_last_name() {
        let Some(docker) = daemon("an_image_never_loses_its_last_name").await else {
            return;
        };
        let short = unique_name("last");
        let name = format!("{short}:latest");
        commit_unique_image(&docker, &name, [])
            .await
            .expect("a test image");
        let image_id = docker
            .inspect_image(&name)
            .await
            .expect("the test image")
            .id
            .expect("an image ID");

        let asked = ImageName {
            name: short.clone(),
            image_id: image_id.clone(),
            deployments: Vec::new(),
        };
        let mut used = NamesInUse::default();
        used.refresh(&docker).await.expect("read the containers");
        let container = format!("{short}-container");
        create_from(&docker, &container, &name).await;
        let late = remove_name(&docker, &asked, &mut used).await;
        let after_late = names_of(&docker, &image_id).await;
        remove_container(&docker, &container).await;

        let answers = remove_names(&docker, &[asked]).await;
        let left = names_of(&docker, &image_id).await;
        for name in left.iter().chain([&name]) {
            force_remove_image(&docker, name).await;
        }

        assert_eq!(late.expect("look"), NameRemoval::InUse { container });
        assert!(after_late.contains(&name), "{after_late:?}");
        assert_eq!(answers.expect("remove the name"), [NameRemoval::Removed]);
        assert_eq!(left.len(), 1);
        assert!(is_own_name(&left[0]), "{left:?}");
    }

    #[tokio::test]
    async fn a_call_takes_a_limited_batch() {
        let Some(docker) = docker_or_skip("a_call_takes_a_limited_batch").await else {
            return;
        };
        let name = ImageName {
            name: "app:1".to_string(),
            image_id: "sha256:aa".to_string(),
            deployments: Vec::new(),
        };
        assert!(matches!(
            remove_names(&docker, &vec![name; MAX_IMAGE_NAMES_BATCH + 1]).await,
            Err(DockerUtilError::ImageBatchTooLarge { .. })
        ));
    }
}
