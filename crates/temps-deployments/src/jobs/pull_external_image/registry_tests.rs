// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The pull job against a real registry, where a tag really moves.

use super::*;
use crate::workflow::JobStatus;
use bollard::models::{ContainerConfig, ContainerCreateBody};
use bollard::query_parameters::{
    CommitContainerOptionsBuilder, CreateContainerOptionsBuilder, PushImageOptionsBuilder,
    RemoveContainerOptionsBuilder, RemoveImageOptionsBuilder,
};
use bollard::Docker;
use std::collections::HashMap;
use std::time::Duration;
use temps_test_containers::TestContainerExt;
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage};

const BASE: &str = "hello-world:latest";
const VERSION_LABEL: &str = "temps.test.version";

struct Registry {
    docker: Arc<Docker>,
    repository: String,
    _container: ContainerAsync<GenericImage>,
}

impl Registry {
    /// `None` when Docker, or an image this needs, cannot be reached.
    async fn start() -> Option<Self> {
        let docker = Docker::connect_with_local_defaults().ok()?;
        docker.ping().await.ok()?;
        docker
            .create_image(
                Some(CreateImageOptionsBuilder::new().from_image(BASE).build()),
                None,
                None,
            )
            .for_each(|_| async {})
            .await;
        docker.inspect_image(BASE).await.ok()?;

        let container = GenericImage::new("registry", "2")
            .with_test_labels()
            .start()
            .await
            .ok()?;
        let port = container.get_host_port_ipv4(5000).await.ok()?;
        let answers = format!("http://127.0.0.1:{port}/v2/");
        for _ in 0..60 {
            if reqwest::get(&answers)
                .await
                .is_ok_and(|answer| answer.status().is_success())
            {
                return Some(Self {
                    docker: Arc::new(docker),
                    repository: format!("localhost:{port}/app"),
                    _container: container,
                });
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        None
    }

    fn tag(&self) -> String {
        format!("{}:main", self.repository)
    }

    /// Builds an image unlike any other, points the tag at it, and leaves no
    /// copy on the daemon so that only the registry can answer.
    async fn publish(&self, version: &str) {
        let labels = HashMap::from([(VERSION_LABEL.to_string(), version.to_string())]);
        let source = format!("temps-moved-tag-{}", uuid::Uuid::new_v4().simple());
        self.docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(&source).build()),
                ContainerCreateBody {
                    image: Some(BASE.to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let committed = self
            .docker
            .commit_container(
                CommitContainerOptionsBuilder::new()
                    .container(&source)
                    .repo(&self.repository)
                    .tag("main")
                    .build(),
                ContainerConfig {
                    labels: Some(labels),
                    ..Default::default()
                },
            )
            .await;
        self.docker
            .remove_container(
                &source,
                Some(RemoveContainerOptionsBuilder::new().force(true).build()),
            )
            .await
            .unwrap();
        committed.unwrap();

        let mut push = self.docker.push_image(
            &self.repository,
            Some(PushImageOptionsBuilder::new().tag("main").build()),
            Some(DockerCredentials::default()),
        );
        while let Some(progress) = push.next().await {
            progress.unwrap();
        }
        self.forget(&self.tag()).await;
    }

    async fn forget(&self, image: &str) {
        let _ = self
            .docker
            .remove_image(
                image,
                Some(RemoveImageOptionsBuilder::new().force(true).build()),
                None,
            )
            .await;
    }

    /// Runs the job and returns the digest reference it reported.
    async fn pull(&self, recorded: Option<String>) -> String {
        let job = PullExternalImageJob::new(
            "pull_external_image".to_string(),
            self.tag(),
            None,
            Arc::new(DockerHandle::available(self.docker.clone())),
        )
        .with_recorded_image(recorded);
        let context = crate::test_utils::create_test_context("run-registry".into(), 1, 1, 1);
        let result = job.execute(context).await.unwrap();
        assert_eq!(result.status, JobStatus::Success, "{:?}", result.message);
        result
            .context
            .get_output("pull_external_image", RESOLVED_IMAGE_OUTPUT)
            .unwrap()
            .expect("a pull from a registry reports the digest")
    }

    async fn version_of(&self, image: &str) -> Option<String> {
        self.docker
            .inspect_image(image)
            .await
            .unwrap()
            .config
            .and_then(|config| config.labels)
            .and_then(|labels| labels.get(VERSION_LABEL).cloned())
    }
}

#[tokio::test]
async fn a_recorded_digest_keeps_naming_the_first_image_after_the_tag_moves() {
    let Some(registry) = Registry::start().await else {
        println!("Docker or a local registry is not available, skipping");
        return;
    };

    registry.publish("one").await;
    let first = registry.pull(None).await;
    assert!(
        first.starts_with(&format!("{}@sha256:", registry.repository)),
        "{first}"
    );
    assert_eq!(registry.version_of(&first).await.as_deref(), Some("one"));
    registry.forget(&registry.tag()).await;
    registry.forget(&first).await;

    registry.publish("two").await;
    let again = registry.pull(Some(first.clone())).await;
    let again_runs = registry.version_of(&again).await;
    let moved = registry.pull(None).await;
    let moved_runs = registry.version_of(&moved).await;
    for image in [&registry.tag(), &first, &moved] {
        registry.forget(image).await;
    }

    assert_eq!(again, first);
    assert_eq!(again_runs.as_deref(), Some("one"));
    assert_ne!(moved, first);
    assert_eq!(moved_runs.as_deref(), Some("two"));
}

/// Other nodes fetch by digest and keep the image under that same reference,
/// which Docker refuses to use as a tag.
#[tokio::test]
async fn a_node_fetches_a_recorded_digest_after_the_tag_moved() {
    use temps_deployer::ImageBuilder;

    let Some(registry) = Registry::start().await else {
        println!("Docker or a local registry is not available, skipping");
        return;
    };
    registry.publish("one").await;
    let first = registry.pull(None).await;
    registry.forget(&registry.tag()).await;
    registry.forget(&first).await;
    registry.publish("two").await;

    let node = temps_deployer::docker::DockerRuntime::new(
        registry.docker.clone(),
        false,
        "temps-test".to_string(),
    );
    let fetched = node.fetch_registry_image(&first, &first, None).await;
    let runs = match &fetched {
        Ok(()) => registry.version_of(&first).await,
        Err(_) => None,
    };
    registry.forget(&first).await;

    fetched.expect("a digest is fetched without tagging it as itself");
    assert_eq!(runs.as_deref(), Some("one"));
}
