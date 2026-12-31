// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What host commands record in `audit_logs`.
//!
//! An operation the HTTP API also performs keeps the API's operation type and
//! field names, so one filter finds a change whichever way it was made. None
//! of these types has a field for a password, token, key or credential value,
//! and none carries free text from an error, which could quote one.

use serde::Serialize;
use temps_core::host_actor::{HostCommandActor, HOST_COMMAND_USER_AGENT};
use temps_core::{AuditOperation, AuditResult, UtcDateTime};

pub(crate) const RESET_ADMIN_PASSWORD: HostCommandActor =
    HostCommandActor::new("temps reset-admin-password");
pub(crate) const API_KEY: HostCommandActor = HostCommandActor::new("temps api-key");
pub(crate) const DOMAIN_IMPORT: HostCommandActor = HostCommandActor::new("temps domain import");
pub(crate) const SETUP_MULTI_NODE: HostCommandActor =
    HostCommandActor::new("temps network setup-multi-node");
pub(crate) const SETUP: HostCommandActor = HostCommandActor::new("temps setup");
pub(crate) const BACKUP_RESTORE: HostCommandActor = HostCommandActor::new("temps backup restore");
pub(crate) const BACKUP_RESTORE_SERVICE: HostCommandActor =
    HostCommandActor::new("temps backup restore-service");
pub(crate) const SERVE: HostCommandActor = HostCommandActor::new("temps serve");

macro_rules! impl_host_operation {
    ($type:ty, $operation_type:expr) => {
        impl AuditOperation for $type {
            fn operation_type(&self) -> String {
                let operation_type: fn(&$type) -> &'static str = $operation_type;
                operation_type(self).to_string()
            }
            /// Nobody signed in: the command ran on the host.
            fn user_id(&self) -> Option<i32> {
                None
            }
            fn ip_address(&self) -> Option<String> {
                None
            }
            fn user_agent(&self) -> &str {
                HOST_COMMAND_USER_AGENT
            }
            fn serialize(&self) -> AuditResult<String> {
                temps_core::serialize_audit_operation(self)
            }
        }
    };
}

/// An administrator's password was replaced.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct AdminPasswordResetAudit {
    pub actor: HostCommandActor,
    pub target_user_id: i32,
    pub username: String,
}
impl_host_operation!(AdminPasswordResetAudit, |_| "ADMIN_PASSWORD_RESET");

/// An administrator's second factor was removed and their sessions ended.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct AdminMfaResetAudit {
    pub actor: HostCommandActor,
    pub target_user_id: i32,
    pub username: String,
    /// Whether they had a second factor to remove.
    pub had_mfa: bool,
    pub sessions_revoked: u64,
}
impl_host_operation!(AdminMfaResetAudit, |_| "ADMIN_MFA_RESET");

/// Platform settings changed. Names only: some settings are credentials.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SettingsUpdatedAudit {
    pub actor: HostCommandActor,
    pub changed_settings: Vec<String>,
}
impl_host_operation!(SettingsUpdatedAudit, |_| "SETTINGS_UPDATED");

impl SettingsUpdatedAudit {
    /// The sign-in rules `temps_config::store_new_installation_rules` stores
    /// with the first account.
    pub(crate) fn new_installation_rules(actor: HostCommandActor) -> Self {
        Self {
            actor,
            changed_settings: vec![
                "second_factor_awaits_administrator".to_string(),
                "session_idle_minutes".to_string(),
            ],
        }
    }
}

/// A user account was created, as the first administrator.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct UserCreatedAudit {
    pub actor: HostCommandActor,
    pub target_user_id: i32,
    pub username: String,
    pub assigned_roles: Vec<String>,
}
impl_host_operation!(UserCreatedAudit, |_| "USER_CREATED");

/// An API key was issued. The key itself is only ever printed.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ApiKeyCreatedAudit {
    pub actor: HostCommandActor,
    pub owner_user_id: i32,
    pub api_key_id: i32,
    pub api_key_name: String,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub role_type: String,
    pub permissions: Option<Vec<String>>,
    pub expires_at: Option<UtcDateTime>,
}
impl_host_operation!(ApiKeyCreatedAudit, |_| "API_KEY_CREATED");

/// A DNS provider was stored with its credentials.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DnsProviderCreatedAudit {
    pub actor: HostCommandActor,
    pub provider_id: i32,
    pub provider_name: String,
    pub provider_type: String,
}
impl_host_operation!(DnsProviderCreatedAudit, |_| "DNS_PROVIDER_CREATED");

/// A Git provider was stored with its credential.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GitProviderCreatedAudit {
    pub actor: HostCommandActor,
    pub provider_id: i32,
    pub provider_name: String,
    pub provider_type: String,
    pub auth_method: String,
}
impl_host_operation!(GitProviderCreatedAudit, |_| "GIT_PROVIDER_CREATED");

/// What happened to a Git account connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GitConnectionChange {
    /// Stored with its own copy of the credential.
    Created,
    /// An existing connection now belongs to `owner_user_id`.
    OwnerChanged,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct GitConnectionAudit {
    pub actor: HostCommandActor,
    pub change: GitConnectionChange,
    pub connection_id: i32,
    pub provider_id: i32,
    pub account_name: String,
    pub owner_user_id: i32,
}
impl_host_operation!(GitConnectionAudit, |audit| match audit.change {
    GitConnectionChange::Created => "GIT_CONNECTION_CREATED",
    GitConnectionChange::OwnerChanged => "GIT_CONNECTION_OWNER_CHANGED",
});

/// A certificate and its private key were imported for a domain.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct CertificateImportedAudit {
    pub actor: HostCommandActor,
    pub domain_id: i32,
    pub domain: String,
    /// Whether the domain already had a certificate.
    pub replaced: bool,
    pub expires_at: UtcDateTime,
}
impl_host_operation!(CertificateImportedAudit, |_| "DOMAIN_CERTIFICATE_IMPORTED");

/// A step of the ACME issuance `temps setup` runs for the wildcard domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DomainChange {
    Created,
    OrderCreated,
    OrderCancelled,
    OrderFinalized,
    /// Issued without a pending challenge.
    Provisioned,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DomainAudit {
    pub actor: HostCommandActor,
    #[serde(skip)]
    pub change: DomainChange,
    pub domain: String,
}
impl_host_operation!(DomainAudit, |audit| match audit.change {
    DomainChange::Created => "DOMAIN_CREATED",
    DomainChange::OrderCreated => "DOMAIN_ORDER_CREATED",
    DomainChange::OrderCancelled => "DOMAIN_ORDER_CANCELLED",
    DomainChange::OrderFinalized => "DOMAIN_ORDER_FINALIZED",
    DomainChange::Provisioned => "DOMAIN_PROVISIONED",
});

/// The cluster compute pool changed; unapplied node allocations moved to it.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ClusterComputePoolChangedAudit {
    pub actor: HostCommandActor,
    /// `<pool>/<per-node prefix>` before and after.
    pub from: String,
    pub to: String,
    /// `<node>: <old subnet> -> <new subnet>` per moved allocation.
    pub reassigned: Vec<String>,
}
impl_host_operation!(ClusterComputePoolChangedAudit, |_| {
    "CLUSTER_COMPUTE_POOL_CHANGED"
});

/// The WireGuard mesh was turned on, or its pool or ports changed.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct WireguardMeshEnabledAudit {
    pub actor: HostCommandActor,
    pub cidr: String,
    pub listen_port: u16,
    pub node_api_port: u16,
}
impl_host_operation!(WireguardMeshEnabledAudit, |_| "WIREGUARD_MESH_ENABLED");

/// The control plane's part of the cluster overlay, as this command's setup
/// saved it. Setup reserves the addresses before it changes the host,
/// so one that fails there leaves them saved with `completed` false.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ControlPlaneNetworkConfiguredAudit {
    pub actor: HostCommandActor,
    pub underlay_address: Option<String>,
    pub compute_cidr: Option<String>,
    /// Where workers are told to dial the WireGuard mesh.
    pub wireguard_endpoint: Option<String>,
    /// Whether this command's setup finished. Not whether the overlay is
    /// ready, which the running server can make it at the same time.
    pub completed: bool,
}
impl_host_operation!(ControlPlaneNetworkConfiguredAudit, |_| {
    "CONTROL_PLANE_NETWORK_CONFIGURED"
});

/// How far a restore got. The error itself is printed, not recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RestoreStatus {
    Started,
    Completed,
    Failed,
}

/// A backup was replayed over the control-plane database, audit log included.
/// Written to that database afterwards. The replay is not one transaction, so
/// a failed one may have replaced part of it and is recorded too.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ControlPlaneRestoreAudit {
    pub actor: HostCommandActor,
    pub status: RestoreStatus,
    pub backup_id: String,
    pub backup_created_at: String,
}
pub(crate) const CONTROL_PLANE_RESTORE_RUN: &str = "CONTROL_PLANE_RESTORE_RUN";
impl_host_operation!(ControlPlaneRestoreAudit, |_| CONTROL_PLANE_RESTORE_RUN);

/// A managed service's data was overwritten from a backup. One row before
/// the data is touched and one with the outcome, so an interrupted restore
/// leaves a trace.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ServiceRestoreAudit {
    pub actor: HostCommandActor,
    pub status: RestoreStatus,
    pub source_service_id: i32,
    pub source_service_name: String,
    pub service_type: String,
    pub source_backup_id: i32,
}
impl_host_operation!(ServiceRestoreAudit, |_| "EXTERNAL_SERVICE_RESTORE_RUN");

/// A database was bound to a stateless control plane's identity.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct StatelessControlPlaneBoundAudit {
    pub actor: HostCommandActor,
    pub instance_id: String,
}
impl_host_operation!(StatelessControlPlaneBoundAudit, |_| {
    "STATELESS_CONTROL_PLANE_BOUND"
});

/// The top-level settings whose value differs between two settings
/// documents, sorted. Names only.
pub(crate) fn changed_settings(
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> Vec<String> {
    let empty = serde_json::Map::new();
    let before = before.as_object().unwrap_or(&empty);
    let after = after.as_object().unwrap_or(&empty);
    let mut names: Vec<String> = before
        .keys()
        .chain(after.keys().filter(|name| !before.contains_key(*name)))
        .filter(|name| before.get(*name) != after.get(*name))
        .cloned()
        .collect();
    names.sort_unstable();
    names
}
