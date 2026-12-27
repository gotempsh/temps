// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation};

pub use temps_ci_tokens::handlers::audit::*;
pub use temps_nodes::handlers::audit::*;
pub use temps_traefik_discovery::handlers::audit::*;

// ── Deployment lifecycle audits ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentRollbackAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub deployment_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentPausedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub deployment_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentResumedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub deployment_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentCancelledAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub deployment_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentTeardownAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub deployment_id: i32,
}

/// A deployment received the host's Docker socket (ADR 045).
///
/// Recorded per deployment that actually got the mount, naming the project and
/// the host that granted it. The grant itself is not API-writable, so this is
/// the only durable record that a given container was root-equivalent on a
/// given machine — which is exactly what an operator reconstructing an
/// incident needs.
#[derive(Debug, Clone, Serialize)]
pub struct DeploymentDockerSocketMountedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub deployment_id: i32,
    /// Host that mounted it: a worker node's name, or `control-plane`.
    pub node: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentTeardownAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
}

/// Someone changed how an environment's deployments receive credentials
/// (ADR-137). Going back to `env` is the rollback, so both modes are
/// recorded.
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentCredentialDeliveryChangedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub previous_mode: String,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentPromotedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub source_deployment_id: i32,
    pub target_environment_id: i32,
}

/// A user sent a redacted failure-trace report to the Temps team, or opened
/// a pre-filled GitHub issue, for a failed deployment. Never carries the
/// report content itself -- just that a report was made, and for what.
#[derive(Debug, Clone, Serialize)]
pub struct DeploymentFailureReportedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub deployment_id: i32,
    pub job_id: String,
}

// ── Container action audits ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct ContainerActionAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub container_id: String,
    pub action: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContainerEnvironmentVariableRevealedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub container_id: String,
    pub variable_name: String,
}

/// What a [`ContainerAccessAudit`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerAccessKind {
    /// One command run in the container.
    Command,
    /// An interactive terminal opened in the container.
    Terminal,
}

/// How a request to use a container ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerAccessOutcome {
    /// The command ran, or the terminal was opened: its shell was started,
    /// or the worker the container runs on accepted the terminal.
    Allowed,
    /// The request was turned down and nothing ran in the container.
    Refused,
    /// Something went wrong. `reached_container` says whether the command
    /// may have run all the same (a timeout, a lost connection).
    Failed,
}

/// Someone ran a command in a container of an environment, opened a terminal
/// in one, or was refused.
///
/// The command, its arguments and its output are never part of this record:
/// they can hold secrets. It says that a command was run, by whom and where.
///
/// A caller without `containers:exec` is not recorded here but as
/// `PERMISSION_DENIED`, like every other missing permission.
#[derive(Debug, Clone, Serialize)]
pub struct ContainerAccessAudit {
    #[serde(skip)]
    pub kind: ContainerAccessKind,
    pub context: AuditContext,
    /// The kind of credential used: `session`, `cli_token`, `api_key` or
    /// `deployment_token`.
    pub auth_source: &'static str,
    /// The id of the API key or deployment token used.
    pub credential_id: Option<i32>,
    pub project_id: i32,
    pub environment_id: i32,
    /// The container found, or the start of what was asked for when none was.
    pub container_id: String,
    /// The container's deployment. Absent when no container was found.
    pub deployment_id: Option<i32>,
    /// The worker the container runs on. Absent for a container on the
    /// control plane, and when no container was found.
    pub node_id: Option<i32>,
    pub outcome: ContainerAccessOutcome,
    /// Whether the request was handed to the container's runtime.
    pub reached_container: bool,
    /// The title of the answer to a refused or failed request. Not its
    /// detail, which can quote the command.
    pub reason: Option<String>,
    /// The exit code of a command that ran to its end.
    pub exit_code: Option<i64>,
}

impl AuditOperation for ContainerAccessAudit {
    fn operation_type(&self) -> String {
        match self.kind {
            ContainerAccessKind::Command => "CONTAINER_COMMAND",
            ContainerAccessKind::Terminal => "CONTAINER_TERMINAL",
        }
        .to_string()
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

// ── External image audits ────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct ExternalImagePushedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub image_ref: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentOperationAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub deployment_id: String,
    pub operation: String,
}

// ── Remote deployment audits ─────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct DeployFromImageAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub image_ref: String,
    pub deployment_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeployFromStaticAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub deployment_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeployFromUploadedSourceAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub deployment_id: i32,
    pub source_bundle_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeployFromImageUploadAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub deployment_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct StaticBundleUploadedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub bundle_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalImageRegisteredAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub image_id: i32,
    pub image_ref: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalImageDeletedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub image_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct StaticBundleDeletedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub bundle_id: i32,
}

// ── Deployment token audits ──────────────────────────────────────────────────

// ── Node audits ─────────────────────────────────────────────────────────────

// ── Traefik discovery audits ────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeHealthPolicyUpdatedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub environment_id: i32,
    pub enabled: bool,
    pub paused: bool,
    pub required_healthy: Option<i32>,
}

// ── AuditOperation implementations ──────────────────────────────────────────

macro_rules! impl_audit_operation {
    ($type:ty, $op:expr) => {
        impl AuditOperation for $type {
            fn operation_type(&self) -> String {
                $op.to_string()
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
    };
}

impl_audit_operation!(
    RuntimeHealthPolicyUpdatedAudit,
    "RUNTIME_HEALTH_POLICY_UPDATED"
);
impl_audit_operation!(DeploymentRollbackAudit, "DEPLOYMENT_ROLLBACK");
impl_audit_operation!(DeploymentPausedAudit, "DEPLOYMENT_PAUSED");
impl_audit_operation!(DeploymentResumedAudit, "DEPLOYMENT_RESUMED");
impl_audit_operation!(DeploymentCancelledAudit, "DEPLOYMENT_CANCELLED");
impl_audit_operation!(DeploymentTeardownAudit, "DEPLOYMENT_TEARDOWN");
impl_audit_operation!(DeploymentPromotedAudit, "DEPLOYMENT_PROMOTED");
impl_audit_operation!(
    DeploymentFailureReportedAudit,
    "DEPLOYMENT_FAILURE_REPORTED"
);
impl_audit_operation!(
    DeploymentDockerSocketMountedAudit,
    "DEPLOYMENT_DOCKER_SOCKET_MOUNTED"
);
impl_audit_operation!(EnvironmentTeardownAudit, "ENVIRONMENT_TEARDOWN");
impl_audit_operation!(
    EnvironmentCredentialDeliveryChangedAudit,
    "ENVIRONMENT_CREDENTIAL_DELIVERY_CHANGED"
);
impl_audit_operation!(ContainerActionAudit, "CONTAINER_ACTION");
impl_audit_operation!(
    ContainerEnvironmentVariableRevealedAudit,
    "CONTAINER_ENVIRONMENT_VARIABLE_REVEALED"
);
impl_audit_operation!(ExternalImagePushedAudit, "EXTERNAL_IMAGE_PUSHED");
impl_audit_operation!(DeploymentOperationAudit, "DEPLOYMENT_OPERATION_EXECUTED");
impl_audit_operation!(DeployFromImageAudit, "DEPLOY_FROM_IMAGE");
impl_audit_operation!(DeployFromStaticAudit, "DEPLOY_FROM_STATIC");
impl_audit_operation!(DeployFromUploadedSourceAudit, "DEPLOY_FROM_UPLOADED_SOURCE");
impl_audit_operation!(DeployFromImageUploadAudit, "DEPLOY_FROM_IMAGE_UPLOAD");
impl_audit_operation!(StaticBundleUploadedAudit, "STATIC_BUNDLE_UPLOADED");
impl_audit_operation!(ExternalImageRegisteredAudit, "EXTERNAL_IMAGE_REGISTERED");
impl_audit_operation!(ExternalImageDeletedAudit, "EXTERNAL_IMAGE_DELETED");
impl_audit_operation!(StaticBundleDeletedAudit, "STATIC_BUNDLE_DELETED");
