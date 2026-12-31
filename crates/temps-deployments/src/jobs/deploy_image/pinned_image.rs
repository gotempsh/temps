// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Turning the tag a registry deployment was asked for into the digest it
//! runs.
//!
//! A tag can be moved at any time, also between two replicas of the same
//! deployment. So the tag is looked up once: by the pull job on this server,
//! or, when this server has no Docker, by the first worker that gets a
//! replica. From then on everything uses `registry/repository@sha256:…`, which
//! the deployment's row keeps for restarts, other nodes, rollbacks and
//! promotions.

use super::*;
use sea_orm::ActiveModelTrait;
use temps_deployer::remote::RemoteNodeDeployer;
use temps_docker_util::image_reference::{digest_in_repository, ImageReference};

impl DeployImageJob {
    /// Replace a registry image's tag by its digest, when it is known before
    /// any replica is placed, and record it on the deployment.
    pub(super) async fn pin_registry_image(
        &self,
        mut image_output: BuildImageOutput,
        context: &WorkflowContext,
    ) -> Result<BuildImageOutput, WorkflowError> {
        if self.resolved_image_source(&image_output.image_tag) != DeployImageSource::Registry {
            return Ok(image_output);
        }
        let reference = ImageReference::parse(&image_output.image_tag).ok();
        let pinned = match reference.as_ref().and_then(ImageReference::pinned) {
            Some(pinned) => Some(pinned),
            None => {
                match context.get_output::<String>(&self.build_job_id, RESOLVED_IMAGE_OUTPUT)? {
                    Some(pinned) => Some(pinned),
                    None => self.pin_own_copy(reference.as_ref()).await,
                }
            }
        };
        if let Some(pinned) = pinned {
            self.record_resolved_image(&pinned, context).await?;
            image_output.image_tag = pinned;
        }
        Ok(image_output)
    }

    /// The digest of this server's copy, for a rollback or promotion of a
    /// deployment that recorded none: only when the copy is the very image
    /// that deployment ran.
    async fn pin_own_copy(&self, reference: Option<&ImageReference>) -> Option<String> {
        let reference = reference?;
        let expected = self.expected_image_identity.as_ref()?;
        let own = self
            .image_builder
            .as_ref()?
            .image_identity(&reference.pull_reference())
            .await
            .ok()?;
        if !expected.matches(&own) {
            return None;
        }
        let digest = digest_in_repository(reference, &own.repo_digests)?;
        reference.at_digest(&digest).ok()?.pinned()
    }

    /// Look the tag up on the worker that gets the first replica, because
    /// nothing did so before: this server has no Docker of its own. The worker
    /// asks the registry even if it holds the tag, as a deployment is a
    /// request for what the tag names now. `None` leaves the tag as it is.
    ///
    /// Only for the first replica: once one runs from the tag, a digest found
    /// now can be another image than that replica's, and recording it would
    /// say something wrong about the deployment.
    pub(super) async fn pin_on_worker(
        &self,
        image_tag: &str,
        replica_index: usize,
        remote: &Arc<RemoteNodeDeployer>,
        node_name: &str,
        context: &WorkflowContext,
    ) -> Result<Option<String>, WorkflowError> {
        if replica_index > 0
            || self.resolved_image_source(image_tag) != DeployImageSource::Registry
            // Something was resolved already, here or by the deployment this
            // one repeats, and a tag must not replace it.
            || self.expected_image_identity(context).is_some()
        {
            return Ok(None);
        }
        let Ok(reference) = ImageReference::parse(image_tag) else {
            return Ok(None);
        };
        if reference.digest().is_some() {
            return Ok(None);
        }
        self.verify_image_platform_for_node(image_tag, remote, node_name, context)
            .await?;
        self.log(
            context,
            format!("Pulling registry image '{image_tag}' on node '{node_name}'..."),
        )
        .await?;
        let digest = match remote
            .pull_image_replacing_cached(
                &reference.pull_reference(),
                self.registry_credentials.clone(),
            )
            .await
        {
            Ok(pulled) => pulled.digest,
            Err(error) => {
                let held = remote
                    .image_identity(image_tag)
                    .await
                    .ok()
                    .and_then(|held| digest_in_repository(&reference, &held.repo_digests));
                if held.is_some() {
                    self.log_at(
                        context,
                        LogLevel::Warning,
                        format!(
                            "WARNING: Node '{node_name}' could not pull '{image_tag}' from its \
                             registry ({error}); using the copy it already has, which may be \
                             older"
                        ),
                    )
                    .await?;
                }
                held
            }
        };
        let pinned = digest
            .and_then(|digest| reference.at_digest(&digest).ok())
            .and_then(|reference| reference.pinned());
        // An agent of an earlier release may report the digest of another
        // repository that serves the same image.
        let Some(pinned) = pinned else {
            return Ok(None);
        };
        if !matches!(remote.image_exists(&pinned).await, Ok(true)) {
            return Ok(None);
        }
        self.record_resolved_image(&pinned, context).await?;
        Ok(Some(pinned))
    }

    /// Keep the digest on the deployment before any container runs it. What
    /// this deployment runs would otherwise be lost to whatever repeats it, so
    /// a failed write fails the deployment.
    async fn record_resolved_image(
        &self,
        pinned: &str,
        context: &WorkflowContext,
    ) -> Result<(), WorkflowError> {
        self.log(context, format!("Image digest: {pinned}")).await?;
        let Some(db) = &self.failed_container_db else {
            return Ok(());
        };
        temps_entities::deployments::ActiveModel {
            id: Set(context.deployment_id),
            resolved_image: Set(Some(pinned.to_string())),
            ..Default::default()
        }
        .update(db.as_ref())
        .await
        .map(|_| ())
        .map_err(|error| {
            WorkflowError::JobExecutionFailed(format!(
                "Could not record that deployment {} runs '{pinned}': {error}",
                context.deployment_id
            ))
        })
    }
}

#[cfg(test)]
mod tests;
