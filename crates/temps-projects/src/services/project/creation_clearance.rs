// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The project service's own check that a creation passed the approval gate
//! (ADR-136).

use temps_core::{Clearance, ClearanceRefused};

use super::ProjectService;
use crate::services::types::{ProjectError, SlugClaimCaller};

/// Every way of creating a project ends in the project service, and only two
/// handlers can hold a creation for a second person (ADR-136). While
/// second-person approvals are on, a creation that did not come through the
/// approval gate is refused here, so a path that cannot be held (an import,
/// an application workspace, a template run) is not a way around the
/// approval. With approvals off, and for a cleared caller, this changes
/// nothing; for one a second person approved, only its time is checked.
///
/// Asked before anything is created for the project, and again in the
/// transaction that inserts it, where the settings stay as they are read
/// until it commits.
///
/// A path that asked the gate while approvals were off is told that they
/// have been turned on since: sent again, its request is held.
pub(super) async fn require_creation_clearance<C: sea_orm::ConnectionTrait>(
    conn: &C,
    project_name: &str,
    caller: &SlugClaimCaller<'_>,
) -> Result<(), ProjectError> {
    let asked_too_early = match &caller.clearance {
        None => None,
        Some(clearance) => match clearance.not_asked() {
            Some(action) => Some(action),
            // Nothing may be created once its time is over. The insert starts
            // the run where it commits.
            None => return Ok(clearance.in_time()?),
        },
    };
    let enabled = temps_entities::approval_settings::enabled_for_write(conn)
        .await
        .map_err(|error| ProjectError::DatabaseError {
            reason: format!(
                "could not read the approval settings before creating project \
                 '{project_name}': {error}"
            ),
        })?;
    if enabled {
        tracing::warn!(
            project_name,
            creator_user_id = ?caller.creator_user_id,
            asked_too_early = asked_too_early.is_some(),
            "Refused a project creation that nobody approved"
        );
        return Err(match asked_too_early {
            Some(action) => ClearanceRefused::NowRequired {
                action: action.to_string(),
            }
            .into(),
            None => ProjectError::CreationNeedsSecondPerson {
                name: project_name.to_string(),
            },
        });
    }
    Ok(())
}

/// The clearance a creation for `caller` begins and commits with.
pub(super) fn of<'a>(caller: &'a SlugClaimCaller<'_>) -> &'a Clearance {
    caller
        .clearance
        .as_ref()
        .unwrap_or(&super::source_check::NO_APPROVAL)
}

impl ProjectService {
    /// The creation's clearance as it stands now, for a caller about to do
    /// something for the project that cannot be undone: a repository created
    /// at the Git provider would stay behind when the insert is refused. An
    /// approved creation starts here, and can no longer be stopped.
    pub async fn ensure_creation_cleared(
        &self,
        project_name: &str,
        caller: &SlugClaimCaller<'_>,
    ) -> Result<(), ProjectError> {
        require_creation_clearance(self.db.as_ref(), project_name, caller).await?;
        Ok(of(caller).start()?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
    use temps_core::ApprovedChange;
    use temps_entities::approval_settings;

    use super::*;

    fn settings(enabled: bool) -> approval_settings::Model {
        let now = chrono::Utc::now();
        approval_settings::Model {
            id: approval_settings::SETTINGS_ROW_ID,
            enabled,
            approver_mfa_min_age_hours: 24,
            request_ttl_hours: 24,
            updated_by: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn approved() -> Clearance {
        Clearance::approved(&ApprovedChange::new(5, "create_project"))
    }

    fn mock() -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
    }

    #[tokio::test]
    async fn with_approvals_off_every_creation_path_creates_as_before() {
        // No stored settings at all: the default, off.
        let db = mock()
            .append_query_results([Vec::<approval_settings::Model>::new()])
            .into_connection();
        require_creation_clearance(&db, "shop", &SlugClaimCaller::project_writer())
            .await
            .expect("nothing stored means approvals are off");

        // Stored, and off.
        let db = mock()
            .append_query_results([vec![settings(false)]])
            .into_connection();
        require_creation_clearance(&db, "shop", &SlugClaimCaller::project_writer())
            .await
            .expect("approvals are off");
    }

    #[tokio::test]
    async fn an_approved_creation_is_refused_once_its_time_is_over() {
        let approval = ApprovedChange::new(5, "create_project");
        approval.run().end();
        let caller = SlugClaimCaller::project_writer().cleared(Clearance::approved(&approval));
        let error = require_creation_clearance(&mock().into_connection(), "shop", &caller)
            .await
            .expect_err("its request is recorded as interrupted");
        assert!(
            matches!(
                error,
                ProjectError::Clearance(ClearanceRefused::RunEnded { request_id: 5, .. })
            ),
            "{error:?}"
        );
    }

    /// A creation is looked at long before it is inserted, and may wait for
    /// its name after that. A repository made at the Git provider stays.
    #[tokio::test]
    async fn an_approved_creation_starts_with_what_cannot_be_undone() {
        let db = Arc::new(mock().into_connection());
        let approval = ApprovedChange::new(5, "create_project");
        let caller = SlugClaimCaller::project_writer().cleared(Clearance::approved(&approval));
        require_creation_clearance(db.as_ref(), "shop", &caller)
            .await
            .expect("in time");
        assert!(approval.run().end(), "looking does not start it");

        let approval = ApprovedChange::new(5, "create_project");
        let caller = SlugClaimCaller::project_writer().cleared(Clearance::approved(&approval));
        let service = super::super::tests::create_test_services(
            db,
            Arc::new(super::super::tests::MockJobQueue::new()),
        )
        .await;
        service
            .ensure_creation_cleared("shop", &caller)
            .await
            .expect("in time");
        assert!(!approval.run().end(), "the repository is being created");
    }

    #[tokio::test]
    async fn with_approvals_on_a_creation_that_skipped_the_gate_is_refused() {
        let db = mock()
            .append_query_results([vec![settings(true)]])
            .into_connection();

        let error = require_creation_clearance(&db, "shop", &SlugClaimCaller::project_writer())
            .await
            .expect_err("an import or a workspace cannot create around the approval");

        assert!(matches!(
            &error,
            ProjectError::CreationNeedsSecondPerson { name } if name == "shop"
        ));
        assert!(error.to_string().contains("'shop'"));
        assert!(error.to_string().contains("POST /projects"));
    }

    #[tokio::test]
    async fn a_creation_the_gate_cleared_is_not_looked_up_again() {
        // A database that fails every query: a cleared caller reads nothing.
        let db = mock().into_connection();

        require_creation_clearance(
            &db,
            "shop",
            &SlugClaimCaller::project_writer().cleared(approved()),
        )
        .await
        .expect("the gate already decided");
    }

    #[tokio::test]
    async fn settings_that_cannot_be_read_stop_the_creation() {
        let db = mock()
            .append_query_errors([DbErr::Custom("connection lost".to_string())])
            .into_connection();

        let error = require_creation_clearance(&db, "shop", &SlugClaimCaller::project_writer())
            .await
            .expect_err("fails closed");

        assert!(matches!(
            &error,
            ProjectError::DatabaseError { reason }
                if reason.contains("'shop'") && reason.contains("connection lost")
        ));
    }

    #[test]
    fn a_caller_is_not_cleared_unless_the_gate_says_so() {
        assert!(SlugClaimCaller::project_writer().clearance.is_none());
    }

    /// Approvals were off when the gate looked, so nobody was asked: the
    /// insert asks the settings again, whatever the gate answered. The same
    /// request can wait for an approval, so the refusal says to send it again.
    #[tokio::test]
    async fn a_creation_nobody_was_asked_about_is_looked_up_again() {
        let db = mock()
            .append_query_results([vec![settings(true)]])
            .into_connection();
        let caller = SlugClaimCaller::project_writer().cleared(Clearance::NotAsked {
            action: "create_project",
        });

        let error = require_creation_clearance(&db, "shop", &caller)
            .await
            .expect_err("nobody approved it");
        assert!(
            matches!(
                &error,
                ProjectError::Clearance(ClearanceRefused::NowRequired { action })
                    if action == "create_project"
            ),
            "{error:?}"
        );
        let problem = temps_core::problemdetails::Problem::from(error);
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
        assert_eq!(problem.body["error_code"], "APPROVAL_NOW_REQUIRED");
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("FOR SHARE"), "held until the insert: {log}");
    }
}
