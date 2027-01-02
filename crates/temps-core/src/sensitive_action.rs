// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Extension point for authorizing security-sensitive control-plane actions.
//!
//! Domain crates classify an operation with [`SensitiveAction`] and ask the
//! registered [`SensitiveActionAuthorizer`] for a decision before mutating
//! state. The authorizer owns policy; callers do not need to know whether a
//! decision came from recent identity verification, the principal type, or a
//! stricter installation-specific rule.

use async_trait::async_trait;
use thiserror::Error;

/// A control-plane operation whose impact warrants an additional policy check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SensitiveAction {
    CreateApiKey,
    InstallExternalPlugin {
        name: String,
    },
    ChangeExternalPluginGrants {
        name: String,
    },
    UninstallExternalPlugin {
        name: String,
    },
    RotateApiKey {
        api_key_id: i32,
    },
    /// Widen or clear the networks an API key may be used from (ADR-137): a
    /// copy of the key taken earlier starts working from more places.
    /// Narrowing them is not sensitive and is never challenged.
    WidenApiKeyNetworks {
        api_key_id: i32,
    },
    DeleteEnvironment {
        project_id: i32,
        environment_id: i32,
    },
    DrainNode {
        node_id: i32,
    },
    /// Remove a node from the cluster: Temps removes the containers it left
    /// on that host, and `force` gives up track of any it cannot confirm.
    RemoveNode {
        node_id: i32,
    },
    /// Turn on the cluster's WireGuard mesh: every node's firewall and
    /// underlay change.
    EnableWireguardMesh,
    /// Turn the cluster's WireGuard mesh off; refused while anything uses it.
    DisableWireguardMesh,
    /// Pair a node the control plane dials (ADR 048 D2b): whoever runs the
    /// returned command at the given address joins the cluster.
    CreateNodePairing,
    /// Add a server over SSH (ADR 048 D2c): the control plane logs in to it
    /// with the operator's credentials, runs commands as root and pairs it.
    AddNodeOverSsh,
    /// Make a mesh member the hub (ADR 048 D4): it relays, and can read,
    /// traffic between members that cannot reach each other.
    SetWireguardMeshHub,
    /// Change the cluster compute pool (ADR 056): every never-applied
    /// overlay allocation is re-assigned from the new pool.
    ChangeClusterComputePool,
    /// Give the cluster a new VXLAN network ID (ADR 062): every overlay is
    /// rebuilt on it, and cross-node traffic pauses until each node follows.
    ChangeClusterNetworkId,
    /// Destroy every sandbox on a worker node, from all owners, including
    /// their files (ADR-048). `node` is the name or id the caller gave.
    EvictNodeSandboxes {
        node: String,
    },
    CreateOidcProvider,
    UpdateOidcProvider {
        provider_id: i32,
    },
    /// Disable an identity provider and change nothing else about it. It only
    /// takes access away, so it never waits for a second person (ADR-136).
    DisableOidcProvider {
        provider_id: i32,
    },
    CreateOidcRoleMapping {
        provider_id: i32,
    },
    DeleteOidcRoleMapping {
        mapping_id: i32,
    },
    AssignRole {
        user_id: i32,
    },
    /// Reset another user's password to a generated temporary one, revoking
    /// all of their sessions.
    ResetUserPassword {
        user_id: i32,
    },
    /// Remove another user's second factor (TOTP secret and recovery codes),
    /// revoking all of their sessions. Recovery for a user who lost both.
    ResetUserMfa {
        user_id: i32,
    },
    /// Remove the identities another user signs in with through single
    /// sign-on, revoking all of their sessions, so their next sign-in links
    /// an identity again.
    ResetUserSsoLink {
        user_id: i32,
    },
    /// Let the caller's own next single sign-on link an identity to their
    /// account, which a sign-in alone does not do for a privileged account
    /// on a provider that confirms privileged access.
    AllowOwnSsoLink,
    /// Create an account with one or more roles.
    CreateUser,
    /// Bring a deleted account back, with the password, second factor and
    /// roles it had.
    RestoreUser {
        user_id: i32,
    },
    /// Change another account's email address, which is where its password
    /// reset links go and what an identity provider links it by.
    ChangeUserEmail {
        user_id: i32,
    },
    /// Let administrators of the linked Temps Cloud organization sign in to
    /// this console as administrators.
    EnableCloudConsoleAccess,
    /// Create or change a mail server that delivers password reset links:
    /// whoever runs it can read them.
    ChangeAccountMailServer,
    /// Change the address of this installation that password reset links
    /// point at: whoever answers there receives the reset token.
    ChangeExternalUrl,
    /// Change the email address of the account that is signed in.
    UpdateAccountEmail,
    /// Change what an enrolled account's second factor consists of: add or
    /// remove a passkey, add or remove the authenticator app. Whoever can do
    /// this can replace the account's factors with their own.
    ManageSecondFactors,
    RotateClusterCa,
    /// Put this server's encryption key on record although it does not open every
    /// stored secret.
    KeepEncryptionKey,
    RestoreExternalService {
        service_id: i32,
    },
    /// Drop a non-empty database of a managed service and fill it with data
    /// imported from an external server.
    ReplaceServiceDatabase {
        service_id: i32,
    },
    DeleteBackup {
        backup_id: String,
    },
    RollbackPgUpgrade {
        service_id: i32,
        upgrade_id: i32,
    },
    DeleteTeam {
        team_id: i32,
    },
    DeleteDomain {
        domain: String,
    },
    DeleteGitProvider {
        provider_id: i32,
    },
    /// Replace the upstream credentials used by an existing git connection.
    ReauthorizeGitConnection,
    DeleteGitConnection {
        connection_id: i32,
    },
    /// Create a token that calls the API for a project.
    CreateDeploymentToken {
        project_id: i32,
    },
    RotateDeploymentToken {
        project_id: i32,
        token_id: i32,
    },
    /// Give a project's deployments access to the Temps API, or change which.
    /// No project yet while one is created with it.
    AllowDeploymentApiAccess {
        project_id: Option<i32>,
    },
    /// Give the deployments of every project created from now on more access
    /// to the Temps API.
    WidenDefaultDeploymentApiAccess,
    /// Make a deployment token usable again or for longer, or change what it
    /// may do.
    WidenDeploymentToken {
        project_id: i32,
        token_id: i32,
    },
    DeleteDeploymentToken {
        project_id: i32,
        token_id: i32,
    },
    /// Retroactively backfill retention-days on already-ingested telemetry
    /// rows (spans, proxy_logs) for a project down to the configured policy.
    /// This is a hard-to-reverse purge of historical data (EE retention
    /// policies, ADR 0017 §7).
    RetentionRetroactiveApply {
        project_id: i32,
    },
    /// Create a project with — or rename one onto — a slug this host grants
    /// `/var/run/docker.sock` to (ADR 045). The project's containers become
    /// root-equivalent on every host that grants the slug.
    ClaimDockerSocketSlug {
        project_id: i32,
    },
    /// Rename a project away from a slug this host grants the Docker socket
    /// to (ADR 045). Revokes that service's host access everywhere and frees
    /// the slug for the next project created — a separate variant from the
    /// claim so the audit record and the 428 response name the direction.
    ReleaseDockerSocketSlug {
        project_id: i32,
    },
    /// Change a probe that can execute code with the host Docker socket.
    ChangeDockerSocketHealth {
        project_id: i32,
    },
    /// Change who an existing address is for (ADR 064 Security), either
    /// way: private to public exposes what it serves to the internet;
    /// public to private locks out everyone outside the network.
    ChangeAddressAudience {
        hostname: String,
        from: String,
        to: String,
    },
    /// Delete a Tailscale Service Temps created (ADR 065 D4). The Services
    /// API has no conditional delete, so a person confirms it, with the
    /// definition they were shown.
    DeleteTailscaleService {
        tailnet: String,
        name: String,
    },
    /// Change who a `tailnet_users` address admits (ADR 065 D6), on a run
    /// or its undo: a longer list lets more people in.
    ChangeTailnetPrincipals {
        hostname: String,
    },
    /// Turn on a tunnel's environment hosts (ADR 068 D3): every environment,
    /// preview environments included, gets a public name under the tunnel's
    /// domain at once.
    PublishEnvironmentHosts {
        connector_id: Option<i32>,
    },
    /// Add Linux capabilities back to a project's containers (container
    /// security): it weakens the hardening every project container gets.
    /// Removing them is not sensitive and is never challenged.
    AllowContainerCapabilities {
        project_id: i32,
    },
    /// Replace a project's Compose security policy: which checks on a
    /// Compose file (privileged containers, the Docker socket, host
    /// namespaces) the project may skip.
    UpdateComposeSecurityPolicy {
        project_id: i32,
    },
    /// Create a project, from a request or from a template: new code starts
    /// running on the installation's hosts.
    CreateProject,
    /// Change where a project's code comes from: its repository, the branch
    /// it deploys, or the kind of source (Git, image, uploaded files).
    ChangeProjectSource {
        project_id: i32,
    },
    /// Change the second-person approval settings while approvals are on:
    /// turning them off, or changing who can approve and for how long a
    /// request stands (ADR-136).
    ChangeApprovalSettings,
    /// Start a deployment by hand (from a branch, an image or a bundle) in
    /// an environment marked protected.
    DeployToProtectedEnvironment {
        project_id: i32,
        environment_id: i32,
    },
    /// Promote another environment's deployment into a protected one.
    PromoteToProtectedEnvironment {
        project_id: i32,
        environment_id: i32,
    },
    /// Roll a protected environment back to one of its earlier deployments.
    RollbackProtectedEnvironment {
        project_id: i32,
        environment_id: i32,
    },
    /// Turn an environment's protection off.
    UnprotectEnvironment {
        project_id: i32,
        environment_id: i32,
    },
    /// Loosen a rule for signing in: stop requiring a second factor, or let
    /// a console session last longer.
    RelaxSignInRules,
    /// Change which addresses and hostnames may reach the console.
    ChangeConsoleAccess,
    /// Create a token that lets a machine join the cluster.
    CreateNodeToken,
}

impl SensitiveAction {
    /// Whether the action hands out access, or decides who gets it: a stolen
    /// credential could use it to keep or widen its access. An installation
    /// that requires a second factor for sensitive actions does not let a
    /// credential without one (an API key) do these.
    pub fn grants_access(&self) -> bool {
        match self {
            Self::CreateApiKey
            | Self::RotateApiKey { .. }
            | Self::WidenApiKeyNetworks { .. }
            | Self::CreateUser
            | Self::RestoreUser { .. }
            | Self::ChangeUserEmail { .. }
            // Who the linked organization's sign-in admits, and where the
            // links that reset a password are sent and lead.
            | Self::EnableCloudConsoleAccess
            | Self::ChangeAccountMailServer
            | Self::ChangeExternalUrl
            | Self::AssignRole { .. }
            | Self::ResetUserPassword { .. }
            | Self::ResetUserMfa { .. }
            | Self::ResetUserSsoLink { .. }
            | Self::AllowOwnSsoLink
            | Self::UpdateAccountEmail
            | Self::ManageSecondFactors
            | Self::CreateOidcProvider
            | Self::UpdateOidcProvider { .. }
            | Self::CreateOidcRoleMapping { .. }
            | Self::DeleteOidcRoleMapping { .. }
            | Self::InstallExternalPlugin { .. }
            | Self::ChangeExternalPluginGrants { .. }
            | Self::CreateDeploymentToken { .. }
            | Self::RotateDeploymentToken { .. }
            | Self::WidenDeploymentToken { .. }
            | Self::AllowDeploymentApiAccess { .. }
            | Self::WidenDefaultDeploymentApiAccess
            | Self::ChangeConsoleAccess
            // Who can reach what an address serves.
            | Self::ChangeAddressAudience { .. }
            | Self::ChangeTailnetPrincipals { .. }
            | Self::PublishEnvironmentHosts { .. }
            // A new node is given the secrets of the workloads placed on it.
            | Self::CreateNodePairing
            | Self::AddNodeOverSsh
            | Self::CreateNodeToken
            // Each gives a project a way onto the host it runs on.
            | Self::ClaimDockerSocketSlug { .. }
            | Self::ChangeDockerSocketHealth { .. }
            | Self::AllowContainerCapabilities { .. }
            | Self::UpdateComposeSecurityPolicy { .. }
            | Self::RelaxSignInRules => true,
            Self::UninstallExternalPlugin { .. }
            | Self::DeleteEnvironment { .. }
            | Self::DrainNode { .. }
            | Self::RemoveNode { .. }
            | Self::EnableWireguardMesh
            | Self::DisableWireguardMesh
            | Self::SetWireguardMeshHub
            | Self::ChangeClusterComputePool
            | Self::ChangeClusterNetworkId
            | Self::EvictNodeSandboxes { .. }
            | Self::RotateClusterCa
            | Self::KeepEncryptionKey
            | Self::RestoreExternalService { .. }
            | Self::ReplaceServiceDatabase { .. }
            | Self::DeleteBackup { .. }
            | Self::RollbackPgUpgrade { .. }
            | Self::DeleteTeam { .. }
            | Self::DeleteDomain { .. }
            | Self::DeleteGitProvider { .. }
            | Self::ReauthorizeGitConnection
            | Self::DeleteGitConnection { .. }
            | Self::DeleteDeploymentToken { .. }
            | Self::RetentionRetroactiveApply { .. }
            | Self::ReleaseDockerSocketSlug { .. }
            | Self::DeleteTailscaleService { .. }
            | Self::DisableOidcProvider { .. }
            // What a project runs and where, not who may do what.
            | Self::CreateProject
            | Self::ChangeProjectSource { .. }
            | Self::DeployToProtectedEnvironment { .. }
            | Self::PromoteToProtectedEnvironment { .. }
            | Self::RollbackProtectedEnvironment { .. }
            | Self::UnprotectEnvironment { .. }
            // Held for a second person whenever it matters: while approvals
            // are on.
            | Self::ChangeApprovalSettings => false,
        }
    }

    /// Whether the action asks for a second factor only where the
    /// installation requires one for sensitive actions. The others always
    /// ask a user who has one.
    pub fn asks_only_when_required(&self) -> bool {
        matches!(
            self,
            Self::CreateUser
                | Self::RestoreUser { .. }
                | Self::ChangeUserEmail { .. }
                | Self::RelaxSignInRules
                | Self::CreateDeploymentToken { .. }
                | Self::WidenDeploymentToken { .. }
                | Self::AllowDeploymentApiAccess { .. }
                | Self::WidenDefaultDeploymentApiAccess
                | Self::ChangeConsoleAccess
                | Self::CreateNodeToken
        )
    }

    /// Stable identifier suitable for API responses, policy matching, and
    /// audit records.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CreateApiKey => "create_api_key",
            Self::InstallExternalPlugin { .. } => "install_external_plugin",
            Self::ChangeExternalPluginGrants { .. } => "change_external_plugin_grants",
            Self::UninstallExternalPlugin { .. } => "uninstall_external_plugin",
            Self::RotateApiKey { .. } => "rotate_api_key",
            Self::WidenApiKeyNetworks { .. } => "widen_api_key_networks",
            Self::DeleteEnvironment { .. } => "delete_environment",
            Self::DrainNode { .. } => "drain_node",
            Self::RemoveNode { .. } => "remove_node",
            Self::EnableWireguardMesh => "enable_wireguard_mesh",
            Self::DisableWireguardMesh => "disable_wireguard_mesh",
            Self::CreateNodePairing => "create_node_pairing",
            Self::AddNodeOverSsh => "add_node_over_ssh",
            Self::SetWireguardMeshHub => "set_wireguard_mesh_hub",
            Self::ChangeClusterComputePool => "change_cluster_compute_pool",
            Self::ChangeClusterNetworkId => "change_cluster_network_id",
            Self::EvictNodeSandboxes { .. } => "evict_node_sandboxes",
            Self::CreateOidcProvider => "create_oidc_provider",
            Self::UpdateOidcProvider { .. } => "update_oidc_provider",
            Self::DisableOidcProvider { .. } => "disable_oidc_provider",
            Self::CreateOidcRoleMapping { .. } => "create_oidc_role_mapping",
            Self::DeleteOidcRoleMapping { .. } => "delete_oidc_role_mapping",
            Self::AssignRole { .. } => "assign_role",
            Self::ResetUserPassword { .. } => "reset_user_password",
            Self::ResetUserMfa { .. } => "reset_user_mfa",
            Self::ResetUserSsoLink { .. } => "reset_user_sso_link",
            Self::AllowOwnSsoLink => "allow_own_sso_link",
            Self::CreateUser => "create_user",
            Self::RestoreUser { .. } => "restore_user",
            Self::ChangeUserEmail { .. } => "change_user_email",
            Self::EnableCloudConsoleAccess => "enable_cloud_console_access",
            Self::ChangeAccountMailServer => "change_account_mail_server",
            Self::ChangeExternalUrl => "change_external_url",
            Self::UpdateAccountEmail => "update_account_email",
            Self::ManageSecondFactors => "manage_second_factors",
            Self::RotateClusterCa => "rotate_cluster_ca",
            Self::KeepEncryptionKey => "keep_encryption_key",
            Self::RestoreExternalService { .. } => "restore_external_service",
            Self::ReplaceServiceDatabase { .. } => "replace_service_database",
            Self::DeleteBackup { .. } => "delete_backup",
            Self::RollbackPgUpgrade { .. } => "rollback_pg_upgrade",
            Self::DeleteTeam { .. } => "delete_team",
            Self::DeleteDomain { .. } => "delete_domain",
            Self::DeleteGitProvider { .. } => "delete_git_provider",
            Self::ReauthorizeGitConnection => "reauthorize_git_connection",
            Self::WidenDeploymentToken { .. } => "widen_deployment_token",
            Self::CreateNodeToken => "create_node_token",
            Self::AllowDeploymentApiAccess { .. } => "allow_deployment_api_access",
            Self::WidenDefaultDeploymentApiAccess => "widen_default_deployment_api_access",
            Self::DeleteGitConnection { .. } => "delete_git_connection",
            Self::RotateDeploymentToken { .. } => "rotate_deployment_token",
            Self::DeleteDeploymentToken { .. } => "delete_deployment_token",
            Self::RetentionRetroactiveApply { .. } => "retention_retroactive_apply",
            Self::ClaimDockerSocketSlug { .. } => "claim_docker_socket_slug",
            Self::ReleaseDockerSocketSlug { .. } => "release_docker_socket_slug",
            Self::ChangeDockerSocketHealth { .. } => "change_docker_socket_health",
            Self::ChangeAddressAudience { .. } => "change_address_audience",
            Self::DeleteTailscaleService { .. } => "delete_tailscale_service",
            Self::ChangeTailnetPrincipals { .. } => "change_tailnet_principals",
            Self::PublishEnvironmentHosts { .. } => "publish_environment_hosts",
            Self::AllowContainerCapabilities { .. } => "allow_container_capabilities",
            Self::UpdateComposeSecurityPolicy { .. } => "update_compose_security_policy",
            Self::CreateProject => "create_project",
            Self::ChangeProjectSource { .. } => "change_project_source",
            Self::ChangeApprovalSettings => "change_approval_settings",
            Self::DeployToProtectedEnvironment { .. } => "deploy_to_protected_environment",
            Self::PromoteToProtectedEnvironment { .. } => "promote_to_protected_environment",
            Self::RollbackProtectedEnvironment { .. } => "rollback_protected_environment",
            Self::UnprotectEnvironment { .. } => "unprotect_environment",
            Self::RelaxSignInRules => "relax_sign_in_rules",
            Self::CreateDeploymentToken { .. } => "create_deployment_token",
            Self::ChangeConsoleAccess => "change_console_access",
        }
    }

    /// The existing account this action changes who can use, when it names
    /// one.
    pub fn target_user_id(&self) -> Option<i32> {
        match self {
            Self::AssignRole { user_id }
            | Self::ResetUserPassword { user_id }
            | Self::ResetUserMfa { user_id }
            | Self::ResetUserSsoLink { user_id }
            | Self::RestoreUser { user_id }
            | Self::ChangeUserEmail { user_id } => Some(*user_id),
            _ => None,
        }
    }
}

/// Authentication principal requesting a sensitive operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SensitiveActionPrincipal {
    UserSession {
        user_id: i32,
        session_id: i32,
        mfa_enabled: bool,
    },
    ApiKey {
        user_id: i32,
        key_id: i32,
    },
    CliToken {
        user_id: i32,
    },
    DeploymentToken {
        token_id: i32,
    },
    /// A caller no policy can challenge: a plugin acting inside a delegated
    /// grant, or an in-process call with no stored browser session. It can
    /// never verify a second factor, so an action that needs verification is
    /// refused for it; it can ask for an approval like any machine credential.
    Unattended {
        user_id: Option<i32>,
        /// The API key the plugin was called with, when there is one: whoever
        /// issued it stands behind what the plugin asks for.
        key_id: Option<i32>,
    },
}

/// Result of evaluating an action against the active policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SensitiveActionDecision {
    Allow,
    RequireVerification {
        /// Whether the user must enroll an MFA method before verification can
        /// succeed. This lets clients present an actionable setup path.
        mfa_setup_required: bool,
    },
    Deny {
        reason: String,
    },
    /// The action may not run on this principal's word alone: a second person
    /// has to approve it (ADR-136). The caller records the request with its
    /// parameters and stops; approval runs exactly what was recorded. A
    /// caller that cannot record the request refuses the action.
    RequireApproval,
}

/// Infrastructure failure while evaluating a sensitive action.
#[derive(Debug, Error)]
#[error("Failed to authorize sensitive action '{action}': {reason}")]
pub struct SensitiveActionAuthorizationError {
    pub action: &'static str,
    pub reason: String,
}

/// Policy boundary for sensitive control-plane mutations.
///
/// Implementations are registered as `Arc<dyn SensitiveActionAuthorizer>` in
/// the service registry. Callers fail closed when evaluation returns an error.
#[async_trait]
pub trait SensitiveActionAuthorizer: Send + Sync {
    async fn authorize(
        &self,
        action: &SensitiveAction,
        principal: &SensitiveActionPrincipal,
    ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_identifiers_are_stable_and_resource_independent() {
        assert_eq!(SensitiveAction::CreateApiKey.as_str(), "create_api_key");
        assert_eq!(
            SensitiveAction::InstallExternalPlugin {
                name: "example".to_string(),
            }
            .as_str(),
            "install_external_plugin"
        );
        assert_eq!(
            SensitiveAction::RotateClusterCa.as_str(),
            "rotate_cluster_ca"
        );
        assert_eq!(
            SensitiveAction::RotateApiKey { api_key_id: 13 }.as_str(),
            "rotate_api_key"
        );
        assert_eq!(
            SensitiveAction::DeleteEnvironment {
                project_id: 7,
                environment_id: 11,
            }
            .as_str(),
            "delete_environment"
        );
        assert_eq!(
            SensitiveAction::DrainNode { node_id: 3 }.as_str(),
            "drain_node"
        );
        assert_eq!(
            SensitiveAction::RemoveNode { node_id: 3 }.as_str(),
            "remove_node"
        );
        assert_eq!(
            SensitiveAction::EvictNodeSandboxes {
                node: "worker-1".into()
            }
            .as_str(),
            "evict_node_sandboxes"
        );
        assert_eq!(
            SensitiveAction::CreateOidcProvider.as_str(),
            "create_oidc_provider"
        );
        assert_eq!(
            SensitiveAction::UpdateOidcProvider { provider_id: 1 }.as_str(),
            "update_oidc_provider"
        );
        assert_eq!(
            SensitiveAction::DisableOidcProvider { provider_id: 1 }.as_str(),
            "disable_oidc_provider"
        );
        assert_eq!(
            SensitiveAction::CreateOidcRoleMapping { provider_id: 1 }.as_str(),
            "create_oidc_role_mapping"
        );
        assert_eq!(
            SensitiveAction::DeleteOidcRoleMapping { mapping_id: 1 }.as_str(),
            "delete_oidc_role_mapping"
        );
        assert_eq!(
            SensitiveAction::AssignRole { user_id: 1 }.as_str(),
            "assign_role"
        );
        assert_eq!(
            SensitiveAction::ResetUserPassword { user_id: 1 }.as_str(),
            "reset_user_password"
        );
        assert_eq!(
            SensitiveAction::ResetUserMfa { user_id: 1 }.as_str(),
            "reset_user_mfa"
        );
        assert_eq!(
            SensitiveAction::ResetUserSsoLink { user_id: 1 }.as_str(),
            "reset_user_sso_link"
        );
        assert_eq!(
            SensitiveAction::AllowOwnSsoLink.as_str(),
            "allow_own_sso_link"
        );
        assert_eq!(
            SensitiveAction::UpdateAccountEmail.as_str(),
            "update_account_email"
        );
        assert_eq!(
            SensitiveAction::ManageSecondFactors.as_str(),
            "manage_second_factors"
        );
        assert_eq!(
            SensitiveAction::RestoreExternalService { service_id: 1 }.as_str(),
            "restore_external_service"
        );
        assert_eq!(
            SensitiveAction::ReplaceServiceDatabase { service_id: 1 }.as_str(),
            "replace_service_database"
        );
        assert_eq!(
            SensitiveAction::DeleteBackup {
                backup_id: "b1".to_string()
            }
            .as_str(),
            "delete_backup"
        );
        assert_eq!(
            SensitiveAction::RollbackPgUpgrade {
                service_id: 1,
                upgrade_id: 2,
            }
            .as_str(),
            "rollback_pg_upgrade"
        );
        assert_eq!(
            SensitiveAction::DeleteTeam { team_id: 1 }.as_str(),
            "delete_team"
        );
        assert_eq!(
            SensitiveAction::DeleteDomain {
                domain: "example.com".to_string()
            }
            .as_str(),
            "delete_domain"
        );
        assert_eq!(
            SensitiveAction::DeleteGitProvider { provider_id: 1 }.as_str(),
            "delete_git_provider"
        );
        assert_eq!(
            SensitiveAction::DeleteGitConnection { connection_id: 1 }.as_str(),
            "delete_git_connection"
        );
        assert_eq!(
            SensitiveAction::RotateDeploymentToken {
                project_id: 1,
                token_id: 2,
            }
            .as_str(),
            "rotate_deployment_token"
        );
        assert_eq!(
            SensitiveAction::DeleteDeploymentToken {
                project_id: 1,
                token_id: 2,
            }
            .as_str(),
            "delete_deployment_token"
        );
        assert_eq!(
            SensitiveAction::RetentionRetroactiveApply { project_id: 42 }.as_str(),
            "retention_retroactive_apply"
        );
        assert_eq!(
            SensitiveAction::ChangeAddressAudience {
                hostname: "internal.example.com".to_string(),
                from: "private".to_string(),
                to: "public".to_string(),
            }
            .as_str(),
            "change_address_audience"
        );
        assert_eq!(
            SensitiveAction::PublishEnvironmentHosts {
                connector_id: Some(3)
            }
            .as_str(),
            "publish_environment_hosts"
        );
        assert_eq!(
            SensitiveAction::UpdateComposeSecurityPolicy { project_id: 1 }.as_str(),
            "update_compose_security_policy"
        );
        assert_eq!(SensitiveAction::CreateProject.as_str(), "create_project");
        assert_eq!(
            SensitiveAction::ChangeProjectSource { project_id: 1 }.as_str(),
            "change_project_source"
        );
        assert_eq!(
            SensitiveAction::ChangeApprovalSettings.as_str(),
            "change_approval_settings"
        );
        for (action, name) in [
            (
                SensitiveAction::DeployToProtectedEnvironment {
                    project_id: 1,
                    environment_id: 2,
                },
                "deploy_to_protected_environment",
            ),
            (
                SensitiveAction::PromoteToProtectedEnvironment {
                    project_id: 1,
                    environment_id: 2,
                },
                "promote_to_protected_environment",
            ),
            (
                SensitiveAction::RollbackProtectedEnvironment {
                    project_id: 1,
                    environment_id: 2,
                },
                "rollback_protected_environment",
            ),
            (
                SensitiveAction::UnprotectEnvironment {
                    project_id: 1,
                    environment_id: 2,
                },
                "unprotect_environment",
            ),
        ] {
            assert_eq!(action.as_str(), name);
        }
    }

    /// The retention-retroactive-apply variant must round-trip through
    /// `as_str()` independent of which `project_id` it carries — the
    /// identifier is used for policy matching and audit records, so it must
    /// not vary with the resource the action targets.
    #[test]
    fn retention_retroactive_apply_identifier_is_resource_independent() {
        assert_eq!(
            SensitiveAction::RetentionRetroactiveApply { project_id: 1 }.as_str(),
            SensitiveAction::RetentionRetroactiveApply { project_id: 999 }.as_str(),
        );
    }
}
