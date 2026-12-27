// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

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
