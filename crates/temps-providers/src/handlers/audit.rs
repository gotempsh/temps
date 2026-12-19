// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation};

// Add these after the other audit structs
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceCreatedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub name: String,
    pub service_type: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceUpdatedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub name: String,
    pub service_type: String,
    pub updated_parameter_names: Vec<String>,
    /// Environment override names the update set or removed (#2124). Names
    /// only: values may be credentials.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub env_override_names: Vec<String>,
    /// The update cleared every environment override (`env: null`).
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub env_overrides_cleared: bool,
    /// Why a saved update could not be applied to the running container
    /// (an edited host port or overrides the recreate guard kept off,
    /// #2454). The configuration was stored all the same; absent when the
    /// update applied.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub not_applied: Option<String>,
}

impl ExternalServiceUpdatedAudit {
    /// The record of an update request that changed `parameters` of service
    /// `service_id`, with `not_applied` when it was saved but not applied.
    pub fn for_update(
        context: AuditContext,
        service_id: i32,
        name: String,
        service_type: String,
        parameters: &std::collections::HashMap<String, serde_json::Value>,
        not_applied: Option<String>,
    ) -> Self {
        let mut updated_parameter_names = parameters.keys().cloned().collect::<Vec<_>>();
        updated_parameter_names.sort();
        let (env_override_names, env_overrides_cleared) = Self::env_override_changes(parameters);
        Self {
            context,
            service_id,
            name,
            service_type,
            updated_parameter_names,
            env_override_names,
            env_overrides_cleared,
            not_applied,
        }
    }

    /// The `env` part of an update request, as `(names, cleared)`.
    pub fn env_override_changes(
        parameters: &std::collections::HashMap<String, serde_json::Value>,
    ) -> (Vec<String>, bool) {
        match parameters.get(crate::env_overrides::ENV_OVERRIDES_PARAMETER) {
            None => (Vec::new(), false),
            Some(serde_json::Value::Null) => (Vec::new(), true),
            Some(value) => {
                let mut names: Vec<String> = value
                    .as_object()
                    .map(|object| object.keys().cloned().collect())
                    .unwrap_or_default();
                names.sort();
                (names, false)
            }
        }
    }
}

/// Bucket data copied from one managed S3 service into another. The source is
/// only read; the target gains the source's objects.
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceS3MigratedAudit {
    pub context: AuditContext,
    pub target_service_id: i32,
    pub target_name: String,
    pub source_service_id: i32,
    pub source_backend: String,
    pub target_backend: String,
    pub buckets: Vec<String>,
}

/// A deliberate, operator-initiated move of a service's continuous
/// archiving process (Postgres/Timescale WAL-G, MariaDB's binlog shipper) to
/// a different S3 source. Audited both directions since it's consequential:
/// data archived before this call under `previous_s3_source_id` will no
/// longer be verifiable or replayable once archiving points at
/// `new_s3_source_id`.
#[derive(Debug, Clone, Serialize)]
pub struct ContinuousArchiveSourceRepointedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub name: String,
    pub previous_s3_source_id: Option<i32>,
    pub new_s3_source_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceParameterRevealedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub parameter_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceEnvironmentVariableRevealedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub project_id: i32,
    pub variable_name: String,
}

/// Bulk reveal of a service's basic (non-docker, non-runtime) environment
/// variables in plaintext, before the service is linked to any project —
/// e.g. so the new-project wizard can offer "fill from service" for a
/// connection-string variable like `DATABASE_URL`. Project-agnostic by
/// necessity (no project exists yet), unlike
/// [`ExternalServiceEnvironmentVariableRevealedAudit`].
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceEnvironmentVariablesRevealedAudit {
    pub context: AuditContext,
    pub service_id: i32,
}

/// Live connection credentials were issued for a service in an environment,
/// and the per-tenant database was provisioned if it did not exist.
///
/// Separate from [`ExternalServiceEnvironmentVariableRevealedAudit`] because
/// it is a stronger event: that one reveals a single named variable a human
/// asked for, this one hands out the whole connection — including the
/// password — and creates a database as a side effect. The variable *names*
/// are recorded so an auditor can see what was handed over; the values
/// obviously are not.
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceRuntimeCredentialsIssuedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    /// Names only, sorted. Never the values.
    pub variable_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceDeletedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub name: String,
    pub service_type: String,
    /// Containers left on nodes that were offline when the service was
    /// deleted (`'name' on node 'worker' (id N)`); remove them on that host
    /// if it still exists.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub orphaned_containers: Vec<String>,
    /// Projects whose storage credentials on the service were not revoked
    /// because its node was offline; they work only against the orphaned
    /// container.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unrevoked_credential_project_ids: Vec<i32>,
    /// Why the service was deleted when no one asked for it: set when a
    /// failed create rolled it back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceStatusChangedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub name: String,
    pub service_type: String,
    pub new_status: String,
}

/// Operator changed a managed service's container log ingestion budget.
///
/// Audited because raising or lifting it lets one service fill the log
/// store; lowering it silently drops that service's lines. Both ends are
/// recorded (`None` = platform default, `Some(0)` = unlimited).
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceLogIngestionUpdatedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub service_name: String,
    pub previous_lines_per_sec: Option<i32>,
    pub previous_kib_per_sec: Option<i32>,
    pub lines_per_sec: Option<i32>,
    pub kib_per_sec: Option<i32>,
}

impl AuditOperation for ExternalServiceLogIngestionUpdatedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_LOG_INGESTION_UPDATED".to_string()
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

/// The AI assistant actually read row data from a service.
///
/// The assistant reads data with the user's own permissions, and rows can carry
/// password hashes, tokens and personal data that then reach the configured
/// model provider. After a suspected prompt injection the operator's first
/// question is "what did the model see?", and without this record there is
/// nothing to answer it with.
///
/// Deliberately records only stable IDs and fixed categories. Service names,
/// container paths and entity names are omitted because key-value/object
/// backends routinely store emails, tokens and filenames in those identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AiBackendCategory {
    Relational,
    Document,
    KeyValue,
    ObjectStore,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AiEntityCategory {
    Table,
    Collection,
    Key,
    Object,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct AiRowsReadAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub backend_category: AiBackendCategory,
    pub entity_category: AiEntityCategory,
    pub returned_rows: usize,
    pub truncated: bool,
    /// Bounded structural category only; literal filter values are never
    /// persisted because they commonly contain emails, tokens, and other PII.
    pub filter_shape: Option<String>,
}

impl AuditOperation for AiRowsReadAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_AI_ROWS_READ".to_string()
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

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceProjectLinkedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub service_name: String,
    pub project_id: i32,
    pub database_provisioning_mode: crate::services::DatabaseProvisioningMode,
    pub custom_database_name: Option<String>,
    /// Variable aliases set on the link (names only; never values).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env_aliases: std::collections::BTreeMap<String, String>,
}

/// A link now gives its project's apps another database.
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceProjectDatabaseChangedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub service_name: String,
    pub project_id: i32,
    pub database_provisioning_mode: crate::services::DatabaseProvisioningMode,
    pub custom_database_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceProjectUnlinkedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub service_name: String,
    pub project_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceHealthChecked {
    pub context: AuditContext,
    pub service_id: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceClusterMemberAddedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub service_name: String,
    pub member_id: i32,
    pub role: String,
    pub ordinal: i32,
    pub node_id: Option<i32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceClusterMemberRemovedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub service_name: String,
    pub member_id: i32,
    /// The member's container, left on its node because the node was
    /// offline (`'name' on node 'worker' (id N)`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orphaned_container: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceClusterMemberPromotedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub service_name: String,
    pub member_id: i32,
    pub container_name: String,
}

impl AuditOperation for ExternalServiceCreatedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_CREATED".to_string()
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

impl AuditOperation for ContinuousArchiveSourceRepointedAudit {
    fn operation_type(&self) -> String {
        "CONTINUOUS_ARCHIVE_SOURCE_REPOINTED".to_string()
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

/// An administrator moved a database between `legacy`, `shadow` and
/// `enforce` (ADR-055 Phase 4). `pending_change_fields` names what a
/// recreate from the spec would change at the time of the move.
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceWorkloadModeChangedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub name: String,
    pub service_type: String,
    pub previous_mode: String,
    pub new_mode: String,
    pub pending_change_fields: Vec<String>,
}

impl AuditOperation for ExternalServiceWorkloadModeChangedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_WORKLOAD_MODE_CHANGED".to_string()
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

/// A service's server TLS mode changed (ADR 093). Records both modes; the
/// certificate and its key are never part of the payload.
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceTlsModeChangedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub name: String,
    pub service_type: String,
    pub previous_mode: temps_providers_core::externalsvc::server_tls::ServerTlsMode,
    pub new_mode: temps_providers_core::externalsvc::server_tls::ServerTlsMode,
}

impl AuditOperation for ExternalServiceTlsModeChangedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_TLS_MODE_CHANGED".to_string()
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

/// An administrator confirmed, and Temps performed, the recreate of an
/// `enforce`-mode database's container from its workload spec.
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceWorkloadRecreatedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub name: String,
    pub node_id: Option<i32>,
    pub confirmed_fingerprint: String,
    pub applied_change_fields: Vec<String>,
    pub remaining_change_fields: Vec<String>,
}

impl AuditOperation for ExternalServiceWorkloadRecreatedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_WORKLOAD_RECREATED".to_string()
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

impl AuditOperation for ExternalServiceUpdatedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_UPDATED".to_string()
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

impl AuditOperation for ExternalServiceS3MigratedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_S3_MIGRATED".to_string()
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

impl AuditOperation for ExternalServiceParameterRevealedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_PARAMETER_REVEALED".to_string()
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

impl AuditOperation for ExternalServiceEnvironmentVariableRevealedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_ENVIRONMENT_VARIABLE_REVEALED".to_string()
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

impl AuditOperation for ExternalServiceEnvironmentVariablesRevealedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_ENVIRONMENT_VARIABLES_REVEALED".to_string()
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

impl AuditOperation for ExternalServiceRuntimeCredentialsIssuedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_RUNTIME_CREDENTIALS_ISSUED".to_string()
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

impl AuditOperation for ExternalServiceDeletedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_DELETED".to_string()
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

impl AuditOperation for ExternalServiceStatusChangedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_STATUS_CHANGED".to_string()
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

impl AuditOperation for ExternalServiceProjectLinkedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_PROJECT_LINKED".to_string()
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

impl AuditOperation for ExternalServiceProjectDatabaseChangedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_PROJECT_DATABASE_CHANGED".to_string()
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

impl AuditOperation for ExternalServiceProjectUnlinkedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_PROJECT_UNLINKED".to_string()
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

impl AuditOperation for ServiceHealthChecked {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_HEALTH_CHECK_TRIGGERED".to_string()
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

impl AuditOperation for ExternalServiceClusterMemberAddedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_CLUSTER_MEMBER_ADDED".to_string()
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

impl AuditOperation for ExternalServiceClusterMemberRemovedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_CLUSTER_MEMBER_REMOVED".to_string()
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

impl AuditOperation for ExternalServiceClusterMemberPromotedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_CLUSTER_MEMBER_PROMOTED".to_string()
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

    #[test]
    fn ai_row_read_audit_never_serializes_filter_literals() {
        let audit = AiRowsReadAudit {
            context: AuditContext {
                user_id: 42,
                ip_address: None,
                user_agent: "test-agent".to_string(),
            },
            service_id: 7,
            backend_category: AiBackendCategory::Relational,
            entity_category: AiEntityCategory::Table,
            returned_rows: 1,
            truncated: false,
            filter_shape: Some("sql_where".to_string()),
        };

        let serialized = AuditOperation::serialize(&audit).expect("audit serializes");
        assert!(serialized.contains("sql_where"));
        assert!(!serialized.contains("alice@example.com"));
        assert!(!serialized.contains("tok_live_secret"));
    }

    #[test]
    fn ai_row_read_audit_omits_secret_bearing_identifiers() {
        // These are the raw values available at the handler boundary. The
        // audit type has no fields capable of accepting them.
        let service_name = "service-alice@example.com";
        let container_path = "bucket/tok_live_secret";
        let entity = "session:alice@example.com:tok_live_secret";
        let audit = AiRowsReadAudit {
            context: AuditContext {
                user_id: 42,
                ip_address: None,
                user_agent: "test-agent".to_string(),
            },
            service_id: 7,
            backend_category: AiBackendCategory::KeyValue,
            entity_category: AiEntityCategory::Key,
            returned_rows: 1,
            truncated: false,
            filter_shape: Some("structured_object".to_string()),
        };
        let serialized = AuditOperation::serialize(&audit).expect("audit serializes");

        for secret_identifier in [service_name, container_path, entity] {
            assert!(!serialized.contains(secret_identifier));
        }
        assert!(serialized.contains("key_value"));
        assert!(serialized.contains("entity_category"));
    }
}

/// A resource alert (CPU / memory / disk) was created on a node.
#[derive(Debug, Clone, Serialize)]
pub struct NodeAlertRuleCreatedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub rule_id: i32,
    pub metric_name: String,
    pub comparator: String,
    pub threshold: f64,
    pub severity: String,
}

/// A node's resource alert was deleted.
#[derive(Debug, Clone, Serialize)]
pub struct NodeAlertRuleDeletedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub rule_id: i32,
    pub metric_name: String,
}

macro_rules! impl_node_alert_rule_audit {
    ($ty:ty, $operation:literal) => {
        impl AuditOperation for $ty {
            fn operation_type(&self) -> String {
                $operation.to_string()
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

impl_node_alert_rule_audit!(NodeAlertRuleCreatedAudit, "NODE_ALERT_RULE_CREATED");
impl_node_alert_rule_audit!(NodeAlertRuleDeletedAudit, "NODE_ALERT_RULE_DELETED");

macro_rules! healthcheck_audit_operation {
    ($audit:ty, $operation:literal) => {
        impl AuditOperation for $audit {
            fn operation_type(&self) -> String {
                $operation.to_string()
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

/// Operator changed a managed service's Docker healthcheck overrides. Both
/// ends are recorded (null = inherit). Nothing running changed.
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceHealthcheckUpdatedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub service_name: String,
    pub previous: temps_providers_core::healthcheck::HealthcheckOverrides,
    pub current: temps_providers_core::healthcheck::HealthcheckOverrides,
}

healthcheck_audit_operation!(
    ExternalServiceHealthcheckUpdatedAudit,
    "EXTERNAL_SERVICE_HEALTHCHECK_UPDATED"
);

/// Operator recreated a managed service's container to apply its
/// healthcheck, which restarts the service briefly.
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceHealthcheckAppliedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub service_name: String,
    pub applied: temps_providers_core::healthcheck::HealthcheckTimings,
}

healthcheck_audit_operation!(
    ExternalServiceHealthcheckAppliedAudit,
    "EXTERNAL_SERVICE_HEALTHCHECK_APPLIED"
);

/// Admin changed the instance-wide default healthcheck of managed service
/// containers. Both ends are recorded (null = built-in).
#[derive(Debug, Clone, Serialize)]
pub struct ManagedServiceHealthcheckDefaultsUpdatedAudit {
    pub context: AuditContext,
    pub previous: temps_providers_core::healthcheck::HealthcheckOverrides,
    pub current: temps_providers_core::healthcheck::HealthcheckOverrides,
}

healthcheck_audit_operation!(
    ManagedServiceHealthcheckDefaultsUpdatedAudit,
    "MANAGED_SERVICE_HEALTHCHECK_DEFAULTS_UPDATED"
);

#[cfg(test)]
mod env_override_audit_tests {
    use super::*;
    use std::collections::HashMap;

    fn audit(parameters: &HashMap<String, serde_json::Value>) -> serde_json::Value {
        let (env_override_names, env_overrides_cleared) =
            ExternalServiceUpdatedAudit::env_override_changes(parameters);
        let audit = ExternalServiceUpdatedAudit {
            context: AuditContext {
                user_id: 1,
                ip_address: None,
                user_agent: "test".to_string(),
            },
            service_id: 7,
            name: "assets".to_string(),
            service_type: "s3".to_string(),
            updated_parameter_names: parameters.keys().cloned().collect(),
            env_override_names,
            env_overrides_cleared,
            not_applied: None,
        };
        serde_json::from_str(&AuditOperation::serialize(&audit).unwrap()).unwrap()
    }

    /// A saved update that could not be applied is still recorded, with why;
    /// one that applied carries no such field.
    #[test]
    fn a_saved_but_unapplied_update_records_why() {
        let parameters = HashMap::from([("port".to_string(), serde_json::json!("5599"))]);
        let context = || AuditContext {
            user_id: 1,
            ip_address: None,
            user_agent: "test".to_string(),
        };
        let reason = "The edited host port of service 'orders' was not applied".to_string();
        let audit = ExternalServiceUpdatedAudit::for_update(
            context(),
            7,
            "orders".to_string(),
            "postgres".to_string(),
            &parameters,
            Some(reason.clone()),
        );
        let record: serde_json::Value =
            serde_json::from_str(&AuditOperation::serialize(&audit).unwrap()).unwrap();
        assert_eq!(record["not_applied"], serde_json::json!(reason));
        assert_eq!(
            record["updated_parameter_names"],
            serde_json::json!(["port"])
        );

        let applied = ExternalServiceUpdatedAudit::for_update(
            context(),
            7,
            "orders".to_string(),
            "postgres".to_string(),
            &parameters,
            None,
        );
        let record: serde_json::Value =
            serde_json::from_str(&AuditOperation::serialize(&applied).unwrap()).unwrap();
        assert!(record.get("not_applied").is_none(), "{record}");
    }

    /// Overrides are audited by name; their values (possibly bearer tokens)
    /// never reach the audit log.
    #[test]
    fn env_override_update_is_audited_by_name_only() {
        let record = audit(&HashMap::from([(
            "env".to_string(),
            serde_json::json!({
                "RUSTFS_OBS_USE_STDOUT": "false",
                "RUSTFS_OBS_ENDPOINT_HEADERS": "Authorization=Bearer%20secret-value",
            }),
        )]));
        assert_eq!(
            record["env_override_names"],
            serde_json::json!(["RUSTFS_OBS_ENDPOINT_HEADERS", "RUSTFS_OBS_USE_STDOUT"])
        );
        assert!(!record.to_string().contains("secret-value"));
        assert!(record.get("env_overrides_cleared").is_none());
    }

    #[test]
    fn clearing_env_overrides_is_audited_and_other_updates_unchanged() {
        let cleared = audit(&HashMap::from([(
            "env".to_string(),
            serde_json::Value::Null,
        )]));
        assert_eq!(cleared["env_overrides_cleared"], serde_json::json!(true));

        let image_only = audit(&HashMap::from([(
            "docker_image".to_string(),
            serde_json::json!("rustfs/rustfs:1.0.0"),
        )]));
        assert!(image_only.get("env_override_names").is_none());
        assert!(image_only.get("env_overrides_cleared").is_none());
    }
}
