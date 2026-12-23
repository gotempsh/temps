// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Typed errors for the insights domain.
//!
//! Every variant names the project and what was asked for, so an agent
//! reading the Problem Details `detail` can tell what to change.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum InsightsError {
    #[error("Project {project_id} not found")]
    ProjectNotFound { project_id: i32 },

    #[error("No person with {subject} in project {project_id}")]
    PersonNotFound { project_id: i32, subject: String },

    #[error("Visitor {visitor_id} not found in project {project_id}")]
    VisitorNotFound { project_id: i32, visitor_id: i32 },

    #[error("Person deletion {deletion_id} not found in project {project_id}")]
    DeletionNotFound { project_id: i32, deletion_id: i32 },

    #[error("{resource} {id} not found in project {project_id}")]
    ResourceNotFound {
        project_id: i32,
        resource: &'static str,
        id: String,
    },

    #[error("Invalid request for project {project_id}: {message}")]
    Validation { project_id: i32, message: String },

    #[error("Invalid cursor for project {project_id}: {reason}; start again without `cursor`")]
    InvalidCursor { project_id: i32, reason: String },

    #[error("{message} (project {project_id})")]
    Conflict { project_id: i32, message: String },

    /// The answer needs data this installation keeps where the query cannot
    /// reach it (request logs in ClickHouse for a per-visitor join).
    #[error(
        "{feature} is not supported on the {backend} backend for project {project_id}: {reason}"
    )]
    NotSupportedOnBackend {
        project_id: i32,
        feature: &'static str,
        backend: &'static str,
        reason: String,
    },

    /// Something the feature needs has not been set up yet.
    #[error(
        "{feature} is not configured for project {project_id}: {reason}. Set it up at {setup_path}"
    )]
    NotConfigured {
        project_id: i32,
        feature: &'static str,
        reason: String,
        setup_path: String,
    },

    #[error("{feature} is unavailable for project {project_id} because it tracks visitors in cookieless mode, where a visitor lasts one day")]
    CookielessProject {
        project_id: i32,
        feature: &'static str,
    },

    #[error("Database error during {operation} for project {project_id}: {source}")]
    Database {
        project_id: i32,
        operation: String,
        #[source]
        source: sea_orm::DbErr,
    },

    #[error("ClickHouse error during {operation} for project {project_id}: {reason}")]
    ClickHouse {
        project_id: i32,
        operation: String,
        reason: String,
    },

    /// Too many of these run at once on this server; try again shortly.
    #[error("{operation} for project {project_id} is refused: {limit} are already running on this server; try again in a minute")]
    Busy {
        project_id: i32,
        operation: &'static str,
        limit: usize,
    },

    /// A service this feature reads through (goals, funnels, flags, traffic)
    /// failed; its own message says why.
    #[error("{service} failed during {operation} for project {project_id}: {reason}")]
    Dependency {
        project_id: i32,
        service: &'static str,
        operation: String,
        reason: String,
    },
}

impl InsightsError {
    /// Closure for `map_err` on a Sea-ORM call.
    pub fn db(
        project_id: i32,
        operation: impl Into<String>,
    ) -> impl FnOnce(sea_orm::DbErr) -> Self {
        let operation = operation.into();
        move |source| match source {
            sea_orm::DbErr::RecordNotFound(_) => InsightsError::ResourceNotFound {
                project_id,
                resource: "Record",
                id: operation,
            },
            source => InsightsError::Database {
                project_id,
                operation,
                source,
            },
        }
    }

    pub fn validation(project_id: i32, message: impl Into<String>) -> Self {
        InsightsError::Validation {
            project_id,
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_name_the_project_and_the_subject() {
        let error = InsightsError::PersonNotFound {
            project_id: 4,
            subject: "user_id 'u-1'".into(),
        };
        assert_eq!(
            error.to_string(),
            "No person with user_id 'u-1' in project 4"
        );
        let error = InsightsError::NotSupportedOnBackend {
            project_id: 4,
            feature: "Per-visitor request latency",
            backend: "clickhouse",
            reason: "request logs are stored in ClickHouse".into(),
        };
        assert!(error
            .to_string()
            .contains("clickhouse backend for project 4"));
    }

    #[test]
    fn a_missing_record_is_not_reported_as_a_database_failure() {
        let mapped =
            InsightsError::db(3, "load deployment 9")(sea_orm::DbErr::RecordNotFound("x".into()));
        assert!(matches!(
            mapped,
            InsightsError::ResourceNotFound { project_id: 3, .. }
        ));
        let mapped = InsightsError::db(3, "load")(sea_orm::DbErr::Custom("boom".into()));
        assert!(matches!(mapped, InsightsError::Database { .. }));
    }
}
