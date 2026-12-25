// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Typed errors for image sources.

use thiserror::Error;

use crate::image_ref::ImageRefError;
use crate::policy::PolicyError;

/// Shortest and longest scan interval a source may have, in seconds.
pub const MIN_INTERVAL_SECONDS: i32 = 60;
pub const MAX_INTERVAL_SECONDS: i32 = 86_400;
/// Interval used when a request names none.
pub const DEFAULT_INTERVAL_SECONDS: i32 = 300;

#[derive(Error, Debug)]
pub enum ImageAutomationError {
    #[error("Project {project_id} not found")]
    ProjectNotFound { project_id: i32 },

    #[error("Environment {environment_id} not found in project {project_id}")]
    EnvironmentNotFound {
        project_id: i32,
        environment_id: i32,
    },

    #[error("Environment {environment_id} of project {project_id} does not follow an image")]
    SourceNotFound {
        project_id: i32,
        environment_id: i32,
    },

    #[error(transparent)]
    InvalidImage(#[from] ImageRefError),

    #[error(transparent)]
    InvalidPolicy(#[from] PolicyError),

    #[error(
        "Scan interval of {interval_seconds} seconds is out of range; choose between \
         {MIN_INTERVAL_SECONDS} and {MAX_INTERVAL_SECONDS} seconds"
    )]
    InvalidInterval { interval_seconds: i32 },

    #[error(
        "Environment {environment_id} of project {project_id} is a preview environment; \
         previews are created per branch and removed with it, so they cannot follow an image"
    )]
    PreviewEnvironment {
        project_id: i32,
        environment_id: i32,
    },

    #[error("Project {project_id} cannot follow an image: {reason}")]
    ProjectNotDeployable { project_id: i32, reason: String },

    #[error(
        "Project {project_id} ('{slug}') holds host Docker access, so only an instance \
         administrator may deploy it; an image source would deploy whatever the registry \
         serves into a container that is root-equivalent on its host"
    )]
    HostDockerAccess { project_id: i32, slug: String },

    #[error(
        "The image source of environment {environment_id} in project {project_id} is paused; \
         resume it before asking for a scan"
    )]
    SourcePaused {
        project_id: i32,
        environment_id: i32,
    },

    #[error(
        "The image source of environment {environment_id} in project {project_id} was changed \
         by another request at the same time; reload it and try again"
    )]
    ConcurrentWrite {
        project_id: i32,
        environment_id: i32,
    },

    #[error(
        "The image source of environment {environment_id} in project {project_id} is not the \
         one this request was made for: it was changed, replaced or removed since it was read. \
         Nothing was written; read it again and repeat the change if it still applies"
    )]
    SourceChanged {
        project_id: i32,
        environment_id: i32,
    },

    /// A scan found an image to deploy to an environment where a second
    /// person has to agree to that (ADR-136), and there is nobody behind a
    /// scan to ask one for.
    #[error(
        "'{image}' was not deployed: environment '{environment_name}' ({environment_id}) of \
         project {project_id} is protected and second-person approvals are on, so nothing is \
         deployed there by itself. Deploy the image by hand to have it held for approval"
    )]
    NeedsSecondPerson {
        project_id: i32,
        environment_id: i32,
        environment_name: String,
        image: String,
    },

    /// The image a scan found may not be deployed to its environment.
    #[error(
        "'{image}' was not deployed to environment {environment_id} of project {project_id}: \
         {source}"
    )]
    SourceRefused {
        project_id: i32,
        environment_id: i32,
        image: String,
        #[source]
        source: temps_core::WorkloadSourceError,
    },

    #[error("Database error while trying to {operation}: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },

    #[error(
        "Could not queue the deployment of '{image}' for environment {environment_id} of \
         project {project_id}: {reason}"
    )]
    Queue {
        project_id: i32,
        environment_id: i32,
        image: String,
        reason: String,
    },
}

impl ImageAutomationError {
    /// Wrap a database error with what was being attempted.
    pub(crate) fn database(operation: &'static str) -> impl FnOnce(sea_orm::DbErr) -> Self {
        move |source| Self::Database { operation, source }
    }
}

/// Whether a database error is a Postgres unique-constraint violation
/// (SQLSTATE 23505). Sea-ORM does not expose the SQLSTATE as a field, so this
/// reads the rendered driver error, as the rest of the codebase does.
pub(crate) fn is_unique_violation(error: &sea_orm::DbErr) -> bool {
    match error {
        sea_orm::DbErr::RecordNotInserted => true,
        other => {
            let rendered = other.to_string();
            rendered.contains("duplicate key value violates unique constraint")
                || (rendered.contains("23505") && rendered.contains("unique"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unique_violation_is_recognised_and_other_errors_are_not() {
        assert!(is_unique_violation(&sea_orm::DbErr::Custom(
            "error returned from database: (23505) duplicate key value violates unique \
             constraint \"idx_environment_image_sources_environment\""
                .to_string()
        )));
        assert!(!is_unique_violation(&sea_orm::DbErr::Custom(
            "connection reset by peer".to_string()
        )));
    }

    #[test]
    fn messages_name_what_failed_and_on_what() {
        let error = ImageAutomationError::SourceNotFound {
            project_id: 4,
            environment_id: 9,
        };
        assert_eq!(
            error.to_string(),
            "Environment 9 of project 4 does not follow an image"
        );
        let error = ImageAutomationError::InvalidInterval {
            interval_seconds: 5,
        };
        assert!(
            error.to_string().contains("between 60 and 86400"),
            "{error}"
        );
        let error = ImageAutomationError::database("load the image source")(
            sea_orm::DbErr::Custom("boom".to_string()),
        );
        assert!(
            error.to_string().contains("load the image source"),
            "{error}"
        );
    }
}
