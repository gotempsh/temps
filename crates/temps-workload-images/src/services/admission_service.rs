// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The one place that decides whether an image reference may run.

use std::sync::Arc;

use temps_docker_util::image_reference::ImageReference;

use super::rules::{ImageRules, ImageRulesSource};
use crate::error::ImageAdmissionError;

/// Asked before a workload is planned and again before it starts, by every
/// path that can start an image a project brought.
///
/// It reads the rules each time, so a rule applies from the next deployment
/// on. When they cannot be read the answer is no.
#[derive(Clone)]
pub struct ImageAdmissionService {
    source: Arc<dyn ImageRulesSource>,
}

impl ImageAdmissionService {
    pub fn new(source: Arc<dyn ImageRulesSource>) -> Self {
        Self { source }
    }

    /// No rule anywhere, for a pipeline assembled without a policy store.
    pub fn without_rules() -> Self {
        Self::new(Arc::new(ImageRules::default()))
    }

    /// The rules for `environment_id`, for a caller that has several images
    /// to check or a check of its own to make (a Compose stack).
    pub async fn rules(
        &self,
        environment_id: impl Into<Option<i32>>,
    ) -> Result<ImageRules, ImageAdmissionError> {
        Ok(self.source.rules(environment_id.into()).await?)
    }

    /// May `reference` be deployed to `environment_id`? For an image named in
    /// a request, and for the one a deployment is about to start. Without an
    /// environment the server's rules decide, and the environment's are asked
    /// once it is known.
    pub async fn check(
        &self,
        environment_id: impl Into<Option<i32>>,
        reference: &str,
    ) -> Result<(), ImageAdmissionError> {
        self.rules(environment_id).await?.check(reference)
    }

    /// May the image an earlier deployment ran be used for a new one (a
    /// rollback, a promotion)? `resolved` is the digest reference that
    /// deployment recorded, `requested` what it was asked to run.
    pub async fn check_recorded(
        &self,
        environment_id: i32,
        deployment_id: i32,
        requested: &str,
        resolved: Option<&str>,
    ) -> Result<(), ImageAdmissionError> {
        let rules = self.rules(environment_id).await?;
        match rules.check(resolved.unwrap_or(requested)) {
            Err(ImageAdmissionError::DigestRequired { origin, .. }) => {
                Err(ImageAdmissionError::DigestNotRecorded {
                    deployment_id,
                    reference: requested.to_string(),
                    origin,
                })
            }
            outcome => outcome,
        }
    }
}

impl ImageRules {
    /// Whether any rule applies. Without one, nothing about a reference is
    /// examined and Docker decides alone, as before there were rules.
    pub fn restricts(&self) -> bool {
        self.require_digest.is_some()
    }

    /// Check one reference against these rules.
    pub fn check(&self, reference: &str) -> Result<(), ImageAdmissionError> {
        let Some(origin) = self.require_digest else {
            return Ok(());
        };
        let parsed = ImageReference::parse(reference)?;
        if parsed.digest().is_none() {
            return Err(ImageAdmissionError::DigestRequired {
                reference: reference.to_string(),
                name: parsed.name(),
                origin,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use sea_orm::DbErr;

    use super::*;
    use crate::error::ImagePolicyError;
    use crate::services::RuleOrigin;

    const PINNED: &str = "registry.example.com/team/app@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn service(rules: ImageRules) -> ImageAdmissionService {
        ImageAdmissionService::new(Arc::new(rules))
    }

    fn digest_only() -> ImageRules {
        ImageRules {
            require_digest: Some(RuleOrigin::Server),
        }
    }

    struct Unreadable;

    #[async_trait]
    impl ImageRulesSource for Unreadable {
        async fn rules(&self, _: Option<i32>) -> Result<ImageRules, ImagePolicyError> {
            Err(ImagePolicyError::Database {
                operation: "read",
                source: DbErr::Custom("connection lost".into()),
            })
        }
    }

    #[tokio::test]
    async fn without_a_rule_every_reference_is_dockers_to_judge() {
        let service = service(ImageRules::default());
        for reference in ["nginx", "registry.example.com/team/app:main", "Not Valid"] {
            service.check(1, reference).await.expect(reference);
        }
        service
            .check_recorded(1, 7, "nginx:1", None)
            .await
            .expect("an old deployment stays usable");
    }

    #[tokio::test]
    async fn a_tag_is_refused_with_the_way_to_pin_it() {
        let error = service(digest_only())
            .check(1, "registry.example.com/team/app:main")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ImageAdmissionError::DigestRequired {
                origin: RuleOrigin::Server,
                ..
            }
        ));
        let message = error.to_string();
        for part in [
            "'registry.example.com/team/app:main' has no digest",
            "this server runs only images pinned by sha256 digest",
            "'registry.example.com/team/app@sha256:<digest>'",
            "docker buildx imagetools inspect registry.example.com/team/app:main",
        ] {
            assert!(message.contains(part), "'{part}' missing from: {message}");
        }
    }

    #[tokio::test]
    async fn a_digest_is_accepted_with_or_without_a_tag() {
        let service = service(digest_only());
        service.check(1, PINNED).await.expect("digest");
        service
            .check(1, &PINNED.replace("app@", "app:main@"))
            .await
            .expect("tag and digest");
    }

    /// Something that looks like a digest but that Docker would read as
    /// another image, or refuse, is not a digest.
    #[tokio::test]
    async fn only_a_whole_digest_counts() {
        let service = service(digest_only());
        for reference in [
            "registry.example.com/team/app@sha256:0123",
            "registry.example.com/team/app:sha256-0123456789abcdef",
            "user:hunter2@registry.example.com/team/app",
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            assert!(service.check(1, reference).await.is_err(), "{reference}");
        }
    }

    #[tokio::test]
    async fn a_reused_deployment_needs_the_digest_it_recorded() {
        let service = service(digest_only());
        service
            .check_recorded(1, 7, "registry.example.com/team/app:main", Some(PINNED))
            .await
            .expect("recorded digest");
        service
            .check_recorded(1, 7, PINNED, None)
            .await
            .expect("deployed by digest before digests were recorded");
        let error = service
            .check_recorded(1, 7, "registry.example.com/team/app:main", None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                ImageAdmissionError::DigestNotRecorded {
                    deployment_id: 7,
                    ..
                }
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn rules_that_cannot_be_read_refuse_the_image() {
        let error = ImageAdmissionService::new(Arc::new(Unreadable))
            .check(1, PINNED)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ImageAdmissionError::PolicyUnavailable(_)),
            "{error}"
        );
    }
}
