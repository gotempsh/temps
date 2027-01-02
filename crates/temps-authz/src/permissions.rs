// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};
use std::fmt;
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
pub enum Permission {
    // Project permissions
    ProjectsRead,
    ProjectsWrite,
    ProjectsDelete,
    ProjectsCreate,

    // Deployment permissions
    DeploymentsRead,
    DeploymentsWrite,
    DeploymentsDelete,
    DeploymentsCreate,

    // Domain permissions
    DomainsRead,
    DomainsWrite,
    DomainsDelete,
    DomainsCreate,

    // Environment permissions
    EnvironmentsRead,
    EnvironmentsWrite,
    EnvironmentsDelete,
    EnvironmentsCreate,

    // Analytics permissions
    AnalyticsRead,
    AnalyticsWrite,
    // Deleting a person and everything recorded about them (ADR-126 D3), for
    // data-subject requests. Its own permission: `analytics:write` changes
    // settings, this destroys visitor data.
    AnalyticsPersonsDelete,

    // User management permissions
    UsersRead,
    UsersWrite,
    UsersDelete,
    UsersCreate,
    /// Elevated user administration: create/update/delete/restore users and
    /// assign or remove their roles. Held only by `Role::Admin` so that a
    /// weaker role such as `PlatformAdmin` (which still has UsersWrite) cannot
    /// mint or promote an `admin` account. Can also be granted directly to an
    /// API key that needs to manage users without being a full admin.
    UsersManage,

    // System admin permissions
    SystemAdmin,
    SystemRead,

    // Plaintext credential access
    SecretsRead,

    // API Key management
    ApiKeysRead,
    ApiKeysWrite,
    ApiKeysDelete,
    ApiKeysCreate,

    // Audit permissions
    AuditRead,

    // Second-person approval permissions (ADR-136). Read lists approval
    // requests; write approves or rejects them and changes the settings.
    ApprovalsRead,
    ApprovalsWrite,

    // Backup permissions
    BackupsRead,
    BackupsWrite,
    BackupsDelete,
    BackupsCreate,
    /// Take an on-demand backup of one project's own database on a shared
    /// server (team deployers and up). Scheduling, restoring and downloading
    /// those backups need `BackupsWrite`.
    DatabaseBackupsCreate,

    // Cron permissions
    CronsRead,
    CronsWrite,
    CronsDelete,
    CronsCreate,

    // External Services permissions
    ExternalServicesRead,
    ExternalServicesWrite,
    ExternalServicesDelete,
    ExternalServicesCreate,

    // Settings permissions
    SettingsRead,
    SettingsWrite,
    /// Replace the cluster certificate authority and invalidate worker trust.
    /// This is deliberately separate from `SettingsWrite` and is granted only
    /// to the full administrator role by default.
    ClusterCaRotate,
    /// Start, renew and end access sessions from the bundle an agent key is
    /// scoped to (ADR-132). Held only by the `vault_launcher` role.
    VaultAgentSessionsWrite,

    /// See and check the accounts that pull private images, never their
    /// passwords. Separate from `SettingsRead`, so that a key for rotating
    /// registry passwords opens nothing else.
    RegistryLoginsRead,
    RegistryLoginsWrite,

    // DNS provider and unattended automation permissions
    DnsProvidersRead,
    DnsProvidersWrite,
    DnsAutomationWrite,
    /// Apply a release update to the server binary and restart the process.
    /// Deliberately separate from `SettingsWrite`: replacing the running binary
    /// and dropping every in-flight request is a different class of action from
    /// editing a config value, so a custom role scoped to settings must not
    /// acquire it implicitly.
    PlatformUpdate,

    // Files permissions
    FilesRead,
    FilesWrite,
    FilesDelete,
    FilesUpload,

    // Funnel permissions
    FunnelRead,
    FunnelWrite,

    // Github permissions
    GithubRead,
    GithubWrite,
    GithubConnect,

    // Load Balancer permissions
    LoadBalancerRead,
    LoadBalancerWrite,

    // Logs permissions
    LogsRead,
    LogsWrite,
    LogsDelete,

    // Metrics permissions
    MetricsRead,

    // Notifications permissions
    NotificationsRead,
    NotificationsWrite,

    // Notification Preferences permissions
    NotificationPreferencesRead,
    NotificationPreferencesWrite,

    // Notification Providers permissions
    NotificationProvidersRead,
    NotificationProvidersWrite,
    NotificationProvidersCreate,
    NotificationProvidersDelete,

    // Pipelines permissions
    PipelinesRead,
    PipelinesWrite,
    PipelinesCreate,
    PipelinesDelete,
    PipelinesExecute,

    // Platform Info permissions
    PlatformInfoRead,

    // Session Metrics permissions
    SessionMetricsRead,

    // Speed Insights permissions
    SpeedInsightsRead,

    // Webhooks permissions
    WebhooksRead,
    WebhooksWrite,
    WebhooksCreate,
    WebhooksDelete,

    // WebSocket Proxy permissions
    WebSocketProxyConnect,

    // Error Tracking permissions
    ErrorTrackingRead,
    ErrorTrackingWrite,
    ErrorTrackingCreate,

    // Git Provider permissions
    GitProvidersRead,
    GitProvidersWrite,
    GitProvidersCreate,
    GitProvidersDelete,
    GitConnectionsRead,
    GitConnectionsWrite,
    GitConnectionsCreate,
    GitConnectionsDelete,
    GitRepositoriesRead,
    GitRepositoriesSync,
    GitRepositoriesCreate,
    GitRepositoriesWrite,

    // Import permissions
    ImportsRead,
    ImportsCreate,

    // Email permissions
    EmailProvidersRead,
    EmailProvidersWrite,
    EmailProvidersCreate,
    EmailProvidersDelete,
    EmailDomainsRead,
    EmailDomainsWrite,
    EmailDomainsCreate,
    EmailDomainsDelete,
    EmailsRead,
    EmailsSend,
    EmailsValidate,

    // Deployment Token permissions
    DeploymentTokensRead,
    DeploymentTokensWrite,
    DeploymentTokensCreate,
    DeploymentTokensDelete,

    // Vulnerability Scanner permissions
    VulnerabilityScansRead,
    VulnerabilityScansWrite,
    VulnerabilityScansCreate,
    VulnerabilityScansDelete,

    // Blob Storage permissions
    BlobRead,
    BlobWrite,
    BlobDelete,

    // KV Store permissions
    KvRead,
    KvWrite,
    KvDelete,

    // Feature flag permissions
    FlagsRead,
    FlagsWrite,
    FlagsDelete,

    // Survey permissions (ADR 110 D1). Write covers create, edit and delete.
    SurveysRead,
    SurveysWrite,

    // Status Page permissions
    StatusPageRead,
    StatusPageWrite,
    StatusPageCreate,
    StatusPageDelete,

    // OTel / Observability permissions
    OtelRead,
    OtelWrite,

    // AI Gateway permissions
    AiGatewayRead,
    AiGatewayWrite,
    AiGatewayExecute,

    // Container Exec permissions
    ContainersExec,

    // Compose Stacks permissions
    StacksRead,
    StacksWrite,
    StacksDelete,
    StacksCreate,

    // Sandbox permissions (Vercel-compatible `/v1/sandbox/*` API).
    // Split from ProjectsRead/ProjectsWrite so sandbox-only API tokens
    // don't grant broader project access.
    SandboxesRead,
    SandboxesWrite,
    // A drive is shared storage several sandboxes mount; its own scope so a
    // token that manages sandboxes cannot delete shared data.
    DrivesRead,
    DrivesWrite,
    SandboxesExec,
    /// Issue the connection settings of the services linked to a sandbox's
    /// project, for a sandbox the caller may already run commands in. Separate
    /// from `SecretsRead`, which reveals every plaintext value the holder can
    /// reach, so a key that prepares workspaces needs nothing that broad.
    SandboxesRuntimeEnvironment,

    // Edge rule permissions (ADR-089): read and change a project's request
    // rules. Separate from ProjectsWrite so a token can manage rules without
    // being able to change the project itself.
    EdgeRulesRead,
    EdgeRulesWrite,

    // Durable workflow permissions (ADR-106). Runs, their steps and events
    // are separate from deployments; reading decrypted payloads is its own
    // permission, held by admins only.
    WorkflowsRead,
    WorkflowsWrite,
    WorkflowRunsCreate,
    WorkflowRunsWrite,
    WorkflowRunsDelete,
    WorkflowEventsCreate,
    WorkflowPayloadsRead,
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Permission::ProjectsRead => "projects:read",
            Permission::ProjectsWrite => "projects:write",
            Permission::ProjectsDelete => "projects:delete",
            Permission::ProjectsCreate => "projects:create",
            Permission::DeploymentsRead => "deployments:read",
            Permission::DeploymentsWrite => "deployments:write",
            Permission::DeploymentsDelete => "deployments:delete",
            Permission::DeploymentsCreate => "deployments:create",
            Permission::DomainsRead => "domains:read",
            Permission::DomainsWrite => "domains:write",
            Permission::DomainsDelete => "domains:delete",
            Permission::DomainsCreate => "domains:create",
            Permission::EnvironmentsRead => "environments:read",
            Permission::EnvironmentsWrite => "environments:write",
            Permission::EnvironmentsDelete => "environments:delete",
            Permission::EnvironmentsCreate => "environments:create",
            Permission::AnalyticsRead => "analytics:read",
            Permission::AnalyticsWrite => "analytics:write",
            Permission::AnalyticsPersonsDelete => "analytics_persons:delete",
            Permission::UsersRead => "users:read",
            Permission::UsersWrite => "users:write",
            Permission::UsersDelete => "users:delete",
            Permission::UsersCreate => "users:create",
            Permission::UsersManage => "users:manage",
            Permission::SystemAdmin => "system:admin",
            Permission::SystemRead => "system:read",
            Permission::SecretsRead => "secrets:read",
            Permission::ApiKeysRead => "api_keys:read",
            Permission::ApiKeysWrite => "api_keys:write",
            Permission::ApiKeysDelete => "api_keys:delete",
            Permission::ApiKeysCreate => "api_keys:create",
            Permission::AuditRead => "audit:read",
            Permission::ApprovalsRead => "approvals:read",
            Permission::ApprovalsWrite => "approvals:write",
            Permission::BackupsRead => "backups:read",
            Permission::BackupsWrite => "backups:write",
            Permission::BackupsDelete => "backups:delete",
            Permission::BackupsCreate => "backups:create",
            Permission::DatabaseBackupsCreate => "database_backups:create",
            Permission::CronsRead => "crons:read",
            Permission::CronsWrite => "crons:write",
            Permission::CronsDelete => "crons:delete",
            Permission::CronsCreate => "crons:create",
            Permission::ExternalServicesRead => "external_services:read",
            Permission::ExternalServicesWrite => "external_services:write",
            Permission::ExternalServicesDelete => "external_services:delete",
            Permission::ExternalServicesCreate => "external_services:create",
            Permission::FilesRead => "files:read",
            Permission::FilesWrite => "files:write",
            Permission::FilesDelete => "files:delete",
            Permission::FilesUpload => "files:upload",
            Permission::FunnelRead => "funnel:read",
            Permission::FunnelWrite => "funnel:write",
            Permission::GithubRead => "github:read",
            Permission::GithubWrite => "github:write",
            Permission::GithubConnect => "github:connect",
            Permission::LoadBalancerRead => "load_balancer:read",
            Permission::LoadBalancerWrite => "load_balancer:write",
            Permission::LogsRead => "logs:read",
            Permission::LogsWrite => "logs:write",
            Permission::LogsDelete => "logs:delete",
            Permission::MetricsRead => "metrics:read",
            Permission::NotificationsRead => "notifications:read",
            Permission::NotificationsWrite => "notifications:write",
            Permission::NotificationPreferencesRead => "notification_preferences:read",
            Permission::NotificationPreferencesWrite => "notification_preferences:write",
            Permission::NotificationProvidersRead => "notification_providers:read",
            Permission::NotificationProvidersWrite => "notification_providers:write",
            Permission::NotificationProvidersCreate => "notification_providers:create",
            Permission::NotificationProvidersDelete => "notification_providers:delete",
            Permission::PipelinesRead => "pipelines:read",
            Permission::PipelinesWrite => "pipelines:write",
            Permission::PipelinesCreate => "pipelines:create",
            Permission::PipelinesDelete => "pipelines:delete",
            Permission::PipelinesExecute => "pipelines:execute",
            Permission::PlatformInfoRead => "platform_info:read",
            Permission::SessionMetricsRead => "session_metrics:read",
            Permission::SpeedInsightsRead => "speed_insights:read",
            Permission::WebhooksRead => "webhooks:read",
            Permission::WebhooksWrite => "webhooks:write",
            Permission::WebhooksCreate => "webhooks:create",
            Permission::WebhooksDelete => "webhooks:delete",
            Permission::WebSocketProxyConnect => "websocket_proxy:connect",
            Permission::SettingsRead => "settings:read",
            Permission::SettingsWrite => "settings:write",
            Permission::ClusterCaRotate => "cluster_ca:rotate",
            Permission::VaultAgentSessionsWrite => "vault_agent_sessions:write",
            Permission::DnsProvidersRead => "dns_providers:read",
            Permission::DnsProvidersWrite => "dns_providers:write",
            Permission::RegistryLoginsRead => "registry_logins:read",
            Permission::RegistryLoginsWrite => "registry_logins:write",
            Permission::DnsAutomationWrite => "dns_automation:write",
            Permission::PlatformUpdate => "platform:update",
            Permission::ErrorTrackingRead => "error_tracking:read",
            Permission::ErrorTrackingWrite => "error_tracking:write",
            Permission::ErrorTrackingCreate => "error_tracking:create",
            Permission::GitProvidersRead => "git_providers:read",
            Permission::GitProvidersWrite => "git_providers:write",
            Permission::GitProvidersCreate => "git_providers:create",
            Permission::GitProvidersDelete => "git_providers:delete",
            Permission::GitConnectionsRead => "git_connections:read",
            Permission::GitConnectionsWrite => "git_connections:write",
            Permission::GitConnectionsCreate => "git_connections:create",
            Permission::GitConnectionsDelete => "git_connections:delete",
            Permission::GitRepositoriesRead => "git_repositories:read",
            Permission::GitRepositoriesSync => "git_repositories:sync",
            Permission::GitRepositoriesCreate => "git_repositories:create",
            Permission::GitRepositoriesWrite => "git_repositories:write",
            Permission::ImportsRead => "imports:read",
            Permission::ImportsCreate => "imports:create",
            Permission::EmailProvidersRead => "email_providers:read",
            Permission::EmailProvidersWrite => "email_providers:write",
            Permission::EmailProvidersCreate => "email_providers:create",
            Permission::EmailProvidersDelete => "email_providers:delete",
            Permission::EmailDomainsRead => "email_domains:read",
            Permission::EmailDomainsWrite => "email_domains:write",
            Permission::EmailDomainsCreate => "email_domains:create",
            Permission::EmailDomainsDelete => "email_domains:delete",
            Permission::EmailsRead => "emails:read",
            Permission::EmailsSend => "emails:send",
            Permission::EmailsValidate => "emails:validate",
            Permission::DeploymentTokensRead => "deployment_tokens:read",
            Permission::DeploymentTokensWrite => "deployment_tokens:write",
            Permission::DeploymentTokensCreate => "deployment_tokens:create",
            Permission::DeploymentTokensDelete => "deployment_tokens:delete",
            Permission::VulnerabilityScansRead => "vulnerability_scans:read",
            Permission::VulnerabilityScansWrite => "vulnerability_scans:write",
            Permission::VulnerabilityScansCreate => "vulnerability_scans:create",
            Permission::VulnerabilityScansDelete => "vulnerability_scans:delete",
            Permission::BlobRead => "blob:read",
            Permission::BlobWrite => "blob:write",
            Permission::BlobDelete => "blob:delete",
            Permission::KvRead => "kv:read",
            Permission::KvWrite => "kv:write",
            Permission::KvDelete => "kv:delete",
            Permission::FlagsRead => "flags:read",
            Permission::FlagsWrite => "flags:write",
            Permission::FlagsDelete => "flags:delete",
            Permission::SurveysRead => "surveys:read",
            Permission::SurveysWrite => "surveys:write",
            Permission::StatusPageRead => "status_page:read",
            Permission::StatusPageWrite => "status_page:write",
            Permission::StatusPageCreate => "status_page:create",
            Permission::StatusPageDelete => "status_page:delete",
            Permission::OtelRead => "otel:read",
            Permission::OtelWrite => "otel:write",
            Permission::AiGatewayRead => "ai_gateway:read",
            Permission::AiGatewayWrite => "ai_gateway:write",
            Permission::AiGatewayExecute => "ai_gateway:execute",
            Permission::ContainersExec => "containers:exec",
            Permission::StacksRead => "stacks:read",
            Permission::StacksWrite => "stacks:write",
            Permission::StacksDelete => "stacks:delete",
            Permission::StacksCreate => "stacks:create",
            Permission::SandboxesRead => "sandboxes:read",
            Permission::SandboxesWrite => "sandboxes:write",
            Permission::DrivesRead => "drives:read",
            Permission::DrivesWrite => "drives:write",
            Permission::SandboxesExec => "sandboxes:exec",
            Permission::SandboxesRuntimeEnvironment => "sandboxes:runtime_environment",
            Permission::EdgeRulesRead => "edge_rules:read",
            Permission::EdgeRulesWrite => "edge_rules:write",
            Permission::WorkflowsRead => "workflows:read",
            Permission::WorkflowsWrite => "workflows:write",
            Permission::WorkflowRunsCreate => "workflow_runs:create",
            Permission::WorkflowRunsWrite => "workflow_runs:write",
            Permission::WorkflowRunsDelete => "workflow_runs:delete",
            Permission::WorkflowEventsCreate => "workflow_events:create",
            Permission::WorkflowPayloadsRead => "workflow_payloads:read",
        };
        write!(f, "{}", name)
    }
}

impl Permission {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "projects:read" => Some(Permission::ProjectsRead),
            "projects:write" => Some(Permission::ProjectsWrite),
            "projects:delete" => Some(Permission::ProjectsDelete),
            "projects:create" => Some(Permission::ProjectsCreate),
            "deployments:read" => Some(Permission::DeploymentsRead),
            "deployments:write" => Some(Permission::DeploymentsWrite),
            "deployments:delete" => Some(Permission::DeploymentsDelete),
            "deployments:create" => Some(Permission::DeploymentsCreate),
            "domains:read" => Some(Permission::DomainsRead),
            "domains:write" => Some(Permission::DomainsWrite),
            "domains:delete" => Some(Permission::DomainsDelete),
            "domains:create" => Some(Permission::DomainsCreate),
            "environments:read" => Some(Permission::EnvironmentsRead),
            "environments:write" => Some(Permission::EnvironmentsWrite),
            "environments:delete" => Some(Permission::EnvironmentsDelete),
            "environments:create" => Some(Permission::EnvironmentsCreate),
            "analytics:read" => Some(Permission::AnalyticsRead),
            "analytics:write" => Some(Permission::AnalyticsWrite),
            "analytics_persons:delete" => Some(Permission::AnalyticsPersonsDelete),
            "users:read" => Some(Permission::UsersRead),
            "users:write" => Some(Permission::UsersWrite),
            "users:delete" => Some(Permission::UsersDelete),
            "users:create" => Some(Permission::UsersCreate),
            "users:manage" => Some(Permission::UsersManage),
            "system:admin" => Some(Permission::SystemAdmin),
            "system:read" => Some(Permission::SystemRead),
            "secrets:read" => Some(Permission::SecretsRead),
            "api_keys:read" => Some(Permission::ApiKeysRead),
            "api_keys:write" => Some(Permission::ApiKeysWrite),
            "api_keys:delete" => Some(Permission::ApiKeysDelete),
            "api_keys:create" => Some(Permission::ApiKeysCreate),
            "audit:read" => Some(Permission::AuditRead),
            "approvals:read" => Some(Permission::ApprovalsRead),
            "approvals:write" => Some(Permission::ApprovalsWrite),
            "backups:read" => Some(Permission::BackupsRead),
            "backups:write" => Some(Permission::BackupsWrite),
            "backups:delete" => Some(Permission::BackupsDelete),
            "backups:create" => Some(Permission::BackupsCreate),
            "database_backups:create" => Some(Permission::DatabaseBackupsCreate),
            "crons:read" => Some(Permission::CronsRead),
            "crons:write" => Some(Permission::CronsWrite),
            "crons:delete" => Some(Permission::CronsDelete),
            "crons:create" => Some(Permission::CronsCreate),
            "external_services:read" => Some(Permission::ExternalServicesRead),
            "external_services:write" => Some(Permission::ExternalServicesWrite),
            "external_services:delete" => Some(Permission::ExternalServicesDelete),
            "external_services:create" => Some(Permission::ExternalServicesCreate),
            "settings:read" => Some(Permission::SettingsRead),
            "settings:write" => Some(Permission::SettingsWrite),
            "cluster_ca:rotate" => Some(Permission::ClusterCaRotate),
            "vault_agent_sessions:write" => Some(Permission::VaultAgentSessionsWrite),
            "dns_providers:read" => Some(Permission::DnsProvidersRead),
            "dns_providers:write" => Some(Permission::DnsProvidersWrite),
            "registry_logins:read" => Some(Permission::RegistryLoginsRead),
            "registry_logins:write" => Some(Permission::RegistryLoginsWrite),
            "dns_automation:write" => Some(Permission::DnsAutomationWrite),
            "platform:update" => Some(Permission::PlatformUpdate),
            "files:read" => Some(Permission::FilesRead),
            "files:write" => Some(Permission::FilesWrite),
            "files:delete" => Some(Permission::FilesDelete),
            "files:upload" => Some(Permission::FilesUpload),
            "funnel:read" => Some(Permission::FunnelRead),
            "funnel:write" => Some(Permission::FunnelWrite),
            "github:read" => Some(Permission::GithubRead),
            "github:write" => Some(Permission::GithubWrite),
            "github:connect" => Some(Permission::GithubConnect),
            "load_balancer:read" => Some(Permission::LoadBalancerRead),
            "load_balancer:write" => Some(Permission::LoadBalancerWrite),
            "logs:read" => Some(Permission::LogsRead),
            "logs:write" => Some(Permission::LogsWrite),
            "logs:delete" => Some(Permission::LogsDelete),
            "metrics:read" => Some(Permission::MetricsRead),
            "notifications:read" => Some(Permission::NotificationsRead),
            "notifications:write" => Some(Permission::NotificationsWrite),
            "notification_preferences:read" => Some(Permission::NotificationPreferencesRead),
            "notification_preferences:write" => Some(Permission::NotificationPreferencesWrite),
            "notification_providers:read" => Some(Permission::NotificationProvidersRead),
            "notification_providers:write" => Some(Permission::NotificationProvidersWrite),
            "notification_providers:create" => Some(Permission::NotificationProvidersCreate),
            "notification_providers:delete" => Some(Permission::NotificationProvidersDelete),
            "pipelines:read" => Some(Permission::PipelinesRead),
            "pipelines:write" => Some(Permission::PipelinesWrite),
            "pipelines:create" => Some(Permission::PipelinesCreate),
            "pipelines:delete" => Some(Permission::PipelinesDelete),
            "pipelines:execute" => Some(Permission::PipelinesExecute),
            "platform_info:read" => Some(Permission::PlatformInfoRead),
            "session_metrics:read" => Some(Permission::SessionMetricsRead),
            "speed_insights:read" => Some(Permission::SpeedInsightsRead),
            "webhooks:read" => Some(Permission::WebhooksRead),
            "webhooks:write" => Some(Permission::WebhooksWrite),
            "webhooks:create" => Some(Permission::WebhooksCreate),
            "webhooks:delete" => Some(Permission::WebhooksDelete),
            "websocket_proxy:connect" => Some(Permission::WebSocketProxyConnect),
            "error_tracking:read" => Some(Permission::ErrorTrackingRead),
            "error_tracking:write" => Some(Permission::ErrorTrackingWrite),
            "error_tracking:create" => Some(Permission::ErrorTrackingCreate),
            "git_providers:read" => Some(Permission::GitProvidersRead),
            "git_providers:write" => Some(Permission::GitProvidersWrite),
            "git_providers:create" => Some(Permission::GitProvidersCreate),
            "git_providers:delete" => Some(Permission::GitProvidersDelete),
            "git_connections:read" => Some(Permission::GitConnectionsRead),
            "git_connections:write" => Some(Permission::GitConnectionsWrite),
            "git_connections:create" => Some(Permission::GitConnectionsCreate),
            "git_connections:delete" => Some(Permission::GitConnectionsDelete),
            "git_repositories:read" => Some(Permission::GitRepositoriesRead),
            "git_repositories:sync" => Some(Permission::GitRepositoriesSync),
            "git_repositories:create" => Some(Permission::GitRepositoriesCreate),
            "git_repositories:write" => Some(Permission::GitRepositoriesWrite),
            "imports:read" => Some(Permission::ImportsRead),
            "imports:create" => Some(Permission::ImportsCreate),
            "email_providers:read" => Some(Permission::EmailProvidersRead),
            "email_providers:write" => Some(Permission::EmailProvidersWrite),
            "email_providers:create" => Some(Permission::EmailProvidersCreate),
            "email_providers:delete" => Some(Permission::EmailProvidersDelete),
            "email_domains:read" => Some(Permission::EmailDomainsRead),
            "email_domains:write" => Some(Permission::EmailDomainsWrite),
            "email_domains:create" => Some(Permission::EmailDomainsCreate),
            "email_domains:delete" => Some(Permission::EmailDomainsDelete),
            "emails:read" => Some(Permission::EmailsRead),
            "emails:send" => Some(Permission::EmailsSend),
            "emails:validate" => Some(Permission::EmailsValidate),
            "deployment_tokens:read" => Some(Permission::DeploymentTokensRead),
            "deployment_tokens:write" => Some(Permission::DeploymentTokensWrite),
            "deployment_tokens:create" => Some(Permission::DeploymentTokensCreate),
            "deployment_tokens:delete" => Some(Permission::DeploymentTokensDelete),
            "vulnerability_scans:read" => Some(Permission::VulnerabilityScansRead),
            "vulnerability_scans:write" => Some(Permission::VulnerabilityScansWrite),
            "vulnerability_scans:create" => Some(Permission::VulnerabilityScansCreate),
            "vulnerability_scans:delete" => Some(Permission::VulnerabilityScansDelete),
            "blob:read" => Some(Permission::BlobRead),
            "blob:write" => Some(Permission::BlobWrite),
            "blob:delete" => Some(Permission::BlobDelete),
            "kv:read" => Some(Permission::KvRead),
            "kv:write" => Some(Permission::KvWrite),
            "kv:delete" => Some(Permission::KvDelete),
            "flags:read" => Some(Permission::FlagsRead),
            "flags:write" => Some(Permission::FlagsWrite),
            "flags:delete" => Some(Permission::FlagsDelete),
            "surveys:read" => Some(Permission::SurveysRead),
            "surveys:write" => Some(Permission::SurveysWrite),
            "status_page:read" => Some(Permission::StatusPageRead),
            "status_page:write" => Some(Permission::StatusPageWrite),
            "status_page:create" => Some(Permission::StatusPageCreate),
            "status_page:delete" => Some(Permission::StatusPageDelete),
            "otel:read" => Some(Permission::OtelRead),
            "otel:write" => Some(Permission::OtelWrite),
            "ai_gateway:read" => Some(Permission::AiGatewayRead),
            "ai_gateway:write" => Some(Permission::AiGatewayWrite),
            "ai_gateway:execute" => Some(Permission::AiGatewayExecute),
            "containers:exec" => Some(Permission::ContainersExec),
            "stacks:read" => Some(Permission::StacksRead),
            "stacks:write" => Some(Permission::StacksWrite),
            "stacks:delete" => Some(Permission::StacksDelete),
            "stacks:create" => Some(Permission::StacksCreate),
            "sandboxes:read" => Some(Permission::SandboxesRead),
            "sandboxes:write" => Some(Permission::SandboxesWrite),
            "drives:read" => Some(Permission::DrivesRead),
            "drives:write" => Some(Permission::DrivesWrite),
            "sandboxes:exec" => Some(Permission::SandboxesExec),
            "sandboxes:runtime_environment" => Some(Permission::SandboxesRuntimeEnvironment),
            "edge_rules:read" => Some(Permission::EdgeRulesRead),
            "edge_rules:write" => Some(Permission::EdgeRulesWrite),
            "workflows:read" => Some(Permission::WorkflowsRead),
            "workflows:write" => Some(Permission::WorkflowsWrite),
            "workflow_runs:create" => Some(Permission::WorkflowRunsCreate),
            "workflow_runs:write" => Some(Permission::WorkflowRunsWrite),
            "workflow_runs:delete" => Some(Permission::WorkflowRunsDelete),
            "workflow_events:create" => Some(Permission::WorkflowEventsCreate),
            "workflow_payloads:read" => Some(Permission::WorkflowPayloadsRead),
            _ => None,
        }
    }

    pub fn all() -> Vec<Permission> {
        vec![
            Permission::ProjectsRead,
            Permission::ProjectsWrite,
            Permission::ProjectsDelete,
            Permission::ProjectsCreate,
            Permission::DeploymentsRead,
            Permission::DeploymentsWrite,
            Permission::DeploymentsDelete,
            Permission::DeploymentsCreate,
            Permission::DomainsRead,
            Permission::DomainsWrite,
            Permission::DomainsDelete,
            Permission::DomainsCreate,
            Permission::EnvironmentsRead,
            Permission::EnvironmentsWrite,
            Permission::EnvironmentsDelete,
            Permission::EnvironmentsCreate,
            Permission::AnalyticsRead,
            Permission::AnalyticsWrite,
            Permission::AnalyticsPersonsDelete,
            Permission::UsersRead,
            Permission::UsersWrite,
            Permission::UsersDelete,
            Permission::UsersCreate,
            Permission::UsersManage,
            Permission::SystemAdmin,
            Permission::SystemRead,
            Permission::SecretsRead,
            Permission::ApiKeysRead,
            Permission::ApiKeysWrite,
            Permission::ApiKeysDelete,
            Permission::ApiKeysCreate,
            Permission::AuditRead,
            Permission::ApprovalsRead,
            Permission::ApprovalsWrite,
            Permission::BackupsRead,
            Permission::BackupsWrite,
            Permission::BackupsDelete,
            Permission::BackupsCreate,
            Permission::DatabaseBackupsCreate,
            Permission::CronsRead,
            Permission::CronsWrite,
            Permission::CronsDelete,
            Permission::CronsCreate,
            Permission::ExternalServicesRead,
            Permission::ExternalServicesWrite,
            Permission::ExternalServicesDelete,
            Permission::ExternalServicesCreate,
            Permission::SettingsRead,
            Permission::SettingsWrite,
            Permission::ClusterCaRotate,
            Permission::VaultAgentSessionsWrite,
            Permission::DnsProvidersRead,
            Permission::DnsProvidersWrite,
            Permission::RegistryLoginsRead,
            Permission::RegistryLoginsWrite,
            Permission::DnsAutomationWrite,
            Permission::PlatformUpdate,
            Permission::FilesRead,
            Permission::FilesWrite,
            Permission::FilesDelete,
            Permission::FilesUpload,
            Permission::FunnelRead,
            Permission::FunnelWrite,
            Permission::GithubRead,
            Permission::GithubWrite,
            Permission::GithubConnect,
            Permission::LoadBalancerRead,
            Permission::LoadBalancerWrite,
            Permission::LogsRead,
            Permission::LogsWrite,
            Permission::LogsDelete,
            Permission::MetricsRead,
            Permission::NotificationsRead,
            Permission::NotificationsWrite,
            Permission::NotificationPreferencesRead,
            Permission::NotificationPreferencesWrite,
            Permission::NotificationProvidersRead,
            Permission::NotificationProvidersWrite,
            Permission::NotificationProvidersCreate,
            Permission::NotificationProvidersDelete,
            Permission::PipelinesRead,
            Permission::PipelinesWrite,
            Permission::PipelinesCreate,
            Permission::PipelinesDelete,
            Permission::PipelinesExecute,
            Permission::PlatformInfoRead,
            Permission::SessionMetricsRead,
            Permission::SpeedInsightsRead,
            Permission::WebhooksRead,
            Permission::WebhooksWrite,
            Permission::WebhooksCreate,
            Permission::WebhooksDelete,
            Permission::WebSocketProxyConnect,
            Permission::ErrorTrackingRead,
            Permission::ErrorTrackingWrite,
            Permission::ErrorTrackingCreate,
            Permission::GitProvidersRead,
            Permission::GitProvidersWrite,
            Permission::GitProvidersCreate,
            Permission::GitProvidersDelete,
            Permission::GitConnectionsRead,
            Permission::GitConnectionsWrite,
            Permission::GitConnectionsCreate,
            Permission::GitConnectionsDelete,
            Permission::GitRepositoriesRead,
            Permission::GitRepositoriesSync,
            Permission::GitRepositoriesCreate,
            Permission::GitRepositoriesWrite,
            Permission::ImportsRead,
            Permission::ImportsCreate,
            Permission::EmailProvidersRead,
            Permission::EmailProvidersWrite,
            Permission::EmailProvidersCreate,
            Permission::EmailProvidersDelete,
            Permission::EmailDomainsRead,
            Permission::EmailDomainsWrite,
            Permission::EmailDomainsCreate,
            Permission::EmailDomainsDelete,
            Permission::EmailsRead,
            Permission::EmailsSend,
            Permission::EmailsValidate,
            Permission::DeploymentTokensRead,
            Permission::DeploymentTokensWrite,
            Permission::DeploymentTokensCreate,
            Permission::DeploymentTokensDelete,
            Permission::VulnerabilityScansRead,
            Permission::VulnerabilityScansWrite,
            Permission::VulnerabilityScansCreate,
            Permission::VulnerabilityScansDelete,
            Permission::BlobRead,
            Permission::BlobWrite,
            Permission::BlobDelete,
            Permission::KvRead,
            Permission::KvWrite,
            Permission::KvDelete,
            Permission::FlagsRead,
            Permission::FlagsWrite,
            Permission::FlagsDelete,
            Permission::SurveysRead,
            Permission::SurveysWrite,
            Permission::StatusPageRead,
            Permission::StatusPageWrite,
            Permission::StatusPageCreate,
            Permission::StatusPageDelete,
            Permission::OtelRead,
            Permission::OtelWrite,
            Permission::AiGatewayRead,
            Permission::AiGatewayWrite,
            Permission::AiGatewayExecute,
            Permission::StacksRead,
            Permission::StacksWrite,
            Permission::StacksDelete,
            Permission::StacksCreate,
            Permission::SandboxesRead,
            Permission::SandboxesWrite,
            Permission::DrivesRead,
            Permission::DrivesWrite,
            Permission::SandboxesExec,
            Permission::SandboxesRuntimeEnvironment,
            Permission::EdgeRulesRead,
            Permission::EdgeRulesWrite,
            Permission::WorkflowsRead,
            Permission::WorkflowsWrite,
            Permission::WorkflowRunsCreate,
            Permission::WorkflowRunsWrite,
            Permission::WorkflowRunsDelete,
            Permission::WorkflowEventsCreate,
            Permission::WorkflowPayloadsRead,
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum Role {
    Admin,
    /// Platform administrator: full access to platform/user/settings administration
    /// (users, settings, system, audit, etc.) but read-only on deployable resources
    /// (projects/deployments/domains/environments). Mirrors `Role::User`, which has
    /// deploy permissions but no admin permissions.
    PlatformAdmin,
    User,
    Reader,
    ApiReader,
    Custom, // For API keys with custom permissions
    MetricsIngest,
    /// An agent key (`tkv_`): starts and ends access sessions of its own
    /// vault bundle, and nothing else (ADR-132).
    VaultLauncher,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Role::Admin => "admin",
            Role::PlatformAdmin => "platform_admin",
            Role::User => "user",
            Role::Reader => "reader",
            Role::ApiReader => "api_reader",
            Role::Custom => "custom",
            Role::MetricsIngest => "metrics_ingest",
            Role::VaultLauncher => "vault_launcher",
        };
        write!(f, "{}", name)
    }
}

impl Role {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "admin" => Some(Role::Admin),
            "platform_admin" => Some(Role::PlatformAdmin),
            "user" => Some(Role::User),
            "reader" => Some(Role::Reader),
            "api_reader" => Some(Role::ApiReader),
            "custom" => Some(Role::Custom),
            "metrics_ingest" => Some(Role::MetricsIngest),
            "vault_launcher" => Some(Role::VaultLauncher),
            _ => None,
        }
    }

    pub fn all() -> Vec<Role> {
        vec![
            Role::Admin,
            Role::PlatformAdmin,
            Role::User,
            Role::Reader,
            Role::ApiReader,
            Role::Custom,
            Role::MetricsIngest,
            Role::VaultLauncher,
        ]
    }

    pub fn permissions(&self) -> &'static [Permission] {
        match self {
            Role::Admin => &[
                Permission::AnalyticsRead,
                Permission::AnalyticsWrite,
                Permission::AnalyticsPersonsDelete,
                Permission::ApiKeysCreate,
                Permission::ApiKeysDelete,
                Permission::ApiKeysRead,
                Permission::ApiKeysWrite,
                Permission::ApprovalsRead,
                Permission::ApprovalsWrite,
                Permission::AuditRead,
                Permission::BackupsCreate,
                Permission::BackupsDelete,
                Permission::BackupsRead,
                Permission::BackupsWrite,
                Permission::CronsCreate,
                Permission::CronsDelete,
                Permission::CronsRead,
                Permission::CronsWrite,
                Permission::DatabaseBackupsCreate,
                Permission::DeploymentsCreate,
                Permission::DeploymentsDelete,
                Permission::DeploymentsRead,
                Permission::DeploymentsWrite,
                Permission::DomainsCreate,
                Permission::DomainsDelete,
                Permission::DomainsRead,
                Permission::DomainsWrite,
                Permission::EnvironmentsCreate,
                Permission::EnvironmentsDelete,
                Permission::EnvironmentsRead,
                Permission::EnvironmentsWrite,
                Permission::ExternalServicesCreate,
                Permission::ExternalServicesDelete,
                Permission::ExternalServicesRead,
                Permission::ExternalServicesWrite,
                Permission::FilesDelete,
                Permission::FilesRead,
                Permission::FilesUpload,
                Permission::FilesWrite,
                Permission::FunnelRead,
                Permission::FunnelWrite,
                Permission::GithubConnect,
                Permission::GithubRead,
                Permission::GithubWrite,
                Permission::LoadBalancerRead,
                Permission::LoadBalancerWrite,
                Permission::LogsRead,
                Permission::LogsWrite,
                Permission::LogsDelete,
                Permission::MetricsRead,
                Permission::NotificationsRead,
                Permission::NotificationsWrite,
                Permission::NotificationPreferencesRead,
                Permission::NotificationPreferencesWrite,
                Permission::NotificationProvidersCreate,
                Permission::NotificationProvidersDelete,
                Permission::NotificationProvidersRead,
                Permission::NotificationProvidersWrite,
                Permission::PipelinesCreate,
                Permission::PipelinesDelete,
                Permission::PipelinesExecute,
                Permission::PipelinesRead,
                Permission::PipelinesWrite,
                Permission::PlatformInfoRead,
                Permission::PlatformUpdate,
                Permission::ProjectsCreate,
                Permission::ProjectsDelete,
                Permission::ProjectsRead,
                Permission::ProjectsWrite,
                Permission::SessionMetricsRead,
                Permission::SettingsRead,
                Permission::SettingsWrite,
                Permission::ClusterCaRotate,
                Permission::DnsProvidersRead,
                Permission::DnsProvidersWrite,
                Permission::RegistryLoginsRead,
                Permission::RegistryLoginsWrite,
                Permission::DnsAutomationWrite,
                Permission::SecretsRead,
                Permission::SpeedInsightsRead,
                Permission::SystemAdmin,
                Permission::SystemRead,
                Permission::UsersCreate,
                Permission::UsersDelete,
                Permission::UsersRead,
                Permission::UsersWrite,
                Permission::UsersManage,
                Permission::WebSocketProxyConnect,
                Permission::WebhooksCreate,
                Permission::WebhooksDelete,
                Permission::WebhooksRead,
                Permission::WebhooksWrite,
                Permission::ErrorTrackingRead,
                Permission::ErrorTrackingWrite,
                Permission::ErrorTrackingCreate,
                Permission::GitProvidersRead,
                Permission::GitProvidersWrite,
                Permission::GitProvidersCreate,
                Permission::GitProvidersDelete,
                Permission::GitConnectionsRead,
                Permission::GitConnectionsWrite,
                Permission::GitConnectionsCreate,
                Permission::GitConnectionsDelete,
                Permission::GitRepositoriesRead,
                Permission::GitRepositoriesSync,
                Permission::GitRepositoriesCreate,
                Permission::GitRepositoriesWrite,
                Permission::ImportsRead,
                Permission::ImportsCreate,
                Permission::EmailProvidersRead,
                Permission::EmailProvidersWrite,
                Permission::EmailProvidersCreate,
                Permission::EmailProvidersDelete,
                Permission::EmailDomainsRead,
                Permission::EmailDomainsWrite,
                Permission::EmailDomainsCreate,
                Permission::EmailDomainsDelete,
                Permission::EmailsRead,
                Permission::EmailsSend,
                Permission::EmailsValidate,
                Permission::DeploymentTokensRead,
                Permission::DeploymentTokensWrite,
                Permission::DeploymentTokensCreate,
                Permission::DeploymentTokensDelete,
                Permission::VulnerabilityScansRead,
                Permission::VulnerabilityScansWrite,
                Permission::VulnerabilityScansCreate,
                Permission::VulnerabilityScansDelete,
                Permission::BlobRead,
                Permission::BlobWrite,
                Permission::BlobDelete,
                Permission::KvRead,
                Permission::KvWrite,
                Permission::KvDelete,
                Permission::FlagsRead,
                Permission::FlagsWrite,
                Permission::FlagsDelete,
                Permission::SurveysRead,
                Permission::SurveysWrite,
                Permission::StatusPageRead,
                Permission::StatusPageWrite,
                Permission::StatusPageCreate,
                Permission::StatusPageDelete,
                Permission::OtelRead,
                Permission::OtelWrite,
                Permission::AiGatewayRead,
                Permission::AiGatewayWrite,
                Permission::AiGatewayExecute,
                Permission::ContainersExec,
                Permission::StacksRead,
                Permission::StacksWrite,
                Permission::StacksDelete,
                Permission::StacksCreate,
                Permission::SandboxesRead,
                Permission::SandboxesWrite,
                Permission::DrivesRead,
                Permission::DrivesWrite,
                Permission::SandboxesExec,
                Permission::SandboxesRuntimeEnvironment,
                Permission::EdgeRulesRead,
                Permission::EdgeRulesWrite,
                Permission::WorkflowsRead,
                Permission::WorkflowsWrite,
                Permission::WorkflowRunsCreate,
                Permission::WorkflowRunsWrite,
                Permission::WorkflowRunsDelete,
                Permission::WorkflowEventsCreate,
                Permission::WorkflowPayloadsRead,
            ],
            // Platform administrator: the same platform/user/settings-admin permission
            // set as `Role::Admin`, but read-only on deployable resources (Projects and
            // Deployments) -- no ability to create, modify, or delete a customer's
            // projects/deployments. See issue #25.
            Role::PlatformAdmin => &[
                Permission::AnalyticsRead,
                Permission::AnalyticsWrite,
                Permission::ApiKeysCreate,
                Permission::ApiKeysDelete,
                Permission::ApiKeysRead,
                Permission::ApiKeysWrite,
                Permission::ApprovalsRead,
                Permission::AuditRead,
                Permission::BackupsCreate,
                Permission::BackupsDelete,
                Permission::BackupsRead,
                Permission::BackupsWrite,
                Permission::CronsCreate,
                Permission::CronsDelete,
                Permission::CronsRead,
                Permission::CronsWrite,
                Permission::DatabaseBackupsCreate,
                Permission::DeploymentsRead,
                Permission::DomainsCreate,
                Permission::DomainsDelete,
                Permission::DomainsRead,
                Permission::DomainsWrite,
                Permission::EnvironmentsCreate,
                Permission::EnvironmentsDelete,
                Permission::EnvironmentsRead,
                Permission::EnvironmentsWrite,
                Permission::ExternalServicesCreate,
                Permission::ExternalServicesDelete,
                Permission::ExternalServicesRead,
                Permission::ExternalServicesWrite,
                Permission::FilesDelete,
                Permission::FilesRead,
                Permission::FilesUpload,
                Permission::FilesWrite,
                Permission::FunnelRead,
                Permission::FunnelWrite,
                Permission::GithubConnect,
                Permission::GithubRead,
                Permission::GithubWrite,
                Permission::LoadBalancerRead,
                Permission::LoadBalancerWrite,
                Permission::LogsRead,
                Permission::LogsWrite,
                Permission::LogsDelete,
                Permission::MetricsRead,
                Permission::NotificationsRead,
                Permission::NotificationsWrite,
                Permission::NotificationPreferencesRead,
                Permission::NotificationPreferencesWrite,
                Permission::NotificationProvidersCreate,
                Permission::NotificationProvidersDelete,
                Permission::NotificationProvidersRead,
                Permission::NotificationProvidersWrite,
                Permission::PipelinesCreate,
                Permission::PipelinesDelete,
                Permission::PipelinesRead,
                Permission::PipelinesWrite,
                Permission::PlatformInfoRead,
                Permission::PlatformUpdate,
                Permission::ProjectsRead,
                Permission::SessionMetricsRead,
                Permission::SettingsRead,
                Permission::SettingsWrite,
                Permission::DnsProvidersRead,
                Permission::DnsProvidersWrite,
                Permission::RegistryLoginsRead,
                Permission::RegistryLoginsWrite,
                Permission::DnsAutomationWrite,
                Permission::SpeedInsightsRead,
                Permission::SystemAdmin,
                Permission::SystemRead,
                Permission::UsersCreate,
                Permission::UsersDelete,
                Permission::UsersRead,
                Permission::UsersWrite,
                Permission::WebSocketProxyConnect,
                Permission::WebhooksCreate,
                Permission::WebhooksDelete,
                Permission::WebhooksRead,
                Permission::WebhooksWrite,
                Permission::ErrorTrackingRead,
                Permission::ErrorTrackingWrite,
                Permission::ErrorTrackingCreate,
                Permission::GitProvidersRead,
                Permission::GitProvidersWrite,
                Permission::GitProvidersCreate,
                Permission::GitProvidersDelete,
                Permission::GitConnectionsRead,
                Permission::GitConnectionsWrite,
                Permission::GitConnectionsCreate,
                Permission::GitConnectionsDelete,
                Permission::GitRepositoriesRead,
                Permission::GitRepositoriesSync,
                Permission::GitRepositoriesCreate,
                Permission::GitRepositoriesWrite,
                Permission::ImportsRead,
                Permission::ImportsCreate,
                Permission::EmailProvidersRead,
                Permission::EmailProvidersWrite,
                Permission::EmailProvidersCreate,
                Permission::EmailProvidersDelete,
                Permission::EmailDomainsRead,
                Permission::EmailDomainsWrite,
                Permission::EmailDomainsCreate,
                Permission::EmailDomainsDelete,
                Permission::EmailsRead,
                Permission::EmailsSend,
                Permission::EmailsValidate,
                // Read only, deliberately. PlatformAdmin is documented as
                // read-only on deployable resources, but a deployment token is
                // a credential, not a resource: creating one returns the
                // plaintext `dt_` secret and defaults to full access when no
                // permissions are supplied, and rotating one returns a fresh
                // plaintext secret. Holding the mutating permissions let a
                // "deploy-read-only" platform admin mint a token that writes to
                // deployed-app APIs (analytics, email sending), and invalidate
                // the tokens live deployments are running with.
                Permission::DeploymentTokensRead,
                Permission::VulnerabilityScansRead,
                Permission::VulnerabilityScansWrite,
                Permission::VulnerabilityScansCreate,
                Permission::VulnerabilityScansDelete,
                Permission::BlobRead,
                Permission::BlobWrite,
                Permission::BlobDelete,
                Permission::KvRead,
                Permission::KvWrite,
                Permission::KvDelete,
                Permission::FlagsRead,
                Permission::FlagsWrite,
                Permission::FlagsDelete,
                Permission::SurveysRead,
                Permission::SurveysWrite,
                Permission::StatusPageRead,
                Permission::StatusPageWrite,
                Permission::StatusPageCreate,
                Permission::StatusPageDelete,
                Permission::OtelRead,
                Permission::OtelWrite,
                Permission::AiGatewayRead,
                Permission::AiGatewayWrite,
                Permission::AiGatewayExecute,
                Permission::StacksRead,
                Permission::StacksWrite,
                Permission::StacksDelete,
                Permission::StacksCreate,
                Permission::SandboxesRead,
                Permission::DrivesRead,
                Permission::EdgeRulesRead,
                Permission::WorkflowsRead,
            ],
            // `LoadBalancerWrite` (custom proxy routes, the instance-wide IP block
            // list) is deliberately absent: those settings affect every tenant on
            // the instance, so they are an administrator action.
            Role::User => &[
                Permission::ApprovalsRead,
                Permission::ProjectsRead,
                Permission::ProjectsWrite,
                Permission::ProjectsCreate,
                Permission::DeploymentsRead,
                Permission::DeploymentsWrite,
                Permission::DeploymentsCreate,
                Permission::DomainsRead,
                Permission::DomainsWrite,
                Permission::DomainsCreate,
                Permission::EnvironmentsRead,
                Permission::EnvironmentsWrite,
                Permission::EnvironmentsCreate,
                Permission::AnalyticsRead,
                Permission::ApiKeysRead,
                Permission::ApiKeysWrite,
                Permission::ApiKeysCreate,
                Permission::BackupsRead,
                Permission::BackupsWrite,
                Permission::BackupsCreate,
                Permission::DatabaseBackupsCreate,
                Permission::CronsRead,
                Permission::CronsWrite,
                Permission::CronsCreate,
                Permission::ExternalServicesRead,
                Permission::ExternalServicesWrite,
                Permission::ExternalServicesCreate,
                Permission::FilesRead,
                Permission::FilesWrite,
                Permission::FilesUpload,
                Permission::FunnelRead,
                Permission::FunnelWrite,
                Permission::GithubRead,
                Permission::GithubWrite,
                Permission::GithubConnect,
                Permission::LoadBalancerRead,
                Permission::LogsRead,
                Permission::LogsWrite,
                Permission::LogsDelete,
                Permission::MetricsRead,
                Permission::NotificationsRead,
                Permission::NotificationsWrite,
                Permission::NotificationPreferencesRead,
                Permission::NotificationPreferencesWrite,
                Permission::NotificationProvidersRead,
                Permission::NotificationProvidersWrite,
                Permission::NotificationProvidersCreate,
                Permission::PipelinesRead,
                Permission::PipelinesWrite,
                Permission::PipelinesCreate,
                Permission::PipelinesExecute,
                Permission::PlatformInfoRead,
                Permission::SessionMetricsRead,
                Permission::SpeedInsightsRead,
                Permission::WebhooksRead,
                Permission::WebhooksWrite,
                Permission::WebhooksCreate,
                Permission::WebSocketProxyConnect,
                Permission::ErrorTrackingRead,
                Permission::ErrorTrackingWrite,
                Permission::ErrorTrackingCreate,
                Permission::GitProvidersRead,
                Permission::GitProvidersWrite,
                Permission::GitProvidersCreate,
                Permission::GitConnectionsRead,
                Permission::GitConnectionsWrite,
                Permission::GitConnectionsCreate,
                Permission::GitRepositoriesRead,
                Permission::GitRepositoriesSync,
                Permission::GitRepositoriesCreate,
                Permission::GitRepositoriesWrite,
                Permission::ImportsRead,
                Permission::ImportsCreate,
                Permission::EmailProvidersRead,
                Permission::EmailProvidersWrite,
                Permission::EmailProvidersCreate,
                Permission::EmailDomainsRead,
                Permission::EmailDomainsWrite,
                Permission::EmailDomainsCreate,
                Permission::EmailsRead,
                Permission::EmailsSend,
                Permission::EmailsValidate,
                Permission::DeploymentTokensRead,
                Permission::DeploymentTokensWrite,
                Permission::DeploymentTokensCreate,
                Permission::VulnerabilityScansRead,
                Permission::VulnerabilityScansWrite,
                Permission::VulnerabilityScansCreate,
                Permission::BlobRead,
                Permission::BlobWrite,
                Permission::KvRead,
                Permission::KvWrite,
                Permission::FlagsRead,
                Permission::FlagsWrite,
                Permission::SurveysRead,
                Permission::SurveysWrite,
                Permission::StatusPageRead,
                Permission::StatusPageWrite,
                Permission::StatusPageCreate,
                Permission::OtelRead,
                Permission::OtelWrite,
                Permission::AiGatewayRead,
                Permission::AiGatewayExecute,
                Permission::StacksRead,
                Permission::StacksWrite,
                Permission::StacksCreate,
                Permission::SandboxesRead,
                Permission::SandboxesWrite,
                Permission::DrivesRead,
                Permission::DrivesWrite,
                Permission::SandboxesExec,
                Permission::SandboxesRuntimeEnvironment,
                Permission::EdgeRulesRead,
                Permission::EdgeRulesWrite,
                Permission::WorkflowsRead,
                Permission::WorkflowRunsCreate,
                Permission::WorkflowRunsWrite,
                Permission::WorkflowEventsCreate,
            ],
            Role::Reader => &[
                Permission::ApprovalsRead,
                Permission::ProjectsRead,
                Permission::DeploymentsRead,
                Permission::DomainsRead,
                Permission::EnvironmentsRead,
                Permission::AnalyticsRead,
                Permission::BackupsRead,
                Permission::CronsRead,
                Permission::ExternalServicesRead,
                Permission::FilesRead,
                Permission::FunnelRead,
                Permission::GithubRead,
                Permission::LoadBalancerRead,
                Permission::LogsRead,
                Permission::MetricsRead,
                Permission::NotificationPreferencesRead,
                Permission::NotificationProvidersRead,
                Permission::PipelinesRead,
                Permission::PlatformInfoRead,
                Permission::SessionMetricsRead,
                Permission::SpeedInsightsRead,
                Permission::WebhooksRead,
                Permission::ErrorTrackingRead,
                Permission::GitProvidersRead,
                Permission::GitConnectionsRead,
                Permission::GitRepositoriesRead,
                Permission::ImportsRead,
                Permission::EmailProvidersRead,
                Permission::EmailDomainsRead,
                Permission::EmailsRead,
                Permission::DeploymentTokensRead,
                Permission::VulnerabilityScansRead,
                Permission::BlobRead,
                Permission::KvRead,
                Permission::FlagsRead,
                Permission::SurveysRead,
                Permission::StatusPageRead,
                Permission::OtelRead,
                Permission::AiGatewayRead,
                Permission::StacksRead,
                Permission::SandboxesRead,
                Permission::DrivesRead,
                Permission::EdgeRulesRead,
                Permission::WorkflowsRead,
            ],
            Role::ApiReader => &[
                Permission::ProjectsRead,
                Permission::DeploymentsRead,
                Permission::AnalyticsRead,
            ],
            Role::Custom => &[],        // Custom role has no default permissions
            Role::MetricsIngest => &[], // Auth is checked by role type string, not permission list
            Role::VaultLauncher => &[Permission::VaultAgentSessionsWrite],
        }
    }

    pub fn has_permission(&self, permission: &Permission) -> bool {
        self.permissions().contains(permission)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creating_a_git_repository_has_its_own_permission_that_readers_lack() {
        let create = Permission::GitRepositoriesCreate;
        assert_eq!(create.to_string(), "git_repositories:create");
        assert_eq!(
            Permission::from_str("git_repositories:create"),
            Some(create)
        );
        assert!(Permission::all().contains(&create));

        // Members who can already connect a git provider may create repos
        // through it; read-only roles may not.
        assert!(Role::Admin.has_permission(&create));
        assert!(Role::PlatformAdmin.has_permission(&create));
        assert!(Role::User.has_permission(&create));
        assert!(!Role::Reader.has_permission(&create));
    }

    #[test]
    fn edge_rules_have_their_own_permissions() {
        let read = Permission::EdgeRulesRead;
        let write = Permission::EdgeRulesWrite;
        assert_eq!(read.to_string(), "edge_rules:read");
        assert_eq!(write.to_string(), "edge_rules:write");
        assert_eq!(Permission::from_str("edge_rules:read"), Some(read));
        assert_eq!(Permission::from_str("edge_rules:write"), Some(write));
        assert!(Permission::all().contains(&read));
        assert!(Permission::all().contains(&write));

        for role in [Role::Admin, Role::User] {
            assert!(role.has_permission(&read), "{role} should read edge rules");
            assert!(
                role.has_permission(&write),
                "{role} should write edge rules"
            );
        }
        // Read-only on deployable resources, like projects themselves.
        for role in [Role::PlatformAdmin, Role::Reader] {
            assert!(role.has_permission(&read), "{role} should read edge rules");
            assert!(
                !role.has_permission(&write),
                "{role} must not write edge rules"
            );
        }
        assert!(!Role::ApiReader.has_permission(&write));
    }

    #[test]
    fn writing_to_a_git_repository_has_its_own_permission_that_readers_lack() {
        let write = Permission::GitRepositoriesWrite;
        assert_eq!(write.to_string(), "git_repositories:write");
        assert_eq!(Permission::from_str("git_repositories:write"), Some(write));
        assert!(Permission::all().contains(&write));

        assert!(Role::Admin.has_permission(&write));
        assert!(Role::PlatformAdmin.has_permission(&write));
        assert!(Role::User.has_permission(&write));
        assert!(!Role::Reader.has_permission(&write));
    }

    // Email permission tests
    #[test]
    fn test_email_permissions_exist() {
        // Verify all email permissions are defined
        let email_permissions = vec![
            Permission::EmailProvidersRead,
            Permission::EmailProvidersWrite,
            Permission::EmailProvidersCreate,
            Permission::EmailProvidersDelete,
            Permission::EmailDomainsRead,
            Permission::EmailDomainsWrite,
            Permission::EmailDomainsCreate,
            Permission::EmailDomainsDelete,
            Permission::EmailsRead,
            Permission::EmailsSend,
        ];

        for perm in &email_permissions {
            assert!(
                Permission::all().contains(perm),
                "Permission {:?} should be in all()",
                perm
            );
        }
    }

    #[test]
    fn test_email_permissions_display() {
        assert_eq!(
            format!("{}", Permission::EmailProvidersRead),
            "email_providers:read"
        );
        assert_eq!(
            format!("{}", Permission::EmailProvidersWrite),
            "email_providers:write"
        );
        assert_eq!(
            format!("{}", Permission::EmailProvidersCreate),
            "email_providers:create"
        );
        assert_eq!(
            format!("{}", Permission::EmailProvidersDelete),
            "email_providers:delete"
        );
        assert_eq!(
            format!("{}", Permission::EmailDomainsRead),
            "email_domains:read"
        );
        assert_eq!(
            format!("{}", Permission::EmailDomainsWrite),
            "email_domains:write"
        );
        assert_eq!(
            format!("{}", Permission::EmailDomainsCreate),
            "email_domains:create"
        );
        assert_eq!(
            format!("{}", Permission::EmailDomainsDelete),
            "email_domains:delete"
        );
        assert_eq!(format!("{}", Permission::EmailsRead), "emails:read");
        assert_eq!(format!("{}", Permission::EmailsSend), "emails:send");
    }

    #[test]
    fn test_email_permissions_from_str() {
        assert_eq!(
            Permission::from_str("email_providers:read"),
            Some(Permission::EmailProvidersRead)
        );
        assert_eq!(
            Permission::from_str("email_providers:write"),
            Some(Permission::EmailProvidersWrite)
        );
        assert_eq!(
            Permission::from_str("email_providers:create"),
            Some(Permission::EmailProvidersCreate)
        );
        assert_eq!(
            Permission::from_str("email_providers:delete"),
            Some(Permission::EmailProvidersDelete)
        );
        assert_eq!(
            Permission::from_str("email_domains:read"),
            Some(Permission::EmailDomainsRead)
        );
        assert_eq!(
            Permission::from_str("email_domains:write"),
            Some(Permission::EmailDomainsWrite)
        );
        assert_eq!(
            Permission::from_str("email_domains:create"),
            Some(Permission::EmailDomainsCreate)
        );
        assert_eq!(
            Permission::from_str("email_domains:delete"),
            Some(Permission::EmailDomainsDelete)
        );
        assert_eq!(
            Permission::from_str("emails:read"),
            Some(Permission::EmailsRead)
        );
        assert_eq!(
            Permission::from_str("emails:send"),
            Some(Permission::EmailsSend)
        );
    }

    #[test]
    fn test_admin_has_all_email_permissions() {
        let admin_permissions = Role::Admin.permissions();

        // Admin should have all email permissions
        assert!(admin_permissions.contains(&Permission::EmailProvidersRead));
        assert!(admin_permissions.contains(&Permission::EmailProvidersWrite));
        assert!(admin_permissions.contains(&Permission::EmailProvidersCreate));
        assert!(admin_permissions.contains(&Permission::EmailProvidersDelete));
        assert!(admin_permissions.contains(&Permission::EmailDomainsRead));
        assert!(admin_permissions.contains(&Permission::EmailDomainsWrite));
        assert!(admin_permissions.contains(&Permission::EmailDomainsCreate));
        assert!(admin_permissions.contains(&Permission::EmailDomainsDelete));
        assert!(admin_permissions.contains(&Permission::EmailsRead));
        assert!(admin_permissions.contains(&Permission::EmailsSend));
    }

    #[test]
    fn dns_governance_permissions_round_trip_and_stay_admin_only() {
        for (permission, serialized) in [
            (Permission::DnsProvidersRead, "dns_providers:read"),
            (Permission::DnsProvidersWrite, "dns_providers:write"),
            (Permission::RegistryLoginsRead, "registry_logins:read"),
            (Permission::RegistryLoginsWrite, "registry_logins:write"),
            (Permission::DnsAutomationWrite, "dns_automation:write"),
        ] {
            assert_eq!(permission.to_string(), serialized);
            assert_eq!(Permission::from_str(serialized), Some(permission));
            assert!(Permission::all().contains(&permission));
            assert!(Role::Admin.has_permission(&permission));
            assert!(Role::PlatformAdmin.has_permission(&permission));
            assert!(!Role::User.has_permission(&permission));
            assert!(!Role::Reader.has_permission(&permission));
        }
    }

    #[test]
    fn cluster_ca_rotation_permission_round_trips_and_stays_admin_only() {
        let permission = Permission::ClusterCaRotate;
        assert_eq!(permission.to_string(), "cluster_ca:rotate");
        assert_eq!(Permission::from_str("cluster_ca:rotate"), Some(permission));
        assert!(Permission::all().contains(&permission));
        assert!(Role::Admin.has_permission(&permission));
        for role in [
            Role::PlatformAdmin,
            Role::User,
            Role::Reader,
            Role::ApiReader,
            Role::MetricsIngest,
        ] {
            assert!(
                !role.has_permission(&permission),
                "role {role:?} must not rotate the cluster CA by default"
            );
        }
    }

    #[test]
    fn instance_wide_proxy_settings_are_not_writable_by_a_plain_user() {
        let write = Permission::LoadBalancerWrite;
        assert_eq!(write.to_string(), "load_balancer:write");
        assert_eq!(Permission::from_str("load_balancer:write"), Some(write));
        assert!(Role::Admin.has_permission(&write));
        assert!(Role::PlatformAdmin.has_permission(&write));
        for role in [
            Role::User,
            Role::Reader,
            Role::ApiReader,
            Role::MetricsIngest,
        ] {
            assert!(
                !role.has_permission(&write),
                "role {role:?} must not change instance-wide proxy routes or the IP block list"
            );
        }
        // Reading the configuration stays available where it was.
        assert!(Role::User.has_permission(&Permission::LoadBalancerRead));
        assert!(Role::Reader.has_permission(&Permission::LoadBalancerRead));
    }

    #[test]
    fn test_user_has_email_permissions() {
        let user_permissions = Role::User.permissions();

        // User should have all email permissions (except delete for providers)
        assert!(user_permissions.contains(&Permission::EmailProvidersRead));
        assert!(user_permissions.contains(&Permission::EmailProvidersWrite));
        assert!(user_permissions.contains(&Permission::EmailProvidersCreate));
        assert!(user_permissions.contains(&Permission::EmailDomainsRead));
        assert!(user_permissions.contains(&Permission::EmailDomainsWrite));
        assert!(user_permissions.contains(&Permission::EmailDomainsCreate));
        assert!(user_permissions.contains(&Permission::EmailsRead));
        assert!(user_permissions.contains(&Permission::EmailsSend));
    }

    #[test]
    fn test_reader_has_read_only_email_permissions() {
        let reader_permissions = Role::Reader.permissions();

        // Reader should only have read permissions
        assert!(reader_permissions.contains(&Permission::EmailProvidersRead));
        assert!(reader_permissions.contains(&Permission::EmailDomainsRead));
        assert!(reader_permissions.contains(&Permission::EmailsRead));

        // Reader should NOT have write/create/delete/send permissions
        assert!(!reader_permissions.contains(&Permission::EmailProvidersWrite));
        assert!(!reader_permissions.contains(&Permission::EmailProvidersCreate));
        assert!(!reader_permissions.contains(&Permission::EmailProvidersDelete));
        assert!(!reader_permissions.contains(&Permission::EmailDomainsWrite));
        assert!(!reader_permissions.contains(&Permission::EmailDomainsCreate));
        assert!(!reader_permissions.contains(&Permission::EmailDomainsDelete));
        assert!(!reader_permissions.contains(&Permission::EmailsSend));
    }

    #[test]
    fn test_role_has_permission_method() {
        // Admin has email send permission
        assert!(Role::Admin.has_permission(&Permission::EmailsSend));
        // User has email send permission
        assert!(Role::User.has_permission(&Permission::EmailsSend));
        // Reader does NOT have email send permission
        assert!(!Role::Reader.has_permission(&Permission::EmailsSend));
    }

    #[test]
    fn plaintext_secret_access_is_admin_only_by_default() {
        assert!(Role::Admin.has_permission(&Permission::SecretsRead));
        assert!(!Role::PlatformAdmin.has_permission(&Permission::SecretsRead));
        assert!(!Role::User.has_permission(&Permission::SecretsRead));
        assert!(!Role::Reader.has_permission(&Permission::SecretsRead));
        assert!(!Role::ApiReader.has_permission(&Permission::SecretsRead));
    }

    #[test]
    fn secrets_read_permission_round_trips() {
        assert_eq!(Permission::SecretsRead.to_string(), "secrets:read");
        assert_eq!(
            Permission::from_str("secrets:read"),
            Some(Permission::SecretsRead)
        );
        assert!(Permission::all().contains(&Permission::SecretsRead));
    }

    /// A user prepares workspaces for the projects they deploy, without being
    /// able to reveal every secret they can reach.
    #[test]
    fn a_workspaces_runtime_environment_does_not_take_secret_access() {
        let issue = Permission::SandboxesRuntimeEnvironment;
        assert_eq!(issue.to_string(), "sandboxes:runtime_environment");
        assert_eq!(
            Permission::from_str("sandboxes:runtime_environment"),
            Some(issue)
        );
        assert!(Permission::all().contains(&issue));
        assert!(Role::Admin.has_permission(&issue));
        assert!(Role::User.has_permission(&issue));
        assert!(!Role::PlatformAdmin.has_permission(&issue));
        assert!(!Role::Reader.has_permission(&issue));
        assert!(!Role::ApiReader.has_permission(&issue));
    }

    #[test]
    fn administrator_permissions_named_by_security_alerts_are_held_only_by_administrators() {
        // The admin API key alert treats a custom key carrying one of these as
        // an administrator key; that is only sound while no other role holds
        // them, and while each name is a real permission.
        for name in temps_core::security_events::ADMINISTRATOR_PERMISSIONS {
            let permission =
                Permission::from_str(name).unwrap_or_else(|| panic!("{name} is not a permission"));
            for role in Role::all() {
                if role.has_permission(&permission) {
                    assert!(
                        temps_core::security_events::ADMINISTRATOR_ROLES
                            .contains(&role.to_string().as_str()),
                        "role {role} holds {name} but is not an administrator role"
                    );
                }
            }
        }
    }

    #[test]
    fn test_only_admin_holds_users_manage() {
        // `users:manage` is the elevated gate for user administration. It must be
        // held by `Admin` alone; if any weaker role (notably `PlatformAdmin`,
        // which still holds `UsersWrite`) gains it, the privilege-escalation hole
        // it was created to close reopens.
        assert!(Role::Admin.has_permission(&Permission::UsersManage));
        for role in [
            Role::PlatformAdmin,
            Role::User,
            Role::Reader,
            Role::ApiReader,
            Role::MetricsIngest,
        ] {
            assert!(
                !role.has_permission(&Permission::UsersManage),
                "role {role:?} must not hold users:manage"
            );
        }
    }

    /// A deployment token is a credential, not a resource: creating one
    /// returns the plaintext `dt_` secret (defaulting to full access when no
    /// permissions are given) and rotating one returns a fresh secret. A role
    /// documented as read-only on deployable resources must therefore not be
    /// able to mint or revoke them, only list them.
    #[test]
    fn test_platform_admin_cannot_mint_deployment_tokens() {
        assert!(Role::PlatformAdmin.has_permission(&Permission::DeploymentTokensRead));
        for perm in [
            Permission::DeploymentTokensWrite,
            Permission::DeploymentTokensCreate,
            Permission::DeploymentTokensDelete,
        ] {
            assert!(
                !Role::PlatformAdmin.has_permission(&perm),
                "PlatformAdmin must not hold {perm:?}"
            );
        }
        // Admin still can — this narrows PlatformAdmin, not token management.
        assert!(Role::Admin.has_permission(&Permission::DeploymentTokensCreate));
    }

    // Deployment token permission tests
    #[test]
    fn test_deployment_token_permissions_exist() {
        let deployment_token_permissions = vec![
            Permission::DeploymentTokensRead,
            Permission::DeploymentTokensWrite,
            Permission::DeploymentTokensCreate,
            Permission::DeploymentTokensDelete,
        ];

        for perm in &deployment_token_permissions {
            assert!(
                Permission::all().contains(perm),
                "Permission {:?} should be in all()",
                perm
            );
        }
    }

    #[test]
    fn test_deployment_token_permissions_display() {
        assert_eq!(
            format!("{}", Permission::DeploymentTokensRead),
            "deployment_tokens:read"
        );
        assert_eq!(
            format!("{}", Permission::DeploymentTokensWrite),
            "deployment_tokens:write"
        );
        assert_eq!(
            format!("{}", Permission::DeploymentTokensCreate),
            "deployment_tokens:create"
        );
        assert_eq!(
            format!("{}", Permission::DeploymentTokensDelete),
            "deployment_tokens:delete"
        );
    }

    #[test]
    fn test_deployment_token_permissions_from_str() {
        assert_eq!(
            Permission::from_str("deployment_tokens:read"),
            Some(Permission::DeploymentTokensRead)
        );
        assert_eq!(
            Permission::from_str("deployment_tokens:write"),
            Some(Permission::DeploymentTokensWrite)
        );
        assert_eq!(
            Permission::from_str("deployment_tokens:create"),
            Some(Permission::DeploymentTokensCreate)
        );
        assert_eq!(
            Permission::from_str("deployment_tokens:delete"),
            Some(Permission::DeploymentTokensDelete)
        );
    }

    #[test]
    fn test_admin_has_all_deployment_token_permissions() {
        let admin_permissions = Role::Admin.permissions();

        assert!(admin_permissions.contains(&Permission::DeploymentTokensRead));
        assert!(admin_permissions.contains(&Permission::DeploymentTokensWrite));
        assert!(admin_permissions.contains(&Permission::DeploymentTokensCreate));
        assert!(admin_permissions.contains(&Permission::DeploymentTokensDelete));
    }

    #[test]
    fn test_user_has_deployment_token_permissions() {
        let user_permissions = Role::User.permissions();

        // User should have read/write/create but NOT delete
        assert!(user_permissions.contains(&Permission::DeploymentTokensRead));
        assert!(user_permissions.contains(&Permission::DeploymentTokensWrite));
        assert!(user_permissions.contains(&Permission::DeploymentTokensCreate));
        assert!(!user_permissions.contains(&Permission::DeploymentTokensDelete));
    }

    #[test]
    fn test_audit_read_is_restricted_to_administration_roles() {
        // The audit log is a platform-wide, security-sensitive view (every
        // user's and admin's actions, IP addresses, emails). Only the
        // administration roles may read it; lower-privilege roles must not (an
        // operator can still grant `audit:read` to a specific API key).
        assert!(Role::Admin.has_permission(&Permission::AuditRead));
        assert!(Role::PlatformAdmin.has_permission(&Permission::AuditRead));
        for role in [
            Role::User,
            Role::Reader,
            Role::ApiReader,
            Role::MetricsIngest,
        ] {
            assert!(
                !role.has_permission(&Permission::AuditRead),
                "role {role:?} must not hold audit:read"
            );
        }
    }

    #[test]
    fn test_reader_has_read_only_deployment_token_permissions() {
        let reader_permissions = Role::Reader.permissions();

        // Reader should only have read permission
        assert!(reader_permissions.contains(&Permission::DeploymentTokensRead));

        // Reader should NOT have write/create/delete permissions
        assert!(!reader_permissions.contains(&Permission::DeploymentTokensWrite));
        assert!(!reader_permissions.contains(&Permission::DeploymentTokensCreate));
        assert!(!reader_permissions.contains(&Permission::DeploymentTokensDelete));
    }

    #[test]
    fn test_platform_admin_cannot_execute_in_customer_workloads() {
        // PlatformAdmin is documented as read-only on deployable resources, so
        // it must not hold permissions that run code inside customer workloads
        // (a container/sandbox shell or a pipeline run would bypass that intent).
        // An operator who wants that capability can grant these to an API key.
        let platform_admin = Role::PlatformAdmin.permissions();
        assert!(!platform_admin.contains(&Permission::ContainersExec));
        assert!(!platform_admin.contains(&Permission::SandboxesWrite));
        assert!(!platform_admin.contains(&Permission::SandboxesExec));
        assert!(!platform_admin.contains(&Permission::SandboxesRuntimeEnvironment));
        assert!(!platform_admin.contains(&Permission::PipelinesExecute));

        // The Admin role still holds them (unchanged), and User keeps the two it
        // legitimately needs for its own deployable resources.
        let admin = Role::Admin.permissions();
        assert!(admin.contains(&Permission::ContainersExec));
        assert!(admin.contains(&Permission::SandboxesWrite));
        assert!(admin.contains(&Permission::SandboxesExec));
        assert!(admin.contains(&Permission::PipelinesExecute));
        let user = Role::User.permissions();
        assert!(user.contains(&Permission::SandboxesWrite));
        assert!(user.contains(&Permission::SandboxesExec));
        assert!(user.contains(&Permission::PipelinesExecute));
        assert!(!user.contains(&Permission::ContainersExec));
    }

    #[test]
    fn every_role_grants_exactly_its_permission_table() {
        for role in Role::all() {
            assert_eq!(Role::from_str(&role.to_string()), Some(role.clone()));
            for permission in Permission::all() {
                assert_eq!(
                    role.has_permission(&permission),
                    role.permissions().contains(&permission),
                    "{role} / {permission}"
                );
            }
        }
        assert!(Role::Custom.permissions().is_empty());
        assert!(Role::MetricsIngest.permissions().is_empty());
        assert_eq!(
            Role::ApiReader.permissions(),
            &[
                Permission::ProjectsRead,
                Permission::DeploymentsRead,
                Permission::AnalyticsRead,
            ]
        );
    }

    #[test]
    fn workflow_permissions_round_trip_and_follow_the_adr_role_table() {
        let all = [
            (Permission::WorkflowsRead, "workflows:read"),
            (Permission::WorkflowsWrite, "workflows:write"),
            (Permission::WorkflowRunsCreate, "workflow_runs:create"),
            (Permission::WorkflowRunsWrite, "workflow_runs:write"),
            (Permission::WorkflowRunsDelete, "workflow_runs:delete"),
            (Permission::WorkflowEventsCreate, "workflow_events:create"),
            (Permission::WorkflowPayloadsRead, "workflow_payloads:read"),
        ];
        for (permission, name) in &all {
            assert_eq!(permission.to_string(), *name);
            assert_eq!(Permission::from_str(name).as_ref(), Some(permission));
            assert!(Permission::all().contains(permission));
            assert!(Role::Admin.has_permission(permission), "admin lacks {name}");
        }
        let user = [
            Permission::WorkflowsRead,
            Permission::WorkflowRunsCreate,
            Permission::WorkflowRunsWrite,
            Permission::WorkflowEventsCreate,
        ];
        for (permission, name) in &all {
            assert_eq!(
                Role::User.has_permission(permission),
                user.contains(permission),
                "user / {name}"
            );
            let read_only = *permission == Permission::WorkflowsRead;
            assert_eq!(
                Role::Reader.has_permission(permission),
                read_only,
                "reader / {name}"
            );
            assert_eq!(
                Role::PlatformAdmin.has_permission(permission),
                read_only,
                "platform admin / {name}"
            );
            assert!(!Role::ApiReader.has_permission(permission));
        }
    }
}
