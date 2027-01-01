// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Project-scoped permission mapping for the four fixed team roles
//! (`owner`/`admin`/`deployer`/`viewer`).
//!
//! This is the single place those labels acquire permission semantics.
//! A plugin can supply a different answer for an individual membership via
//! [`temps_core::MembershipPermissionResolver`], but the result is still
//! capped by the team's grant role resolved through this same mapping.
//!
//! Lives here rather than as a method on [`TeamRole`] because
//! `temps-entities` is a pure Sea-ORM data crate with no dependency on
//! `temps-auth`, where `Permission` is defined.

use temps_auth::permissions::Permission;
use temps_entities::TeamRole;

/// Read-only permissions across project-scoped resources. No instance-admin
/// surfaces (`Users*`, `System*`, `ApiKeys*`, `Settings*`, `Audit*`) — those
/// are never project-scoped, so they have no place in a project-role
/// permission set regardless of which role.
const VIEWER: &[Permission] = &[
    Permission::ProjectsRead,
    Permission::DeploymentsRead,
    Permission::DomainsRead,
    Permission::EnvironmentsRead,
    Permission::LogsRead,
    Permission::MetricsRead,
    Permission::AnalyticsRead,
    Permission::BackupsRead,
    Permission::CronsRead,
    Permission::ExternalServicesRead,
    Permission::FilesRead,
    Permission::PipelinesRead,
    Permission::ErrorTrackingRead,
    Permission::StatusPageRead,
    Permission::OtelRead,
    Permission::VulnerabilityScansRead,
    Permission::BlobRead,
    Permission::KvRead,
    Permission::StacksRead,
    Permission::SandboxesRead,
    Permission::SpeedInsightsRead,
    Permission::SessionMetricsRead,
    Permission::FunnelRead,
    Permission::DeploymentTokensRead,
    Permission::EdgeRulesRead,
    Permission::WorkflowsRead,
];

/// `viewer` plus the ability to ship code and manage what shipping it
/// needs — deploy, and the env vars/pipelines that go with it. Cannot
/// delete resources, touch domains, or change project settings.
const DEPLOYER_ADDITIONS: &[Permission] = &[
    Permission::DeploymentsCreate,
    Permission::DeploymentsWrite,
    Permission::EnvironmentsCreate,
    Permission::EnvironmentsWrite,
    Permission::PipelinesCreate,
    Permission::PipelinesWrite,
    Permission::PipelinesExecute,
    Permission::StacksWrite,
    // Durable workflows (ADR-106): start, operate and signal runs.
    Permission::WorkflowRunsCreate,
    Permission::WorkflowRunsWrite,
    Permission::WorkflowEventsCreate,
    // Work inside the project's shared workspaces: edit their files, run
    // commands, pause and resume them. Destroying a workspace someone else
    // created stays with project admins (it needs `ProjectsWrite`).
    Permission::SandboxesWrite,
    Permission::SandboxesExec,
    // Connect a workspace of their own to the project's development data: the
    // `<project>_sandbox` namespace all of its sandboxes share (ADR-084).
    Permission::SandboxesRuntimeEnvironment,
    // Back up the project's own database on a shared server now. Choosing
    // how often, restoring and downloading need `BackupsWrite` (admins).
    Permission::DatabaseBackupsCreate,
];

/// `deployer` plus full operational control of a project — every
/// resource's write/create/delete variants and project settings — but
/// **not** the ability to destroy the project itself. Excludes
/// `ProjectsDelete`: the standard "project admin, not owner" split.
const ADMIN_ADDITIONS: &[Permission] = &[
    Permission::ProjectsWrite,
    Permission::DeploymentsDelete,
    Permission::DomainsCreate,
    Permission::DomainsWrite,
    Permission::DomainsDelete,
    Permission::EnvironmentsDelete,
    Permission::BackupsCreate,
    Permission::BackupsWrite,
    Permission::BackupsDelete,
    Permission::CronsCreate,
    Permission::CronsWrite,
    Permission::CronsDelete,
    Permission::ExternalServicesCreate,
    Permission::ExternalServicesWrite,
    Permission::ExternalServicesDelete,
    Permission::FilesWrite,
    Permission::FilesUpload,
    Permission::FilesDelete,
    Permission::ErrorTrackingWrite,
    Permission::ErrorTrackingCreate,
    Permission::StatusPageWrite,
    Permission::StatusPageCreate,
    Permission::StatusPageDelete,
    Permission::VulnerabilityScansWrite,
    Permission::VulnerabilityScansCreate,
    Permission::VulnerabilityScansDelete,
    Permission::BlobWrite,
    Permission::BlobDelete,
    Permission::KvWrite,
    Permission::KvDelete,
    Permission::StacksCreate,
    Permission::StacksDelete,
    Permission::DeploymentTokensWrite,
    Permission::DeploymentTokensCreate,
    Permission::DeploymentTokensDelete,
    Permission::OtelWrite,
    // Edge rules decide who reaches the project (ADR-089), like its domains
    // and IP rules: project configuration, not something a deploy needs.
    Permission::EdgeRulesWrite,
    // Workflow settings, credentials, run deletion and reading decrypted
    // payloads (ADR-106) are project administration.
    Permission::WorkflowsWrite,
    Permission::WorkflowRunsDelete,
    Permission::WorkflowPayloadsRead,
    // A shell in a running container reads the environment's secrets and can
    // change what it serves without a deployment. The instance role or API
    // key has to include it too, which the `user` role does not.
    Permission::ContainersExec,
];

/// `admin` plus the one thing only an owner can do: delete the project.
const OWNER_ADDITIONS: &[Permission] = &[Permission::ProjectsDelete];

/// Project-scoped permission set for a fixed team role.
///
/// Sets are strictly monotonic — `viewer ⊆ deployer ⊆ admin ⊆ owner` — by
/// construction (each tier is the prior tier's `Vec` extended with that
/// tier's additions), not by separately-maintained lists that could drift
/// out of the subset relationship.
pub fn fixed_role_permissions(role: TeamRole) -> Vec<Permission> {
    let mut perms: Vec<Permission> = VIEWER.to_vec();
    if matches!(role, TeamRole::Deployer | TeamRole::Admin | TeamRole::Owner) {
        perms.extend_from_slice(DEPLOYER_ADDITIONS);
    }
    if matches!(role, TeamRole::Admin | TeamRole::Owner) {
        perms.extend_from_slice(ADMIN_ADDITIONS);
    }
    if role == TeamRole::Owner {
        perms.extend_from_slice(OWNER_ADDITIONS);
    }
    perms
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn as_set(role: TeamRole) -> HashSet<Permission> {
        fixed_role_permissions(role).into_iter().collect()
    }

    #[test]
    fn viewer_is_read_only() {
        let perms = as_set(TeamRole::Viewer);
        for p in &perms {
            let s = p.to_string();
            assert!(
                s.ends_with(":read"),
                "viewer permission set must be read-only, found {s}"
            );
        }
        assert!(!perms.contains(&Permission::DeploymentsCreate));
        assert!(!perms.contains(&Permission::DeploymentsWrite));
        assert!(!perms.contains(&Permission::ProjectsDelete));
        assert!(!perms.contains(&Permission::EnvironmentsWrite));
    }

    #[test]
    fn deployer_adds_deploy_not_delete() {
        let perms = as_set(TeamRole::Deployer);
        assert!(perms.contains(&Permission::DeploymentsCreate));
        assert!(perms.contains(&Permission::DeploymentsWrite));
        assert!(perms.contains(&Permission::EnvironmentsWrite));
        for p in &perms {
            let s = p.to_string();
            assert!(!s.ends_with(":delete"), "deployer must not hold {s}");
        }
        assert!(!perms.contains(&Permission::ProjectsWrite));
        assert!(!perms.contains(&Permission::ProjectsDelete));
    }

    #[test]
    fn admin_excludes_project_delete() {
        let perms = as_set(TeamRole::Admin);
        assert!(perms.contains(&Permission::DeploymentsDelete));
        assert!(perms.contains(&Permission::DomainsDelete));
        assert!(perms.contains(&Permission::ProjectsWrite));
        assert!(
            !perms.contains(&Permission::ProjectsDelete),
            "admin must not hold ProjectsDelete — that's owner-only"
        );
    }

    #[test]
    fn edge_rules_are_read_by_every_role_and_written_by_admins() {
        for role in [
            TeamRole::Viewer,
            TeamRole::Deployer,
            TeamRole::Admin,
            TeamRole::Owner,
        ] {
            assert!(
                as_set(role).contains(&Permission::EdgeRulesRead),
                "{role:?}"
            );
        }
        assert!(!as_set(TeamRole::Viewer).contains(&Permission::EdgeRulesWrite));
        assert!(!as_set(TeamRole::Deployer).contains(&Permission::EdgeRulesWrite));
        assert!(as_set(TeamRole::Admin).contains(&Permission::EdgeRulesWrite));
        assert!(as_set(TeamRole::Owner).contains(&Permission::EdgeRulesWrite));
    }

    /// Shared workspaces: a viewer reads them, a deployer works in them, and
    /// destroying one someone else created needs `ProjectsWrite`, which
    /// only project admins and owners hold.
    #[test]
    fn sandbox_permissions_follow_the_shared_workspace_tiers() {
        let viewer = as_set(TeamRole::Viewer);
        let deployer = as_set(TeamRole::Deployer);
        assert!(viewer.contains(&Permission::SandboxesRead));
        assert!(!viewer.contains(&Permission::SandboxesWrite));
        assert!(!viewer.contains(&Permission::SandboxesExec));
        assert!(!viewer.contains(&Permission::SandboxesRuntimeEnvironment));
        assert!(deployer.contains(&Permission::SandboxesWrite));
        assert!(deployer.contains(&Permission::SandboxesExec));
        assert!(deployer.contains(&Permission::SandboxesRuntimeEnvironment));
        assert!(!deployer.contains(&Permission::ProjectsWrite));
        for role in [TeamRole::Admin, TeamRole::Owner] {
            let perms = as_set(role);
            assert!(perms.contains(&Permission::SandboxesWrite), "{role:?}");
            assert!(perms.contains(&Permission::ProjectsWrite), "{role:?}");
        }
    }

    /// Per-database backups: a viewer sees them, a deployer backs up now,
    /// and only admins and owners schedule, restore and download.
    #[test]
    fn database_backup_permissions_follow_the_project_roles() {
        let viewer = as_set(TeamRole::Viewer);
        let deployer = as_set(TeamRole::Deployer);
        assert!(viewer.contains(&Permission::BackupsRead));
        assert!(!viewer.contains(&Permission::DatabaseBackupsCreate));
        assert!(deployer.contains(&Permission::DatabaseBackupsCreate));
        assert!(!deployer.contains(&Permission::BackupsWrite));
        assert!(!deployer.contains(&Permission::BackupsCreate));
        for role in [TeamRole::Admin, TeamRole::Owner] {
            let perms = as_set(role);
            assert!(
                perms.contains(&Permission::DatabaseBackupsCreate),
                "{role:?}"
            );
            assert!(perms.contains(&Permission::BackupsWrite), "{role:?}");
        }
    }

    /// A shell in a production container is project administration, unlike one
    /// in a shared workspace (`SandboxesExec`), which a deployer works in.
    #[test]
    fn only_admins_and_owners_enter_containers() {
        for (role, expected) in [
            (TeamRole::Viewer, false),
            (TeamRole::Deployer, false),
            (TeamRole::Admin, true),
            (TeamRole::Owner, true),
        ] {
            assert_eq!(
                as_set(role).contains(&Permission::ContainersExec),
                expected,
                "{role:?}"
            );
        }
    }

    #[test]
    fn owner_includes_project_delete() {
        assert!(as_set(TeamRole::Owner).contains(&Permission::ProjectsDelete));
    }

    #[test]
    fn permission_sets_are_monotonic() {
        let viewer = as_set(TeamRole::Viewer);
        let deployer = as_set(TeamRole::Deployer);
        let admin = as_set(TeamRole::Admin);
        let owner = as_set(TeamRole::Owner);

        assert!(viewer.is_subset(&deployer), "viewer ⊆ deployer must hold");
        assert!(deployer.is_subset(&admin), "deployer ⊆ admin must hold");
        assert!(admin.is_subset(&owner), "admin ⊆ owner must hold");

        // And strictly so — each tier actually adds something.
        assert!(viewer.len() < deployer.len());
        assert!(deployer.len() < admin.len());
        assert!(admin.len() < owner.len());
    }

    #[test]
    fn no_instance_admin_surfaces_leak_into_any_tier() {
        for role in [
            TeamRole::Viewer,
            TeamRole::Deployer,
            TeamRole::Admin,
            TeamRole::Owner,
        ] {
            for p in fixed_role_permissions(role) {
                let s = p.to_string();
                assert!(
                    !s.starts_with("users:")
                        && !s.starts_with("system:")
                        && !s.starts_with("api_keys:")
                        && !s.starts_with("settings:")
                        && !s.starts_with("audit:"),
                    "project role {role:?} must never hold instance-admin permission {s}"
                );
            }
        }
    }

    #[test]
    fn workflow_permissions_follow_the_team_tiers() {
        let viewer = as_set(TeamRole::Viewer);
        let deployer = as_set(TeamRole::Deployer);
        let admin = as_set(TeamRole::Admin);
        assert!(viewer.contains(&Permission::WorkflowsRead));
        assert!(!viewer.contains(&Permission::WorkflowRunsCreate));
        for permission in [
            Permission::WorkflowRunsCreate,
            Permission::WorkflowRunsWrite,
            Permission::WorkflowEventsCreate,
        ] {
            assert!(deployer.contains(&permission), "{permission}");
        }
        for permission in [
            Permission::WorkflowsWrite,
            Permission::WorkflowRunsDelete,
            Permission::WorkflowPayloadsRead,
        ] {
            assert!(!deployer.contains(&permission), "{permission}");
            assert!(admin.contains(&permission), "{permission}");
        }
    }
}
