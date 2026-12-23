// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

mod access_log;
mod agent;
mod approval;
mod audit;
mod handler;
pub use handler::{configure_routes, ServiceAccessApiDoc};
use std::sync::Arc;
pub struct AccessAppState {
    pub coordinator: Arc<crate::coordinator::ServiceAccessCoordinator>,
    pub service: Arc<crate::service::ServiceAccessService>,
    /// Agent keys, agent sessions and the agent proxy (ADR-132).
    pub agent: Arc<crate::agent::AgentAccessService>,
    /// Reads the per-request vault access log.
    pub access_log: Arc<crate::access_log::AccessLogService>,
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    /// Decides whether a browser session must step up (recent MFA) before
    /// minting a credential, as for every other API key.
    pub sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    /// Optional organization/team authorization extension, absent in OSS.
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

mod vaults;

mod assignments;
mod sessions;

mod general_vaults;

mod links;

mod general_sessions;

mod general_services;
