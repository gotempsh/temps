// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared by the Docker-backed tests: they skip when no daemon answers, and
//! name and remove only their own resources.

use bollard::errors::Error as DockerError;
use bollard::models::ContainerCreateBody;
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, InspectContainerOptions, RemoveContainerOptions,
    StartContainerOptions,
};
use bollard::Docker;

use crate::pull::{pull_image, PullSpec};

pub(crate) const TEST_IMAGE: &str = "busybox:1.36";

/// The local Docker client, or `None` (with a message) if no daemon answers.
pub(crate) async fn docker_or_skip(test: &str) -> Option<Docker> {
    let docker = match Docker::connect_with_defaults() {
        Ok(docker) => docker,
        Err(error) => {
            println!("Docker client unavailable, skipping {test}: {error}");
            return None;
        }
    };
    if let Err(error) = docker.ping().await {
        println!("Docker daemon not responding, skipping {test}: {error}");
        return None;
    }
    Some(docker)
}

/// A name no other test or running instance uses.
pub(crate) fn unique_name(prefix: &str) -> String {
    format!(
        "temps-docker-util-test-{prefix}-{}",
        uuid::Uuid::new_v4().simple()
    )
}

/// Create and start a container that sleeps, for exec tests. Returns its name.
pub(crate) async fn start_sleeping_container(docker: &Docker, prefix: &str) -> String {
    start_container(docker, prefix, &["sleep", "300"], &[]).await
}

/// Create and start a container running `cmd` with `env`. Returns its name.
pub(crate) async fn start_container(
    docker: &Docker,
    prefix: &str,
    cmd: &[&str],
    env: &[&str],
) -> String {
    pull_image(docker, PullSpec::new(TEST_IMAGE))
        .await
        .expect("pull the test image");
    let name = unique_name(prefix);
    create_and_start(docker, &name, cmd, env)
        .await
        .expect("start the test container");
    name
}

/// Create and start a container named `name`. One that was created but would
/// not start is removed first, because the caller's cleanup never sees it.
async fn create_and_start(
    docker: &Docker,
    name: &str,
    cmd: &[&str],
    env: &[&str],
) -> Result<(), DockerError> {
    docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(name).build()),
            ContainerCreateBody {
                image: Some(TEST_IMAGE.to_string()),
                cmd: Some(cmd.iter().map(ToString::to_string).collect()),
                env: Some(env.iter().map(ToString::to_string).collect()),
                ..Default::default()
            },
        )
        .await?;
    if let Err(error) = docker
        .start_container(name, None::<StartContainerOptions>)
        .await
    {
        remove_container(docker, name).await;
        return Err(error);
    }
    Ok(())
}

pub(crate) async fn remove_container(docker: &Docker, name: &str) {
    let _ = docker
        .remove_container(
            name,
            Some(RemoveContainerOptions {
                force: true,
                v: true,
                ..Default::default()
            }),
        )
        .await;
}

/// Creates the image `tag` with its own ID and `extra_labels`, committed from a
/// container: nothing untagged is left that another client could remove.
pub(crate) async fn commit_unique_image<'a>(
    docker: &Docker,
    tag: &str,
    extra_labels: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(), Box<dyn std::error::Error>> {
    use bollard::models::ContainerConfig;
    use bollard::query_parameters::CommitContainerOptionsBuilder;

    let (repo, version) = tag
        .rsplit_once(':')
        .ok_or_else(|| format!("{tag} has no tag after a ':'"))?;
    // The nonce gives every image its own ID, as a per-deployment build has.
    let mut labels = std::collections::HashMap::from([(
        "sh.temps.test.nonce".to_string(),
        uuid::Uuid::new_v4().to_string(),
    )]);
    labels.extend(
        extra_labels
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string())),
    );
    let source = unique_name("image-source");
    docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(&source).build()),
            ContainerCreateBody {
                image: Some(TEST_IMAGE.to_string()),
                cmd: Some(vec!["true".to_string()]),
                labels: Some(labels.clone()),
                ..Default::default()
            },
        )
        .await?;
    let committed = docker
        .commit_container(
            CommitContainerOptionsBuilder::new()
                .container(&source)
                .repo(repo)
                .tag(version)
                .build(),
            ContainerConfig {
                labels: Some(labels),
                ..Default::default()
            },
        )
        .await;
    let _ = docker
        .remove_container(
            &source,
            Some(RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await;
    committed?;
    Ok(())
}

pub(crate) async fn force_remove_image(docker: &Docker, tag: &str) {
    let _ = docker
        .remove_image(
            tag,
            Some(bollard::query_parameters::RemoveImageOptions {
                force: true,
                ..Default::default()
            }),
            None,
        )
        .await;
}

#[tokio::test]
async fn a_container_that_will_not_start_is_removed() {
    let Some(docker) = docker_or_skip("a_container_that_will_not_start_is_removed").await else {
        return;
    };
    pull_image(&docker, PullSpec::new(TEST_IMAGE))
        .await
        .expect("pull the test image");
    let name = unique_name("no-start");

    let started = create_and_start(&docker, &name, &["/no/such/binary"], &[]).await;
    let left_behind = docker
        .inspect_container(&name, None::<InspectContainerOptions>)
        .await;
    remove_container(&docker, &name).await;

    assert!(started.is_err(), "the start should fail: {started:?}");
    assert!(
        matches!(
            left_behind,
            Err(DockerError::DockerResponseServerError {
                status_code: 404,
                ..
            })
        ),
        "the container should be gone: {left_behind:?}"
    );
}
