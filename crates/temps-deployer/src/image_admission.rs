// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An optional last check on the image a container is about to be created from.
//!
//! Temps has no rule of its own here. A plugin (for example one that verifies
//! image signatures, or reads scan results) registers an [`ImageAdmission`],
//! and every container made from a project's image asks it once the image is on
//! the host that will run it: ordinary deployments, rollbacks, promotions,
//! extra replicas, replicas on worker nodes, and runs of `job` crons.
//!
//! A cron's run is asked about once, when it comes due. The answer holds for
//! that run and its retries, which all use the image that was checked; the next
//! run asks again.
//!
//! [`temps_core::DeploymentGate`] answers an earlier question. It runs before a
//! deployment starts, when the image may not have been built or pulled yet, so
//! it cannot say anything about the image's content.

use std::sync::Arc;

use async_trait::async_trait;

use crate::{ImageBuilder, LocalImageIdentity};

/// What is about to be started.
#[derive(Clone)]
pub struct ImageAdmissionRequest {
    pub project_id: i32,
    pub environment_id: i32,
    pub deployment_id: i32,
    /// The worker node it will run on. `None` is the control plane.
    pub node_id: Option<i32>,
    pub subject: AdmissionSubject,
}

#[derive(Clone)]
pub enum AdmissionSubject {
    /// One application replica, or one run of a `job` cron.
    Image {
        /// The tag or reference the deployment names. Mutable, and only for
        /// messages and for finding the repository.
        reference: String,
        /// What `reference` names on that host right now. When admitted, the
        /// container is created from `identity.id`, never from the tag, so
        /// this is the image that runs.
        ///
        /// `repo_digests` is empty for an image that never touched a registry,
        /// and for one on a worker whose agent does not report them.
        identity: LocalImageIdentity,
        /// The host that holds the image, for a check that has to look inside
        /// it ([`ImageBuilder::scan_image_vulnerabilities`]).
        host: Arc<dyn ImageBuilder>,
    },
    /// The same, for an image that could not be read on that host, so
    /// nothing is known about it. Asked so that an environment without a rule
    /// carries on as before; [`ImageAdmissionDecision::Admit`] is treated as a
    /// refusal, because there is no image to hold the container to.
    UnidentifiedImage { reference: String, reason: String },
    /// A Docker Compose stack. Compose pulls and builds its images itself, so
    /// they cannot be named one by one before the stack starts.
    ComposeStack,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageAdmissionDecision {
    /// There is no rule for this environment. The deployment goes on exactly
    /// as if nothing had been registered.
    NotApplicable,
    /// The image may run. The container is pinned to the checked image.
    Admit,
    /// The container must not be created. `reason` is shown in the
    /// deployment's log, after what was refused.
    Refuse { reason: String },
}

/// Registered with `context.register_service`, and looked up as an optional
/// service: without one, nothing is checked. An implementation that enforces
/// several rules combines them before it answers.
#[async_trait]
pub trait ImageAdmission: Send + Sync {
    /// An error counts as a refusal: a broken check never lets an image run.
    /// So does no answer in time: a deployment waits 45 minutes and a run of a
    /// `job` cron 15, and the call is then dropped.
    async fn admit(
        &self,
        request: &ImageAdmissionRequest,
    ) -> Result<ImageAdmissionDecision, Box<dyn std::error::Error + Send + Sync>>;
}
