// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Asks the optional [`temps_core::WorkloadSourceGate`] about the images a
//! build pulls, right before it is handed to a builder. The Dockerfile and
//! its arguments are final then, a generated one included, and it is the same
//! on this server, on a worker and in CI.

use temps_core::WorkloadSource;

use temps_deployer::docker::possible_build_args;

use super::registry_credentials::{read_dockerfile, MAX_DOCKERFILE_BYTES};
use super::*;

/// The images `dockerfile` makes a builder pull, or why they are not known.
fn base_images(dockerfile: &str, args: &HashMap<String, String>) -> Vec<WorkloadSource> {
    match temps_deployer::build_protocol::dockerfile_pulled_images(dockerfile, args).all() {
        Ok(images) => images
            .into_iter()
            .map(|reference| WorkloadSource::BaseImage { reference })
            .collect(),
        Err(reason) => vec![unlisted(reason)],
    }
}

/// [`base_images`] of every build this job makes, each named once. A later
/// platform gets another cache namespace, and a machine without BuildKit
/// other arguments; a Dockerfile can use any of them to name an image.
fn base_images_of_platforms(
    dockerfile: &str,
    platforms: &[Option<String>],
    build_args: &HashMap<String, String>,
    buildkit_args: &HashMap<String, String>,
) -> Vec<WorkloadSource> {
    let mut sources = Vec::new();
    for (index, platform) in platforms.iter().enumerate() {
        let given = |args| platform_build_args(args, index, platform.as_deref());
        for args in possible_build_args(&given(build_args), &given(buildkit_args)) {
            for source in base_images(dockerfile, &args) {
                if !sources.contains(&source) {
                    sources.push(source);
                }
            }
        }
    }
    sources
}

fn unlisted(reason: impl std::fmt::Display) -> WorkloadSource {
    WorkloadSource::UnlistedBaseImages {
        reason: format!("the Dockerfile's base images are not known: {reason}"),
    }
}

impl BuildImageJob {
    /// The check is about names. Docker may hold other content under one than
    /// its registry, so a checked build asks the registry again.
    pub(super) fn pulls_base_images(&self) -> bool {
        self.base_image_gate.0.has_gate()
    }

    /// Refuse the build when one of its base images may not be used. Nothing
    /// has been pulled yet.
    pub(super) async fn check_base_images(
        &self,
        context: &WorkflowContext,
        dockerfile_path: &Path,
        build_args: &HashMap<String, String>,
        buildkit_args: &HashMap<String, String>,
        secrets: &temps_deployer::build_log_redaction::BuildLogRedactor,
    ) -> Result<(), WorkflowError> {
        let (gate, scope) = &self.base_image_gate;
        if !gate.has_gate() {
            return Ok(());
        }
        let sources = match read_dockerfile(dockerfile_path) {
            Ok(Some(contents)) => base_images_of_platforms(
                &contents,
                &self.platforms_in_build_order(),
                build_args,
                buildkit_args,
            ),
            Ok(None) => vec![unlisted(format!(
                "it is larger than {MAX_DOCKERFILE_BYTES} bytes"
            ))],
            Err(error) => vec![unlisted(format!("it could not be read ({error})"))],
        };
        // An image name can hold a build argument, and that can be a secret.
        let hide = |text: &str| secrets.redact(text).into_owned();
        let Err(refusal) = gate.check_hiding(*scope, &sources, hide).await else {
            return Ok(());
        };
        let refusal = hide(&refusal.to_string());
        self.log_with_level(context, LogLevel::Error, refusal.clone())
            .await?;
        Err(WorkflowError::JobExecutionFailed(refusal))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn named(images: &[&str]) -> Vec<WorkloadSource> {
        images
            .iter()
            .map(|reference| WorkloadSource::BaseImage {
                reference: reference.to_string(),
            })
            .collect()
    }

    #[test]
    fn every_image_a_build_pulls_is_named() {
        let dockerfile = "# syntax=docker/dockerfile:1\n\
            ARG BASE=node:22\n\
            FROM --platform=$BUILDPLATFORM $BASE AS build\n\
            RUN --mount=type=bind,from=tools:1,target=/t true\n\
            FROM build AS test\n\
            FROM scratch\n\
            COPY --from=0 /a /a\n\
            COPY --from=build /b /b\n\
            COPY --from=registry.example.com/files:2 /c /c\n";
        assert_eq!(
            base_images(dockerfile, &args(&[])),
            named(&[
                "docker/dockerfile:1",
                "node:22",
                "registry.example.com/files:2",
                "tools:1"
            ])
        );
        assert_eq!(
            base_images(
                "ARG BASE=node:22\nFROM $BASE\n",
                &args(&[("BASE", "evil:1")])
            ),
            named(&["evil:1"])
        );
    }

    /// BuildKit keeps the last `from` of a mount.
    #[test]
    fn a_mount_is_judged_by_the_image_docker_takes() {
        assert_eq!(
            base_images(
                "FROM node:22\n\
                 RUN --mount=type=bind,from=node:22,target=/t,from=evil:1 true\n",
                &args(&[])
            ),
            named(&["evil:1", "node:22"])
        );
    }

    #[test]
    fn the_images_of_every_platform_are_named() {
        let dockerfile = "ARG BUILDKIT_CACHE_MOUNT_NS=none\n\
            FROM node:22 AS build\n\
            FROM registry.example.com/$BUILDKIT_CACHE_MOUNT_NS\n";
        let platforms = [
            Some("linux/amd64".to_string()),
            Some("linux/arm64".to_string()),
        ];
        let namespace = args(&[("BUILDKIT_CACHE_MOUNT_NS", "app")]);
        assert_eq!(
            base_images_of_platforms(dockerfile, &platforms, &args(&[]), &namespace),
            named(&[
                "node:22",
                "registry.example.com/app",
                "registry.example.com/none",
                "registry.example.com/app-arm64"
            ])
        );
        assert_eq!(
            base_images_of_platforms(dockerfile, &[None], &args(&[]), &namespace),
            named(&[
                "node:22",
                "registry.example.com/app",
                "registry.example.com/none"
            ])
        );
    }

    /// What the builder adds and drops decides too, and that differs between
    /// machines with and without BuildKit.
    #[test]
    fn images_are_named_with_the_arguments_each_builder_uses() {
        let app = |tags: &[&str]| -> Vec<WorkloadSource> {
            tags.iter()
                .map(|tag| WorkloadSource::BaseImage {
                    reference: format!("registry.example.com/app:{tag}"),
                })
                .collect()
        };
        // BuildKit gets this one by itself.
        assert_eq!(
            base_images_of_platforms(
                "ARG BUILDKIT_INLINE_CACHE=0\nFROM registry.example.com/app:$BUILDKIT_INLINE_CACHE\n",
                &[None],
                &args(&[]),
                &args(&[]),
            ),
            app(&["1", "0"])
        );
        // An empty value takes the other one away, and the default applies.
        assert_eq!(
            base_images_of_platforms(
                "ARG TAG=default\nFROM registry.example.com/app:$TAG\n",
                &[None],
                &args(&[("TAG", "project")]),
                &args(&[("TAG", "")]),
            ),
            app(&["default", "project"])
        );
    }

    /// `FROM` takes no stage index, so a number there is an image's name.
    #[test]
    fn a_number_is_a_stage_only_where_docker_takes_an_index() {
        assert_eq!(
            base_images("FROM node:22\nFROM 0\n", &args(&[])),
            named(&["0", "node:22"])
        );
        assert_eq!(
            base_images(
                "FROM node:22\nRUN --mount=type=bind,from=0,target=/t true\n",
                &args(&[])
            ),
            named(&["0", "node:22"])
        );
    }

    #[test]
    fn a_name_that_is_not_known_before_the_build_is_said_to_be_unknown() {
        for dockerfile in [
            "FROM node:22-$TARGETARCH\n",
            "FROM --platform=linux/amd64 registry-$TARGETARCH.example.com/app\n",
            "FROM node:22\nENV A=evil\nCOPY --from=$A /a /a\n",
            "FROM node:22\nRUN <<EOT\nFROM evil\n",
            "FROM ${TARGETSTAGE:+evil}\n",
            "FROM $UNSET\n",
        ] {
            let sources = base_images(dockerfile, &args(&[]));
            assert!(
                matches!(
                    sources.as_slice(),
                    [WorkloadSource::UnlistedBaseImages { .. }]
                ),
                "{dockerfile}: {sources:?}"
            );
        }
    }
}
