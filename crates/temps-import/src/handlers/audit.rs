// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit events for import operations.
//!
//! `create_plan` only reads from the source platform, but `execute_import`
//! creates real projects/services/deployments from user-supplied platform
//! credentials — exactly the kind of write operation CLAUDE.md requires an
//! audit trail for, and the only one worth recording here.

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation};

use super::types::{ExecuteImportResponse, ImportExecutionStatus};

#[derive(Debug, Clone, Serialize)]
pub struct ImportExecutedAudit {
    pub context: AuditContext,
    pub session_id: String,
    pub project_name: String,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub dry_run: bool,
    /// Whether the caller asked for the application to be started
    pub start_requested: bool,
    /// Whether the import did what was asked for. Importing without starting
    /// counts; an application that was started but does not answer does not.
    pub succeeded: bool,
    /// The status returned to the caller, absent when execution returned an
    /// error (managed services may already have been created by then)
    pub status: Option<ImportExecutionStatus>,
}

impl ImportExecutedAudit {
    /// The event for one execution, from what it returned.
    pub fn new<E>(
        context: AuditContext,
        request: ImportExecutionRequested,
        result: Result<&ExecuteImportResponse, E>,
    ) -> Self {
        let response = result.ok();
        let status = response.map(|response| response.status);
        Self {
            context,
            session_id: request.session_id,
            project_name: request.project_name,
            project_id: response.and_then(|response| response.project_id),
            environment_id: response.and_then(|response| response.environment_id),
            dry_run: request.dry_run,
            start_requested: request.start,
            succeeded: matches!(
                status,
                Some(ImportExecutionStatus::Completed | ImportExecutionStatus::ImportedNotStarted)
            ),
            status,
        }
    }
}

/// What the caller asked to execute, as the audit event records it.
#[derive(Debug, Clone)]
pub struct ImportExecutionRequested {
    pub session_id: String,
    pub project_name: String,
    pub dry_run: bool,
    pub start: bool,
}

impl AuditOperation for ImportExecutedAudit {
    fn operation_type(&self) -> String {
        "IMPORT_EXECUTED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> AuditContext {
        AuditContext {
            user_id: 7,
            ip_address: None,
            user_agent: "test".to_string(),
        }
    }

    fn requested(start: bool) -> ImportExecutionRequested {
        ImportExecutionRequested {
            session_id: "session-1".to_string(),
            project_name: "shop".to_string(),
            dry_run: false,
            start,
        }
    }

    fn response(status: ImportExecutionStatus) -> ExecuteImportResponse {
        ExecuteImportResponse {
            session_id: "session-1".to_string(),
            status,
            project_id: Some(3),
            environment_id: Some(4),
            deployment_id: None,
            step_results: vec![],
        }
    }

    #[test]
    fn records_that_the_import_was_asked_not_to_start() {
        let response = response(ImportExecutionStatus::ImportedNotStarted);
        let event = ImportExecutedAudit::new::<()>(context(), requested(false), Ok(&response));
        assert!(event.succeeded);
        let json: serde_json::Value =
            serde_json::from_str(&AuditOperation::serialize(&event).unwrap()).unwrap();
        assert_eq!(json["start_requested"], false);
        assert_eq!(json["status"], "imported-not-started");
        assert_eq!(json["project_id"], 3);
    }

    #[test]
    fn records_a_started_import_by_its_outcome() {
        let completed = response(ImportExecutionStatus::Completed);
        let failed = response(ImportExecutionStatus::Failed);
        let event = ImportExecutedAudit::new::<()>(context(), requested(true), Ok(&completed));
        assert!(event.succeeded && event.start_requested);
        let event = ImportExecutedAudit::new::<()>(context(), requested(true), Ok(&failed));
        assert!(!event.succeeded);
    }

    #[test]
    fn records_an_execution_that_returned_an_error() {
        let event = ImportExecutedAudit::new(context(), requested(false), Err("boom"));
        assert!(!event.succeeded);
        assert_eq!(event.status, None);
        assert_eq!(event.project_id, None);
        assert_eq!(event.session_id, "session-1");
    }
}
