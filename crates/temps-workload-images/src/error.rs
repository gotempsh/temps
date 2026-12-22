// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Typed errors: reading and changing the policy, and refusing an image.

use temps_docker_util::image_reference::ImageReferenceError;
use thiserror::Error;

use crate::services::RuleOrigin;

#[derive(Error, Debug)]
pub enum ImagePolicyError {
    #[error("Environment {environment_id} not found in project {project_id}")]
    EnvironmentNotFound {
        project_id: i32,
        environment_id: i32,
    },

    #[error(
        "The image policy of {origin} changed since it was read (revision {expected_revision}); \
         reload it and apply the change again"
    )]
    StaleWrite {
        origin: RuleOrigin,
        expected_revision: i32,
    },

    #[error("Could not {operation} the image policy: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
}

/// Why an image may not run. Each message is shown to the person deploying,
/// so it says what to do about it.
#[derive(Error, Debug)]
pub enum ImageAdmissionError {
    /// Only reported while a rule applies: without one, Docker is the judge
    /// of a reference.
    #[error(transparent)]
    InvalidReference(#[from] ImageReferenceError),

    #[error(
        "Image '{reference}' has no digest, and {origin} runs only images pinned by sha256 digest. \
         Deploy it as '{name}@sha256:<digest>'; 'docker buildx imagetools inspect {reference}' \
         prints the digest"
    )]
    DigestRequired {
        reference: String,
        name: String,
        origin: RuleOrigin,
    },

    #[error(
        "Deployment {deployment_id} did not record the digest of its image '{reference}', and \
         {origin} runs only images pinned by sha256 digest. Deploy the image again by its digest"
    )]
    DigestNotRecorded {
        deployment_id: i32,
        reference: String,
        origin: RuleOrigin,
    },

    /// The policy could not be read. Not knowing the rules is not permission
    /// to run the image.
    #[error("The image was not checked, so it was not started. {0}")]
    PolicyUnavailable(#[from] ImagePolicyError),
}
