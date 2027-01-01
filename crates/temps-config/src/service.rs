// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::resolve_installation_secrets;
use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseTransaction, EntityTrait,
    FromQueryResult, PaginatorTrait, QueryFilter, QuerySelect, Statement, TransactionTrait,
};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use temps_database::DbConnection;
use temps_entities::{external_services, network_config, node_enrollment_tokens, nodes, settings};
use thiserror::Error;
use tracing::{debug, info, warn};

mod cloud_app_domain;
mod cloud_external_url;
mod hostname_claim;
mod new_installation;
mod second_factor_rule;
pub use new_installation::{
    store_new_installation_rules, turn_on_awaited_second_factor_rule,
    NEW_INSTALLATION_SESSION_IDLE_MINUTES,
};
pub use second_factor_rule::another_administrator_has_mfa;

pub use cloud_app_domain::{
    is_unset_preview_domain, keep_certificate_contact, rebase_on_cloud_app_domain, CloudAppDomain,
};
pub use cloud_external_url::{rebase_on_cloud_external_url, CloudExternalUrl};

// Well-known paths relative to data_dir
pub const STATIC_DIR_NAME: &str = "static";
pub const PIPELINE_LOGS_DIR_NAME: &str = "logs";
pub const ENCRYPTION_KEY_FILE: &str = "encryption_key";
pub const AUTH_SECRET_FILE: &str = "auth_secret";
pub const SQLITE_DB_NAME: &str = "temps.db";

/// Read only telemetry consent, independently of unrelated settings sections.
pub async fn anonymous_telemetry_preference(
    db: &DbConnection,
) -> Result<Option<bool>, ConfigServiceError> {
    let model = settings::Entity::find_by_id(1).one(db).await?;
    match model
        .as_ref()
        .and_then(|row| row.data.get("anonymous_telemetry_enabled"))
    {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Bool(enabled)) => Ok(Some(*enabled)),
        Some(_) => Err(ConfigServiceError::MalformedSettingsSection {
            section: "anonymous_telemetry_enabled",
        }),
    }
}

/// Key of the geolocation section inside the singleton `settings.data`
/// document. Named once so the surgical, geo-only writer below cannot drift
/// from `AppSettings`' serde field name.
const GEO_SETTINGS_KEY: &str = "geo";

use crate::private_server::{self, PrivateServerChange, PrivateServerSettings, PRIVATE_SERVER_KEY};
use crate::settings_guard::{store_settings_document, StoreSettingsError};
use crate::AgentSandboxSettings;
use crate::AnalyticsRetentionSettings;
use crate::AppSettings;
use crate::BlobSettings;
use crate::BuildLimitsSettings;
use crate::GeoLicenseKeyIntent;
use crate::KvSettings;
use crate::PreviewGatewaySettings;
use serde_derive::{Deserialize, Serialize};
use temps_core::settings_refusal::SettingsWriteRefusal;
use temps_core::{ClickHouseCompression, ObservabilityRetentionSettings, PublicHostnameStrategy};

/// Whether a settings write explicitly changes outbound private-network trust.
pub enum TrustedPrivateNetworksIntent {
    Unchanged,
    Replace(Vec<String>),
}

/// Whether a settings write explicitly changes inbound proxy trust.
pub enum TrustedProxyRangesIntent {
    Unchanged,
    Replace(Vec<String>),
}

/// The settings that decide who may administer the instance and how nodes
/// join it, as stored at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SecuritySettingValues {
    pub require_mfa_for_admins: bool,
    pub require_mfa_for_all_users: bool,
    pub require_mfa_for_sensitive_actions: bool,
    pub second_factor_awaits_administrator: bool,
    pub require_mtls: bool,
    pub legacy_shared_token_enabled: bool,
}

impl SecuritySettingValues {
    pub fn of(settings: &AppSettings) -> Self {
        Self {
            require_mfa_for_admins: settings.require_mfa_for_admins,
            require_mfa_for_all_users: settings.require_mfa_for_all_users,
            require_mfa_for_sensitive_actions: settings.require_mfa_for_sensitive_actions,
            second_factor_awaits_administrator: settings.second_factor_awaits_administrator,
            require_mtls: settings.multi_node.require_mtls,
            legacy_shared_token_enabled: settings.multi_node.legacy_shared_token_enabled,
        }
    }
}

/// Records a change of the security settings through the transaction that
/// saves it, given the values before and after. Called only when they differ,
/// right before the commit: when it fails nothing is saved, so such a change
/// never exists without its record.
pub type SecuritySettingsRecorder = Box<
    dyn for<'t> FnOnce(
            SecuritySettingValues,
            SecuritySettingValues,
            &'t sea_orm::DatabaseTransaction,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = temps_core::AuditResult<()>> + Send + 't>,
        > + Send,
>;

/// Values from the locked row and the committed update, for accurate auditing.
pub struct SettingsUpdateResult {
    pub previous_trusted_proxy_cidrs: Vec<String>,
    pub trusted_proxy_cidrs: Vec<String>,
    pub previous_trusted_private_networks: Vec<String>,
    pub trusted_private_networks: Vec<String>,
    pub previous_unrouted_hosts: crate::UnroutedHostSettings,
    pub unrouted_hosts: crate::UnroutedHostSettings,
    /// The security settings in the row this write locked, and as written:
    /// what actually changed, even when another save committed in between.
    pub previous_security: SecuritySettingValues,
    pub security: SecuritySettingValues,
    /// Revision of the saved settings, when the write carried a
    /// [`SettingsRevisionCheck`].
    pub revision: Option<String>,
}

/// Optimistic-concurrency preconditions on a settings write: the revision a
/// client read (`expected`) and the document the caller merged the request
/// onto (`merge_base`).
///
/// The revision is computed by the caller's `revision_of` (the handler's,
/// over the masked view a reader sees), so this crate never decides what a
/// revision covers. It is compared with the row the write locks, so no save
/// can land between the check and the write.
#[derive(Debug, Clone)]
pub struct SettingsRevisionCheck {
    /// The revision the client read. `None` writes unconditionally; the
    /// saved revision is still returned.
    pub expected: Option<String>,
    pub revision_of: fn(&AppSettings) -> String,
    /// The stored document the caller merged the request onto (omitted
    /// fields, masked secrets). The write is refused when the locked row no
    /// longer matches it, whether or not a revision was expected: every
    /// field the client did not send would otherwise be written back from
    /// this older base, reverting what another save stored since. With an
    /// `expected` revision that is [`ConfigServiceError::StaleRevision`]
    /// (the revision covers only what a reader sees, so a rotated credential
    /// can change underneath a matching one); without one it is
    /// [`ConfigServiceError::MergeBaseMoved`], and the caller merges again
    /// onto the current row. Sections the write keeps from the locked row
    /// anyway are not compared.
    pub merge_base: Option<AppSettings>,
}

/// Sections a generic settings write takes from the locked row whatever the
/// caller sent (their dedicated writers own them), so a change to them since
/// the caller's merge base cannot be reverted and does not make it stale.
const KEPT_FROM_LOCKED_ROW: [&str; 13] = [
    "second_factor_awaits_administrator",
    PRIVATE_SERVER_KEY,
    "plugin_installation_reporting_enabled",
    "anonymous_telemetry_enabled",
    "preview_gateway",
    "kv",
    "blob",
    "vault_agent_proxy",
    "managed_service_healthchecks",
    "shield",
    "trusted_private_networks",
    "trusted_proxy_cidrs",
    "serve_profile",
];

/// Whether a write merged onto `base` would revert something stored in
/// `locked` since: they differ outside [`KEPT_FROM_LOCKED_ROW`]. Compared in
/// memory only, credentials included; nothing of it is returned.
fn merge_base_is_stale(base: &AppSettings, locked: &AppSettings) -> bool {
    let comparable = |settings: &AppSettings| {
        let mut value = serde_json::to_value(settings).unwrap_or_default();
        if let Some(map) = value.as_object_mut() {
            for key in KEPT_FROM_LOCKED_ROW {
                map.remove(key);
            }
            if let Some(multi_node) = map.get_mut("multi_node").and_then(|v| v.as_object_mut()) {
                for key in [
                    "cluster_ca_cert_pem",
                    "cluster_ca_key_encrypted",
                    "join_token_hash",
                ] {
                    multi_node.remove(key);
                }
            }
            if let Some(sandbox) = map.get_mut("agent_sandbox").and_then(|v| v.as_object_mut()) {
                sandbox.remove("allowed_node_ids");
            }
        }
        value
    };
    comparable(base) != comparable(locked)
}

/// Rebase credential-owned fields onto the row locked by the settings writer.
/// A bulk settings payload (including one built from an older GET) is never
/// allowed to create, restore, or verify a provider credential.
pub fn preserve_provider_credential_proof(incoming: &mut AppSettings, current: &AppSettings) {
    for (id, current_cfg) in &current.agent_sandbox.providers {
        match incoming.agent_sandbox.providers.get_mut(id) {
            Some(candidate) => {
                candidate.credentials_encrypted = current_cfg.credentials_encrypted.clone();
                candidate.auth_type = current_cfg.auth_type.clone();
                if !candidate.extra.is_object() {
                    candidate.extra = serde_json::json!({});
                }
                if let Some(extra) = candidate.extra.as_object_mut() {
                    extra.remove("credential_verified");
                    if let Some(proof) = current_cfg.extra.get("credential_verified") {
                        extra.insert("credential_verified".into(), proof.clone());
                    }
                }
            }
            None => {
                incoming
                    .agent_sandbox
                    .providers
                    .insert(id.clone(), current_cfg.clone());
            }
        }
    }
    for (id, candidate) in &mut incoming.agent_sandbox.providers {
        if !current.agent_sandbox.providers.contains_key(id) {
            candidate.credentials_encrypted = None;
            if let Some(extra) = candidate.extra.as_object_mut() {
                extra.remove("credential_verified");
            }
        }
    }
}

/// Rebase the geolocation section onto the row locked by the settings writer.
///
/// Two fields classes are restored:
///
/// * **Recorded state** (`source`, `build_epoch`, `last_refreshed_at`,
///   `last_check_at`, `last_check_status`, `last_error`) is written only by
///   the background refresh job, through `update_geo_settings`. A settings
///   save must never carry an older copy of it back over a check the job just
///   recorded, so the locked row always wins.
/// * **The encrypted license key** is kept from the locked row unless this
///   request explicitly set or cleared it. The handler encrypts (and consumes)
///   the plaintext before this lock is taken, so the incoming ciphertext alone
///   cannot be distinguished from one carried forward out of a stale snapshot.
pub(crate) fn preserve_geo_recorded_state(
    incoming: &mut AppSettings,
    current: &AppSettings,
    license_key_intent: GeoLicenseKeyIntent,
) {
    incoming.geo.preserve_recorded_state(&current.geo);
    match license_key_intent {
        GeoLicenseKeyIntent::Unchanged => {
            incoming.geo.maxmind_license_key_encrypted =
                current.geo.maxmind_license_key_encrypted.clone();
        }
        // The incoming value is this request's own result: fresh ciphertext
        // for `Set`, `None` for `Cleared`. Either way it is authoritative.
        GeoLicenseKeyIntent::Set | GeoLicenseKeyIntent::Cleared => {}
    }
}

#[derive(Error, Debug)]
pub enum ConfigServiceError {
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error(transparent)]
    StaleRevision(temps_core::revision::StaleRevision),

    /// The save changes a security setting and its audit record could not be
    /// written, so nothing was saved.
    #[error("Settings not saved: the audit record of a security settings change could not be written: {source}")]
    SecurityChangeNotRecorded {
        #[source]
        source: temps_core::AuditError,
    },

    #[error(
        "Platform settings (row 1) were saved again while this save was being prepared, so \
         nothing was written: merge the change onto the settings as they are now and save again"
    )]
    MergeBaseMoved,

    /// Approvals were turned on after the save was checked (ADR-136).
    #[error(transparent)]
    Clearance(#[from] temps_core::ClearanceRefused),

    #[error(
        "Platform settings (row 1) were not saved: require_mfa_for_all_users would sign every \
         administrator out, because no active administrator has a second factor"
    )]
    NoAdministratorHasSecondFactor,

    #[error("Failed to read external TLS policy from settings row 1: {source}")]
    ExternalTlsSettingDatabase {
        #[source]
        source: sea_orm::DbErr,
    },

    #[error("Failed to determine persisted installation mode while {operation}: {source}")]
    InstallationModeDatabase {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },

    #[error("AI provider '{provider_id}' credential changed during verification")]
    ProviderCredentialChanged { provider_id: String },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Invalid value for environment variable {variable}: {details}")]
    InvalidEnvironmentValue {
        variable: &'static str,
        details: String,
    },

    #[error("Conflicting secret sources: set only one of {value_variable} or {file_variable}")]
    ConflictingSecretSources {
        value_variable: &'static str,
        file_variable: &'static str,
    },

    #[error("Stateless mode requires {value_variable} or {file_variable}")]
    MissingStatelessSecret {
        value_variable: &'static str,
        file_variable: &'static str,
    },

    #[error("Invalid installation secret from {origin}: {details}")]
    InvalidInjectedSecret {
        origin: &'static str,
        details: String,
    },

    #[error("Failed to read installation secret file from {variable} at {path}: {source}")]
    SecretFileRead {
        variable: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to read local installation secret at {path}: {source}")]
    LocalSecretRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to write local installation secret at {path}: {source}")]
    LocalSecretWrite {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Setting not found: {key}")]
    SettingNotFound { key: String },

    /// This read waited for another caller's settings reload, which failed;
    /// it did not query the database again. The failing reload's caller got
    /// (and logged) the underlying database error.
    #[error(
        "Settings row 1 could not be reloaded: {failed_reloads} reload(s) failed while this read \
         waited, so it did not query the database again"
    )]
    SettingsReloadFailed { failed_reloads: u64 },

    #[error("Invalid configuration: {details}")]
    InvalidConfiguration { details: String },

    /// See [`crate::settings_guard::SettingsWriteGuard`].
    #[error(transparent)]
    ChangeRefused(#[from] SettingsWriteRefusal),

    #[error("Settings section '{section}' is malformed")]
    MalformedSettingsSection { section: &'static str },

    #[error("'{address}' cannot be this server's public address: {reason}")]
    InvalidPublicAddress { address: String, reason: String },

    /// The submitted public ingress hostname was claimed by a status page
    /// while the settings save was in flight (#1412).
    #[error("Public ingress hostname '{hostname}' is attached to a status page")]
    PublicIngressHostnameInUse { hostname: String },

    #[error(
        "Could not check whether an application on this instance serves '{hostname}', so it was \
         not taken for the console: {source}"
    )]
    HostnameUnverifiable {
        hostname: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("Cluster CA is not initialized")]
    ClusterCaNotInitialized,

    #[error("Cluster CA fingerprint does not match the currently active trust root")]
    ClusterCaFingerprintMismatch,

    #[error("Serialization error: {0}")]
    Serialization(String),

    #[error("OS randomness failed while {operation}: {reason}")]
    RandomnessFailed { operation: String, reason: String },

    #[error(
        "Failed to set TimescaleDB compression policy for {table} to {after_hours} hours: {source}"
    )]
    CompressionPolicyUpdate {
        table: &'static str,
        after_hours: u32,
        #[source]
        source: sea_orm::DbErr,
    },

    #[error(
        "Failed to set TimescaleDB retention policy for {table} to {after_days} days: {source}"
    )]
    RetentionPolicyUpdate {
        table: &'static str,
        after_days: u32,
        #[source]
        source: sea_orm::DbErr,
    },
}

impl ConfigServiceError {
    /// The API response when a settings change was refused, `None` for every
    /// other error. An endpoint that stores settings asks this before its own
    /// mapping, so the reason reaches whoever made the change.
    pub fn refusal_problem(&self) -> Option<temps_core::problemdetails::Problem> {
        match self {
            Self::ChangeRefused(refusal) => Some(refusal.to_problem()),
            _ => None,
        }
    }
}

impl From<StoreSettingsError> for ConfigServiceError {
    fn from(error: StoreSettingsError) -> Self {
        match error {
            StoreSettingsError::Refused(refusal) => Self::ChangeRefused(refusal),
            StoreSettingsError::Database(error) => Self::Database(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterCaRotationResult {
    pub previous_fingerprint: String,
    pub revoked_enrollment_tokens: u64,
}

#[cfg(test)]
fn fill_random_bytes_with<R: rand::TryCryptoRng>(
    rng: &mut R,
    operation: &str,
    bytes: &mut [u8],
) -> Result<(), ConfigServiceError> {
    rng.try_fill_bytes(bytes)
        .map_err(|error| ConfigServiceError::RandomnessFailed {
            operation: operation.to_string(),
            reason: error.to_string(),
        })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveTelemetryPolicies {
    pub metrics_raw_days: Option<u32>,
    pub metrics_hourly_days: Option<u32>,
    pub metrics_daily_years: Option<u32>,
    pub proxy_logs_compression_hours: Option<u32>,
    pub otel_spans_compression_hours: Option<u32>,
    pub proxy_logs_retention_days: Option<u32>,
    pub otel_spans_retention_days: Option<u32>,
    pub otel_logs_retention_days: Option<u32>,
    pub otel_metrics_retention_days: Option<u32>,
}

/// Effective cluster-wide container-network allocation state.
///
/// `allocation_count` counts handed-out subnets. Since ADR 056 only the ones
/// in use (overlay reported up) lock the pool; see
/// `temps_network::allocator::PostgresAllocator::configure_pool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterNetworkState {
    pub compute_pool_cidr: String,
    pub subnet_prefix_len: u8,
    pub allocation_count: u64,
}

#[derive(Debug, FromQueryResult)]
struct TimescalePolicyRow {
    hypertable_name: String,
    proc_name: String,
    interval_seconds: i64,
}

const SECONDS_PER_HOUR: i64 = 60 * 60;
const SECONDS_PER_DAY: i64 = 24 * SECONDS_PER_HOUR;

fn rounded_u32(value: i64, divisor: i64) -> Option<u32> {
    if value <= 0 {
        return None;
    }
    u32::try_from((value + divisor / 2) / divisor).ok()
}

fn policies_from_rows(rows: Vec<TimescalePolicyRow>) -> EffectiveTelemetryPolicies {
    let mut policies = EffectiveTelemetryPolicies::default();

    for row in rows {
        let value = match row.proc_name.as_str() {
            "policy_compression" => rounded_u32(row.interval_seconds, SECONDS_PER_HOUR),
            "policy_retention" => rounded_u32(row.interval_seconds, SECONDS_PER_DAY),
            _ => None,
        };
        let Some(value) = value else {
            continue;
        };

        match (row.hypertable_name.as_str(), row.proc_name.as_str()) {
            ("service_metrics", "policy_retention") => policies.metrics_raw_days = Some(value),
            ("service_metrics_hourly", "policy_retention") => {
                policies.metrics_hourly_days = Some(value)
            }
            ("service_metrics_daily", "policy_retention") => {
                // The API represents this tier in whole years. Do not claim an
                // arbitrary manually configured day count (for example 500
                // days) is an exact year value. Leaving it unset falls back to
                // the configured value, and the next save reconciles the drift.
                if value % 365 == 0 {
                    policies.metrics_daily_years = Some(value / 365);
                }
            }
            ("proxy_logs", "policy_compression") => {
                policies.proxy_logs_compression_hours = Some(value)
            }
            ("otel_spans", "policy_compression") => {
                policies.otel_spans_compression_hours = Some(value)
            }
            ("proxy_logs", "policy_retention") => policies.proxy_logs_retention_days = Some(value),
            ("otel_spans", "policy_retention") => policies.otel_spans_retention_days = Some(value),
            ("otel_log_events", "policy_retention") => {
                policies.otel_logs_retention_days = Some(value)
            }
            ("otel_metrics", "policy_retention") => {
                policies.otel_metrics_retention_days = Some(value)
            }
            _ => {}
        }
    }

    policies
}

fn compression_policy_sql(table: &'static str, after_hours: u32) -> String {
    format!(
        "SELECT remove_compression_policy('{table}', if_exists => TRUE); \
         SELECT add_compression_policy(\
             '{table}', \
             compress_after => make_interval(hours => {after_hours}), \
             if_not_exists => TRUE\
         )"
    )
}

async fn replace_compression_policy<C>(
    db: &C,
    table: &'static str,
    after_hours: u32,
) -> Result<(), ConfigServiceError>
where
    C: ConnectionTrait,
{
    db.execute_unprepared(&compression_policy_sql(table, after_hours))
        .await
        .map_err(|source| ConfigServiceError::CompressionPolicyUpdate {
            table,
            after_hours,
            source,
        })?;
    Ok(())
}

fn retention_policy_sql(table: &'static str, after_days: u32) -> String {
    format!(
        "SELECT remove_retention_policy('{table}', if_exists => TRUE); \
         SELECT add_retention_policy(\
             '{table}', \
             drop_after => make_interval(days => {after_days}), \
             if_not_exists => TRUE\
         )"
    )
}

async fn replace_retention_policy<C>(
    db: &C,
    table: &'static str,
    after_days: u32,
) -> Result<(), ConfigServiceError>
where
    C: ConnectionTrait,
{
    db.execute_unprepared(&retention_policy_sql(table, after_days))
        .await
        .map_err(|source| ConfigServiceError::RetentionPolicyUpdate {
            table,
            after_days,
            source,
        })?;
    Ok(())
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ServerConfig {
    // Required fields
    pub address: String,
    pub database_url: String,

    // Optional fields
    pub tls_address: Option<String>,
    pub console_address: String,

    // Admin listener (optional). When set, admin/management routes bind here
    // while the `console_address` listener only serves public ingest routes
    // (analytics events, error tracking ingest, AI gateway, worker route sync,
    // etc.). When unset, both surfaces share `console_address` for backwards
    // compatibility. See [admin-listener-split] for the route classification.
    pub console_admin_address: Option<String>,
    /// Address of a listener that serves only the console's public routes
    /// (ADR-051): health probes and the receivers third parties call (email
    /// tracking, provider webhooks, ingest). The proxy sends the public
    /// ingress hostname and admin-gate-denied requests here, so they cannot
    /// reach an admin handler or the dashboard whatever their path.
    ///
    /// Bootstrap configuration, like `console_address`: it has to be known
    /// before the listener binds. It is a listener of its own even when
    /// `console_admin_address` is set — see
    /// [`ServerConfig::public_surface_address`], which is what to read.
    pub console_ingress_address: Option<String>,
    /// Comma-separated list of IPs / CIDRs allowed to reach the admin listener.
    /// Empty / unset = no IP allowlist (admin gated only by binding address).
    pub admin_allowed_ips: Vec<String>,
    /// Comma-separated list of HTTP Host headers allowed on the admin listener.
    /// Empty / unset = no Host check.
    pub admin_allowed_hosts: Vec<String>,
    /// When true, honor `X-Forwarded-For` from loopback peers only (for
    /// reverse-proxy deployments). Defaults to false.
    pub admin_trust_forwarded_for: bool,

    // Generated/derived fields
    pub data_dir: PathBuf,
    pub auth_secret: String,
    pub encryption_key: String,

    // Fixed value
    pub api_base_url: String,

    // PostgreSQL connection pool settings (all optional with defaults)
    pub postgres_max_connections: Option<u32>,
    pub postgres_min_connections: Option<u32>,
    pub postgres_connect_timeout_secs: Option<u64>,
    pub postgres_acquire_timeout_secs: Option<u64>,
    pub postgres_idle_timeout_secs: Option<u64>,
    pub postgres_max_lifetime_secs: Option<u64>,

    // ClickHouse analytics backend (optional, opt-in via env vars).
    // When `clickhouse_url` is unset, Temps runs in PG-only mode and the
    // CH fan-out worker is not started. See ADR-012.
    pub clickhouse_url: Option<String>,
    pub clickhouse_database: Option<String>,
    pub clickhouse_user: Option<String>,
    pub clickhouse_password: Option<String>,

    // Required Docker networks that every deployed app container should join
    // before start, in addition to Temps' primary app network. This is useful
    // for self-hosted installs where apps depend on services exposed by a
    // sibling Docker Compose network.
    pub docker_extra_networks: Vec<String>,
}

/// The data directory a server started here uses: `TEMPS_DATA_DIR`, or
/// `~/.temps`. `None` when neither the variable nor the home directory is
/// known.
#[allow(
    clippy::disallowed_methods,
    reason = "bootstrap: the data directory holds the key, which is needed before the database"
)]
pub fn data_dir_from_environment() -> Option<PathBuf> {
    std::env::var("TEMPS_DATA_DIR")
        .ok()
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".temps")))
}

impl ServerConfig {
    /// Create a new configuration with minimal parameters
    #[allow(
        clippy::disallowed_methods,
        reason = "bootstrap: ServerConfig assembly (data dir, listener addresses, admin allow-lists, Postgres/ClickHouse connection settings) runs before the database exists"
    )]
    pub fn new(
        address: String,
        database_url: String,
        tls_address: Option<String>,
        console_address: Option<String>,
    ) -> anyhow::Result<Self> {
        let data_dir = data_dir_from_environment().ok_or_else(|| {
            anyhow::anyhow!(
                "Cannot determine the data directory: TEMPS_DATA_DIR is unset and \
                 the home directory is unknown; set TEMPS_DATA_DIR"
            )
        })?;

        // Create data directory if it doesn't exist
        fs::create_dir_all(&data_dir)?;

        let installation_secrets = resolve_installation_secrets(&data_dir)?;
        let auth_secret = installation_secrets.auth_secret;
        let encryption_key = installation_secrets.encryption_key;

        // Get console address - hold a random available port until it is served
        let console_address = match console_address {
            Some(address) => address,
            None => crate::loopback_reservation::reserve_loopback_address()?,
        };

        // Admin listener (opt-in). When unset, the existing single-listener
        // mode is used and every route binds to `console_address`.
        let console_admin_address = std::env::var("TEMPS_CONSOLE_ADMIN_ADDRESS")
            .ok()
            .filter(|s| !s.is_empty());

        // Public-only listener (ADR-051). Named explicitly only when the
        // proxy is a separate process that must be told where it is; the
        // single-binary server picks a loopback port for itself via
        // `with_default_ingress_listener`.
        let console_ingress_address = std::env::var("TEMPS_CONSOLE_INGRESS_ADDRESS")
            .ok()
            .filter(|s| !s.is_empty());

        let admin_allowed_ips = std::env::var("TEMPS_ADMIN_ALLOWED_IPS")
            .ok()
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        let admin_allowed_hosts = std::env::var("TEMPS_ADMIN_ALLOWED_HOSTS")
            .ok()
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        let admin_trust_forwarded_for = std::env::var("TEMPS_ADMIN_TRUST_FORWARDED_FOR")
            .ok()
            .map(|s| matches!(s.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false);

        Ok(ServerConfig {
            address,
            database_url,
            tls_address,
            console_address,
            console_admin_address,
            console_ingress_address,
            admin_allowed_ips,
            admin_allowed_hosts,
            admin_trust_forwarded_for,
            data_dir,
            auth_secret,
            encryption_key,
            api_base_url: "/api".to_string(),

            // PostgreSQL settings from env or defaults
            postgres_max_connections: std::env::var("TEMPS_POSTGRES_MAX_CONNECTIONS")
                .ok()
                .and_then(|s| s.parse().ok())
                .or(Some(100)),
            postgres_min_connections: std::env::var("TEMPS_POSTGRES_MIN_CONNECTIONS")
                .ok()
                .and_then(|s| s.parse().ok())
                .or(Some(10)),
            postgres_connect_timeout_secs: std::env::var("TEMPS_POSTGRES_CONNECT_TIMEOUT")
                .ok()
                .and_then(|s| s.parse().ok())
                .or(Some(30)),
            postgres_acquire_timeout_secs: std::env::var("TEMPS_POSTGRES_ACQUIRE_TIMEOUT")
                .ok()
                .and_then(|s| s.parse().ok())
                .or(Some(30)),
            postgres_idle_timeout_secs: std::env::var("TEMPS_POSTGRES_IDLE_TIMEOUT")
                .ok()
                .and_then(|s| s.parse().ok())
                .or(Some(600)),
            postgres_max_lifetime_secs: std::env::var("TEMPS_POSTGRES_MAX_LIFETIME")
                .ok()
                .and_then(|s| s.parse().ok())
                .or(Some(1800)),

            // ClickHouse analytics backend. All four keys must be present
            // for CH to be considered enabled — partial config is treated
            // as off so a half-configured operator never silently loses
            // analytics.
            clickhouse_url: std::env::var("TEMPS_CLICKHOUSE_URL")
                .ok()
                .filter(|s| !s.is_empty()),
            // The database name defaults to "temps" so ALL ClickHouse-backed
            // telemetry (analytics events/sessions, OTel traces, resource
            // metrics, proxy/request logs) lives in one consistent database.
            // Operators only need to set URL/USER/PASSWORD; the name is
            // overridable via TEMPS_CLICKHOUSE_DATABASE if they prefer another.
            // Only default it when ClickHouse is actually being configured
            // (URL present) — otherwise leave None so `is_clickhouse_enabled()`
            // stays false for an unconfigured server.
            clickhouse_database: std::env::var("TEMPS_CLICKHOUSE_DATABASE")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    std::env::var("TEMPS_CLICKHOUSE_URL")
                        .ok()
                        .filter(|s| !s.is_empty())
                        .map(|_| "temps".to_string())
                }),
            clickhouse_user: std::env::var("TEMPS_CLICKHOUSE_USER")
                .ok()
                .filter(|s| !s.is_empty()),
            clickhouse_password: std::env::var("TEMPS_CLICKHOUSE_PASSWORD")
                .ok()
                .filter(|s| !s.is_empty()),

            docker_extra_networks: parse_csv_env("TEMPS_DOCKER_EXTRA_NETWORKS"),
        })
    }

    /// Returns true when all four ClickHouse env vars are populated and
    /// the analytics fan-out path can be enabled. Partial config returns
    /// false (fail closed).
    pub fn is_clickhouse_enabled(&self) -> bool {
        self.clickhouse_url.is_some()
            && self.clickhouse_database.is_some()
            && self.clickhouse_user.is_some()
            && self.clickhouse_password.is_some()
    }

    /// Reserve a loopback address for the public-only listener when the
    /// operator named none.
    ///
    /// For the single-binary server, where the in-process proxy is handed the
    /// address directly. A split console must not call this: a sibling
    /// `temps proxy` cannot discover a random port, so there the listener is
    /// only bound when `--console-ingress-address` names one.
    pub fn with_default_ingress_listener(mut self) -> std::io::Result<Self> {
        if self.public_surface_address().is_none() {
            self.console_ingress_address =
                Some(crate::loopback_reservation::reserve_loopback_address()?);
        }
        Ok(self)
    }

    /// The address of the listener that serves only the console's public
    /// routes, when one exists (ADR-051). The console binds it, and the proxy
    /// sends it every request that may reach nothing else.
    ///
    /// It is a listener of its own in every topology. In dual-listener mode
    /// `console_address` looks like a candidate, since no admin route is
    /// mounted there, but it also serves the MCP endpoint, whose operations
    /// accept a session cookie or an API key. Reusing it would let a client
    /// the admin gate denied run MCP operations with valid credentials, which
    /// is exactly what the gate exists to prevent.
    pub fn public_surface_address(&self) -> Option<&str> {
        self.console_ingress_address
            .as_deref()
            .filter(|address| !address.is_empty())
    }

    // Helper methods
    pub fn get_data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    // PostgreSQL connection pool getters with defaults
    pub fn get_postgres_max_connections(&self) -> u32 {
        self.postgres_max_connections.unwrap_or(100)
    }

    pub fn get_postgres_min_connections(&self) -> u32 {
        self.postgres_min_connections.unwrap_or(10)
    }

    pub fn get_postgres_connect_timeout_secs(&self) -> u64 {
        self.postgres_connect_timeout_secs.unwrap_or(30)
    }

    pub fn get_postgres_acquire_timeout_secs(&self) -> u64 {
        self.postgres_acquire_timeout_secs.unwrap_or(30)
    }

    pub fn get_postgres_idle_timeout_secs(&self) -> u64 {
        self.postgres_idle_timeout_secs.unwrap_or(600)
    }

    pub fn get_postgres_max_lifetime_secs(&self) -> u64 {
        self.postgres_max_lifetime_secs.unwrap_or(1800)
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "bootstrap: part of ServerConfig assembly (TEMPS_DOCKER_EXTRA_NETWORKS), read before the database exists"
)]
fn parse_csv_env(key: &str) -> Vec<String> {
    std::env::var(key)
        .ok()
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

// Default domain for local development (resolves to 127.0.0.1)
pub const DEFAULT_LOCAL_DOMAIN: &str = "localho.st";

/// Service that provides centralized access to configuration paths and settings
/// Handles path resolution, persistent settings, and ensures consistency across the application
/// How long a cached `AppSettings` snapshot is served before `get_settings`
/// re-reads from the database. Short enough that an out-of-process writer (e.g.
/// the console process in the ADR-017 split topology, which updates settings
/// while the proxy reads them) is picked up promptly; long enough that the
/// proxy's per-request hot path (`request_filter`) never hammers Postgres.
const SETTINGS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallationMode {
    Local,
    Stateless,
}

impl InstallationMode {
    pub const fn is_stateless(self) -> bool {
        matches!(self, Self::Stateless)
    }
}

/// Read the installation mode persisted in PostgreSQL.
///
/// A missing table or singleton row means the installation has not been bound
/// to stateless mode. `TEMPS_STATELESS` is deliberately not consulted here:
/// it is only a bootstrap request and must not change runtime behavior.
pub async fn installation_mode(db: &DbConnection) -> Result<InstallationMode, ConfigServiceError> {
    let table = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT to_regclass('stateless_control_plane') IS NOT NULL AS present".to_string(),
        ))
        .await
        .map_err(|source| ConfigServiceError::InstallationModeDatabase {
            operation: "checking the installation identity table",
            source,
        })?
        .ok_or_else(|| ConfigServiceError::InvalidConfiguration {
            details: "database returned no result while checking installation mode".to_string(),
        })?;
    if !table.try_get::<bool>("", "present").map_err(|source| {
        ConfigServiceError::InstallationModeDatabase {
            operation: "reading the installation identity table status",
            source,
        }
    })? {
        return Ok(InstallationMode::Local);
    }

    let identity = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM stateless_control_plane WHERE id = 1) AS present"
                .to_string(),
        ))
        .await
        .map_err(|source| ConfigServiceError::InstallationModeDatabase {
            operation: "reading the persisted installation identity",
            source,
        })?
        .ok_or_else(|| ConfigServiceError::InvalidConfiguration {
            details: "database returned no result while reading installation identity".to_string(),
        })?;
    let present = identity.try_get::<bool>("", "present").map_err(|source| {
        ConfigServiceError::InstallationModeDatabase {
            operation: "decoding the persisted installation identity",
            source,
        }
    })?;
    Ok(if present {
        InstallationMode::Stateless
    } else {
        InstallationMode::Local
    })
}

/// Read the stored `clickhouse.compression` setting straight from the
/// `settings` row, for one-shot CLI commands that talk to ClickHouse but have
/// no [`ConfigService`] (the backfills). A missing row, an undecodable row or
/// a failed read all yield the default (LZ4), with a warning for the last.
pub async fn stored_clickhouse_compression(db: &DbConnection) -> ClickHouseCompression {
    match settings::Entity::find_by_id(1).one(db).await {
        Ok(record) => record
            .map(|r| AppSettings::from_json(r.data).clickhouse.compression)
            .unwrap_or_default(),
        Err(error) => {
            warn!(
                %error,
                default = %ClickHouseCompression::default(),
                "Could not read the stored ClickHouse compression setting; using the default"
            );
            ClickHouseCompression::default()
        }
    }
}

/// Return the stable instance identifier for a stateless installation.
pub async fn stateless_instance_id(
    db: &DbConnection,
) -> Result<Option<String>, ConfigServiceError> {
    if !installation_mode(db).await?.is_stateless() {
        return Ok(None);
    }
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT instance_id FROM stateless_control_plane WHERE id = 1".to_string(),
        ))
        .await
        .map_err(|source| ConfigServiceError::InstallationModeDatabase {
            operation: "reading the persisted stateless instance ID",
            source,
        })?
        .ok_or_else(|| ConfigServiceError::InvalidConfiguration {
            details: "stateless installation identity disappeared while it was being read"
                .to_string(),
        })?;
    row.try_get::<String>("", "instance_id")
        .map(Some)
        .map_err(|source| ConfigServiceError::InstallationModeDatabase {
            operation: "decoding the persisted stateless instance ID",
            source,
        })
}

/// Return the anonymous telemetry ID of a stateless installation, or `None`
/// for a local installation (which keeps its ID in the data directory).
///
/// The ID is a random `inst_<32 hex>` value generated by the
/// `stateless_control_plane.telemetry_anonymous_id` column default and shared
/// by every replica. It is deliberately NOT derived from the operator-chosen
/// instance ID, which anyone could hash to predict it.
pub async fn stateless_telemetry_anonymous_id(
    db: &DbConnection,
) -> Result<Option<String>, ConfigServiceError> {
    if !installation_mode(db).await?.is_stateless() {
        return Ok(None);
    }
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT telemetry_anonymous_id FROM stateless_control_plane WHERE id = 1".to_string(),
        ))
        .await
        .map_err(|source| ConfigServiceError::InstallationModeDatabase {
            operation: "reading the stateless telemetry anonymous ID",
            source,
        })?
        .ok_or_else(|| ConfigServiceError::InvalidConfiguration {
            details:
                "stateless installation identity disappeared while its telemetry ID was being read"
                    .to_string(),
        })?;
    let id = row
        .try_get::<String>("", "telemetry_anonymous_id")
        .map_err(|source| ConfigServiceError::InstallationModeDatabase {
            operation: "decoding the stateless telemetry anonymous ID",
            source,
        })?;
    if id.trim().is_empty() {
        return Err(ConfigServiceError::InvalidConfiguration {
            details: "stateless_control_plane.telemetry_anonymous_id is empty".to_string(),
        });
    }
    Ok(Some(id))
}

#[derive(Default)]
struct SettingsCacheState {
    /// Monotonic generation protecting publication from stale in-flight
    /// database reads. The snapshot ([`ConfigService::settings_snapshot`]) and
    /// the global TLS publication are only changed while this lock is held for
    /// writing, so invalidation cannot split the generation check from its
    /// side effects.
    generation: u64,
}

/// A cached settings row and when it was read.
struct CachedSettings {
    settings: Arc<AppSettings>,
    fetched_at: std::time::Instant,
}

/// What the analytics retention sweep needs from the settings row; see
/// [`ConfigService::get_retention_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub analytics: AnalyticsRetentionSettings,
    /// `observability_retention.proxy_logs_days`, the instance-wide window the
    /// stored-IP floor is derived from.
    pub proxy_logs_days: u32,
}

pub struct ConfigService {
    config: Arc<ServerConfig>,
    db: Arc<DbConnection>,
    /// In-memory cache of the singleton settings row so `get_settings` does not
    /// do a DB round-trip on every call. The proxy reads settings per request
    /// (security headers, preview gateway, on-demand TLS), so an uncached read
    /// would amplify any request flood into a Postgres QPS flood. Invalidated
    /// write-through by `update_settings`; otherwise refreshed after
    /// `SETTINGS_CACHE_TTL`.
    settings_cache: tokio::sync::RwLock<SettingsCacheState>,
    /// The cached settings, read without a lock: the proxy reads settings
    /// several times per request on every data-plane thread, and a lock (even
    /// a read lock) plus a deep copy per read showed up in its profile. Only
    /// replaced or cleared while `settings_cache` is held for writing.
    settings_snapshot: arc_swap::ArcSwapOption<CachedSettings>,
    /// Held by the one caller reloading the snapshot. While it is held,
    /// callers serve the expired snapshot, or, when there is none, wait for
    /// the reload instead of each querying the database.
    settings_refresh: tokio::sync::Mutex<()>,
    /// Reloads through `settings()` that failed. A caller that waited behind
    /// a failed reload returns at once rather than querying again, so during
    /// a database outage waiting requests fail together, not one timeout
    /// after another.
    settings_reload_failures: std::sync::atomic::AtomicU64,
    expose_platform_identity: std::sync::atomic::AtomicBool,
    /// Background task that LISTENs on the Postgres `settings_change` channel and
    /// invalidates `settings_cache` the instant another process writes settings.
    /// The 5s `SETTINGS_CACHE_TTL` remains as a safety net for any missed NOTIFY.
    /// Stored so it can be aborted on `Drop`. Only the plugin singleton spawns
    /// this (via [`ConfigService::start_settings_listener`]); throwaway
    /// `ConfigService::new()` instances never start it.
    listener_handle: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The build limits of the newest settings snapshot that reached the
    /// cache, `None` until settings have been read once. Fed from the same
    /// two places that publish the other process-wide settings, so a save in
    /// this process and a `settings_change` NOTIFY from another one both
    /// reach subscribers. Subscribers are woken only when the value actually
    /// changes. See [`ConfigService::subscribe_build_limits`].
    build_limits: tokio::sync::watch::Sender<Option<BuildLimitsSettings>>,
    /// The managed service healthcheck defaults of the newest settings
    /// snapshot that reached the cache, fed like `build_limits`. See
    /// [`ConfigService::subscribe_managed_service_healthchecks`].
    managed_service_healthchecks:
        tokio::sync::watch::Sender<Option<crate::ManagedServiceHealthcheckSettings>>,
    /// The screenshot settings of the newest settings snapshot that reached
    /// the cache, fed like `build_limits`. See
    /// [`ConfigService::subscribe_screenshots`].
    screenshots: tokio::sync::watch::Sender<Option<crate::ScreenshotSettings>>,
    /// The ClickHouse wire-compression mode this process builds its clients
    /// with. Resolved once at startup from the stored
    /// `clickhouse.compression` setting (see
    /// [`ConfigService::stored_clickhouse_compression`]) and fixed for the
    /// life of the process: clients are cloned throughout the server and carry
    /// their codec, so a changed setting is applied by the next restart. The
    /// Settings API reports this next to the stored value.
    ///
    /// Defaults to [`ClickHouseCompression::Lz4`] for throwaway
    /// `ConfigService::new()` instances that never build ClickHouse clients.
    clickhouse_compression: ClickHouseCompression,
}

/// Publish the settings that sync call sites read from process-wide caches
/// (TLS verification and the outbound SSRF trust list), so they never await
/// a DB lookup. Always called under the settings-cache generation guard, which
/// orders the reads of one service; `private_server_changes`, taken before the
/// read, orders the private server setting across the services of a process.
fn publish_process_wide_settings(settings: &AppSettings, private_server_changes: u64) {
    let proxy_ranges = match temps_core::trusted_proxies::TrustedProxyRanges::parse(
        &settings.trusted_proxy_cidrs,
    ) {
        Ok(ranges) => ranges,
        Err(error) => {
            warn!(%error, "Invalid stored trusted proxy ranges; forwarded headers from those peers are ignored");
            temps_core::trusted_proxies::TrustedProxyRanges::default()
        }
    };
    temps_core::trusted_proxies::set_trusted_proxy_ranges(proxy_ranges);
    temps_core::tls::set_insecure_tls(settings.insecure_tls);
    // Auth cookies take `Secure` from this trusted value rather than from
    // client-supplied headers (see `temps_core::secure_cookie_for_request`).
    temps_core::set_declared_console_scheme(temps_core::DeclaredConsoleScheme::from_external_url(
        settings.external_url.as_deref(),
    ));
    temps_core::url_validation::set_trusted_private_networks(trusted_networks_from_settings(
        settings,
    ));
    settings
        .private_server
        .publish_read_since(private_server_changes);
}

/// Entries are validated on save; one that fails here was written around the
/// API (a hand-edited row). Skip it rather than trusting it, and say so.
fn trusted_networks_from_settings(
    settings: &AppSettings,
) -> Vec<temps_core::url_validation::IpNet> {
    let mut networks = Vec::with_capacity(settings.trusted_private_networks.len());
    for entry in &settings.trusted_private_networks {
        match temps_core::url_validation::parse_trusted_private_network(entry) {
            Ok(network) => networks.push(network),
            Err(error) => {
                warn!(%error, "Ignoring invalid trusted private network from AppSettings")
            }
        }
    }
    networks
}

impl ConfigService {
    pub fn new(config: Arc<ServerConfig>, db: Arc<DbConnection>) -> Self {
        Self {
            config,
            db,
            settings_cache: tokio::sync::RwLock::new(SettingsCacheState::default()),
            settings_snapshot: arc_swap::ArcSwapOption::empty(),
            settings_refresh: tokio::sync::Mutex::new(()),
            settings_reload_failures: std::sync::atomic::AtomicU64::new(0),
            expose_platform_identity: std::sync::atomic::AtomicBool::new(false),
            listener_handle: std::sync::Mutex::new(None),
            build_limits: tokio::sync::watch::channel(None).0,
            managed_service_healthchecks: tokio::sync::watch::channel(None).0,
            screenshots: tokio::sync::watch::channel(None).0,
            clickhouse_compression: ClickHouseCompression::default(),
        }
    }

    /// Follow the build limits (`AppSettings.build_limits`).
    ///
    /// The receiver holds the latest value (`None` until settings have been
    /// read once) and is notified only when the limits change, whichever
    /// process saved them. The deployer uses this to apply new limits to the
    /// running build gate instead of waiting for a restart.
    pub fn subscribe_build_limits(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<BuildLimitsSettings>> {
        self.build_limits.subscribe()
    }

    /// Follow the managed service healthcheck defaults
    /// (`AppSettings.managed_service_healthchecks`).
    ///
    /// Like [`Self::subscribe_build_limits`]: the receiver holds the latest
    /// value (`None` until settings have been read once) and is notified
    /// only when the defaults change, whichever process saved them. The
    /// providers plugin uses this to give containers this process creates
    /// a default another process saved.
    pub fn subscribe_managed_service_healthchecks(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<crate::ManagedServiceHealthcheckSettings>> {
        self.managed_service_healthchecks.subscribe()
    }

    /// Follow the screenshot settings (`AppSettings.screenshots`).
    ///
    /// Like [`Self::subscribe_build_limits`]: the receiver holds the latest
    /// value (`None` until settings have been read once) and is notified
    /// only when the settings change, whichever process saved them. The
    /// screenshot service uses this to prepare its provider (download
    /// Chromium) as soon as screenshots are switched on, not on the first
    /// capture.
    pub fn subscribe_screenshots(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<crate::ScreenshotSettings>> {
        self.screenshots.subscribe()
    }

    /// Hand the settings that have subscribers, from a snapshot that is
    /// becoming the cached one, to them. Called under the settings-cache
    /// generation guard, like [`publish_process_wide_settings`], so a stale
    /// read cannot publish.
    fn publish_subscribed_settings(&self, settings: &AppSettings) {
        self.publish_build_limits(settings);
        self.screenshots.send_if_modified(|current| {
            if current.as_ref() == Some(&settings.screenshots) {
                return false;
            }
            *current = Some(settings.screenshots.clone());
            true
        });
        let healthchecks = settings.managed_service_healthchecks;
        self.managed_service_healthchecks
            .send_if_modified(|current| {
                if *current == Some(healthchecks) {
                    return false;
                }
                *current = Some(healthchecks);
                true
            });
    }

    fn publish_build_limits(&self, settings: &AppSettings) {
        let published = self.build_limits.send_if_modified(|current| {
            if current.as_ref() == Some(&settings.build_limits) {
                return false;
            }
            *current = Some(settings.build_limits.clone());
            true
        });
        if published {
            debug!(
                max_concurrent = settings.build_limits.max_concurrent,
                cpu_limit_cores = settings.build_limits.cpu_limit_cores,
                memory_limit_mb = settings.build_limits.memory_limit_mb,
                "Published changed build limits to subscribers"
            );
        }
    }

    /// Fix the ClickHouse compression mode this process builds clients with.
    /// Called once by the composition root, with the value read from
    /// [`ConfigService::stored_clickhouse_compression`].
    pub fn with_clickhouse_compression(mut self, mode: ClickHouseCompression) -> Self {
        self.clickhouse_compression = mode;
        self
    }

    /// The ClickHouse compression mode this process's clients were built with
    /// (not necessarily the stored setting: a change applies on restart).
    pub fn clickhouse_compression(&self) -> ClickHouseCompression {
        self.clickhouse_compression
    }

    /// Read the stored `clickhouse.compression` setting.
    ///
    /// A failed read falls back to the default (LZ4) with a warning rather
    /// than failing startup: every other component that needs the database is
    /// about to fail loudly on its own, and LZ4 is what the clients did before
    /// the mode was configurable.
    pub async fn stored_clickhouse_compression(&self) -> ClickHouseCompression {
        match self.get_settings().await {
            Ok(settings) => settings.clickhouse.compression,
            Err(error) => {
                warn!(
                    %error,
                    default = %ClickHouseCompression::default(),
                    "Could not read the stored ClickHouse compression setting; using the default"
                );
                ClickHouseCompression::default()
            }
        }
    }

    /// Return the durable installation mode recorded in PostgreSQL.
    pub async fn installation_mode(&self) -> Result<InstallationMode, ConfigServiceError> {
        installation_mode(self.db.as_ref()).await
    }

    pub async fn is_stateless_installation(&self) -> Result<bool, ConfigServiceError> {
        Ok(self.installation_mode().await?.is_stateless())
    }

    pub async fn stateless_instance_id(&self) -> Result<Option<String>, ConfigServiceError> {
        stateless_instance_id(self.db.as_ref()).await
    }

    /// Get the base data directory path
    pub fn data_dir(&self) -> PathBuf {
        PathBuf::from(self.config.get_data_dir())
    }

    /// Whether the ClickHouse backend is usable at runtime — i.e. all four
    /// `TEMPS_CLICKHOUSE_*` env vars are populated (see
    /// [`ServerConfig::is_clickhouse_enabled`]). The metrics/analytics/OTel
    /// stores fall back to TimescaleDB when this is `false`, regardless of the
    /// `monitoring.store` DB toggle. Callers use this to report the *effective*
    /// storage backend rather than the configured-but-maybe-inactive one.
    pub fn is_clickhouse_enabled(&self) -> bool {
        self.config.is_clickhouse_enabled()
    }

    /// Parse the port from the main proxy listener address (`host:port`).
    ///
    /// Internal container traffic (OTLP metrics, agent callbacks) goes through
    /// the Pingora proxy on this port — the proxy routes `/api/*` to the
    /// console/API listener via a path rule. This is the conventional single
    /// public port operators expose. Falls back to 8080 if unparsable.
    pub fn proxy_port(&self) -> u16 {
        self.config
            .address
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(8080)
    }

    /// Resolve the internal URL service containers use to reach the Temps API
    /// from inside the Docker network. Reads the `internal_url` setting from
    /// the DB, falling back to `TEMPS_INTERNAL_API_URL` then
    /// `http://host.docker.internal:{proxy_port}`. No trailing slash.
    pub async fn resolve_internal_url(&self) -> String {
        let port = self.proxy_port();
        match self.get_settings().await {
            Ok(settings) => settings.resolve_internal_url(port),
            Err(_) => AppSettings::default().resolve_internal_url(port),
        }
    }

    /// Get the static files directory path (always under data_dir/static)
    pub fn static_dir(&self) -> PathBuf {
        self.data_dir().join(STATIC_DIR_NAME)
    }

    /// Get the pipeline logs directory path (always under data_dir/logs)
    pub fn pipeline_logs_path(&self) -> PathBuf {
        self.data_dir().join(PIPELINE_LOGS_DIR_NAME)
    }

    /// Get the log data directory path (always under data_dir/logs)
    pub fn log_data_dir(&self) -> PathBuf {
        self.data_dir().join("logs")
    }

    /// Get the SQLite database file path (if using SQLite)
    pub fn sqlite_db_path(&self) -> Option<PathBuf> {
        if self.config.database_url.starts_with("sqlite:") {
            Some(self.data_dir().join(SQLITE_DB_NAME))
        } else {
            None
        }
    }
    pub fn get_database_url(&self) -> String {
        self.config.database_url.clone()
    }
    pub fn get_server_config(&self) -> Arc<ServerConfig> {
        self.config.clone()
    }
    /// Get the database backend type from the configured database URL
    pub fn get_database_backend(&self) -> DatabaseBackend {
        let database_url = &self.config.database_url;

        if database_url.starts_with("sqlite://") || database_url.starts_with("sqlite:") {
            DatabaseBackend::Sqlite
        } else if database_url.starts_with("postgres://")
            || database_url.starts_with("postgresql://")
        {
            DatabaseBackend::Postgres
        } else if database_url.starts_with("mysql://") || database_url.starts_with("mariadb://") {
            DatabaseBackend::MySql
        } else {
            // Default to SQLite for unknown URLs
            tracing::warn!(
                "Unknown database URL scheme, defaulting to SQLite: {}",
                database_url
            );
            DatabaseBackend::Sqlite
        }
    }

    /// Check if using SQLite database
    pub fn is_sqlite(&self) -> bool {
        matches!(self.get_database_backend(), DatabaseBackend::Sqlite)
    }

    /// Check if using PostgreSQL database
    pub fn is_postgres(&self) -> bool {
        matches!(self.get_database_backend(), DatabaseBackend::Postgres)
    }

    /// Read the active TimescaleDB retention/compression durations in one
    /// metadata query. This view contains one row per background policy, so
    /// the query does not scan telemetry data or hypertable chunks.
    pub async fn get_effective_telemetry_policies(
        &self,
    ) -> Result<EffectiveTelemetryPolicies, ConfigServiceError> {
        if !self.is_postgres() {
            return Ok(EffectiveTelemetryPolicies::default());
        }

        let rows = TimescalePolicyRow::find_by_statement(Statement::from_string(
            DatabaseBackend::Postgres,
            r#"
SELECT
    hypertable_name,
    proc_name,
    EXTRACT(
        EPOCH FROM (
            CASE proc_name
                WHEN 'policy_compression' THEN config ->> 'compress_after'
                WHEN 'policy_retention' THEN config ->> 'drop_after'
            END
        )::interval
    )::BIGINT AS interval_seconds
FROM timescaledb_information.jobs
WHERE proc_name IN ('policy_compression', 'policy_retention')
  AND hypertable_schema = current_schema()
  AND hypertable_name IN (
      'service_metrics',
      'service_metrics_hourly',
      'service_metrics_daily',
      'proxy_logs',
      'otel_spans',
      'otel_log_events',
      'otel_metrics'
  )
"#
            .to_owned(),
        ))
        .all(self.db.as_ref())
        .await?;

        Ok(policies_from_rows(rows))
    }

    /// Count exactly the services the MetricsScraper will include in its next
    /// cycle. This is a COUNT over the control-plane service table, not a scan
    /// of metric samples.
    pub async fn count_monitored_services(&self) -> Result<u64, ConfigServiceError> {
        external_services::Entity::find()
            .filter(external_services::Column::MetricsEnabled.eq(true))
            .filter(external_services::Column::Status.eq("running"))
            .count(self.db.as_ref())
            .await
            .map_err(ConfigServiceError::from)
    }

    /// Read the cluster-wide overlay pool and whether any node already owns a
    /// subnet. This is deliberately read-only: changes must go through the
    /// allocator's exclusive-lock and no-existing-allocation guard.
    pub async fn get_cluster_network_state(
        &self,
    ) -> Result<ClusterNetworkState, ConfigServiceError> {
        let config = network_config::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| ConfigServiceError::InvalidConfiguration {
                details: "network_config singleton row is missing".to_string(),
            })?;
        let subnet_prefix_len = u8::try_from(config.subnet_prefix_len).map_err(|_| {
            ConfigServiceError::InvalidConfiguration {
                details: format!(
                    "network_config subnet prefix {} is outside the supported u8 range",
                    config.subnet_prefix_len
                ),
            }
        })?;
        let worker_allocations = nodes::Entity::find()
            .filter(nodes::Column::ComputeCidr.is_not_null())
            .count(self.db.as_ref())
            .await?;

        Ok(ClusterNetworkState {
            compute_pool_cidr: config.compute_pool_cidr,
            subnet_prefix_len,
            allocation_count: worker_allocations
                + u64::from(config.control_plane_compute_cidr.is_some()),
        })
    }

    /// Check if using MySQL/MariaDB database
    pub fn is_mysql(&self) -> bool {
        matches!(self.get_database_backend(), DatabaseBackend::MySql)
    }

    /// Ensure all required directories exist
    pub async fn ensure_directories(&self) -> Result<(), ConfigServiceError> {
        // Create data directory
        tokio::fs::create_dir_all(self.data_dir()).await?;

        // Create static directory
        tokio::fs::create_dir_all(self.static_dir()).await?;

        // Create pipeline logs directory
        tokio::fs::create_dir_all(self.pipeline_logs_path()).await?;

        Ok(())
    }

    /// Get a specific subdirectory under data_dir
    pub fn get_data_subdir(&self, subdir: &str) -> PathBuf {
        self.data_dir().join(subdir)
    }

    /// Check if a path exists
    pub async fn path_exists(&self, path: &PathBuf) -> bool {
        tokio::fs::metadata(path).await.is_ok()
    }

    /// Get or create the encryption key
    /// Loads from data_dir/encryption_key if exists, otherwise generates and saves a new one
    pub async fn get_or_create_encryption_key(&self) -> Result<String, ConfigServiceError> {
        Ok(resolve_installation_secrets(&self.data_dir())?.encryption_key)
    }

    /// Get or create the auth secret
    /// Loads from data_dir/auth_secret if exists, otherwise generates and saves a new one
    pub async fn get_or_create_auth_secret(&self) -> Result<String, ConfigServiceError> {
        Ok(resolve_installation_secrets(&self.data_dir())?.auth_secret)
    }
    pub async fn get_external_url(&self) -> Result<Option<String>, ConfigServiceError> {
        let settings = self.get_settings().await?;
        Ok(settings.external_url)
    }

    /// Get the external URL with a default fallback to http://localho.st
    /// This ensures there's always a valid URL even when not configured
    pub async fn get_external_url_or_default(&self) -> Result<String, ConfigServiceError> {
        let settings = self.get_settings().await?;
        Ok(settings
            .external_url
            .unwrap_or_else(|| "http://localho.st".to_string()))
    }

    /// The address deployed containers are given to call Temps
    /// (`TEMPS_API_URL`), with whether it can work from inside a container
    /// at all.
    pub async fn workload_api_address(
        &self,
    ) -> Result<temps_core::workload_api_address::WorkloadApiAddress, ConfigServiceError> {
        let settings = self.get_settings().await?;
        let (base, configured) =
            self.container_reachable_base(&settings, settings.external_url.as_deref());
        Ok(temps_core::workload_api_address::WorkloadApiAddress::from_base_url(&base, configured))
    }

    /// Base URL a deployed container calls Temps on: `TEMPS_API_URL` (with
    /// `/api`). No trailing slash.
    ///
    /// The external URL when containers can reach it. When it is unset, or
    /// names the machine itself (`localhost`, a `localho.st` name), it would
    /// point a container at itself, so the internal URL is used instead
    /// ([`Self::resolve_internal_url`]: the `internal_url` setting, else
    /// `host.docker.internal` on the proxy port).
    pub async fn workload_api_base_url(&self) -> Result<String, ConfigServiceError> {
        let settings = self.get_settings().await?;
        Ok(self
            .container_reachable_base(&settings, settings.external_url.as_deref())
            .0)
    }

    /// Base URL a deployed container's own server code reports to: its
    /// telemetry endpoint (`OTEL_EXPORTER_OTLP_ENDPOINT`) and its
    /// error-reporting DSN (`SENTRY_DSN`). The public ingress URL when it is
    /// set, else the external URL, else the internal URL when that is unset or
    /// names the machine itself. The external URL may be a private address for
    /// operators, which containers cannot connect to; a public ingress is
    /// there to be reported to. Browser bundles keep the public ingress URL
    /// ([`Self::get_public_ingress_url`]): a browser runs outside the
    /// container.
    pub async fn workload_reporting_base_url(&self) -> Result<String, ConfigServiceError> {
        let settings = self.get_settings().await?;
        let configured = settings.configured_public_ingress_url();
        Ok(self
            .container_reachable_base(&settings, configured.as_deref())
            .0)
    }

    /// `configured_url` when a container can reach it, else the internal URL.
    /// Also says whether the returned URL was set by an operator (the
    /// internal URL always counts as set: it has a working default).
    fn container_reachable_base(
        &self,
        settings: &AppSettings,
        configured_url: Option<&str>,
    ) -> (String, bool) {
        use temps_core::workload_api_address::{WorkloadApiAddress, WorkloadApiAddressProblem};

        let configured_url = configured_url
            .map(|url| url.trim().trim_end_matches('/'))
            .filter(|url| !url.is_empty());
        let base = configured_url.unwrap_or("http://localho.st");
        let address = WorkloadApiAddress::from_base_url(base, configured_url.is_some());
        match address.problem {
            Some(WorkloadApiAddressProblem::NotConfigured)
            | Some(WorkloadApiAddressProblem::PointsAtItself) => {
                (settings.resolve_internal_url(self.proxy_port()), true)
            }
            Some(WorkloadApiAddressProblem::Invalid) | None => {
                (base.to_string(), configured_url.is_some())
            }
        }
    }

    /// Base URL handed to third parties that call back into Temps (ADR-051):
    /// `public_ingress_url` when set, `external_url` otherwise, the local
    /// default when neither is. No trailing slash.
    ///
    /// Use this, not [`Self::get_external_url_or_default`], for any URL a
    /// machine or person who is not an operator will request: tracking pixels
    /// and click redirects, provider webhooks, a browser-SDK DSN. Links an
    /// operator opens in the console keep using the external URL.
    pub async fn get_public_ingress_url(&self) -> Result<String, ConfigServiceError> {
        Ok(self.get_settings().await?.effective_public_ingress_url())
    }

    /// Name the kind of stored domain record that covers `host`, or `None`
    /// when no record does.
    ///
    /// A record covers `host` when it names it exactly or is a single-label
    /// wildcard over it (`*.example.com` covers `app.example.com`, matching
    /// how the proxy resolves wildcards).
    ///
    /// This sees records the route table does not serve yet — a custom domain
    /// on an environment that was never deployed — but it is not the whole
    /// answer: names generated from an environment's subdomain are not stored
    /// as domain rows at all. Callers that must know whether a hostname is in
    /// use combine it with the route table's own check
    /// (`RouteTableRefresher::application_serving_host`).
    pub async fn hostname_claimed_by(
        &self,
        host: &str,
    ) -> Result<Option<&'static str>, ConfigServiceError> {
        Self::hostname_claimed_by_on(self.db.as_ref(), host).await
    }

    /// [`Self::hostname_claimed_by`] on a caller-supplied connection, so a
    /// caller holding a transaction (and the hostname-claim lock in it) runs
    /// the check on that same connection instead of taking a second one from
    /// the pool while the first is held.
    pub async fn hostname_claimed_by_on<C: ConnectionTrait>(
        conn: &C,
        host: &str,
    ) -> Result<Option<&'static str>, ConfigServiceError> {
        use temps_entities::{
            custom_routes, environment_domains, project_custom_domains, status_page_domains,
        };

        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return Ok(None);
        }
        let mut candidates = vec![host.clone()];
        if let Some((label, parent)) = host.split_once('.') {
            if !label.is_empty() && !parent.is_empty() {
                candidates.push(format!("*.{parent}"));
            }
        }

        if project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.is_in(candidates.clone()))
            .one(conn)
            .await?
            .is_some()
        {
            return Ok(Some("a project custom domain"));
        }
        if environment_domains::Entity::find()
            .filter(environment_domains::Column::Domain.is_in(candidates.clone()))
            .one(conn)
            .await?
            .is_some()
        {
            return Ok(Some("an environment domain"));
        }
        if custom_routes::Entity::find()
            .filter(custom_routes::Column::Domain.is_in(candidates))
            .one(conn)
            .await?
            .is_some()
        {
            return Ok(Some("a custom route"));
        }
        // A hostname attached to a status page (#1412). Tombstones (removed
        // hostnames) do not count: any application may claim those.
        if status_page_domains::attached_hostname_conflict(conn, &host).await? {
            return Ok(Some("a status page custom domain"));
        }
        Ok(None)
    }

    /// Derive the URL scheme from `external_url` — returns "http" or "https".
    /// Defaults to "https" when no external_url is configured (production
    /// assumption) and to the actual scheme otherwise, so HTTP-only sslip.io
    /// installs emit `http://` links instead of dead `https://` ones.
    pub async fn get_url_scheme(&self) -> Result<String, ConfigServiceError> {
        let settings = self.get_settings().await?;
        Ok(Self::url_scheme_of(settings.external_url.as_deref()).to_string())
    }

    /// The rule of [`Self::get_url_scheme`] over a console URL already read:
    /// "http" only when one is set and starts with `http://`, "https"
    /// otherwise, a missing one included. The proxy's redirect default and
    /// the reachability check of a certificate both follow it, so they
    /// cannot disagree about which installs send their apps on to HTTPS.
    pub fn url_scheme_of(external_url: Option<&str>) -> &'static str {
        match external_url {
            Some(url) if url.starts_with("http://") => "http",
            _ => "https",
        }
    }

    /// Why CDN `provider` (`"cloudflare"` or `"bunny"`) cannot be turned on as
    /// the delivery default for new projects, or `None` when it is usable.
    ///
    /// Mirrors what project creation needs to attach a delivery profile, so a
    /// default the settings page accepts is one project creation can honour.
    pub async fn delivery_default_unavailable_reason(
        &self,
        provider: &str,
    ) -> Result<Option<String>, ConfigServiceError> {
        use temps_entities::{delivery_profiles, dns_providers};

        let label = match provider {
            "cloudflare" => "Cloudflare",
            "bunny" => "Bunny",
            other => {
                return Ok(Some(format!(
                    "Unknown delivery provider '{other}'; choose cloudflare or bunny"
                )))
            }
        };
        if provider == "cloudflare" {
            let active_dns_provider = dns_providers::Entity::find()
                .filter(dns_providers::Column::ProviderType.eq("cloudflare"))
                .filter(dns_providers::Column::IsActive.eq(true))
                .one(self.db.as_ref())
                .await?;
            if active_dns_provider.is_none() {
                return Ok(Some(
                    "Cloudflare cannot be the delivery default for new projects: no active Cloudflare DNS provider is connected. Connect one in Settings > DNS Providers (/dns-providers) first".to_string(),
                ));
            }
        }
        let profile = delivery_profiles::Entity::find()
            .filter(delivery_profiles::Column::ProviderKind.eq(provider))
            .one(self.db.as_ref())
            .await?;
        if profile.is_none() {
            return Ok(Some(format!(
                "{label} cannot be the delivery default for new projects: no {label} delivery profile exists. Create one in Delivery Profiles (/delivery-profiles) first"
            )));
        }
        Ok(None)
    }

    /// Read setup's installation-wide TLS owner at proxy startup. This key is
    /// independent of AppSettings so older API clients cannot reset it when
    /// saving console settings. AppSettings::to_json_merged preserves it.
    pub async fn external_tls_enabled(&self) -> Result<bool, ConfigServiceError> {
        let row = settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await
            .map_err(|source| ConfigServiceError::ExternalTlsSettingDatabase { source })?;
        match row.as_ref().and_then(|row| row.data.get("external_tls")) {
            None | Some(serde_json::Value::Null) => Ok(false),
            Some(serde_json::Value::Bool(enabled)) => Ok(*enabled),
            Some(_) => Err(ConfigServiceError::InvalidConfiguration {
                details: "settings row 1 external_tls must be a boolean".to_string(),
            }),
        }
    }

    /// Lock-free view for console ingress error pages, updated with the settings cache.
    pub fn expose_platform_identity(&self) -> bool {
        self.expose_platform_identity
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The application settings read from the database now, bypassing (and
    /// refreshing) the cache: for a writer that merges a request onto the
    /// stored document, which a cached snapshot up to
    /// [`SETTINGS_CACHE_TTL`] old would revert.
    pub async fn get_settings_uncached(&self) -> Result<AppSettings, ConfigServiceError> {
        Ok(Arc::unwrap_or_clone(self.load_settings().await?))
    }

    /// Get the application settings.
    pub async fn get_settings(&self) -> Result<AppSettings, ConfigServiceError> {
        Ok(AppSettings::clone(&*self.settings().await?))
    }

    /// The application settings, shared rather than copied: what per-request
    /// callers (the proxy) should use. A fresh snapshot costs a reference
    /// count, with no lock and no copy.
    ///
    /// Only one caller at a time reloads from the database. While it does,
    /// the others serve the expired snapshot, so a slow database never stalls
    /// requests that already have settings. With no snapshot at all (startup,
    /// or an invalidation, which fails closed) they wait for that reload, and
    /// if it fails they fail with it instead of each retrying in turn.
    pub async fn settings(&self) -> Result<Arc<AppSettings>, ConfigServiceError> {
        let snapshot = self.settings_snapshot.load_full();
        if let Some(cached) = &snapshot {
            if cached.fetched_at.elapsed() < SETTINGS_CACHE_TTL {
                return Ok(Arc::clone(&cached.settings));
            }
        }

        if let Some(expired) = snapshot {
            let Ok(_refresh) = self.settings_refresh.try_lock() else {
                return Ok(Arc::clone(&expired.settings));
            };
            if let Some(settings) = self.fresh_settings() {
                return Ok(settings);
            }
            return self.reload_settings().await;
        }

        let failures_before = self
            .settings_reload_failures
            .load(std::sync::atomic::Ordering::Acquire);
        let _refresh = self.settings_refresh.lock().await;
        if let Some(settings) = self.fresh_settings() {
            return Ok(settings);
        }
        let failures = self
            .settings_reload_failures
            .load(std::sync::atomic::Ordering::Acquire);
        if failures != failures_before {
            return Err(ConfigServiceError::SettingsReloadFailed {
                failed_reloads: failures.wrapping_sub(failures_before),
            });
        }
        self.reload_settings().await
    }

    /// [`Self::load_settings`] for `settings()`, counting failures so callers
    /// waiting behind this reload can tell it failed.
    async fn reload_settings(&self) -> Result<Arc<AppSettings>, ConfigServiceError> {
        let loaded = self.load_settings().await;
        if loaded.is_err() {
            self.settings_reload_failures
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        loaded
    }

    /// The settings as last read, however long ago, without waiting: for a
    /// caller that cannot. `None` before the first read and right after a
    /// change, until something reads them again.
    pub fn last_read_settings(&self) -> Option<Arc<AppSettings>> {
        self.settings_snapshot
            .load()
            .as_ref()
            .map(|cached| Arc::clone(&cached.settings))
    }

    /// The cached snapshot, if it is younger than [`SETTINGS_CACHE_TTL`].
    fn fresh_settings(&self) -> Option<Arc<AppSettings>> {
        self.settings_snapshot
            .load()
            .as_ref()
            .filter(|cached| cached.fetched_at.elapsed() < SETTINGS_CACHE_TTL)
            .map(|cached| Arc::clone(&cached.settings))
    }

    /// Load the settings row and cache it.
    async fn load_settings(&self) -> Result<Arc<AppSettings>, ConfigServiceError> {
        let generation = self.settings_cache.read().await.generation;
        let private_server_changes = private_server::published_changes();

        // Cache miss or stale: load from the DB and repopulate.
        let record = settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await?;

        // A row that does not decode as a whole is read as the defaults (see
        // `AppSettings::from_json`). That is the right answer for callers, but
        // not a statement about the operator's build limits, so it must not
        // reach the running build gate and silently reset them.
        let (settings, decoded) = match record {
            Some(r) => match serde_json::from_value::<AppSettings>(r.data.clone()) {
                Ok(settings) => (settings, true),
                Err(error) => {
                    debug!(%error, "Settings row did not decode; using defaults for this read");
                    (AppSettings::from_json(r.data), false)
                }
            },
            None => (AppSettings::default(), true),
        };
        let settings = Arc::new(settings);
        self.cache_settings(
            generation,
            private_server_changes,
            Arc::clone(&settings),
            decoded,
        )
        .await;
        Ok(settings)
    }

    /// Load only the AI sandbox section from the authoritative settings row.
    /// This deliberately bypasses whole-document decoding and its cache: an
    /// unrelated malformed section must neither hide valid provider settings
    /// nor cause stale credentials to be returned.
    pub async fn get_agent_sandbox_settings(
        &self,
    ) -> Result<AgentSandboxSettings, ConfigServiceError> {
        let record = settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await?;
        let Some(value) = record.and_then(|row| row.data.get("agent_sandbox").cloned()) else {
            return Ok(AgentSandboxSettings::default());
        };
        serde_json::from_value(value).map_err(|_| ConfigServiceError::MalformedSettingsSection {
            section: "agent_sandbox",
        })
    }

    /// Load only the registry login from the authoritative settings row, for
    /// the same reasons as [`Self::get_agent_sandbox_settings`]: a document
    /// that does not decode must not read as a login that was removed.
    ///
    /// Takes the connection to read on: a caller inside a transaction must
    /// not wait for a second one from a pool that may have no other.
    pub async fn get_docker_registry_settings_in<C: sea_orm::ConnectionTrait>(
        &self,
        db: &C,
    ) -> Result<crate::DockerRegistrySettings, ConfigServiceError> {
        let record = settings::Entity::find_by_id(1).one(db).await?;
        let section = record
            .and_then(|row| row.data.get("docker_registry").cloned())
            .filter(|section| !section.is_null());
        let Some(section) = section else {
            return Ok(crate::DockerRegistrySettings::default());
        };
        serde_json::from_value(section).map_err(|_| ConfigServiceError::MalformedSettingsSection {
            section: "docker_registry",
        })
    }

    /// Load only the retention inputs the analytics sweep deletes by, straight
    /// from the authoritative settings row.
    ///
    /// The sweep removes data permanently, so it must never run on a policy
    /// that was invented rather than read. [`Self::get_settings`] returns the
    /// whole default document when any field fails to decode, which would
    /// replace a saved 730-day policy with the 365-day default (and a saved
    /// "keep addresses" with the 30-day one) over an unrelated bad section.
    /// Here an unrelated malformed section is ignored, while a missing section
    /// is the default and a malformed retention section is an error, so the
    /// caller skips the pass instead of acting.
    pub async fn get_retention_policy(&self) -> Result<RetentionPolicy, ConfigServiceError> {
        let record = settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await?;
        let Some(data) = record.map(|row| row.data) else {
            // No row yet: a fresh install running on defaults.
            return Ok(RetentionPolicy {
                analytics: AnalyticsRetentionSettings::default(),
                proxy_logs_days: ObservabilityRetentionSettings::default().proxy_logs_days,
            });
        };
        let section = |name: &'static str| data.get(name).filter(|value| !value.is_null()).cloned();
        let analytics = match section("analytics_retention") {
            None => AnalyticsRetentionSettings::default(),
            Some(value) => serde_json::from_value(value).map_err(|_| {
                ConfigServiceError::MalformedSettingsSection {
                    section: "analytics_retention",
                }
            })?,
        };
        let observability: ObservabilityRetentionSettings = match section("observability_retention")
        {
            None => ObservabilityRetentionSettings::default(),
            Some(value) => serde_json::from_value(value).map_err(|_| {
                ConfigServiceError::MalformedSettingsSection {
                    section: "observability_retention",
                }
            })?,
        };
        Ok(RetentionPolicy {
            analytics,
            proxy_logs_days: observability.proxy_logs_days,
        })
    }

    /// Load only the sandbox placement allow-list (ADR-048) from the
    /// authoritative settings row. `None` = every node may run sandboxes.
    ///
    /// The allow-list is a security boundary, so it never falls back to a
    /// default: [`Self::get_settings`] returns the whole default document when
    /// any field fails to decode, which would silently read as "allow every
    /// node". Unrelated malformed settings are ignored; a missing or `null`
    /// list means every node; anything else that is not a list of node ids
    /// is an error, so placement fails closed.
    pub async fn get_sandbox_allowed_node_ids(
        &self,
    ) -> Result<Option<Vec<i32>>, ConfigServiceError> {
        let record = settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await?;
        let Some(value) = record.and_then(|row| {
            row.data
                .get("agent_sandbox")
                .and_then(|section| section.get("allowed_node_ids"))
                .cloned()
        }) else {
            return Ok(None);
        };
        serde_json::from_value(value).map_err(|_| ConfigServiceError::MalformedSettingsSection {
            section: "agent_sandbox.allowed_node_ids",
        })
    }

    #[cfg(test)]
    async fn cache_settings_if_current(&self, generation: u64, settings: AppSettings) -> bool {
        self.cache_settings(
            generation,
            private_server::published_changes(),
            Arc::new(settings),
            true,
        )
        .await
    }

    /// `publish_limits` is false for a snapshot that is a fallback to the
    /// defaults rather than what the row says.
    async fn cache_settings(
        &self,
        generation: u64,
        private_server_changes: u64,
        settings: Arc<AppSettings>,
        publish_limits: bool,
    ) -> bool {
        let cache = self.settings_cache.write().await;
        if cache.generation != generation {
            return false;
        }
        // Publish the process-wide TLS opt-in under the same generation
        // guard as the settings snapshot. A DB read started before an
        // invalidation must not be able to restore stale TLS behavior after
        // the newer settings have become authoritative.
        self.expose_platform_identity.store(
            settings.expose_platform_identity(),
            std::sync::atomic::Ordering::Relaxed,
        );
        publish_process_wide_settings(&settings, private_server_changes);
        if publish_limits {
            self.publish_subscribed_settings(&settings);
        }
        self.store_settings_snapshot(&cache, settings);
        true
    }

    async fn publish_committed_settings_if_current(
        &self,
        generation: u64,
        private_server_changes: u64,
        settings: AppSettings,
    ) -> bool {
        let mut cache = self.settings_cache.write().await;
        if cache.generation != generation {
            return false;
        }
        cache.generation = cache.generation.wrapping_add(1);
        self.expose_platform_identity.store(
            settings.expose_platform_identity(),
            std::sync::atomic::Ordering::Relaxed,
        );
        publish_process_wide_settings(&settings, private_server_changes);
        self.publish_subscribed_settings(&settings);
        self.store_settings_snapshot(&cache, Arc::new(settings));
        true
    }

    /// Replace the cached snapshot. Takes the write guard of `settings_cache`
    /// as proof that the caller holds it, so the snapshot only ever changes
    /// together with the generation check that decided it may.
    fn store_settings_snapshot(
        &self,
        _cache: &tokio::sync::RwLockWriteGuard<'_, SettingsCacheState>,
        settings: Arc<AppSettings>,
    ) {
        self.settings_snapshot.store(Some(Arc::new(CachedSettings {
            settings,
            fetched_at: std::time::Instant::now(),
        })));
    }

    /// Update the application settings.
    ///
    /// Equivalent to [`Self::update_settings_with_geo_intent`] with
    /// [`GeoLicenseKeyIntent::Unchanged`]: a caller that does not say it is
    /// changing the MaxMind license key never changes it.
    pub async fn update_settings(&self, settings: AppSettings) -> Result<(), ConfigServiceError> {
        self.update_settings_with_geo_intent(settings, GeoLicenseKeyIntent::Unchanged)
            .await
    }

    /// Update the application settings, declaring whether this write intends
    /// to change the stored MaxMind license key.
    ///
    /// `geo_license_key_intent` exists because the geo section has a second
    /// writer: the background refresh job records `source`/`build_epoch`/
    /// `last_check_*` through [`Self::update_geo_settings`] on its own timer.
    /// An admin's settings PUT is built from a 5-second-cached snapshot, so
    /// without an explicit signal the request cannot tell "the admin submitted
    /// this key" from "this ciphertext came out of a snapshot that is already
    /// stale" — and the latter silently reverts a key saved moments earlier.
    /// The recorded freshness metadata is likewise always taken from the
    /// locked row, never from the request.
    pub async fn update_settings_with_geo_intent(
        &self,
        settings: AppSettings,
        geo_license_key_intent: GeoLicenseKeyIntent,
    ) -> Result<(), ConfigServiceError> {
        self.update_settings_with_intents(
            settings,
            geo_license_key_intent,
            TrustedPrivateNetworksIntent::Unchanged,
        )
        .await
        .map(|_| ())
    }

    /// Apply explicit admin changes while preserving private-network trust
    /// from the locked row for unrelated writes. A cached settings snapshot
    /// must never restore trust that an administrator has since revoked.
    pub async fn update_settings_with_intents(
        &self,
        settings: AppSettings,
        geo_license_key_intent: GeoLicenseKeyIntent,
        trusted_private_networks_intent: TrustedPrivateNetworksIntent,
    ) -> Result<SettingsUpdateResult, ConfigServiceError> {
        self.update_settings_with_proxy_intent(
            settings,
            geo_license_key_intent,
            trusted_private_networks_intent,
            TrustedProxyRangesIntent::Unchanged,
        )
        .await
    }

    /// Rebase omitted proxy trust on the locked settings row, so an unrelated
    /// write cannot restore a range revoked by a concurrent administrator.
    pub async fn update_settings_with_proxy_intent(
        &self,
        settings: AppSettings,
        geo_license_key_intent: GeoLicenseKeyIntent,
        trusted_private_networks_intent: TrustedPrivateNetworksIntent,
        proxy_intent: TrustedProxyRangesIntent,
    ) -> Result<SettingsUpdateResult, ConfigServiceError> {
        self.update_settings_checked(
            settings,
            geo_license_key_intent,
            trusted_private_networks_intent,
            proxy_intent,
            None,
            None,
            &temps_core::Clearance::Settled,
        )
        .await
    }

    /// [`Self::update_settings_with_proxy_intent`] with an optional
    /// [`SettingsRevisionCheck`]: a stale `expected` revision is refused with
    /// [`ConfigServiceError::StaleRevision`], a `merge_base` the row has
    /// moved past without one with [`ConfigServiceError::MergeBaseMoved`],
    /// and nothing is written. A change of the security settings is recorded
    /// through `record_security_change` (see [`SecuritySettingsRecorder`]).
    /// `clearance` is what the approval gate answered for a save that moves
    /// the external URL; one nobody was asked about is refused when approvals
    /// are on by the time the row is locked.
    #[allow(
        clippy::too_many_arguments,
        reason = "what the save checks and records under the row lock, one parameter each"
    )]
    pub async fn update_settings_checked(
        &self,
        mut settings: AppSettings,
        geo_license_key_intent: GeoLicenseKeyIntent,
        trusted_private_networks_intent: TrustedPrivateNetworksIntent,
        proxy_intent: TrustedProxyRangesIntent,
        revision_check: Option<SettingsRevisionCheck>,
        record_security_change: Option<SecuritySettingsRecorder>,
        clearance: &temps_core::Clearance,
    ) -> Result<SettingsUpdateResult, ConfigServiceError> {
        let proxy_ranges = match proxy_intent {
            TrustedProxyRangesIntent::Unchanged => None,
            TrustedProxyRangesIntent::Replace(entries) => Some(
                temps_core::trusted_proxies::TrustedProxyRanges::parse(&entries)
                    .map_err(|error| ConfigServiceError::InvalidConfiguration {
                        details: error.to_string(),
                    })?
                    .canonical_ranges(),
            ),
        };
        let now = Utc::now();
        let cache_generation = self.settings_cache.read().await.generation;
        let private_server_changes = private_server::published_changes();

        // The settings row can drift from the actual TimescaleDB jobs (for
        // example after a manual policy change). Prefer the live, tiny policy
        // snapshot when deciding what must be replaced. If metadata is
        // temporarily unavailable, retain the previous settings comparison so
        // unrelated settings can still be saved.
        let effective_policies = if self.is_postgres() {
            match self.get_effective_telemetry_policies().await {
                Ok(policies) => Some(policies),
                Err(error) => {
                    warn!(%error, "Failed to read active TimescaleDB policies before settings update");
                    None
                }
            }
        } else {
            None
        };

        // Persist the settings and replace changed TimescaleDB policies in one
        // transaction. A policy error therefore cannot leave the API reporting
        // a delay that the database did not actually apply (or vice versa).
        let txn = self.db.begin().await?;

        // Check if record exists.
        //
        // Locked FOR UPDATE on Postgres: this is a read-modify-write of a
        // shared JSON document, and the window between the read and the write
        // below spans the TimescaleDB policy comparison — seconds, not
        // microseconds. Without the lock two concurrent writers both merge
        // onto the same pre-race snapshot and the loser's sub-document (e.g.
        // the admin gate's allowlist, saved from the console at the same
        // moment as a startup `console_version` write) is silently dropped
        // despite `to_json_merged`. SQLite serializes write transactions
        // already and has no `FOR UPDATE`, so the lock is Postgres-only.
        let existing_query = settings::Entity::find_by_id(1);
        let existing_query = if self.is_postgres() {
            existing_query.lock_exclusive()
        } else {
            existing_query
        };
        let existing = existing_query.one(&txn).await?;

        // The handler's earlier snapshot is advisory only. Rebase against the
        // authoritative row while its write lock is held, before serializing.
        let locked_settings = match existing.as_ref() {
            Some(model) => serde_json::from_value(model.data.clone()).map_err(|_| {
                ConfigServiceError::MalformedSettingsSection {
                    section: "settings",
                }
            })?,
            None => AppSettings::default(),
        };
        if let Some(check) = &revision_check {
            let current = (check.revision_of)(&locked_settings);
            let refused = temps_core::revision::check_expected_revision(
                || "Platform settings".to_string(),
                check.expected.as_deref(),
                &current,
            )
            .err()
            .map(ConfigServiceError::StaleRevision)
            .or_else(|| {
                let base = check.merge_base.as_ref()?;
                merge_base_is_stale(base, &locked_settings).then(|| match &check.expected {
                    Some(expected) => {
                        ConfigServiceError::StaleRevision(temps_core::revision::StaleRevision {
                            resource: "Platform settings (saved again while this save was being \
                                       prepared)"
                                .to_string(),
                            expected: expected.clone(),
                            current: current.clone(),
                        })
                    }
                    None => ConfigServiceError::MergeBaseMoved,
                })
            });
            if let Some(refused) = refused {
                if let Err(rollback) = txn.rollback().await {
                    warn!(%rollback, "Failed to roll back a refused stale settings update");
                }
                return Err(refused);
            }
        }
        temps_entities::approval_settings::confirm::<_, ConfigServiceError>(
            clearance,
            &txn,
            String::new,
        )
        .await?;
        settings.trusted_private_networks = match trusted_private_networks_intent {
            TrustedPrivateNetworksIntent::Unchanged => {
                locked_settings.trusted_private_networks.clone()
            }
            TrustedPrivateNetworksIntent::Replace(networks) => networks,
        };
        settings.trusted_proxy_cidrs =
            proxy_ranges.unwrap_or_else(|| locked_settings.trusted_proxy_cidrs.clone());
        let mut result = SettingsUpdateResult {
            previous_trusted_proxy_cidrs: locked_settings.trusted_proxy_cidrs.clone(),
            trusted_proxy_cidrs: settings.trusted_proxy_cidrs.clone(),
            previous_trusted_private_networks: locked_settings.trusted_private_networks.clone(),
            trusted_private_networks: settings.trusted_private_networks.clone(),
            previous_unrouted_hosts: locked_settings.unrouted_hosts.clone(),
            unrouted_hosts: settings.unrouted_hosts.clone(),
            previous_security: SecuritySettingValues::of(&locked_settings),
            security: SecuritySettingValues::default(),
            revision: None,
        };
        // Consent belongs to the SystemAdmin-only plugin endpoint. A generic
        // settings save must not undo a consent update committed before this lock.
        settings.plugin_installation_reporting_enabled =
            locked_settings.plugin_installation_reporting_enabled;
        // Anonymous product telemetry consent likewise has its own locked,
        // audit-logged write path (`set_anonymous_telemetry_enabled`).
        settings.anonymous_telemetry_enabled = locked_settings.anonymous_telemetry_enabled;
        settings.keep_started_second_factor_rule(&locked_settings);
        settings.settle_awaited_second_factor_rule(&locked_settings);
        // And so has the private server setting (`set_private_server`).
        settings.private_server = locked_settings.private_server.clone();
        // CA lifecycle and join tokens have dedicated, locked write paths. Generic
        // settings saves must neither erase them nor revert a concurrent rotation.
        settings.multi_node.cluster_ca_cert_pem =
            locked_settings.multi_node.cluster_ca_cert_pem.clone();
        settings.multi_node.cluster_ca_key_encrypted =
            locked_settings.multi_node.cluster_ca_key_encrypted.clone();
        settings.multi_node.join_token_hash = locked_settings.multi_node.join_token_hash.clone();
        // The sandbox placement allow-list is owned by
        // `set_sandbox_allowed_node_ids` (ADR-048); a settings-page save built
        // from an older snapshot must not revert it.
        settings.agent_sandbox.allowed_node_ids =
            locked_settings.agent_sandbox.allowed_node_ids.clone();
        // The preview gateway section is owned by
        // `update_preview_gateway_settings`, which its handlers call while
        // holding the gateway's operations lock, so the saved settings and the
        // gateway's containers change together. A generic save must neither
        // change the section outside that lock nor revert it from an older
        // snapshot.
        settings.preview_gateway = locked_settings.preview_gateway.clone();
        // The KV and Blob container-name sections are owned by
        // `update_kv_settings` / `update_blob_settings`, which their handlers
        // call only while the service does not exist: a generic save built
        // from an older snapshot must not rename a running service's container.
        settings.kv = locked_settings.kv.clone();
        settings.blob = locked_settings.blob.clone();
        // The agent proxy listener is a public port: only its own audited
        // write path opens, moves or closes it.
        settings.vault_agent_proxy = locked_settings.vault_agent_proxy.clone();
        // The managed-service healthcheck defaults are owned by
        // `update_managed_service_healthcheck_settings`, whose handler
        // validates and audits them.
        settings.managed_service_healthchecks = locked_settings.managed_service_healthchecks;
        rebase_on_cloud_external_url(&mut settings, &locked_settings);
        rebase_on_cloud_app_domain(&mut settings, &locked_settings);
        // Shield's platform settings are owned by `update_shield_settings`
        // (`PUT /settings/shield`), which audits each change.
        settings.shield = locked_settings.shield.clone();
        // The serve profile is recorded by a starting console through
        // `record_serve_profile`. A save prepared before that start must not
        // put the previous profile back: a standalone proxy decides by it
        // whether to run containers on the control plane.
        settings.serve_profile = locked_settings.serve_profile.clone();
        preserve_provider_credential_proof(&mut settings, &locked_settings);

        match second_factor_rule::locks_every_administrator_out(&txn, &locked_settings, &settings)
            .await
        {
            Ok(false) => {}
            refused => {
                if let Err(rollback) = txn.rollback().await {
                    warn!(%rollback, "Failed to roll back refused settings update");
                }
                return Err(match refused {
                    Err(error) => error.into(),
                    Ok(_) => ConfigServiceError::NoAdministratorHasSecondFactor,
                });
            }
        }

        // The handler checked that a new public ingress hostname was free, but
        // before this transaction. Status page hostnames (#1412) are claimed
        // under a per-hostname advisory lock; take the same lock and repeat
        // that check here, so a status page cannot claim the name between the
        // handler's check and this commit (nor the other way round: an attach
        // waiting on the lock reads the committed settings afterwards).
        if self.is_postgres() {
            if let Some(host) = settings.public_ingress_hostname().filter(|host| {
                locked_settings.public_ingress_hostname().as_deref() != Some(host.as_str())
            }) {
                let claimed = async {
                    temps_entities::status_page_domains::lock_hostname_claim(&txn, &host).await?;
                    temps_entities::status_page_domains::attached_hostname_conflict(&txn, &host)
                        .await
                }
                .await;
                match claimed {
                    Ok(false) => {}
                    Ok(true) => {
                        if let Err(rollback) = txn.rollback().await {
                            warn!(%rollback, "Failed to roll back refused settings update");
                        }
                        return Err(ConfigServiceError::PublicIngressHostnameInUse {
                            hostname: host,
                        });
                    }
                    Err(error) => {
                        if let Err(rollback) = txn.rollback().await {
                            warn!(%rollback, "Failed to roll back settings update");
                        }
                        return Err(error.into());
                    }
                }
            }
        }
        // Claims of a hostname check, under this lock, that it is not the
        // console's. Taking it here means one cannot pass that check while the
        // console moves to its name.
        if self.is_postgres() {
            if let Err(error) =
                hostname_claim::lock_new_console_hostname(&txn, &locked_settings, &settings).await
            {
                if let Err(rollback) = txn.rollback().await {
                    warn!(%rollback, "Failed to roll back settings update");
                }
                return Err(error.into());
            }
        }
        // The geo section's freshness metadata belongs to the refresh job, and
        // its license key belongs to whichever request last submitted one.
        // Both are rebased here, under the lock, so a settings save built from
        // a stale snapshot can neither erase a check the job just recorded nor
        // revert a key that was stored while this request was in flight.
        preserve_geo_recorded_state(&mut settings, &locked_settings, geo_license_key_intent);
        // Lowering the proxy-log window must not delete addresses that older
        // logs still point at. The hold is derived here, from the row this
        // transaction locked, never from the handler's snapshot or the client:
        // two saves racing from the same snapshot would otherwise compute the
        // hold from a window one of them had already replaced.
        settings.analytics_retention = settings.analytics_retention.clone().with_ip_hold(
            locked_settings.analytics_retention.ip_hold_until,
            locked_settings.observability_retention.proxy_logs_days,
            settings.observability_retention.proxy_logs_days,
            now,
        );

        let previous_compression = existing
            .as_ref()
            .map(|model| AppSettings::from_json(model.data.clone()).observability_compression)
            .unwrap_or_default();
        let previous_retention = existing
            .as_ref()
            .map(|model| AppSettings::from_json(model.data.clone()).observability_retention)
            .unwrap_or_default();
        let previous_monitoring = existing
            .as_ref()
            .map(|model| AppSettings::from_json(model.data.clone()).monitoring)
            .unwrap_or_default();

        if self.db.get_database_backend() == DatabaseBackend::Postgres {
            let monitoring = &settings.monitoring;
            let metric_policies = [
                (
                    "service_metrics",
                    monitoring.retention_raw_days,
                    effective_policies
                        .as_ref()
                        .map(|policies| policies.metrics_raw_days)
                        .unwrap_or(Some(previous_monitoring.retention_raw_days)),
                ),
                (
                    "service_metrics_hourly",
                    monitoring.retention_hourly_days,
                    effective_policies
                        .as_ref()
                        .map(|policies| policies.metrics_hourly_days)
                        .unwrap_or(Some(previous_monitoring.retention_hourly_days)),
                ),
                (
                    "service_metrics_daily",
                    monitoring.retention_daily_years.saturating_mul(365),
                    effective_policies
                        .as_ref()
                        .map(|policies| {
                            policies
                                .metrics_daily_years
                                .map(|years| years.saturating_mul(365))
                        })
                        .unwrap_or(Some(
                            previous_monitoring
                                .retention_daily_years
                                .saturating_mul(365),
                        )),
                ),
            ];
            for (table, after_days, previous_days) in metric_policies {
                if Some(after_days) != previous_days {
                    replace_retention_policy(&txn, table, after_days).await?;
                }
            }

            let compression = &settings.observability_compression;
            let proxy_logs_compression_hours = effective_policies
                .as_ref()
                .map(|policies| policies.proxy_logs_compression_hours)
                .unwrap_or(Some(previous_compression.proxy_logs_after_hours));
            if Some(compression.proxy_logs_after_hours) != proxy_logs_compression_hours {
                replace_compression_policy(&txn, "proxy_logs", compression.proxy_logs_after_hours)
                    .await?;
            }
            let otel_spans_compression_hours = effective_policies
                .as_ref()
                .map(|policies| policies.otel_spans_compression_hours)
                .unwrap_or(Some(previous_compression.otel_spans_after_hours));
            if Some(compression.otel_spans_after_hours) != otel_spans_compression_hours {
                replace_compression_policy(&txn, "otel_spans", compression.otel_spans_after_hours)
                    .await?;
            }

            let retention = &settings.observability_retention;
            let policies = [
                (
                    "proxy_logs",
                    retention.proxy_logs_days,
                    effective_policies
                        .as_ref()
                        .map(|policies| policies.proxy_logs_retention_days)
                        .unwrap_or(Some(previous_retention.proxy_logs_days)),
                ),
                (
                    "otel_spans",
                    retention.otel_spans_days,
                    effective_policies
                        .as_ref()
                        .map(|policies| policies.otel_spans_retention_days)
                        .unwrap_or(Some(previous_retention.otel_spans_days)),
                ),
                (
                    "otel_log_events",
                    retention.otel_logs_days,
                    effective_policies
                        .as_ref()
                        .map(|policies| policies.otel_logs_retention_days)
                        .unwrap_or(Some(previous_retention.otel_logs_days)),
                ),
                (
                    "otel_metrics",
                    retention.otel_metrics_days,
                    effective_policies
                        .as_ref()
                        .map(|policies| policies.otel_metrics_retention_days)
                        .unwrap_or(Some(previous_retention.otel_metrics_days)),
                ),
            ];
            for (table, after_days, previous_days) in policies {
                if Some(after_days) != previous_days {
                    replace_retention_policy(&txn, table, after_days).await?;
                }
            }
        }

        // Merge into the stored document rather than replacing it: the `settings`
        // row carries sub-documents owned by other subsystems (`admin_gate`)
        // that `AppSettings` cannot round-trip. See
        // `AppSettings::to_json_merged`.
        let document = match &existing {
            Some(model) => settings.to_json_merged(&model.data),
            None => settings.to_json(),
        };
        store_settings_document(&txn, existing, document).await?;
        result.security = SecuritySettingValues::of(&settings);
        // Of exactly what is written, which is also what the next read sees.
        result.revision = revision_check
            .as_ref()
            .map(|check| (check.revision_of)(&settings));
        if result.security != result.previous_security {
            if let Some(record) = record_security_change {
                if let Err(source) = record(result.previous_security, result.security, &txn).await {
                    if let Err(rollback) = txn.rollback().await {
                        warn!(%rollback, "Failed to roll back an unrecorded settings update");
                    }
                    return Err(ConfigServiceError::SecurityChangeNotRecorded { source });
                }
            }
        }

        txn.commit().await?;

        // A dedicated writer may commit and invalidate between our commit and
        // cache publication. Its generation change prevents this older bulk
        // snapshot from replacing the authoritative cache.
        if !self
            .publish_committed_settings_if_current(
                cache_generation,
                private_server_changes,
                settings,
            )
            .await
        {
            self.invalidate_settings_cache().await;
        }

        Ok(result)
    }

    /// Drop the cached `AppSettings` snapshot so the next `get_settings` call
    /// re-reads from the database. Called by the `settings_change` LISTEN task
    /// when another process writes settings, and on listener
    /// reconnect-recovery (so a NOTIFY missed during a connection gap can't
    /// strand stale data). Takes the async write lock, so it must be awaited.
    pub async fn invalidate_settings_cache(&self) {
        {
            let mut cache = self.settings_cache.write().await;
            cache.generation = cache.generation.wrapping_add(1);
            self.settings_snapshot.store(None);
            // Fail closed until the authoritative row has been reloaded. This
            // is important when the invalidated value had insecure TLS enabled
            // or trusted private networks the operator has since removed.
            temps_core::trusted_proxies::set_trusted_proxy_ranges(Default::default());
            temps_core::tls::set_insecure_tls(false);
            temps_core::url_validation::set_trusted_private_networks(Vec::new());
        }

        // Reload immediately so cross-process settings changes (including an
        // intentional insecure-TLS opt-in) become effective when the NOTIFY is
        // processed, rather than waiting for an unrelated future caller.
        if let Err(error) = self.get_settings().await {
            warn!(%error, "Failed to reload AppSettings after cache invalidation; strict TLS and the default SSRF policy remain in effect");
        }
        debug!("Invalidated AppSettings cache (settings_change NOTIFY)");
    }

    async fn refresh_settings_snapshot(&self) {
        match tokio::time::timeout(SETTINGS_CACHE_TTL, self.get_settings()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                warn!(%error, "Settings snapshot refresh failed; retaining the last known value")
            }
            Err(_) => warn!("Settings snapshot refresh timed out; retaining the last known value"),
        }
    }

    /// Spawn the background task that LISTENs on the Postgres `settings_change`
    /// channel and invalidates the in-memory settings cache the instant any
    /// process writes the settings row. This makes cross-process settings
    /// changes take effect immediately instead of waiting out the 5s
    /// `SETTINGS_CACHE_TTL` (which stays as the missed-NOTIFY safety net).
    ///
    /// Invoked once from `ConfigPlugin` against the shared singleton, so the
    /// task always invalidates the cache of the instance everyone reads from.
    /// Startup failure to connect is non-fatal — the TTL still refreshes the
    /// cache, just with up to 5s of latency. Mirrors the listener structure in
    /// `temps-routes::project_change_listener`.
    ///
    /// The task holds the service weakly. [`Drop`] is what stops it, and a strong
    /// reference would keep that from ever running, leaving the task and its
    /// database connection alive after everything else let go of the service.
    pub fn start_settings_listener(self: &std::sync::Arc<Self>) {
        let service = std::sync::Arc::downgrade(self);
        let database_url = self.get_database_url();

        let handle = tokio::spawn(async move {
            let refresh_service = service.clone();
            let refresh = async move {
                loop {
                    let Some(service) = refresh_service.upgrade() else {
                        return;
                    };
                    service.refresh_settings_snapshot().await;
                    drop(service);
                    tokio::time::sleep(SETTINGS_CACHE_TTL).await;
                }
            };
            let listen = async move {
                use sqlx::postgres::{PgListener, PgPool};

                // Establish the initial connection + subscription. A failure here is
                // non-fatal: the cache TTL still expires settings within 5s.
                let pool = match PgPool::connect(&database_url).await {
                    Ok(pool) => pool,
                    Err(e) => {
                        warn!(
                            "settings_change listener: failed to connect to Postgres ({}); \
                         falling back to {}s cache TTL only",
                            e,
                            SETTINGS_CACHE_TTL.as_secs()
                        );
                        return;
                    }
                };

                let mut pg_listener = match PgListener::connect_with(&pool).await {
                    Ok(listener) => listener,
                    Err(e) => {
                        warn!(
                            "settings_change listener: failed to create PgListener ({}); \
                         falling back to {}s cache TTL only",
                            e,
                            SETTINGS_CACHE_TTL.as_secs()
                        );
                        return;
                    }
                };

                if let Err(e) = pg_listener.listen("settings_change").await {
                    warn!(
                        "settings_change listener: failed to subscribe ({}); \
                     falling back to {}s cache TTL only",
                        e,
                        SETTINGS_CACHE_TTL.as_secs()
                    );
                    return;
                }
                info!("Started listening for settings_change events");

                // Pure event-driven loop: invalidate on each NOTIFY. After a
                // listener error we reconnect, re-subscribe, and invalidate once to
                // catch any change missed during the gap.
                loop {
                    match pg_listener.recv().await {
                        Ok(_notification) => {
                            let Some(service) = service.upgrade() else {
                                return;
                            };
                            service.invalidate_settings_cache().await;
                        }
                        Err(e) => {
                            warn!("Error receiving settings_change notification: {}", e);

                            // Back off, then attempt to reconnect.
                            tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

                            match PgListener::connect_with(&pool).await {
                                Ok(mut new_listener) => {
                                    if let Err(e) = new_listener.listen("settings_change").await {
                                        warn!("Failed to re-subscribe to settings_change: {}", e);
                                    } else {
                                        pg_listener = new_listener;
                                        info!("Reconnected to settings_change listener");
                                    }
                                }
                                Err(e) => {
                                    warn!("Failed to reconnect settings_change listener: {}", e);
                                }
                            }

                            // Recovery: invalidate so a NOTIFY missed during the gap
                            // can't leave the cache holding stale settings.
                            let Some(service) = service.upgrade() else {
                                return;
                            };
                            service.invalidate_settings_cache().await;
                        }
                    }
                }
            };
            // Keep the atomic ingress snapshot fresh even when no requests read
            // settings, LISTEN startup fails, or a notification reload fails.
            tokio::join!(listen, refresh);
        });

        if let Ok(mut guard) = self.listener_handle.lock() {
            *guard = Some(handle);
        }
    }

    /// Update a specific field in the settings
    pub async fn update_setting_field<F>(&self, update_fn: F) -> Result<(), ConfigServiceError>
    where
        F: FnOnce(&mut AppSettings),
    {
        let mut settings = self.get_settings().await?;
        update_fn(&mut settings);
        self.update_settings(settings).await
    }

    /// Change the preview gateway settings under the settings-row lock and
    /// return them as saved. Generic settings saves restore this section
    /// from the locked row, so this is its only write path: the preview
    /// gateway handlers call it while holding the gateway's operations lock.
    ///
    /// A stored section that does not parse is reported rather than
    /// replaced, so nothing in it is lost to a partial update.
    pub async fn update_preview_gateway_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<PreviewGatewaySettings, ConfigServiceError>
    where
        F: FnOnce(&mut PreviewGatewaySettings),
    {
        self.update_settings_section("preview_gateway", update_fn)
            .await
    }

    /// Change the managed KV service settings under the settings-row lock and
    /// return them as saved. Generic settings saves restore this section from
    /// the locked row, so this is its only write path.
    pub async fn update_kv_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<KvSettings, ConfigServiceError>
    where
        F: FnOnce(&mut KvSettings),
    {
        self.update_settings_section("kv", update_fn).await
    }

    /// Change the agent proxy listener settings (ADR-132) under the
    /// settings-row lock and return them as saved. Generic settings saves
    /// restore this section from the locked row, so this is its only write
    /// path.
    pub async fn update_vault_agent_proxy_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<crate::VaultAgentProxySettings, ConfigServiceError>
    where
        F: FnOnce(&mut crate::VaultAgentProxySettings),
    {
        self.update_settings_section("vault_agent_proxy", update_fn)
            .await
    }

    /// Change the managed Blob service settings under the settings-row lock
    /// and return them as saved. Same write-path contract as
    /// [`Self::update_kv_settings`].
    pub async fn update_blob_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<BlobSettings, ConfigServiceError>
    where
        F: FnOnce(&mut BlobSettings),
    {
        self.update_settings_section("blob", update_fn).await
    }

    /// Change the managed-service healthcheck defaults under the settings-row
    /// lock and return them as saved. Generic settings saves restore this
    /// section from the locked row, so this is its only write path.
    pub async fn update_managed_service_healthcheck_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<crate::ManagedServiceHealthcheckSettings, ConfigServiceError>
    where
        F: FnOnce(&mut crate::ManagedServiceHealthcheckSettings),
    {
        self.update_settings_section("managed_service_healthchecks", update_fn)
            .await
    }

    /// Change the OTLP ingest settings under the settings-row lock and return
    /// them as saved, leaving every other section byte-for-byte untouched.
    /// Used by the OTel plugin's one-release `TEMPS_OTEL_*` migration; admins
    /// change the section through the generic settings save.
    pub async fn update_otel_ingest_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<crate::OtelIngestSettings, ConfigServiceError>
    where
        F: FnOnce(&mut crate::OtelIngestSettings),
    {
        self.update_settings_section("otel_ingest", update_fn).await
    }

    /// Change the backup executor settings under the settings-row lock. Same
    /// contract as [`Self::update_otel_ingest_settings`].
    pub async fn update_backup_executor_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<crate::BackupExecutorSettings, ConfigServiceError>
    where
        F: FnOnce(&mut crate::BackupExecutorSettings),
    {
        self.update_settings_section("backup_executor", update_fn)
            .await
    }

    /// Change the Let's Encrypt settings under the settings-row lock. Same
    /// contract as [`Self::update_otel_ingest_settings`].
    pub async fn update_letsencrypt_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<crate::LetsEncryptSettings, ConfigServiceError>
    where
        F: FnOnce(&mut crate::LetsEncryptSettings),
    {
        self.update_settings_section("letsencrypt", update_fn).await
    }

    /// The deprecated environment variables the one-release shim already
    /// acted on, read from the settings row. Stored beside `AppSettings`
    /// rather than in it, like `external_tls`, so the settings API neither
    /// shows nor resets it.
    pub async fn env_migration_ledger(
        &self,
    ) -> Result<crate::EnvMigrationLedger, ConfigServiceError> {
        let malformed = || ConfigServiceError::MalformedSettingsSection {
            section: crate::ENV_MIGRATION_LEDGER_KEY,
        };
        let row = settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await?;
        match row
            .as_ref()
            .and_then(|row| row.data.get(crate::ENV_MIGRATION_LEDGER_KEY))
        {
            None | Some(serde_json::Value::Null) => Ok(crate::EnvMigrationLedger::default()),
            Some(ledger) => serde_json::from_value(ledger.clone()).map_err(|_| malformed()),
        }
    }

    /// Record deprecated environment variables as handled, so later starts
    /// ignore them (see [`crate::EnvMigrationLedger`]). Runs under the
    /// settings-row lock; a no-op for an empty list.
    pub async fn record_env_migrations_handled(
        &self,
        env_vars: &[&str],
    ) -> Result<(), ConfigServiceError> {
        if env_vars.is_empty() {
            return Ok(());
        }
        self.update_settings_section(
            crate::ENV_MIGRATION_LEDGER_KEY,
            |ledger: &mut crate::EnvMigrationLedger| {
                ledger
                    .handled
                    .extend(env_vars.iter().map(|env_var| (*env_var).to_string()));
            },
        )
        .await
        .map(|_| ())
    }

    /// [`Self::env_migration_ledger`] for the boot-time shim, which must never
    /// block startup: a failed read is logged and treated as an empty ledger,
    /// the behaviour before the ledger existed.
    pub async fn env_migration_ledger_or_empty(&self) -> crate::EnvMigrationLedger {
        self.env_migration_ledger().await.unwrap_or_else(|error| {
            warn!(
                %error,
                "Failed to read the environment-migration ledger; deprecated variables are \
                 treated as not yet migrated this start"
            );
            crate::EnvMigrationLedger::default()
        })
    }

    /// [`Self::record_env_migrations_handled`] for the boot-time shim: a
    /// failed write is logged, and the variables are considered again on the
    /// next start.
    pub async fn mark_env_migrations_handled(&self, env_vars: &[&str]) {
        if let Err(error) = self.record_env_migrations_handled(env_vars).await {
            warn!(
                %error,
                ?env_vars,
                "Failed to record deprecated environment variables as migrated; they will be \
                 considered again on the next start"
            );
        }
    }

    /// Change the screenshot settings under the settings-row lock. Same
    /// contract as [`Self::update_otel_ingest_settings`].
    pub async fn update_screenshot_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<crate::ScreenshotSettings, ConfigServiceError>
    where
        F: FnOnce(&mut crate::ScreenshotSettings),
    {
        self.update_settings_section("screenshots", update_fn).await
    }

    /// Turn cluster DNS on because a worker joined, unless an operator has
    /// already decided either way (see
    /// [`ClusterDnsSettings::should_enable_for_worker`]). Cross-node links
    /// need `*.temps.local`, so a cluster that gains a worker would otherwise
    /// refuse them until someone found the setting. Runs under the
    /// settings-row lock; returns whether it changed anything.
    pub async fn enable_cluster_dns_for_worker(&self) -> Result<bool, ConfigServiceError> {
        let mut changed = false;
        self.update_settings_section("cluster_dns", |dns: &mut crate::ClusterDnsSettings| {
            if dns.should_enable_for_worker() {
                dns.enabled = true;
                changed = true;
            }
        })
        .await?;
        Ok(changed)
    }

    /// Change the multi-node settings under the settings-row lock and return
    /// them as saved. `update_fn` sees the stored values, so what it finds
    /// changed is what this write changes.
    pub async fn update_multi_node_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<crate::MultiNodeSettings, ConfigServiceError>
    where
        F: FnOnce(&mut crate::MultiNodeSettings),
    {
        self.update_settings_section("multi_node", update_fn).await
    }

    /// Change the platform Shield settings (ADR 066, I10) under the
    /// settings-row lock and return them as saved. What `change` leaves out
    /// keeps its value; a change that would leave an invalid setting writes
    /// nothing, not even the row's time of change. Generic settings saves
    /// restore this section from the locked row, so this is its only write
    /// path and its audit entry is the record of every change.
    pub async fn update_shield_settings(
        &self,
        change: crate::UpdateShieldSettingsRequest,
    ) -> Result<crate::ShieldSettings, ConfigServiceError> {
        let transaction = self.db.begin().await?;
        // A refusal returns before the commit, and dropping the transaction
        // rolls back the lock it took.
        let saved = self
            .try_write_settings_section(
                &transaction,
                "shield",
                |current: &mut crate::ShieldSettings| {
                    *current = change
                        .apply(current)
                        .map_err(|details| ConfigServiceError::InvalidConfiguration { details })?;
                    Ok(())
                },
            )
            .await?;
        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(saved)
    }

    /// Record the serve profile (`full` or `control-plane`) of the console
    /// that is starting, under the settings-row lock. Generic settings saves
    /// restore it from the locked row, so this is its only write path.
    ///
    /// Whatever was recorded before is replaced, readable or not, and the
    /// rest of the document is not decoded: a bad value elsewhere must not
    /// keep the profile from being recorded.
    pub async fn record_serve_profile(&self, profile: &str) -> Result<(), ConfigServiceError> {
        self.update_settings_section("serve_profile", |recorded: &mut serde_json::Value| {
            *recorded = serde_json::Value::from(profile);
        })
        .await
        .map(|_| ())
    }

    /// Change only the `docker_registry` section, under the settings-row lock.
    pub async fn update_docker_registry_settings<F>(
        &self,
        update_fn: F,
    ) -> Result<crate::DockerRegistrySettings, ConfigServiceError>
    where
        F: FnOnce(&mut crate::DockerRegistrySettings),
    {
        self.update_settings_section("docker_registry", update_fn)
            .await
    }

    /// [`Self::update_docker_registry_settings`] as part of the caller's own
    /// transaction. The caller commits, and then calls
    /// [`Self::invalidate_settings_cache`].
    pub async fn update_docker_registry_settings_in<F>(
        &self,
        transaction: &DatabaseTransaction,
        update_fn: F,
    ) -> Result<crate::DockerRegistrySettings, ConfigServiceError>
    where
        F: FnOnce(&mut crate::DockerRegistrySettings),
    {
        self.write_settings_section(transaction, "docker_registry", update_fn)
            .await
    }

    /// Read-modify-write one top-level section of the settings document under
    /// the settings-row lock. A missing section starts from its default; a
    /// stored section that does not parse is reported rather than replaced, so
    /// nothing in it is lost to a partial update.
    async fn update_settings_section<T, F>(
        &self,
        section_name: &'static str,
        update_fn: F,
    ) -> Result<T, ConfigServiceError>
    where
        T: Default + serde::Serialize + serde::de::DeserializeOwned,
        F: FnOnce(&mut T),
    {
        let transaction = self.db.begin().await?;
        let value = self
            .write_settings_section(&transaction, section_name, update_fn)
            .await?;
        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(value)
    }

    async fn write_settings_section<T, F>(
        &self,
        transaction: &DatabaseTransaction,
        section_name: &'static str,
        update_fn: F,
    ) -> Result<T, ConfigServiceError>
    where
        T: Default + serde::Serialize + serde::de::DeserializeOwned,
        F: FnOnce(&mut T),
    {
        self.try_write_settings_section(transaction, section_name, |value| {
            update_fn(value);
            Ok(())
        })
        .await
    }

    /// [`Self::write_settings_section`] for a change that can be refused:
    /// when `update_fn` fails, nothing is stored.
    async fn try_write_settings_section<T, F>(
        &self,
        transaction: &DatabaseTransaction,
        section_name: &'static str,
        update_fn: F,
    ) -> Result<T, ConfigServiceError>
    where
        T: Default + serde::Serialize + serde::de::DeserializeOwned,
        F: FnOnce(&mut T) -> Result<(), ConfigServiceError>,
    {
        let malformed = || ConfigServiceError::MalformedSettingsSection {
            section: section_name,
        };
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(transaction).await?;

        let mut document = existing
            .as_ref()
            .map(|model| model.data.clone())
            .unwrap_or_else(|| AppSettings::default().to_json());
        let fields = document.as_object_mut().ok_or_else(malformed)?;
        let mut value = match fields.get(section_name) {
            None | Some(serde_json::Value::Null) => T::default(),
            Some(section) => serde_json::from_value(section.clone()).map_err(|_| malformed())?,
        };
        update_fn(&mut value)?;
        let section = serde_json::to_value(&value).map_err(|error| {
            ConfigServiceError::Serialization(format!(
                "Failed to serialize the {section_name} settings section: {error}"
            ))
        })?;
        fields.insert(section_name.to_string(), section);

        store_settings_document(transaction, existing, document).await?;

        Ok(value)
    }

    /// Set the sandbox placement allow-list (ADR-048) under the settings-row
    /// lock. Generic settings saves restore this value from the locked row,
    /// so this is its only write path. `None` = every node may run sandboxes.
    pub async fn set_sandbox_allowed_node_ids(
        &self,
        allowed_node_ids: Option<Vec<i32>>,
    ) -> Result<(), ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;

        if let Some(model) = existing {
            let mut document = model.data.clone();
            let fields =
                document
                    .as_object_mut()
                    .ok_or(ConfigServiceError::MalformedSettingsSection {
                        section: "agent_sandbox",
                    })?;
            let section = fields
                .entry("agent_sandbox")
                .or_insert_with(|| serde_json::json!({}));
            if section.is_null() {
                *section = serde_json::json!({});
            }
            let section =
                section
                    .as_object_mut()
                    .ok_or(ConfigServiceError::MalformedSettingsSection {
                        section: "agent_sandbox",
                    })?;
            section.insert(
                "allowed_node_ids".to_string(),
                serde_json::json!(allowed_node_ids),
            );

            store_settings_document(&transaction, Some(model), document).await?;
        } else {
            let mut settings = AppSettings::default();
            settings.agent_sandbox.allowed_node_ids = allowed_node_ids;
            store_settings_document(&transaction, None, settings.to_json()).await?;
        }

        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(())
    }

    /// Set the legacy join-token hash under the settings-row lock.
    ///
    /// Bulk settings saves deliberately restore this server-owned value from
    /// the locked row. Token generation and revocation must therefore write
    /// this field directly, without a cached whole-document snapshot. Keep
    /// every other key, including cluster CA material, as it was committed.
    pub async fn set_join_token_hash(
        &self,
        token_hash: Option<String>,
    ) -> Result<(), ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;

        if let Some(model) = existing {
            let mut document = model.data.clone();
            let fields =
                document
                    .as_object_mut()
                    .ok_or(ConfigServiceError::MalformedSettingsSection {
                        section: "multi_node",
                    })?;
            let multi_node = fields
                .entry("multi_node")
                .or_insert_with(|| serde_json::json!({}));
            if multi_node.is_null() {
                *multi_node = serde_json::json!({});
            }
            let multi_node =
                multi_node
                    .as_object_mut()
                    .ok_or(ConfigServiceError::MalformedSettingsSection {
                        section: "multi_node",
                    })?;
            multi_node.insert("join_token_hash".to_string(), serde_json::json!(token_hash));

            store_settings_document(&transaction, Some(model), document).await?;
        } else {
            let mut settings = AppSettings::default();
            settings.multi_node.join_token_hash = token_hash;
            store_settings_document(&transaction, None, settings.to_json()).await?;
        }

        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(())
    }

    /// Atomically update only managed Cloud export consent. The settings row
    /// is shared by many subsystems, so reading through the cache and writing
    /// the whole document would lose concurrent unrelated changes.
    pub async fn update_cloud_features(
        &self,
        telemetry_enabled: Option<bool>,
        backups_enabled: Option<bool>,
        notifications_enabled: Option<bool>,
        console_access_enabled: Option<bool>,
    ) -> Result<AppSettings, ConfigServiceError> {
        self.update_cloud_features_cleared(
            telemetry_enabled,
            backups_enabled,
            notifications_enabled,
            console_access_enabled,
            &temps_core::Clearance::Settled,
            String::new,
        )
        .await
    }

    /// [`Self::update_cloud_features`] for a change the approval gate was asked
    /// about: `clearance` is confirmed in the transaction that writes, so
    /// approvals cannot be turned on between the two and no second connection
    /// is needed. `state_now` is the fingerprint of what an approver read
    /// about (ADR-136 D5).
    pub async fn update_cloud_features_cleared(
        &self,
        telemetry_enabled: Option<bool>,
        backups_enabled: Option<bool>,
        notifications_enabled: Option<bool>,
        console_access_enabled: Option<bool>,
        clearance: &temps_core::Clearance,
        state_now: impl FnOnce() -> String,
    ) -> Result<AppSettings, ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;
        temps_entities::approval_settings::confirm::<_, ConfigServiceError>(
            clearance,
            &transaction,
            state_now,
        )
        .await?;
        let mut current = existing
            .as_ref()
            .map(|model| AppSettings::from_json(model.data.clone()))
            .unwrap_or_default();
        if let Some(value) = telemetry_enabled {
            current.cloud.telemetry_enabled = value;
        }
        if let Some(value) = backups_enabled {
            current.cloud.backups_enabled = value;
        }
        if let Some(value) = notifications_enabled {
            current.cloud.notifications_enabled = value;
        }
        if let Some(value) = console_access_enabled {
            current.cloud.console_access_enabled = value;
        }
        let document = match &existing {
            Some(model) => current.to_json_merged(&model.data),
            None => current.to_json(),
        };
        store_settings_document(&transaction, existing, document).await?;
        transaction.commit().await?;
        // Invalidate instead of publishing this transaction's clone: another
        // writer may commit later but update the cache earlier, and publishing
        // here would then regress the cache out of commit order.
        self.invalidate_settings_cache().await;
        Ok(current)
    }

    /// Apply the telemetry-export consent carried by Temps Cloud's bootstrap
    /// file, at most once per instance (ADR-045 Amendment 2): in one locked
    /// transaction, turn `cloud.telemetry_enabled` on and record
    /// `cloud.telemetry_consent_bootstrapped`. Returns `None`, writing
    /// nothing, when an earlier bootstrap already did -- whatever the operator
    /// has chosen since stands.
    pub async fn grant_bootstrap_telemetry_consent(
        &self,
    ) -> Result<Option<AppSettings>, ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;
        // Read and write the raw document: decoding it whole falls back to
        // defaults when an unrelated section is malformed, which would drop
        // the marker (re-granting a consent the operator withdrew) and, on
        // write-back, reset every other setting.
        let mut document = existing
            .as_ref()
            .map(|model| model.data.clone())
            .unwrap_or_else(|| AppSettings::default().to_json());
        let fields =
            document
                .as_object_mut()
                .ok_or(ConfigServiceError::MalformedSettingsSection {
                    section: "settings",
                })?;
        let cloud = fields
            .entry("cloud")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if cloud.is_null() {
            *cloud = serde_json::Value::Object(serde_json::Map::new());
        }
        let cloud = cloud
            .as_object_mut()
            .ok_or(ConfigServiceError::MalformedSettingsSection { section: "cloud" })?;
        // Anything but an absent or `false` marker counts as already decided:
        // a corrupt marker must not hand the operator's choice back to the
        // bootstrap file.
        match cloud.get("telemetry_consent_bootstrapped") {
            None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => {}
            Some(_) => {
                transaction.rollback().await?;
                return Ok(None);
            }
        }
        cloud.insert(
            "telemetry_enabled".to_string(),
            serde_json::Value::Bool(true),
        );
        cloud.insert(
            "telemetry_consent_bootstrapped".to_string(),
            serde_json::Value::Bool(true),
        );
        store_settings_document(&transaction, existing, document.clone()).await?;
        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(Some(AppSettings::from_json(document)))
    }

    /// Persist only the console-access switch under the shared settings lock.
    /// Used when an operator explicitly configures remote console access.
    pub async fn set_console_access_enabled(
        &self,
        enabled: bool,
    ) -> Result<AppSettings, ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;
        let mut current = existing
            .as_ref()
            .map(|model| AppSettings::from_json(model.data.clone()))
            .unwrap_or_default();
        current.cloud.console_access_enabled = enabled;
        let document = match &existing {
            Some(model) => current.to_json_merged(&model.data),
            None => current.to_json(),
        };
        store_settings_document(&transaction, existing, document).await?;
        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(current)
    }

    /// Atomically set only `cloud.backend_url`, leaving the rest of the
    /// shared settings row untouched. Mirrors [`Self::update_cloud_features`]'s
    /// locked read-modify-write for the same reason: the settings row is
    /// shared, and a `get_settings`/`update_settings` round trip through the
    /// 5s cache would lose a concurrent unrelated write.
    ///
    /// Used by the `TEMPS_CLOUD_BACKEND_URL` one-shot bootstrap input, which
    /// runs once at first boot before any admin has touched Cloud settings --
    /// the caller is responsible for validating `backend_url` first (see
    /// `CloudService::apply_bootstrap_backend_url`); this just persists it.
    pub async fn set_cloud_backend_url(
        &self,
        backend_url: &str,
    ) -> Result<AppSettings, ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;
        let mut current = existing
            .as_ref()
            .map(|model| AppSettings::from_json(model.data.clone()))
            .unwrap_or_default();
        current.cloud.backend_url = backend_url.to_string();
        let document = match &existing {
            Some(model) => current.to_json_merged(&model.data),
            None => current.to_json(),
        };
        store_settings_document(&transaction, existing, document).await?;
        transaction.commit().await?;
        // Invalidate instead of publishing this transaction's clone: another
        // writer may commit later but update the cache earlier, and publishing
        // here would then regress the cache out of commit order.
        self.invalidate_settings_cache().await;
        Ok(current)
    }

    /// Read the consent key without decoding or caching unrelated settings.
    pub async fn anonymous_telemetry_preference(&self) -> Result<Option<bool>, ConfigServiceError> {
        anonymous_telemetry_preference(self.db.as_ref()).await
    }

    /// Persist the admin's anonymous product telemetry preference
    /// (`anonymous_telemetry_enabled`) and return the stored value.
    ///
    /// Only that one key of the shared settings document is rewritten, under
    /// the row lock, so a concurrent unrelated settings write is never lost
    /// and a malformed unrelated section is never reset to defaults. The
    /// `settings_change` trigger notifies every other process, whose
    /// telemetry reporters pick the new value up without a restart.
    pub async fn set_anonymous_telemetry_enabled(
        &self,
        enabled: bool,
    ) -> Result<Option<bool>, ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;

        let mut document = existing
            .as_ref()
            .map(|model| model.data.clone())
            .unwrap_or_else(|| AppSettings::default().to_json());
        let fields =
            document
                .as_object_mut()
                .ok_or(ConfigServiceError::MalformedSettingsSection {
                    section: "settings",
                })?;
        fields.insert(
            "anonymous_telemetry_enabled".to_string(),
            serde_json::Value::Bool(enabled),
        );

        store_settings_document(&transaction, existing, document).await?;

        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(Some(enabled))
    }

    /// Change the private server setting and return it as it was and as it
    /// is. What `change` does not name stays as stored.
    ///
    /// Only its own key is rewritten, under the row lock, for the reasons
    /// given on [`Self::set_anonymous_telemetry_enabled`]. This process
    /// applies it before returning; the others when their settings cache
    /// hears of the change.
    pub async fn set_private_server(
        &self,
        change: PrivateServerChange,
    ) -> Result<(PrivateServerSettings, PrivateServerSettings), ConfigServiceError> {
        // An address that is refused is refused before the row is locked.
        change.apply(&PrivateServerSettings::default())?;
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;
        let mut document = existing
            .as_ref()
            .map(|model| model.data.clone())
            .unwrap_or_else(|| AppSettings::default().to_json());
        let before = PrivateServerSettings::from_document(&document);
        let after = change.apply(&before)?;
        let value = serde_json::to_value(&after).map_err(|_| {
            ConfigServiceError::MalformedSettingsSection {
                section: PRIVATE_SERVER_KEY,
            }
        })?;
        let fields =
            document
                .as_object_mut()
                .ok_or(ConfigServiceError::MalformedSettingsSection {
                    section: "settings",
                })?;
        fields.insert(PRIVATE_SERVER_KEY.to_string(), value);
        store_settings_document(&transaction, existing, document).await?;
        {
            // Commit and publish under the settings-cache guard, so a load
            // that read the row before this change cannot publish the old
            // value afterwards, and two saves publish in the order they
            // commit. Nothing takes the row lock while holding the guard, so
            // waiting for it here cannot deadlock.
            let mut cache = self.settings_cache.write().await;
            transaction.commit().await?;
            cache.generation = cache.generation.wrapping_add(1);
            self.settings_snapshot.store(None);
            after.publish();
        }
        self.invalidate_settings_cache().await;
        Ok((before, after))
    }

    /// Atomically update only the geolocation section of the shared settings
    /// row.
    ///
    /// The geo database refresh job records its freshness metadata
    /// (`last_check_at`, `source`, `build_epoch`, ...) on its own schedule,
    /// which can land in the same instant as an admin saving an unrelated
    /// settings page. Going through `update_setting_field` would read the whole
    /// document through the 5s cache and write it back, so whichever writer
    /// committed second would discard the other's change. Here the row is
    /// re-read under an exclusive lock and only `geo` is mutated.
    ///
    /// The closure receives the *stored* section, so callers can preserve
    /// fields they are not writing (e.g. recording a failed check must leave
    /// the last successful refresh intact).
    ///
    /// Only the document's `"geo"` key is parsed and rewritten. Deserializing
    /// the whole row into `AppSettings` would be unsafe here: `from_json` is
    /// `unwrap_or_default()`, so one malformed key anywhere in the document
    /// would turn this unattended, timer-driven write into a reset of every
    /// unrelated setting on it (MFA requirements, security headers, rate
    /// limits, IP trust, ceilings) with no admin action and no audit entry.
    /// A `geo` section that will not deserialize is therefore reported as
    /// [`ConfigServiceError::MalformedSettingsSection`] and nothing is
    /// written, rather than silently overwritten with defaults — which would
    /// discard the stored license key.
    pub async fn update_geo_settings<F>(
        &self,
        mutate: F,
    ) -> Result<crate::GeoSettings, ConfigServiceError>
    where
        F: FnOnce(&mut crate::GeoSettings),
    {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;

        if let Some(model) = existing {
            let mut document = model.data.clone();
            let mut geo = match document.get(GEO_SETTINGS_KEY) {
                None | Some(serde_json::Value::Null) => crate::GeoSettings::default(),
                Some(stored) => serde_json::from_value(stored.clone()).map_err(|error| {
                    warn!(
                        %error,
                        "Stored geolocation settings are malformed; refusing to overwrite them \
                         with defaults from the refresh job"
                    );
                    ConfigServiceError::MalformedSettingsSection {
                        section: GEO_SETTINGS_KEY,
                    }
                })?,
            };
            mutate(&mut geo);
            let updated = geo.clone();
            let geo_json = serde_json::to_value(&geo).map_err(|error| {
                ConfigServiceError::Serialization(format!(
                    "Failed to serialize the geolocation settings section: {error}"
                ))
            })?;

            match document.as_object_mut() {
                // Every other key is left byte-for-byte as it was read.
                Some(object) => {
                    object.insert(GEO_SETTINGS_KEY.to_string(), geo_json);
                }
                // Not a JSON object at all (a corrupt or `null` `data`
                // column): there is nothing to preserve, so write a document
                // that carries only the section this method owns.
                None => {
                    document = serde_json::json!({ GEO_SETTINGS_KEY: geo_json });
                }
            }

            store_settings_document(&transaction, Some(model), document).await?;
            transaction.commit().await?;
            // Invalidate rather than publish this clone, for the same
            // commit-order reason documented on `update_cloud_features`.
            self.invalidate_settings_cache().await;
            return Ok(updated);
        }

        // No row yet (a fresh install whose first geo check runs before any
        // settings save): insert the defaults with this section applied.
        let mut geo = crate::GeoSettings::default();
        mutate(&mut geo);
        let updated = geo.clone();
        let settings = AppSettings {
            geo,
            ..AppSettings::default()
        };
        store_settings_document(&transaction, None, settings.to_json()).await?;
        transaction.commit().await?;
        // Invalidate rather than publish this clone, for the same commit-order
        // reason documented on `update_cloud_features`.
        self.invalidate_settings_cache().await;
        Ok(updated)
    }

    /// Atomically merge one provider credential into the shared settings row.
    /// `expected` binds a verification result to the exact saved credential
    /// that was probed; a concurrent replacement is never restored or marked
    /// verified by an older in-flight request.
    pub async fn update_agent_provider_credential(
        &self,
        provider_id: &str,
        auth_type: &str,
        encrypted: &str,
        verified: bool,
        verified_default_model: Option<&str>,
        expected: Option<(&str, &str)>,
    ) -> Result<(), ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;
        let mut data = existing
            .as_ref()
            .map(|row| row.data.clone())
            .unwrap_or_else(|| serde_json::json!({}));
        let providers = data
            .as_object_mut()
            .and_then(|root| {
                root.entry("agent_sandbox")
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut()
            })
            .and_then(|sandbox| {
                sandbox
                    .entry("providers")
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut()
            })
            .ok_or_else(|| ConfigServiceError::InvalidConfiguration {
                details: "agent_sandbox.providers is not a JSON object".into(),
            })?;
        let mut provider = providers
            .get(provider_id)
            .and_then(serde_json::Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some((expected_auth_type, expected_encrypted)) = expected {
            if provider
                .get("auth_type")
                .and_then(serde_json::Value::as_str)
                != Some(expected_auth_type)
                || provider
                    .get("credentials_encrypted")
                    .and_then(serde_json::Value::as_str)
                    != Some(expected_encrypted)
            {
                return Err(ConfigServiceError::ProviderCredentialChanged {
                    provider_id: provider_id.into(),
                });
            }
        }
        provider.insert(
            "auth_type".into(),
            serde_json::Value::String(auth_type.into()),
        );
        provider.insert(
            "credentials_encrypted".into(),
            serde_json::Value::String(encrypted.into()),
        );
        if let Some(model) = verified_default_model {
            provider.insert(
                "default_model".into(),
                serde_json::Value::String(model.into()),
            );
        }
        let extra = provider
            .entry("extra")
            .or_insert_with(|| serde_json::json!({}));
        if !extra.is_object() {
            *extra = serde_json::json!({});
        }
        let extra =
            extra
                .as_object_mut()
                .ok_or_else(|| ConfigServiceError::InvalidConfiguration {
                    details: format!(
                        "AI provider '{provider_id}' extra settings is not a JSON object"
                    ),
                })?;
        extra.insert(
            "credential_verified".into(),
            serde_json::Value::Bool(verified),
        );
        providers.insert(provider_id.into(), serde_json::Value::Object(provider));
        store_settings_document(&transaction, existing, data).await?;
        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(())
    }

    /// Change the active harness without losing concurrent credential updates.
    pub async fn activate_agent_provider(
        &self,
        provider_id: &str,
    ) -> Result<(), ConfigServiceError> {
        self.mutate_agent_sandbox_json(|sandbox| {
            let has_credential = sandbox
                .get("providers")
                .and_then(serde_json::Value::as_object)
                .and_then(|providers| providers.get(provider_id))
                .and_then(|provider| provider.get("credentials_encrypted"))
                .and_then(serde_json::Value::as_str)
                .is_some();
            if !has_credential {
                return Err(ConfigServiceError::InvalidConfiguration {
                    details: format!("Provider '{provider_id}' has no saved credential"),
                });
            }
            sandbox.insert(
                "default_provider".into(),
                serde_json::Value::String(provider_id.into()),
            );
            Ok(())
        })
        .await
    }

    /// Update provider preferences while retaining its latest credential.
    pub async fn update_agent_provider_preferences(
        &self,
        provider_id: &str,
        default_auth_type: &str,
        default_model: Option<&str>,
        turns: [Option<i32>; 3],
    ) -> Result<[Option<i32>; 3], ConfigServiceError> {
        self.mutate_agent_sandbox_json(|sandbox| {
            let providers = sandbox
                .entry("providers")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                .ok_or_else(|| ConfigServiceError::InvalidConfiguration {
                    details: "agent_sandbox.providers is not a JSON object".into(),
                })?;
            let mut provider = providers
                .get(provider_id)
                .and_then(serde_json::Value::as_object)
                .cloned()
                .unwrap_or_default();
            provider.insert(
                "default_model".into(),
                default_model.map_or(serde_json::Value::Null, |model| {
                    serde_json::Value::String(model.into())
                }),
            );
            let keys = ["max_turns_analysis", "max_turns_fix", "max_turns_feedback"];
            for (key, value) in keys.into_iter().zip(turns) {
                if let Some(value) = value {
                    provider.insert(
                        key.into(),
                        if value == 0 {
                            serde_json::Value::Null
                        } else {
                            serde_json::Value::from(value)
                        },
                    );
                }
            }
            provider
                .entry("auth_type")
                .or_insert_with(|| serde_json::Value::String(default_auth_type.into()));
            provider.entry("extra").or_insert(serde_json::Value::Null);
            let result = keys.map(|key| {
                provider
                    .get(key)
                    .and_then(serde_json::Value::as_i64)
                    .map(|value| value as i32)
            });
            providers.insert(provider_id.into(), serde_json::Value::Object(provider));
            Ok(result)
        })
        .await
    }

    /// Store the encrypted token of the older single-provider setup, which
    /// still feeds `provider_config("claude_cli")`.
    pub async fn set_legacy_agent_token(
        &self,
        encrypted: String,
    ) -> Result<(), ConfigServiceError> {
        self.mutate_agent_sandbox_json(|sandbox| {
            sandbox.insert(
                "api_key_encrypted".into(),
                serde_json::Value::String(encrypted),
            );
            Ok(())
        })
        .await
    }

    async fn mutate_agent_sandbox_json<T>(
        &self,
        mutate: impl FnOnce(
            &mut serde_json::Map<String, serde_json::Value>,
        ) -> Result<T, ConfigServiceError>,
    ) -> Result<T, ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_postgres() {
            query.lock_exclusive()
        } else {
            query
        };
        let existing = query.one(&transaction).await?;
        let mut data = existing
            .as_ref()
            .map(|row| row.data.clone())
            .unwrap_or_else(|| serde_json::json!({}));
        let sandbox = data
            .as_object_mut()
            .and_then(|root| {
                root.entry("agent_sandbox")
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut()
            })
            .ok_or_else(|| ConfigServiceError::InvalidConfiguration {
                details: "agent_sandbox is not a JSON object".into(),
            })?;
        let result = mutate(sandbox)?;
        store_settings_document(&transaction, existing, data).await?;
        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(result)
    }

    /// Whether `encryption`'s key is not this installation's. Nothing that has
    /// to last is made with it then.
    pub(crate) async fn encryption_key_is_doubted(
        &self,
        encryption: &temps_core::EncryptionService,
    ) -> Result<bool, ConfigServiceError> {
        Ok(crate::installation_key_is_doubted(self.db.as_ref(), encryption).await?)
    }

    /// What is known about the encryption key of this process, for an
    /// administrator.
    pub async fn encryption_key_status(
        &self,
        encryption: &temps_core::EncryptionService,
    ) -> Result<crate::InstallationKeyStatus, ConfigServiceError> {
        Ok(crate::installation_key_doubt::status(self.db.as_ref(), encryption).await?)
    }

    /// Whether `encryption`'s key is on record as this installation's own, so
    /// that Temps may encrypt with it what nobody just entered. One that cannot
    /// be looked up is not.
    pub async fn encryption_key_is_recorded(
        &self,
        encryption: &temps_core::EncryptionService,
    ) -> bool {
        crate::installation_key_is_recorded(self.db.as_ref(), encryption)
            .await
            .unwrap_or_else(|error| {
                tracing::error!(%error, "Could not read whether the encryption key is recorded");
                false
            })
    }

    /// Persist cluster CA material exactly once and return the material that
    /// owns the settings row after the transaction commits.
    ///
    /// Token minting and node registration can race during initial cluster
    /// setup. Locking the singleton settings row keeps every enrollment pinned
    /// to one trust root instead of allowing two callers to publish different
    /// CAs. A half-populated CA is never repaired implicitly because replacing
    /// either half could invalidate already-issued node identities.
    pub async fn initialize_cluster_ca_material(
        &self,
        generated_cert_pem: String,
        generated_key_encrypted: String,
    ) -> Result<(String, String), ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_sqlite() {
            query
        } else {
            query.lock_exclusive()
        };
        let existing = query.one(&transaction).await?;
        let mut current = existing
            .as_ref()
            .map(|model| AppSettings::from_json(model.data.clone()))
            .unwrap_or_default();

        let material = match (
            current.multi_node.cluster_ca_cert_pem.as_ref(),
            current.multi_node.cluster_ca_key_encrypted.as_ref(),
        ) {
            (Some(cert), Some(key)) => (cert.clone(), key.clone()),
            (None, None) => {
                current.multi_node.cluster_ca_cert_pem = Some(generated_cert_pem.clone());
                current.multi_node.cluster_ca_key_encrypted = Some(generated_key_encrypted.clone());
                (generated_cert_pem, generated_key_encrypted)
            }
            (Some(_), None) => {
                return Err(ConfigServiceError::InvalidConfiguration {
                    details: "cluster CA certificate exists but its encrypted private key is missing; refusing automatic replacement"
                        .to_string(),
                });
            }
            (None, Some(_)) => {
                return Err(ConfigServiceError::InvalidConfiguration {
                    details: "cluster CA encrypted private key exists but its certificate is missing; refusing automatic replacement"
                        .to_string(),
                });
            }
        };

        let needs_write = existing
            .as_ref()
            .map(|model| {
                let saved = AppSettings::from_json(model.data.clone());
                saved.multi_node.cluster_ca_cert_pem.is_none()
                    && saved.multi_node.cluster_ca_key_encrypted.is_none()
            })
            .unwrap_or(true);

        if needs_write {
            transaction
                .execute(sea_orm::Statement::from_sql_and_values(
                    transaction.get_database_backend(),
                    "INSERT INTO cluster_certificate_history (ca_key) VALUES ($1)",
                    [hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
                        material.0.as_bytes(),
                    ))
                    .into()],
                ))
                .await?;
            let document = match &existing {
                Some(model) => current.to_json_merged(&model.data),
                None => current.to_json(),
            };
            store_settings_document(&transaction, existing, document).await?;
        }

        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(material)
    }

    /// Replace a complete cluster CA pair and revoke every outstanding node
    /// enrollment token in the same transaction.
    ///
    /// The caller must provide the fingerprint it independently observed before
    /// starting recovery. This compare-and-swap guard prevents a stale browser
    /// tab or automation run from replacing a newer trust root. Existing worker
    /// certificates intentionally stop authenticating after this commits; every
    /// worker must be re-enrolled against the returned root.
    pub async fn rotate_cluster_ca_material(
        &self,
        expected_fingerprint: &str,
        replacement_cert_pem: String,
        replacement_key_encrypted: String,
    ) -> Result<ClusterCaRotationResult, ConfigServiceError> {
        let transaction = self.db.begin().await?;
        let query = settings::Entity::find_by_id(1);
        let query = if self.is_sqlite() {
            query
        } else {
            query.lock_exclusive()
        };
        let model = query
            .one(&transaction)
            .await?
            .ok_or(ConfigServiceError::ClusterCaNotInitialized)?;
        let mut current = AppSettings::from_json(model.data.clone());
        let current_cert = current
            .multi_node
            .cluster_ca_cert_pem
            .as_deref()
            .ok_or(ConfigServiceError::ClusterCaNotInitialized)?;
        if current.multi_node.cluster_ca_key_encrypted.is_none() {
            return Err(ConfigServiceError::InvalidConfiguration {
                details: "cluster CA certificate exists but its encrypted private key is missing"
                    .to_string(),
            });
        }

        let previous_fingerprint = temps_core::node_pki::ca_fingerprint_sha256(current_cert)
            .map_err(|error| ConfigServiceError::InvalidConfiguration {
                details: format!("active cluster CA certificate is invalid: {error}"),
            })?;
        if !previous_fingerprint.eq_ignore_ascii_case(expected_fingerprint.trim()) {
            return Err(ConfigServiceError::ClusterCaFingerprintMismatch);
        }

        transaction
            .execute(sea_orm::Statement::from_sql_and_values(
                transaction.get_database_backend(),
                "INSERT INTO cluster_certificate_history (ca_key) VALUES ($1)",
                [hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
                    replacement_cert_pem.as_bytes(),
                ))
                .into()],
            ))
            .await?;
        current.multi_node.cluster_ca_cert_pem = Some(replacement_cert_pem);
        current.multi_node.cluster_ca_key_encrypted = Some(replacement_key_encrypted);
        let now = Utc::now();
        let merged = current.to_json_merged(&model.data);
        store_settings_document(&transaction, Some(model), merged).await?;

        let revoked = node_enrollment_tokens::Entity::update_many()
            .col_expr(
                node_enrollment_tokens::Column::RevokedAt,
                Expr::value(Some(now)),
            )
            .col_expr(node_enrollment_tokens::Column::UpdatedAt, Expr::value(now))
            .filter(node_enrollment_tokens::Column::RevokedAt.is_null())
            .exec(&transaction)
            .await?;

        transaction.commit().await?;
        self.invalidate_settings_cache().await;
        Ok(ClusterCaRotationResult {
            previous_fingerprint,
            revoked_enrollment_tokens: revoked.rows_affected,
        })
    }

    /// Initialize default settings if they don't exist
    pub async fn initialize_defaults(&self) -> Result<(), ConfigServiceError> {
        // Check if settings exist
        let existing = settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await?;

        if existing.is_none() {
            // Create default settings
            let default_settings = AppSettings::default();
            self.update_settings(default_settings).await?;
        }

        Ok(())
    }

    /// Get a specific setting value (convenience methods)
    pub async fn get_setting(&self, key: &str) -> Result<Option<String>, ConfigServiceError> {
        let settings = self.get_settings().await?;
        Ok(match key {
            "external_url" => settings.external_url,
            "preview_domain" => Some(settings.preview_domain),
            "letsencrypt_email" => settings.letsencrypt.email,
            "letsencrypt_environment" => Some(settings.letsencrypt.environment),
            "letsencrypt_dns_provider" => Some(settings.dns_provider.provider),
            "cloudflare_api_key" => settings.dns_provider.cloudflare_api_key,
            "screenshot_url" => Some(settings.screenshots.url),
            _ => None,
        })
    }

    /// Get or default setting - returns the setting value or a default if not found
    pub async fn get_setting_or_default(&self, key: &str, default: &str) -> String {
        self.get_setting(key)
            .await
            .unwrap_or(None)
            .unwrap_or_else(|| default.to_string())
    }

    /// Check if screenshots are enabled
    pub async fn is_screenshots_enabled(&self) -> bool {
        self.get_settings()
            .await
            .map(|s| s.screenshots.enabled)
            .unwrap_or(false)
    }

    /// Get screenshot URL
    pub async fn get_screenshot_url(&self) -> String {
        self.get_settings()
            .await
            .map(|s| s.screenshots.url)
            .unwrap_or_else(|_| "".to_string())
    }

    /// Check if preview domain is configured and is a wildcard
    pub async fn has_wildcard_domain(&self) -> bool {
        self.get_settings()
            .await
            .map(|s| s.preview_domain.starts_with("*."))
            .unwrap_or(false)
    }

    /// Auto-detect and set external_url from the first incoming request
    pub async fn auto_set_external_url(&self, request_url: &str) -> Result<(), ConfigServiceError> {
        let settings = self.get_settings().await?;

        // Only set if not already set
        if settings.external_url.is_none() {
            // Extract the base URL from the request
            if let Ok(parsed) = url::Url::parse(request_url) {
                let external_url = format!(
                    "{}://{}",
                    parsed.scheme(),
                    parsed.host_str().unwrap_or("localhost")
                );
                self.update_setting_field(|s| {
                    s.external_url = Some(external_url);
                })
                .await?;
            }
        }
        Ok(())
    }

    /// Get the full deployment URL for a given deployment slug
    /// Always returns [protocol]://{slug}.{preview_domain}
    /// Get the deployment URL by deployment ID
    pub async fn get_deployment_url(
        &self,
        deployment_id: i32,
    ) -> Result<String, ConfigServiceError> {
        use sea_orm::EntityTrait;
        use temps_entities::prelude::Deployments;

        // Get the deployment to find its slug
        let deployment = Deployments::find_by_id(deployment_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| ConfigServiceError::SettingNotFound {
                key: format!("deployment_{}", deployment_id),
            })?;

        self.get_deployment_url_by_slug(&deployment.slug).await
    }

    /// Get the deployment URL by deployment slug
    pub async fn get_deployment_url_by_slug(
        &self,
        deployment_slug: &str,
    ) -> Result<String, ConfigServiceError> {
        self.get_deployment_url_by_slug_with_source(deployment_slug)
            .await
            .map(|(url, _)| url)
    }

    /// Get the deployment URL and whether an explicit external URL supplied
    /// its transport scheme/port. Monitor routing consumes both values from a
    /// single settings snapshot so public/manual checks do not gain a second
    /// database failure path.
    pub async fn get_deployment_url_by_slug_with_source(
        &self,
        deployment_slug: &str,
    ) -> Result<(String, bool), ConfigServiceError> {
        let settings = self.get_settings().await?;
        let uses_external_url = settings.external_url.is_some();

        // Determine protocol and port from external_url if set.
        //
        // This MUST match how the deployment overview builds the visitable URL
        // (`temps-deployments::compute_environment_url`/`compute_deployment_url`)
        // so that uptime monitors check the same endpoint the app actually
        // serves on. When `external_url` is unset (typical local install), the
        // app is reachable over HTTP on the proxy listener port (e.g. :8080),
        // NOT over HTTPS on :443 — defaulting to https here made monitors ping
        // an unreachable URL and report a false "Major Outage".
        let (protocol, port) = if let Some(ref external_url) = settings.external_url {
            if let Ok(parsed) = url::Url::parse(external_url) {
                (parsed.scheme().to_string(), parsed.port())
            } else if external_url.starts_with("https://") {
                ("https".to_string(), None)
            } else if external_url.starts_with("http://") {
                ("http".to_string(), None)
            } else {
                ("https".to_string(), None)
            }
        } else {
            ("http".to_string(), Some(self.proxy_port()))
        };

        // Use preview_domain if set, otherwise fallback to DEFAULT_LOCAL_DOMAIN
        let preview_domain = if !settings.preview_domain.is_empty() {
            settings.preview_domain.trim_start_matches("*.").to_string()
        } else {
            DEFAULT_LOCAL_DOMAIN.to_string()
        };
        // Deployment hostnames are identical across hostname strategies (single
        // label below the base domain), so no per-domain resolution is needed here.
        let hostname =
            PublicHostnameStrategy::Standard.deployment_hostname(&preview_domain, deployment_slug);

        // Construct the URL as [protocol]://{slug}.{preview_domain}[:port]
        // Only include port if it's non-standard (not 443 for https, not 80 for http)
        let url = if let Some(port) = port {
            let is_standard_port =
                (protocol == "https" && port == 443) || (protocol == "http" && port == 80);
            if is_standard_port {
                format!("{}://{}", protocol, hostname)
            } else {
                format!("{}://{}:{}", protocol, hostname, port)
            }
        } else {
            format!("{}://{}", protocol, hostname)
        };

        Ok((url, uses_external_url))
    }
}

impl Drop for ConfigService {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.listener_handle.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
                debug!("settings_change listener stopped");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, Set};
    use sea_orm::{DatabaseBackend, MockDatabase, Value};
    use std::collections::BTreeMap;

    struct FailingCryptoRng;

    impl rand::TryRng for FailingCryptoRng {
        type Error = std::io::Error;

        fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
            Err(std::io::Error::other("config entropy unavailable"))
        }

        fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
            Err(std::io::Error::other("config entropy unavailable"))
        }

        fn try_fill_bytes(&mut self, _dst: &mut [u8]) -> Result<(), Self::Error> {
            Err(std::io::Error::other("config entropy unavailable"))
        }
    }

    impl rand::TryCryptoRng for FailingCryptoRng {}

    #[tokio::test]
    async fn persisted_installation_mode_is_authoritative() {
        let database = match temps_test_utils::TestDatabase::new().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping installation mode test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("installation mode test database failed: {error}"),
        };

        assert_eq!(
            installation_mode(&database.db).await.expect("fresh mode"),
            InstallationMode::Local
        );
        database
            .db
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                "CREATE TABLE stateless_control_plane (id INTEGER PRIMARY KEY, instance_id TEXT NOT NULL)".to_string(),
            ))
            .await
            .expect("create identity table");
        assert_eq!(
            installation_mode(&database.db).await.expect("unbound mode"),
            InstallationMode::Local
        );
        database
            .db
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                "INSERT INTO stateless_control_plane (id, instance_id) VALUES (1, 'durable-instance')".to_string(),
            ))
            .await
            .expect("bind stateless identity");
        assert_eq!(
            installation_mode(&database.db)
                .await
                .expect("persisted mode"),
            InstallationMode::Stateless
        );
        assert_eq!(
            stateless_instance_id(&database.db)
                .await
                .expect("persisted instance ID")
                .as_deref(),
            Some("durable-instance")
        );
    }

    #[tokio::test]
    async fn installation_mode_preserves_database_failure_context() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom(
                "identity database unavailable".to_string(),
            )])
            .into_connection();

        let error = installation_mode(&db)
            .await
            .expect_err("database lookup must fail closed");
        assert!(matches!(
            error,
            ConfigServiceError::InstallationModeDatabase { operation, source }
                if operation == "checking the installation identity table"
                    && source.to_string().contains("identity database unavailable")
        ));
    }

    #[test]
    fn randomness_failure_preserves_config_operation_context() {
        let error = fill_random_bytes_with(
            &mut FailingCryptoRng,
            "testing config entropy",
            &mut [0u8; 32],
        )
        .unwrap_err();

        assert!(matches!(
            error,
            ConfigServiceError::RandomnessFailed { operation, reason }
                if operation == "testing config entropy"
                    && reason.contains("config entropy unavailable")
        ));
    }

    /// A server that accepts a connection and never answers holds the listener
    /// where a real one would sit between events: running, with a socket open.
    #[tokio::test]
    async fn dropping_the_service_stops_its_settings_listener() {
        use tokio::io::AsyncReadExt;

        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            format!(
                "postgresql://user:pass@{}/temps",
                server.local_addr().unwrap()
            ),
            None,
            Some("127.0.0.1:8000".to_string()),
        )
        .expect("ServerConfig::new");
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = Arc::new(ConfigService::new(Arc::new(config), Arc::new(db)));

        service.start_settings_listener();
        let (mut connection, _) =
            tokio::time::timeout(std::time::Duration::from_secs(10), server.accept())
                .await
                .expect("the listener should connect")
                .unwrap();

        let weak = Arc::downgrade(&service);
        drop(service);
        assert!(
            weak.upgrade().is_none(),
            "the listener must not keep the service alive"
        );

        let closed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut buffer = [0u8; 1024];
            while matches!(connection.read(&mut buffer).await, Ok(read) if read > 0) {}
        })
        .await;
        assert!(closed.is_ok(), "the listener's connection was never closed");
    }

    pub(super) fn test_config() -> Arc<ServerConfig> {
        Arc::new(
            ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgresql://test".to_string(),
                None,
                Some("127.0.0.1:8000".to_string()),
            )
            .expect("ServerConfig::new"),
        )
    }

    pub(super) fn settings_row(preview_domain: &str) -> settings::Model {
        let s = AppSettings {
            preview_domain: preview_domain.to_string(),
            ..AppSettings::default()
        };
        settings::Model {
            id: 1,
            data: s.to_json(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn telemetry_consent_read_ignores_malformed_unrelated_sections_on_each_backend() {
        for backend in [
            DatabaseBackend::Postgres,
            DatabaseBackend::Sqlite,
            DatabaseBackend::MySql,
        ] {
            let mut row = settings_row("kept.example.com");
            row.data["rate_limiting"] = serde_json::json!("invalid");
            row.data["anonymous_telemetry_enabled"] = serde_json::json!(false);
            let db = MockDatabase::new(backend)
                .append_query_results(vec![vec![row]])
                .into_connection();
            assert_eq!(
                anonymous_telemetry_preference(&db).await.unwrap(),
                Some(false)
            );
        }
    }

    #[test]
    fn malformed_settings_fallback_and_reserialization_keep_opt_out() {
        let raw =
            serde_json::json!({"rate_limiting":"invalid", "anonymous_telemetry_enabled":false});
        let decoded = AppSettings::from_json(raw.clone());
        assert_eq!(decoded.anonymous_telemetry_enabled, Some(false));
        assert_eq!(
            decoded.to_json_merged(&raw)["anonymous_telemetry_enabled"],
            false
        );
    }

    #[tokio::test]
    async fn set_anonymous_telemetry_enabled_rewrites_only_its_own_key() {
        // A malformed unrelated section must survive the write untouched: a
        // whole-document decode would reset it (and everything else) to
        // defaults.
        let mut locked = settings_row("kept.example.com");
        locked.data["rate_limiting"] = serde_json::json!("not-an-object");
        let mut written = locked.clone();
        written.data["anonymous_telemetry_enabled"] = serde_json::json!(false);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results(vec![
                    vec![locked],
                    vec![written.clone()],
                    vec![written.clone()],
                    vec![written],
                ])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        let stored = svc
            .set_anonymous_telemetry_enabled(false)
            .await
            .expect("telemetry preference saved");
        assert_eq!(stored, Some(false));
        drop(svc);

        let statements = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log();
        let update_sql = statements
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .find(|sql| sql.starts_with("UPDATE "))
            .expect("settings update statement");
        assert!(
            update_sql.contains(r#""anonymous_telemetry_enabled":false"#),
            "{update_sql}"
        );
        assert!(update_sql.contains("kept.example.com"), "{update_sql}");
        assert!(update_sql.contains("not-an-object"), "{update_sql}");
    }

    #[tokio::test]
    async fn set_private_server_rewrites_only_its_own_key() {
        let mut locked = settings_row("kept.example.com");
        locked.data["rate_limiting"] = serde_json::json!("not-an-object");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results(vec![vec![locked.clone()], vec![locked]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        // An address alone: publishing `enabled` would reach other tests.
        let (before, after) = svc
            .set_private_server(PrivateServerChange {
                enabled: None,
                public_address: Some(Some(" 203.0.113.7 ".to_string())),
            })
            .await
            .expect("private server setting saved");
        assert_eq!(before, PrivateServerSettings::default());
        assert_eq!(after.public_address.as_deref(), Some("203.0.113.7"));
        drop(svc);

        let update_sql = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .find(|sql| sql.starts_with("UPDATE "))
            .expect("settings update statement");
        assert!(update_sql.contains("203.0.113.7"), "{update_sql}");
        assert!(update_sql.contains("kept.example.com"), "{update_sql}");
        assert!(update_sql.contains("not-an-object"), "{update_sql}");
    }

    /// What the change leaves out comes from the locked row, not from what
    /// the caller last read.
    #[tokio::test]
    async fn set_private_server_keeps_what_the_change_does_not_name() {
        let mut stored = settings_row("kept.example.com");
        stored.data["private_server"] =
            serde_json::json!({"enabled": false, "public_address": "203.0.113.7"});
        let db = MockDatabase::new(DatabaseBackend::Sqlite)
            .append_query_results(vec![vec![stored.clone()], vec![stored]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let (before, after) = svc
            .set_private_server(PrivateServerChange {
                enabled: Some(false),
                public_address: None,
            })
            .await
            .expect("private server setting saved");
        assert_eq!(after, before);
        assert_eq!(after.public_address.as_deref(), Some("203.0.113.7"));
    }

    #[tokio::test]
    async fn an_unusable_public_address_is_refused_before_the_database() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Sqlite).into_connection());
        let svc = ConfigService::new(test_config(), db);
        let error = svc
            .set_private_server(PrivateServerChange {
                enabled: Some(true),
                public_address: Some(Some("127.0.0.1".to_string())),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, ConfigServiceError::InvalidPublicAddress { .. }),
            "{error}"
        );
    }

    /// The bootstrap marker is read from the raw document: a malformed
    /// unrelated section must not hide it and re-grant a consent the
    /// operator has since withdrawn.
    #[tokio::test]
    async fn bootstrap_telemetry_consent_reads_its_marker_past_a_malformed_section() {
        let mut row = settings_row("kept.example.com");
        row.data["rate_limiting"] = serde_json::json!("not-an-object");
        row.data["cloud"]["telemetry_enabled"] = serde_json::json!(false);
        row.data["cloud"]["telemetry_consent_bootstrapped"] = serde_json::json!(true);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results(vec![vec![row]])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        assert!(svc
            .grant_bootstrap_telemetry_consent()
            .await
            .expect("an already-applied consent is not an error")
            .is_none());
        drop(svc);

        let statements = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log();
        assert!(!statements
            .iter()
            .flat_map(|transaction| transaction.statements())
            .any(|statement| statement.to_string().starts_with("UPDATE ")));
    }

    /// Granting writes only the two telemetry keys: a malformed unrelated
    /// section and every other setting survive untouched.
    #[tokio::test]
    async fn bootstrap_telemetry_consent_writes_only_its_own_keys() {
        let mut locked = settings_row("kept.example.com");
        locked.data["rate_limiting"] = serde_json::json!("not-an-object");
        locked.data["cloud"]["backups_enabled"] = serde_json::json!(true);
        let mut written = locked.clone();
        written.data["cloud"]["telemetry_enabled"] = serde_json::json!(true);
        written.data["cloud"]["telemetry_consent_bootstrapped"] = serde_json::json!(true);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results(vec![
                    vec![locked],
                    vec![written.clone()],
                    vec![written.clone()],
                    vec![written],
                ])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        svc.grant_bootstrap_telemetry_consent()
            .await
            .expect("bootstrap consent applied")
            .expect("first bootstrap grants the consent");
        drop(svc);

        let statements = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log();
        let update_sql = statements
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .find(|sql| sql.starts_with("UPDATE "))
            .expect("settings update statement");
        assert!(
            update_sql.contains(r#""telemetry_enabled":true"#),
            "{update_sql}"
        );
        assert!(
            update_sql.contains(r#""telemetry_consent_bootstrapped":true"#),
            "{update_sql}"
        );
        assert!(
            update_sql.contains(r#""backups_enabled":true"#),
            "{update_sql}"
        );
        assert!(update_sql.contains("kept.example.com"), "{update_sql}");
        assert!(update_sql.contains("not-an-object"), "{update_sql}");
    }

    #[tokio::test]
    async fn agent_sandbox_getter_ignores_malformed_unrelated_settings() {
        let mut row = settings_row("example.test");
        let mut sandbox = AgentSandboxSettings::default();
        sandbox.providers.insert(
            "codex_cli".into(),
            crate::ProviderConfig {
                auth_type: "subscription".into(),
                credentials_encrypted: Some("encrypted-test-token".into()),
                ..Default::default()
            },
        );
        row.data["agent_sandbox"] = serde_json::to_value(sandbox).expect("sandbox JSON");
        row.data["preview_domain"] = serde_json::json!(false);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[row]])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db);

        let loaded = service
            .get_agent_sandbox_settings()
            .await
            .expect("valid scoped settings");

        assert_eq!(
            loaded
                .provider_config("codex_cli")
                .credentials_encrypted
                .as_deref(),
            Some("encrypted-test-token")
        );
    }

    #[tokio::test]
    async fn agent_sandbox_getter_rejects_a_malformed_present_section() {
        let mut row = settings_row("example.test");
        row.data["agent_sandbox"] = serde_json::json!("malformed-secret-must-not-leak");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[row]])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db);

        let error = service
            .get_agent_sandbox_settings()
            .await
            .expect_err("malformed section");

        assert!(matches!(
            error,
            ConfigServiceError::MalformedSettingsSection {
                section: "agent_sandbox"
            }
        ));
        assert!(!error.to_string().contains("malformed-secret"));
    }

    #[tokio::test]
    async fn agent_sandbox_getter_defaults_only_when_row_or_section_is_absent() {
        let row_without_section = settings::Model {
            id: 1,
            data: serde_json::json!({"unrelated": true}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        for rows in [vec![], vec![row_without_section]] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([rows])
                    .into_connection(),
            );
            let service = ConfigService::new(test_config(), db);
            let loaded = service
                .get_agent_sandbox_settings()
                .await
                .expect("absent section default");
            assert!(loaded.providers.is_empty());
            assert_eq!(
                loaded.default_provider,
                AgentSandboxSettings::default().default_provider
            );
        }
    }

    async fn allowed_node_ids_from(
        data: serde_json::Value,
    ) -> Result<Option<Vec<i32>>, ConfigServiceError> {
        let row = settings::Model {
            id: 1,
            data,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[row]])
                .into_connection(),
        );
        ConfigService::new(test_config(), db)
            .get_sandbox_allowed_node_ids()
            .await
    }

    #[tokio::test]
    async fn allow_list_survives_malformed_unrelated_settings() {
        // The whole-document decode fails here and would fall back to the
        // default ("every node"); the allow-list must still be read.
        let mut row = settings_row("example.test");
        row.data["preview_domain"] = serde_json::json!(false);
        row.data["agent_sandbox"]["providers"] = serde_json::json!("not-a-map");
        row.data["agent_sandbox"]["allowed_node_ids"] = serde_json::json!([3, 7]);
        assert!(AppSettings::from_json(row.data.clone())
            .agent_sandbox
            .allowed_node_ids
            .is_none());

        assert_eq!(
            allowed_node_ids_from(row.data).await.expect("allow-list"),
            Some(vec![3, 7])
        );
    }

    #[tokio::test]
    async fn malformed_allow_list_fails_closed() {
        for malformed in [
            serde_json::json!("3,7"),
            serde_json::json!([3, "seven"]),
            serde_json::json!({"ids": [3]}),
        ] {
            let error = allowed_node_ids_from(serde_json::json!({
                "agent_sandbox": {"allowed_node_ids": malformed}
            }))
            .await
            .expect_err("a malformed allow-list must not read as 'every node'");
            assert!(matches!(
                error,
                ConfigServiceError::MalformedSettingsSection {
                    section: "agent_sandbox.allowed_node_ids"
                }
            ));
        }
    }

    #[tokio::test]
    async fn absent_or_null_allow_list_allows_every_node() {
        for data in [
            serde_json::json!({"unrelated": true}),
            serde_json::json!({"agent_sandbox": {}}),
            serde_json::json!({"agent_sandbox": {"allowed_node_ids": null}}),
        ] {
            assert_eq!(allowed_node_ids_from(data).await.expect("default"), None);
        }
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<settings::Model>::new()])
                .into_connection(),
        );
        assert_eq!(
            ConfigService::new(test_config(), db)
                .get_sandbox_allowed_node_ids()
                .await
                .expect("no settings row"),
            None
        );
    }

    #[test]
    fn locked_provider_rebase_rejects_stale_and_forged_credentials() {
        let mut locked = AppSettings::default();
        locked.agent_sandbox.providers.insert(
            "replaced".into(),
            crate::ProviderConfig {
                auth_type: "subscription".into(),
                credentials_encrypted: Some("new-ciphertext".into()),
                extra: serde_json::json!({"credential_verified": true}),
                ..Default::default()
            },
        );
        locked.agent_sandbox.providers.insert(
            "omitted".into(),
            crate::ProviderConfig {
                auth_type: "api_key".into(),
                credentials_encrypted: Some("omitted-ciphertext".into()),
                extra: serde_json::json!({"credential_verified": true}),
                ..Default::default()
            },
        );
        let mut incoming = AppSettings::default();
        incoming.agent_sandbox.providers.insert(
            "replaced".into(),
            crate::ProviderConfig {
                auth_type: "api_key".into(),
                credentials_encrypted: Some("old-ciphertext".into()),
                extra: serde_json::json!({"credential_verified": false, "custom": 1}),
                ..Default::default()
            },
        );
        incoming.agent_sandbox.providers.insert(
            "new".into(),
            crate::ProviderConfig {
                credentials_encrypted: Some("forged-ciphertext".into()),
                extra: serde_json::json!({"credential_verified": true}),
                ..Default::default()
            },
        );
        preserve_provider_credential_proof(&mut incoming, &locked);
        let replaced = &incoming.agent_sandbox.providers["replaced"];
        assert_eq!(replaced.auth_type, "subscription");
        assert_eq!(
            replaced.credentials_encrypted.as_deref(),
            Some("new-ciphertext")
        );
        assert_eq!(replaced.extra["credential_verified"], true);
        assert_eq!(replaced.extra["custom"], 1);
        assert_eq!(
            incoming.agent_sandbox.providers["omitted"]
                .credentials_encrypted
                .as_deref(),
            Some("omitted-ciphertext")
        );
        let new_provider = &incoming.agent_sandbox.providers["new"];
        assert_eq!(new_provider.credentials_encrypted, None);
        assert!(new_provider.extra.get("credential_verified").is_none());

        // A credential deleted by the dedicated endpoint must not be restored
        // by a bulk payload prepared before that deletion.
        let mut deleted = locked.clone();
        deleted.agent_sandbox.providers.insert(
            "replaced".into(),
            crate::ProviderConfig {
                auth_type: "api_key".into(),
                credentials_encrypted: None,
                extra: serde_json::json!({}),
                ..Default::default()
            },
        );
        let mut stale = incoming;
        stale
            .agent_sandbox
            .providers
            .get_mut("replaced")
            .expect("provider")
            .credentials_encrypted = Some("old-ciphertext".into());
        preserve_provider_credential_proof(&mut stale, &deleted);
        let after_deletion = &stale.agent_sandbox.providers["replaced"];
        assert_eq!(after_deletion.credentials_encrypted, None);
        assert!(after_deletion.extra.get("credential_verified").is_none());
    }

    #[tokio::test]
    async fn bulk_update_uses_locked_credential_and_publishes_rebased_cache() {
        let mut locked = settings_row("old.example.com");
        let mut locked_settings = AppSettings::from_json(locked.data.clone());
        locked_settings.plugin_installation_reporting_enabled = true;
        locked_settings.anonymous_telemetry_enabled = Some(false);
        locked_settings.private_server.enabled = true;
        locked_settings.agent_sandbox.providers.insert(
            "codex_cli".into(),
            crate::ProviderConfig {
                auth_type: "subscription".into(),
                credentials_encrypted: Some("replacement".into()),
                extra: serde_json::json!({"credential_verified": true}),
                ..Default::default()
            },
        );
        locked.data = locked_settings.to_json();
        let db = MockDatabase::new(DatabaseBackend::Sqlite)
            .append_query_results(vec![
                vec![locked.clone()],
                vec![locked.clone()],
                vec![locked.clone()],
                vec![locked],
            ])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();
        let db = Arc::new(db);
        let svc = ConfigService::new(test_config(), db.clone());
        let mut incoming = AppSettings {
            preview_domain: "new.example.com".into(),
            ..AppSettings::default()
        };
        incoming.agent_sandbox.providers.insert(
            "codex_cli".into(),
            crate::ProviderConfig {
                auth_type: "api_key".into(),
                credentials_encrypted: Some("stale".into()),
                extra: serde_json::json!({"credential_verified": false}),
                ..Default::default()
            },
        );
        svc.update_settings(incoming).await.expect("bulk update");
        let cached = svc.get_settings().await.expect("rebased cache");
        assert_eq!(cached.preview_domain, "new.example.com");
        assert!(cached.plugin_installation_reporting_enabled);
        assert_eq!(cached.anonymous_telemetry_enabled, Some(false));
        assert!(cached.private_server.enabled);
        let provider = &cached.agent_sandbox.providers["codex_cli"];
        assert_eq!(provider.auth_type, "subscription");
        assert_eq!(
            provider.credentials_encrypted.as_deref(),
            Some("replacement")
        );
        assert_eq!(provider.extra["credential_verified"], true);
        drop(svc);
        let statements = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log();
        let update_sql = statements
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .find(|sql| sql.starts_with("UPDATE "))
            .expect("settings update statement");
        assert!(update_sql.contains("replacement"), "{update_sql}");
        assert!(
            update_sql.contains("plugin_installation_reporting_enabled"),
            "{update_sql}"
        );
        // Matched as a quoted JSON *value* so the assertion stays about the
        // forged ciphertext: unrelated field names legitimately contain
        // "stale" as a substring (e.g. `geo.stale_lookup_days`).
        assert!(!update_sql.contains(r#""stale""#), "{update_sql}");
    }

    /// The race the geo section actually has two writers for: the refresh job
    /// records a check through `update_geo_settings` while an admin's settings
    /// PUT, built from the 5s-cached snapshot, is already in flight. The PUT
    /// touched nothing geo-related, so neither the job's metadata nor the
    /// stored license key may come back to the pre-race values.
    #[tokio::test]
    async fn settings_save_cannot_clobber_the_refresh_jobs_recorded_geo_state() {
        // What both writers started from: no metadata, no key.
        let stale_snapshot = AppSettings::from_json(settings_row("example.test").data);
        assert_eq!(stale_snapshot.geo, crate::GeoSettings::default());

        // The job (and a concurrent key save) committed first, so this is what
        // the row holds by the time the PUT takes the lock.
        let checked_at = Utc::now();
        let mut locked = settings_row("example.test");
        let mut locked_settings = AppSettings::from_json(locked.data.clone());
        locked_settings.geo.source = Some(crate::GEO_SOURCE_MAXMIND_OFFICIAL.to_string());
        locked_settings.geo.build_epoch = Some(1_767_225_600);
        locked_settings.geo.last_refreshed_at = Some(checked_at);
        locked_settings.geo.last_check_at = Some(checked_at);
        locked_settings.geo.last_check_status = Some(crate::GEO_CHECK_STATUS_OK.to_string());
        locked_settings.geo.maxmind_license_key_encrypted =
            Some("just-saved-ciphertext".to_string());
        locked.data = locked_settings.to_json();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results(vec![
                    vec![locked.clone()],
                    vec![locked.clone()],
                    vec![locked.clone()],
                    vec![locked.clone()],
                ])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        // The admin's payload: an unrelated field changed, geo carried
        // forward verbatim out of the stale snapshot.
        let mut incoming = stale_snapshot.clone();
        incoming.preview_domain = "new.example.test".into();
        incoming.geo.last_check_status = Some(crate::GEO_CHECK_STATUS_ERROR.to_string());
        incoming.geo.last_error = Some("a failure the client invented".to_string());

        svc.update_settings(incoming).await.expect("settings save");

        let cached = svc.get_settings().await.expect("rebased settings");
        assert_eq!(cached.preview_domain, "new.example.test");
        assert_eq!(
            cached.geo.source.as_deref(),
            Some(crate::GEO_SOURCE_MAXMIND_OFFICIAL)
        );
        assert_eq!(cached.geo.build_epoch, Some(1_767_225_600));
        assert_eq!(
            cached.geo.last_check_status.as_deref(),
            Some(crate::GEO_CHECK_STATUS_OK)
        );
        assert_eq!(cached.geo.last_error, None);
        assert!(cached.geo.last_check_at.is_some());
        assert_eq!(
            cached.geo.maxmind_license_key_encrypted.as_deref(),
            Some("just-saved-ciphertext"),
            "a save that never touched the key must not revert it"
        );

        drop(svc);
        let statements = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log();
        let update_sql = statements
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .find(|sql| sql.starts_with("UPDATE "))
            .expect("settings update statement");
        assert!(update_sql.contains("just-saved-ciphertext"), "{update_sql}");
        assert!(
            !update_sql.contains("a failure the client invented"),
            "{update_sql}"
        );
    }

    /// The counterpart: a request that *did* submit a key must still store it,
    /// otherwise the rebase above would make the field unwritable.
    #[tokio::test]
    async fn settings_save_that_submitted_a_license_key_replaces_the_stored_one() {
        let mut locked = settings_row("example.test");
        let mut locked_settings = AppSettings::from_json(locked.data.clone());
        locked_settings.geo.maxmind_license_key_encrypted = Some("previous".to_string());
        locked.data = locked_settings.to_json();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results(vec![
                    vec![locked.clone()],
                    vec![locked.clone()],
                    vec![locked.clone()],
                    vec![locked.clone()],
                ])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        // What the handler produces for a submitted key: ciphertext in place
        // and the intent declared explicitly.
        let mut incoming = AppSettings::from_json(settings_row("example.test").data);
        incoming.geo.maxmind_license_key_encrypted = Some("rotated-ciphertext".to_string());
        svc.update_settings_with_geo_intent(incoming, GeoLicenseKeyIntent::Set)
            .await
            .expect("settings save");

        assert_eq!(
            svc.get_settings()
                .await
                .expect("settings")
                .geo
                .maxmind_license_key_encrypted
                .as_deref(),
            Some("rotated-ciphertext")
        );

        // And clearing it is honoured rather than treated as an omission.
        let mut cleared = AppSettings::from_json(locked.data.clone());
        cleared.geo.maxmind_license_key_encrypted = None;
        preserve_geo_recorded_state(
            &mut cleared,
            &AppSettings::from_json(locked.data),
            GeoLicenseKeyIntent::Cleared,
        );
        assert_eq!(cleared.geo.maxmind_license_key_encrypted, None);
    }

    /// The refresh job's write is unattended and fires on a timer, so it must
    /// touch nothing but `geo` — a document it cannot fully parse must never
    /// become `AppSettings::default()` (which would silently reset MFA
    /// requirements, security headers, rate limits and IP trust).
    #[tokio::test]
    async fn geo_update_rewrites_only_the_geo_key_of_the_settings_document() {
        let mut settings = AppSettings {
            preview_domain: "keep.example.test".into(),
            require_mfa_for_admins: true,
            ..AppSettings::default()
        };
        settings.rate_limiting.enabled = true;
        let mut document = settings.to_json();
        // A sub-document `AppSettings` does not own, plus a key it does own
        // but whose stored shape it could not deserialize.
        if let Some(object) = document.as_object_mut() {
            object.insert(
                "admin_gate".to_string(),
                serde_json::json!({"allowed_ips": ["203.0.113.7"]}),
            );
            object.insert(
                "security_headers".to_string(),
                serde_json::json!("not the shape AppSettings expects"),
            );
        }
        let row = settings::Model {
            id: 1,
            data: document,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                // Locked read, then the row Sea-ORM re-selects after UPDATE.
                .append_query_results(vec![vec![row.clone()], vec![row]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        let updated = svc
            .update_geo_settings(|geo| {
                geo.last_check_status = Some(crate::GEO_CHECK_STATUS_OK.to_string());
                geo.build_epoch = Some(1_767_225_600);
            })
            .await
            .expect("record the geo check");
        assert_eq!(
            updated.last_check_status.as_deref(),
            Some(crate::GEO_CHECK_STATUS_OK)
        );

        drop(svc);
        let statements = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log();
        let update_sql = statements
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .find(|sql| sql.starts_with("UPDATE "))
            .expect("geo update statement");
        assert!(update_sql.contains("keep.example.test"), "{update_sql}");
        assert!(update_sql.contains("203.0.113.7"), "{update_sql}");
        assert!(
            update_sql.contains("not the shape AppSettings expects"),
            "an unparsable unrelated key must survive byte-for-byte: {update_sql}"
        );
        assert!(update_sql.contains("1767225600"), "{update_sql}");
    }

    /// A `geo` section that will not deserialize is reported instead of being
    /// overwritten with defaults, which would discard the stored license key.
    #[tokio::test]
    async fn geo_update_refuses_to_overwrite_a_malformed_geo_section() {
        let mut document = AppSettings::default().to_json();
        if let Some(object) = document.as_object_mut() {
            object.insert(
                GEO_SETTINGS_KEY.to_string(),
                serde_json::json!("not an object"),
            );
        }
        let row = settings::Model {
            id: 1,
            data: document,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = MockDatabase::new(DatabaseBackend::Sqlite)
            .append_query_results(vec![vec![row]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));

        let error = svc
            .update_geo_settings(|geo| geo.build_epoch = Some(1))
            .await
            .expect_err("a malformed section must be reported, not reset");
        assert!(matches!(
            error,
            ConfigServiceError::MalformedSettingsSection { section: "geo" }
        ));
    }

    #[tokio::test]
    async fn late_bulk_cache_publish_cannot_restore_snapshot_after_credential_invalidation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings_row("authoritative.example.com")]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let started_generation = svc.settings_cache.read().await.generation;
        svc.invalidate_settings_cache().await;
        let stale = AppSettings {
            preview_domain: "stale.example.com".into(),
            ..AppSettings::default()
        };
        assert!(
            !svc.publish_committed_settings_if_current(
                started_generation,
                private_server::published_changes(),
                stale
            )
            .await
        );
        assert_eq!(
            svc.get_settings()
                .await
                .expect("authoritative cache")
                .preview_domain,
            "authoritative.example.com"
        );
    }

    fn settings_row_with_cluster_ca(
        cert_pem: Option<&str>,
        encrypted_key: Option<&str>,
    ) -> settings::Model {
        let mut app_settings = AppSettings::default();
        app_settings.multi_node.cluster_ca_cert_pem = cert_pem.map(ToString::to_string);
        app_settings.multi_node.cluster_ca_key_encrypted = encrypted_key.map(ToString::to_string);
        settings::Model {
            id: 1,
            data: app_settings.to_json(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn bulk_settings_save_preserves_authoritative_ca_and_join_token() {
        for submitted in [None, Some("stale-or-client-supplied")] {
            let mut locked =
                settings_row_with_cluster_ca(Some("authoritative-cert"), Some("authoritative-key"));
            let mut locked_settings = AppSettings::from_json(locked.data.clone());
            locked_settings.multi_node.join_token_hash = Some("authoritative-token-hash".into());
            locked.data = locked_settings.to_json();
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Sqlite)
                    .append_query_results([
                        vec![locked.clone()],
                        vec![locked.clone()],
                        vec![locked.clone()],
                    ])
                    .append_exec_results([sea_orm::MockExecResult {
                        last_insert_id: 1,
                        rows_affected: 1,
                    }])
                    .into_connection(),
            );
            let service = ConfigService::new(test_config(), db.clone());
            let mut incoming = AppSettings {
                preview_domain: "updated.example.test".into(),
                ..Default::default()
            };
            incoming.multi_node.cluster_ca_cert_pem = submitted.map(str::to_string);
            incoming.multi_node.cluster_ca_key_encrypted = submitted.map(str::to_string);
            incoming.multi_node.join_token_hash = submitted.map(str::to_string);
            service
                .update_settings(incoming)
                .await
                .expect("unrelated settings save");
            let saved = service.get_settings().await.unwrap();
            assert_eq!(saved.preview_domain, "updated.example.test");
            assert_eq!(
                saved.multi_node.cluster_ca_cert_pem.as_deref(),
                Some("authoritative-cert")
            );
            assert_eq!(
                saved.multi_node.cluster_ca_key_encrypted.as_deref(),
                Some("authoritative-key")
            );
            assert_eq!(
                saved.multi_node.join_token_hash.as_deref(),
                Some("authoritative-token-hash")
            );
            drop(service);
            let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
            let sql = transactions
                .iter()
                .flat_map(|t| t.statements())
                .map(ToString::to_string)
                .find(|sql| sql.starts_with("UPDATE "))
                .expect("saved settings SQL");
            assert!(sql.contains("authoritative-cert") && sql.contains("authoritative-key"));
            assert!(!sql.contains("stale-or-client-supplied"));
        }
    }

    #[tokio::test]
    async fn bulk_settings_save_rejects_malformed_unrelated_field_before_touching_cluster_trust() {
        let mut row =
            settings_row_with_cluster_ca(Some("authoritative-cert"), Some("authoritative-key"));
        row.data["multi_node"]["join_token_hash"] = serde_json::json!("authoritative-hash");
        row.data["preview_domain"] = serde_json::json!(42);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results([[row.clone()], [row.clone()], [row]])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db.clone());

        let error = service
            .update_settings(AppSettings::default())
            .await
            .expect_err("malformed stored settings must abort the bulk save");
        assert!(
            matches!(
                error,
                ConfigServiceError::MalformedSettingsSection {
                    section: "settings"
                }
            ),
            "unexpected settings-save error: {error:?}"
        );
        drop(service);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert!(transactions
            .iter()
            .flat_map(|transaction| transaction.statements())
            .all(|statement| !statement.to_string().starts_with("UPDATE ")));
    }

    /// The setting is committed and published in one step that a settings
    /// load cannot interleave with: while one holds the cache, nothing is
    /// committed yet, so it cannot publish the old value over the new one.
    /// Stores an address only: publishing `enabled` would reach other tests.
    #[tokio::test]
    async fn the_private_server_setting_commits_under_the_settings_cache_guard() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping private server test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("private server test database failed: {error}"),
        };
        let service = Arc::new(ConfigService::new(test_config(), database.db.clone()));
        service
            .update_settings(service.get_settings().await.expect("settings"))
            .await
            .expect("a settings row");
        let stored = || async {
            let row = settings::Entity::find_by_id(1)
                .one(database.db.as_ref())
                .await
                .expect("read the row")
                .expect("a settings row");
            PrivateServerSettings::from_document(&row.data).public_address
        };

        let loading = service.settings_cache.read().await;
        let saving = tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .set_private_server(PrivateServerChange {
                        enabled: None,
                        public_address: Some(Some("203.0.113.7".to_string())),
                    })
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(stored().await, None, "committed while a load was running");
        drop(loading);
        saving.await.expect("task").expect("save");
        assert_eq!(stored().await.as_deref(), Some("203.0.113.7"));
    }

    #[tokio::test]
    async fn env_migration_ledger_survives_settings_saves_and_stays_out_of_the_api() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping env migration ledger test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("env migration ledger test database failed: {error}"),
        };
        let service = ConfigService::new(test_config(), database.db.clone());

        assert!(service
            .env_migration_ledger()
            .await
            .expect("fresh ledger")
            .handled
            .is_empty());
        service
            .record_env_migrations_handled(&["LETSENCRYPT_MODE"])
            .await
            .expect("record first variable");
        service
            .record_env_migrations_handled(&["TEMPS_OTEL_RATE_LIMIT", "LETSENCRYPT_MODE"])
            .await
            .expect("record more variables");
        service
            .record_env_migrations_handled(&[])
            .await
            .expect("an empty list is a no-op");

        // An admin save of the whole settings document, built from what the
        // API returns, must not drop the ledger.
        let mut settings = service.get_settings().await.expect("settings");
        settings.letsencrypt.environment = "production".to_string();
        service
            .update_settings(settings.clone())
            .await
            .expect("admin settings save");
        assert!(
            settings
                .to_json()
                .get(crate::ENV_MIGRATION_LEDGER_KEY)
                .is_none(),
            "the ledger must not be part of the settings API document"
        );

        let ledger = service.env_migration_ledger().await.expect("ledger");
        assert_eq!(
            ledger.handled.into_iter().collect::<Vec<_>>(),
            vec![
                "LETSENCRYPT_MODE".to_string(),
                "TEMPS_OTEL_RATE_LIMIT".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn a_malformed_env_migration_ledger_is_reported_and_treated_as_empty_at_boot() {
        let mut row = settings_row("preserved.example.test");
        row.data[crate::ENV_MIGRATION_LEDGER_KEY] = serde_json::json!({ "handled": 7 });
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results([[row.clone()], [row]])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db);

        let error = service
            .env_migration_ledger()
            .await
            .expect_err("a malformed ledger must be an error");
        assert!(
            matches!(
                error,
                ConfigServiceError::MalformedSettingsSection {
                    section: crate::ENV_MIGRATION_LEDGER_KEY
                }
            ),
            "unexpected ledger error: {error:?}"
        );
        assert!(service
            .env_migration_ledger_or_empty()
            .await
            .handled
            .is_empty());
    }

    /// A revision covers what a reader sees, so a rotated credential leaves it
    /// unchanged. A save merged onto a document read before the rotation
    /// (masked secrets restored from it) must not write the old credential
    /// back because the client's revision still matches (#2081).
    #[tokio::test]
    async fn a_save_merged_onto_a_document_older_than_the_row_is_refused() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping stale merge base test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("stale merge base test database failed: {error}"),
        };
        let service = ConfigService::new(test_config(), database.db.clone());
        // Like the handler's: what a reader sees, here without the password.
        fn visible(settings: &AppSettings) -> String {
            temps_core::revision::document_revision(&serde_json::json!({
                "preview_domain": settings.preview_domain,
                "registry": settings.docker_registry.registry_url,
            }))
        }
        let mut initial = service.get_settings_uncached().await.expect("read");
        initial.docker_registry.password = Some("before-rotation".to_string());
        service
            .update_settings(initial)
            .await
            .expect("store a password");
        let base = service.get_settings_uncached().await.expect("merge base");

        let mut rotated = base.clone();
        rotated.docker_registry.password = Some("after-rotation".to_string());
        service.update_settings(rotated).await.expect("rotate");
        let revision = visible(&service.get_settings_uncached().await.expect("read"));
        assert_eq!(
            revision,
            visible(&base),
            "a rotation leaves the revision as it was"
        );

        let base_for_unconditional = base.clone();
        let mut stale = base.clone();
        stale.preview_domain = "mine.example.test".to_string();
        let check = |merge_base: AppSettings| SettingsRevisionCheck {
            expected: Some(revision.clone()),
            revision_of: visible,
            merge_base: Some(merge_base),
        };
        match service
            .update_settings_checked(
                stale,
                GeoLicenseKeyIntent::Unchanged,
                TrustedPrivateNetworksIntent::Unchanged,
                TrustedProxyRangesIntent::Unchanged,
                Some(check(base)),
                None,
                &temps_core::Clearance::Settled,
            )
            .await
        {
            Err(ConfigServiceError::StaleRevision(stale)) => {
                assert!(stale.resource.contains("saved again"), "{stale}")
            }
            Err(other) => panic!("expected a stale merge base to be refused, got {other}"),
            Ok(_) => panic!("a save merged onto a stale document was written"),
        }
        let stored = service.get_settings_uncached().await.expect("read");
        assert_eq!(
            stored.docker_registry.password.as_deref(),
            Some("after-rotation"),
            "the rotation is kept"
        );

        // The same save without an expected revision is refused too: the
        // fields its client did not send still come from the older document.
        let mut unconditional = base_for_unconditional.clone();
        unconditional.preview_domain = "mine.example.test".to_string();
        let refused = service
            .update_settings_checked(
                unconditional,
                GeoLicenseKeyIntent::Unchanged,
                TrustedPrivateNetworksIntent::Unchanged,
                TrustedProxyRangesIntent::Unchanged,
                Some(SettingsRevisionCheck {
                    expected: None,
                    ..check(base_for_unconditional)
                }),
                None,
                &temps_core::Clearance::Settled,
            )
            .await;
        assert!(
            matches!(refused, Err(ConfigServiceError::MergeBaseMoved)),
            "an unconditional save merged onto a stale document was not refused"
        );
        assert_eq!(
            service
                .get_settings_uncached()
                .await
                .expect("read")
                .docker_registry
                .password
                .as_deref(),
            Some("after-rotation"),
            "the rotation is still kept"
        );

        // Merged onto the current row, the same change is saved.
        let mut fresh = stored.clone();
        fresh.preview_domain = "mine.example.test".to_string();
        service
            .update_settings_checked(
                fresh,
                GeoLicenseKeyIntent::Unchanged,
                TrustedPrivateNetworksIntent::Unchanged,
                TrustedProxyRangesIntent::Unchanged,
                Some(check(stored)),
                None,
                &temps_core::Clearance::Settled,
            )
            .await
            .expect("a save on the current row");
    }

    /// ADR-136: changing the external URL is refused while approvals are on.
    /// They are turned on here between the handler's check and the write,
    /// which waits for that to commit and then writes nothing.
    #[tokio::test]
    async fn settings_nobody_was_asked_about_are_not_saved_once_approvals_are_on() {
        use sea_orm::{ConnectionTrait, TransactionTrait};
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping settings approval test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("settings approval test database failed: {error}"),
        };
        let service = Arc::new(ConfigService::new(test_config(), database.db.clone()));
        let before = service.get_settings_uncached().await.expect("read");
        let turning_on = database.db.begin().await.expect("begin");
        turning_on
            .execute_unprepared("UPDATE approval_settings SET enabled = true")
            .await
            .expect("turn approvals on");
        let saving = tokio::spawn({
            let service = service.clone();
            let mut wanted = before.clone();
            wanted.external_url = Some("https://elsewhere.example.test".to_string());
            async move {
                service
                    .update_settings_checked(
                        wanted,
                        GeoLicenseKeyIntent::Unchanged,
                        TrustedPrivateNetworksIntent::Unchanged,
                        TrustedProxyRangesIntent::Unchanged,
                        None,
                        None,
                        &temps_core::Clearance::NotAsked {
                            action: "change_external_url",
                        },
                    )
                    .await
                    .map(|_| ())
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!saving.is_finished(), "the save did not wait");
        turning_on.commit().await.expect("commit");
        let saved = saving.await.expect("join");
        assert!(
            matches!(saved, Err(ConfigServiceError::Clearance(_))),
            "{saved:?}"
        );
        assert_eq!(
            service
                .get_settings_uncached()
                .await
                .expect("read")
                .external_url,
            before.external_url
        );
    }

    #[tokio::test]
    async fn a_worker_turns_cluster_dns_on_once_unless_an_operator_decided() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping cluster DNS integration test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("cluster DNS test database failed: {error}"),
        };
        let service = ConfigService::new(test_config(), database.db.clone());

        assert!(service
            .enable_cluster_dns_for_worker()
            .await
            .expect("first worker"));
        assert!(
            service
                .get_settings()
                .await
                .expect("settings after first worker")
                .cluster_dns
                .enabled
        );
        assert!(!service
            .enable_cluster_dns_for_worker()
            .await
            .expect("second worker"));

        // An operator turns it off; the next worker leaves it off.
        service
            .update_settings_section("cluster_dns", |dns: &mut crate::ClusterDnsSettings| {
                *dns = crate::ClusterDnsSettings::after_operator_save(
                    &dns.clone(),
                    &crate::ClusterDnsSettings {
                        enabled: false,
                        operator_chosen: false,
                    },
                );
            })
            .await
            .expect("operator turns cluster DNS off");
        assert!(!service
            .enable_cluster_dns_for_worker()
            .await
            .expect("worker after the operator's choice"));
        let stored = service
            .get_settings()
            .await
            .expect("settings after the operator's choice")
            .cluster_dns;
        assert!(!stored.enabled);
        assert!(stored.operator_chosen);
    }

    #[tokio::test]
    async fn join_token_writes_survive_stale_bulk_settings_saves() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping join-token integration test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("join-token test database failed: {error}"),
        };
        let service = ConfigService::new(test_config(), database.db.clone());
        let stale_bulk_document = service.get_settings().await.expect("initial settings");

        service
            .set_join_token_hash(Some("new-token-hash".into()))
            .await
            .expect("generate join token");
        let generated = settings::Entity::find_by_id(1)
            .one(database.db.as_ref())
            .await
            .expect("read generated token")
            .expect("settings row");
        assert_eq!(
            AppSettings::from_json(generated.data)
                .multi_node
                .join_token_hash
                .as_deref(),
            Some("new-token-hash")
        );

        service
            .update_settings(stale_bulk_document.clone())
            .await
            .expect("stale bulk save after token creation");
        assert_eq!(
            service
                .get_settings()
                .await
                .expect("settings after stale save")
                .multi_node
                .join_token_hash
                .as_deref(),
            Some("new-token-hash")
        );

        service
            .set_join_token_hash(None)
            .await
            .expect("revoke join token");
        service
            .update_settings(stale_bulk_document)
            .await
            .expect("stale bulk save after token revocation");
        let revoked = settings::Entity::find_by_id(1)
            .one(database.db.as_ref())
            .await
            .expect("read revoked token")
            .expect("settings row");
        assert_eq!(
            AppSettings::from_json(revoked.data)
                .multi_node
                .join_token_hash,
            None
        );
    }

    #[tokio::test]
    async fn preview_gateway_settings_change_only_through_their_own_write_path() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping preview gateway settings test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("preview gateway settings test database failed: {error}"),
        };
        let service = ConfigService::new(test_config(), database.db.clone());
        let stale_bulk_document = service.get_settings().await.expect("initial settings");
        assert!(stale_bulk_document.preview_gateway.enabled);

        let saved = service
            .update_preview_gateway_settings(|gateway| {
                gateway.enabled = false;
                gateway.host_port = 18_090;
            })
            .await
            .expect("disable the preview gateway");
        assert!(!saved.enabled);
        assert_eq!(saved.host_port, 18_090);

        // A settings-page save built before the change does not revert it,
        // and one that sets the section itself does not change it.
        service
            .update_settings(stale_bulk_document.clone())
            .await
            .expect("stale bulk save");
        let mut rewrite = stale_bulk_document;
        rewrite.preview_gateway.enabled = true;
        rewrite.preview_gateway.image = "registry.example.test/gateway:other".into();
        service
            .update_settings(rewrite)
            .await
            .expect("bulk save that sets the gateway section");

        let stored = settings::Entity::find_by_id(1)
            .one(database.db.as_ref())
            .await
            .expect("read settings")
            .expect("settings row");
        let gateway = AppSettings::from_json(stored.data).preview_gateway;
        assert!(
            !gateway.enabled,
            "a generic settings save re-enabled the gateway"
        );
        assert_eq!(gateway.host_port, 18_090);
        assert!(
            gateway.image.is_empty(),
            "a generic settings save changed the gateway image to {}",
            gateway.image
        );
    }

    #[tokio::test]
    async fn preview_gateway_write_rejects_a_malformed_section_without_overwriting_it() {
        let mut row = settings_row("preserved.example.test");
        row.data["preview_gateway"] = serde_json::json!({ "enabled": "sometimes" });
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results([[row]])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db.clone());

        let error = service
            .update_preview_gateway_settings(|gateway| gateway.enabled = false)
            .await
            .expect_err("a malformed preview gateway section must abort the write");
        assert!(
            matches!(
                error,
                ConfigServiceError::MalformedSettingsSection {
                    section: "preview_gateway"
                }
            ),
            "unexpected preview gateway write error: {error:?}"
        );
        drop(service);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert!(transactions
            .iter()
            .flat_map(|transaction| transaction.statements())
            .all(|statement| !statement.to_string().starts_with("UPDATE ")));
    }

    #[tokio::test]
    async fn healthcheck_defaults_change_only_through_their_own_write_path() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping healthcheck settings test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("healthcheck settings test database failed: {error}"),
        };
        let service = ConfigService::new(test_config(), database.db.clone());
        let stale_bulk_document = service.get_settings().await.expect("initial settings");
        assert_eq!(
            stale_bulk_document.managed_service_healthchecks,
            crate::ManagedServiceHealthcheckSettings::default(),
            "nothing is overridden by default"
        );

        let saved = service
            .update_managed_service_healthcheck_settings(|h| {
                h.interval_secs = Some(60);
                h.retries = Some(4);
            })
            .await
            .expect("save the healthcheck defaults");
        assert_eq!(saved.interval_secs, Some(60));

        // A settings-page save from before the change neither reverts the
        // section nor, when it sets the section itself, changes it.
        let mut rewrite = stale_bulk_document;
        rewrite.managed_service_healthchecks.interval_secs = Some(5);
        service
            .update_settings(rewrite)
            .await
            .expect("bulk save that sets the healthcheck section");
        let stored = service
            .get_settings()
            .await
            .expect("settings after the saves");
        assert_eq!(stored.managed_service_healthchecks, saved);
    }

    #[tokio::test]
    async fn the_agent_proxy_listener_changes_only_through_its_own_write_path() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping agent proxy settings test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("agent proxy settings test database failed: {error}"),
        };
        let service = ConfigService::new(test_config(), database.db.clone());
        let stale = service.get_settings().await.expect("initial settings");
        assert_eq!(
            stale.vault_agent_proxy,
            crate::VaultAgentProxySettings::default()
        );
        assert!(!stale.vault_agent_proxy.enabled);

        let saved = service
            .update_vault_agent_proxy_settings(|proxy| {
                proxy.enabled = true;
                proxy.port = 7555;
            })
            .await
            .expect("save the agent proxy settings");
        assert!(saved.enabled);

        // A settings-page save built before the change neither closes the
        // listener nor, when it sets the section itself, opens or moves it.
        service
            .update_settings(stale.clone())
            .await
            .expect("stale bulk save");
        let mut rewrite = stale;
        rewrite.vault_agent_proxy.port = 1;
        service.update_settings(rewrite).await.expect("bulk save");
        let stored = settings::Entity::find_by_id(1)
            .one(database.db.as_ref())
            .await
            .expect("read settings")
            .expect("settings row");
        let stored = AppSettings::from_json(stored.data);
        assert_eq!(stored.vault_agent_proxy, saved);

        // An unrelated malformed section does not reset it to the default.
        let mut document = AppSettings::default().to_json();
        document["vault_agent_proxy"] = serde_json::to_value(&saved).unwrap();
        document["kv"] = serde_json::json!("not an object");
        assert_eq!(AppSettings::from_json(document).vault_agent_proxy, saved);
    }

    #[tokio::test]
    async fn kv_and_blob_container_names_change_only_through_their_own_write_path() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping KV/Blob settings test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("KV/Blob settings test database failed: {error}"),
        };
        let service = ConfigService::new(test_config(), database.db.clone());
        let stale_bulk_document = service.get_settings().await.expect("initial settings");
        assert!(stale_bulk_document.kv.container_name.is_empty());
        assert!(stale_bulk_document.blob.container_name.is_empty());

        let kv = service
            .update_kv_settings(|kv| kv.container_name = "redis-temps-kv-staging".into())
            .await
            .expect("save the KV container name");
        let blob = service
            .update_blob_settings(|blob| blob.container_name = "rustfs-files".into())
            .await
            .expect("save the Blob container name");
        assert_eq!(kv.container_name, "redis-temps-kv-staging");
        assert_eq!(blob.container_name, "rustfs-files");

        // A settings-page save built before the change neither reverts the
        // names nor, when it sets them itself, changes them.
        service
            .update_settings(stale_bulk_document.clone())
            .await
            .expect("stale bulk save");
        let mut rewrite = stale_bulk_document;
        rewrite.kv.container_name = "redis-rewritten".into();
        rewrite.blob.container_name = "rustfs-rewritten".into();
        service
            .update_settings(rewrite)
            .await
            .expect("bulk save that sets the KV and Blob sections");

        let stored = settings::Entity::find_by_id(1)
            .one(database.db.as_ref())
            .await
            .expect("read settings")
            .expect("settings row");
        let stored = AppSettings::from_json(stored.data);
        assert_eq!(stored.kv.container_name, "redis-temps-kv-staging");
        assert_eq!(stored.blob.container_name, "rustfs-files");

        // Resetting writes the empty default back.
        let reset = service
            .update_kv_settings(|kv| kv.container_name.clear())
            .await
            .expect("reset the KV container name");
        assert!(reset.container_name.is_empty());
    }

    /// ADR 066 I10: `PUT /settings/shield` is the only way the platform
    /// Shield settings change, so its audit entry records every change.
    #[tokio::test]
    async fn shield_settings_change_only_through_their_own_write_path() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping Shield settings test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("Shield settings test database failed: {error}"),
        };
        let service = ConfigService::new(test_config(), database.db.clone());
        let stale_bulk_document = service.get_settings().await.expect("initial settings");
        assert!(stale_bulk_document.shield.share_observations);

        let saved = service
            .update_shield_settings(crate::UpdateShieldSettingsRequest {
                share_observations: Some(false),
                auto_ban: Some(crate::UpdateShieldAutoBanRequest {
                    probe_threshold: Some(8),
                    ..Default::default()
                }),
            })
            .await
            .expect("save the Shield settings");
        assert!(!saved.share_observations);

        // An invalid change writes nothing: not the valid half of it, and
        // not the row's time of change.
        let row = || async {
            settings::Entity::find_by_id(1)
                .one(database.db.as_ref())
                .await
                .expect("read settings")
                .expect("settings row")
        };
        let before = row().await;
        let refused = service
            .update_shield_settings(crate::UpdateShieldSettingsRequest {
                share_observations: Some(true),
                auto_ban: Some(crate::UpdateShieldAutoBanRequest {
                    backoff_multiplier: Some(0),
                    ..Default::default()
                }),
            })
            .await;
        assert!(matches!(
            refused,
            Err(ConfigServiceError::InvalidConfiguration { ref details })
                if details.contains("backoff_multiplier")
        ));
        let after = row().await;
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(after.data, before.data);

        let mut rewrite = stale_bulk_document;
        rewrite.shield.share_observations = true;
        service
            .update_settings(rewrite)
            .await
            .expect("bulk save that sets the Shield section");
        let stored = settings::Entity::find_by_id(1)
            .one(database.db.as_ref())
            .await
            .expect("read settings")
            .expect("settings row");
        let stored = AppSettings::from_json(stored.data).shield;
        assert!(!stored.share_observations);
        assert_eq!(stored.auto_ban.probe_threshold, 8);
        assert_eq!(stored.auto_ban.backoff_multiplier, 24);
    }

    #[tokio::test]
    async fn kv_write_rejects_a_malformed_section_without_overwriting_it() {
        let mut row = settings_row("preserved.example.test");
        row.data["kv"] = serde_json::json!({ "container_name": 7 });
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results([[row]])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db.clone());

        let error = service
            .update_kv_settings(|kv| kv.container_name = "redis-x".into())
            .await
            .expect_err("a malformed KV section must abort the write");
        assert!(
            matches!(
                error,
                ConfigServiceError::MalformedSettingsSection { section: "kv" }
            ),
            "unexpected KV write error: {error:?}"
        );
        drop(service);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert!(transactions
            .iter()
            .flat_map(|transaction| transaction.statements())
            .all(|statement| !statement.to_string().starts_with("UPDATE ")));
    }

    #[tokio::test]
    async fn join_token_write_rejects_malformed_multi_node_without_overwriting_settings() {
        let mut row = settings_row("preserved.example.test");
        row.data["multi_node"] = serde_json::json!(["invalid"]);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results([[row]])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db.clone());

        let error = service
            .set_join_token_hash(Some("new-token-hash".into()))
            .await
            .expect_err("malformed multi-node settings must abort token write");
        assert!(matches!(
            error,
            ConfigServiceError::MalformedSettingsSection {
                section: "multi_node"
            }
        ));
        drop(service);
        let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert!(transactions
            .iter()
            .flat_map(|transaction| transaction.statements())
            .all(|statement| !statement.to_string().starts_with("UPDATE ")));
    }

    fn update_and_insert_sql(db: Arc<DbConnection>) -> Vec<String> {
        Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log()
            .iter()
            .flat_map(|t| t.statements())
            // Postgres escapes the JSON's quotes in the logged literal.
            .map(|statement| statement.to_string().replace('\\', ""))
            .filter(|sql| sql.starts_with("UPDATE ") || sql.starts_with("INSERT "))
            .collect()
    }

    /// ADR-048: the placement allow-list write touches only its own key and
    /// keeps every other setting as stored.
    #[tokio::test]
    async fn sandbox_allow_list_write_updates_only_its_key() {
        for (allowed, expected) in [
            (Some(vec![0, 3]), r#""allowed_node_ids":[0,3]"#),
            (None, r#""allowed_node_ids":null"#),
        ] {
            let mut row = settings_row("keep.example.test");
            row.data["agent_sandbox"]["allowed_node_ids"] = serde_json::json!([7]);
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    // Locked read, then UPDATE ... RETURNING.
                    .append_query_results([[row.clone()], [row]])
                    .into_connection(),
            );
            let service = ConfigService::new(test_config(), db.clone());

            service
                .set_sandbox_allowed_node_ids(allowed.clone())
                .await
                .expect("save allow-list");
            drop(service);

            let sql = update_and_insert_sql(db);
            assert_eq!(sql.len(), 1, "{sql:?}");
            assert!(sql[0].starts_with("UPDATE "), "{}", sql[0]);
            assert!(sql[0].contains(expected), "{allowed:?}: {}", sql[0]);
            assert!(sql[0].contains("keep.example.test"), "{}", sql[0]);
            assert!(!sql[0].contains(r#""allowed_node_ids":[7]"#), "{}", sql[0]);
        }
    }

    #[tokio::test]
    async fn sandbox_allow_list_write_creates_the_settings_row_when_missing() {
        let mut created = AppSettings::default();
        created.agent_sandbox.allowed_node_ids = Some(vec![0]);
        let created_row = settings::Model {
            id: 1,
            data: created.to_json(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<settings::Model>::new()])
                // INSERT ... RETURNING.
                .append_query_results([[created_row]])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db.clone());

        service
            .set_sandbox_allowed_node_ids(Some(vec![0]))
            .await
            .expect("create settings with the allow-list");
        drop(service);

        let sql = update_and_insert_sql(db);
        assert_eq!(sql.len(), 1, "{sql:?}");
        assert!(sql[0].starts_with("INSERT "), "{}", sql[0]);
        assert!(sql[0].contains(r#""allowed_node_ids":[0]"#), "{}", sql[0]);
    }

    /// A stored `agent_sandbox` that is not an object is reported, not
    /// replaced (that would reset every other sandbox setting).
    #[tokio::test]
    async fn sandbox_allow_list_write_refuses_a_malformed_section() {
        for malformed in [
            serde_json::json!(["not", "an", "object"]),
            serde_json::json!({ "agent_sandbox": "not an object" }),
        ] {
            let row = settings::Model {
                id: 1,
                data: malformed.clone(),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([[row]])
                    .into_connection(),
            );
            let service = ConfigService::new(test_config(), db.clone());

            let error = service
                .set_sandbox_allowed_node_ids(Some(vec![0]))
                .await
                .expect_err("malformed settings must not be overwritten");
            assert!(
                matches!(
                    error,
                    ConfigServiceError::MalformedSettingsSection {
                        section: "agent_sandbox"
                    }
                ),
                "{malformed}: {error:?}"
            );
            drop(service);
            assert!(update_and_insert_sql(db).is_empty(), "{malformed}");
        }
    }

    /// A settings-page save built from a snapshot taken before the
    /// allow-list changed must not revert it: the locked row's value wins.
    #[tokio::test]
    async fn bulk_settings_save_preserves_the_sandbox_allow_list() {
        let mut locked = settings_row("old.example.test");
        locked.data["agent_sandbox"]["allowed_node_ids"] = serde_json::json!([0, 3]);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results([vec![locked.clone()], vec![locked.clone()], vec![locked]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db.clone());
        let mut stale = AppSettings {
            preview_domain: "new.example.test".into(),
            ..Default::default()
        };
        stale.agent_sandbox.allowed_node_ids = None;

        service
            .update_settings(stale)
            .await
            .expect("unrelated settings save");
        let saved = service.get_settings().await.expect("saved settings");
        assert_eq!(saved.preview_domain, "new.example.test");
        assert_eq!(saved.agent_sandbox.allowed_node_ids, Some(vec![0, 3]));
        drop(service);

        let sql = update_and_insert_sql(db);
        let update = sql
            .iter()
            .find(|s| s.starts_with("UPDATE "))
            .expect("settings update");
        assert!(update.contains(r#""allowed_node_ids":[0,3]"#), "{update}");
    }

    fn retention_row(data: serde_json::Value) -> settings::Model {
        settings::Model {
            id: 1,
            data,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn retention_policy_survives_an_unrelated_malformed_section() {
        // `preview_domain: 42` makes the whole document undecodable, which
        // `get_settings` turns into the defaults. The sweep must still see the
        // 730-day events window and "keep addresses" that were saved.
        let row = retention_row(serde_json::json!({
            "preview_domain": 42,
            "analytics_retention": {
                "events_days": 730,
                "unreferenced_ip_days": null,
            },
            "observability_retention": { "proxy_logs_days": 90 },
        }));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row]])
            .into_connection();
        let service = ConfigService::new(test_config(), Arc::new(db));

        let policy = service.get_retention_policy().await.expect("policy");

        assert_eq!(policy.analytics.events_days, 730);
        assert_eq!(policy.analytics.unreferenced_ip_days, None);
        assert_eq!(policy.proxy_logs_days, 90);
    }

    #[tokio::test]
    async fn a_malformed_retention_section_is_an_error_not_a_default() {
        let row = retention_row(serde_json::json!({
            "analytics_retention": { "events_days": "forever" },
        }));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row]])
            .into_connection();
        let service = ConfigService::new(test_config(), Arc::new(db));

        let error = service
            .get_retention_policy()
            .await
            .expect_err("the pass must be skipped");

        assert!(
            matches!(
                error,
                ConfigServiceError::MalformedSettingsSection {
                    section: "analytics_retention"
                }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn retention_policy_defaults_apply_only_when_nothing_was_saved() {
        let empty = retention_row(serde_json::json!({}));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![empty], Vec::<settings::Model>::new()])
            .into_connection();
        let service = ConfigService::new(test_config(), Arc::new(db));

        let sections_absent = service.get_retention_policy().await.expect("policy");
        let no_row = service.get_retention_policy().await.expect("policy");

        for policy in [sections_absent, no_row] {
            assert_eq!(policy.analytics, AnalyticsRetentionSettings::default());
            assert_eq!(
                policy.proxy_logs_days,
                ObservabilityRetentionSettings::default().proxy_logs_days
            );
        }
    }

    #[tokio::test]
    async fn the_ip_hold_is_derived_from_the_locked_proxy_log_window() {
        // The caller's snapshot may be older than the row this save locks: the
        // window it lowers is the one stored, not the one it last read.
        let mut locked = settings_row("old.example.test");
        locked.data["observability_retention"] = serde_json::json!({ "proxy_logs_days": 90 });
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results([vec![locked.clone()], vec![locked.clone()], vec![locked]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db.clone());
        let mut lowered = AppSettings {
            preview_domain: "new.example.test".into(),
            ..Default::default()
        };
        lowered.observability_retention.proxy_logs_days = 7;
        // A client-supplied hold is replaced, never trusted.
        lowered.analytics_retention.ip_hold_until = Some(Utc::now() + chrono::Duration::days(1));

        service
            .update_settings(lowered)
            .await
            .expect("settings save lowering the window");
        let saved = service.get_settings().await.expect("saved settings");

        let hold = saved
            .analytics_retention
            .ip_hold_until
            .expect("lowering the window from 90 days holds addresses");
        let held_for = hold - Utc::now();
        assert!(
            held_for > chrono::Duration::days(90)
                && held_for <= chrono::Duration::days(91) + chrono::Duration::minutes(1),
            "held for the locked 90-day window plus the lookup slack, got {held_for}"
        );
    }

    #[tokio::test]
    async fn initialize_cluster_ca_material_persists_first_complete_pair() {
        let empty = settings_row_with_cluster_ca(None, None);
        let persisted = settings_row_with_cluster_ca(Some("generated-cert"), Some("generated-key"));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[empty], [persisted]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();
        let service = ConfigService::new(test_config(), Arc::new(db));

        let material = service
            .initialize_cluster_ca_material(
                "generated-cert".to_string(),
                "generated-key".to_string(),
            )
            .await
            .expect("first complete cluster CA pair should be persisted");

        assert_eq!(material.0, "generated-cert");
        assert_eq!(material.1, "generated-key");
    }

    #[tokio::test]
    async fn initialize_cluster_ca_material_reuses_existing_pair() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[settings_row_with_cluster_ca(
                Some("existing-cert"),
                Some("existing-key"),
            )]])
            .into_connection();
        let service = ConfigService::new(test_config(), Arc::new(db));

        let material = service
            .initialize_cluster_ca_material("racing-cert".to_string(), "racing-key".to_string())
            .await
            .expect("existing cluster CA should win initialization race");

        assert_eq!(material.0, "existing-cert");
        assert_eq!(material.1, "existing-key");
    }

    #[tokio::test]
    async fn initialize_cluster_ca_material_rejects_partial_state() {
        for row in [
            settings_row_with_cluster_ca(Some("orphan-cert"), None),
            settings_row_with_cluster_ca(None, Some("orphan-key")),
        ] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[row]])
                .into_connection();
            let service = ConfigService::new(test_config(), Arc::new(db));

            let error = service
                .initialize_cluster_ca_material(
                    "generated-cert".to_string(),
                    "generated-key".to_string(),
                )
                .await
                .expect_err("partial CA state must require operator recovery");

            assert!(matches!(
                error,
                ConfigServiceError::InvalidConfiguration { details }
                    if details.contains("refusing automatic replacement")
            ));
        }
    }

    #[tokio::test]
    async fn rotate_cluster_ca_material_replaces_pair_and_revokes_tokens() {
        let existing = temps_core::node_pki::generate_cluster_ca()
            .expect("test cluster CA generation should succeed");
        let expected = temps_core::node_pki::ca_fingerprint_sha256(&existing.cert_pem)
            .expect("test cluster CA fingerprint should succeed");
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                [settings_row_with_cluster_ca(
                    Some(&existing.cert_pem),
                    Some("existing-encrypted-key"),
                )],
                [settings_row_with_cluster_ca(
                    Some("replacement-cert"),
                    Some("replacement-encrypted-key"),
                )],
            ])
            .append_exec_results([
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 3,
                },
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 3,
                },
            ])
            .into_connection();
        let service = ConfigService::new(test_config(), Arc::new(db));

        let result = service
            .rotate_cluster_ca_material(
                &expected,
                "replacement-cert".to_string(),
                "replacement-encrypted-key".to_string(),
            )
            .await
            .expect("matching expected root should rotate atomically");

        assert_eq!(result.previous_fingerprint, expected);
        assert_eq!(result.revoked_enrollment_tokens, 3);
    }

    #[tokio::test]
    async fn rotate_cluster_ca_material_rejects_stale_fingerprint() {
        let existing = temps_core::node_pki::generate_cluster_ca()
            .expect("test cluster CA generation should succeed");
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[settings_row_with_cluster_ca(
                Some(&existing.cert_pem),
                Some("existing-encrypted-key"),
            )]])
            .into_connection();
        let service = ConfigService::new(test_config(), Arc::new(db));

        let error = service
            .rotate_cluster_ca_material(
                "stale-fingerprint",
                "replacement-cert".to_string(),
                "replacement-encrypted-key".to_string(),
            )
            .await
            .expect_err("stale operator state must not replace the active root");

        assert!(matches!(
            error,
            ConfigServiceError::ClusterCaFingerprintMismatch
        ));
    }

    fn timescale_policy_row(
        hypertable_name: &str,
        proc_name: &str,
        interval_seconds: i64,
    ) -> BTreeMap<String, Value> {
        BTreeMap::from([
            (
                "hypertable_name".to_string(),
                Value::String(Some(Box::new(hypertable_name.to_string()))),
            ),
            (
                "proc_name".to_string(),
                Value::String(Some(Box::new(proc_name.to_string()))),
            ),
            (
                "interval_seconds".to_string(),
                Value::BigInt(Some(interval_seconds)),
            ),
        ])
    }

    fn count_row(count: i64) -> BTreeMap<String, Value> {
        BTreeMap::from([("num_items".to_string(), Value::BigInt(Some(count)))])
    }

    fn network_config_row(
        subnet_prefix_len: i32,
        control_plane_compute_cidr: Option<&str>,
    ) -> network_config::Model {
        network_config::Model {
            id: 1,
            compute_pool_cidr: "10.240.0.0/16".to_string(),
            subnet_prefix_len,
            transport: "vxlan".to_string(),
            vxlan_vni: 42,
            vxlan_port: 4789,
            underlay_mtu: 1500,
            control_plane_compute_cidr: control_plane_compute_cidr.map(str::to_string),
            control_plane_underlay_address: Some("10.200.4.1".to_string()),
            control_plane_overlay_ready: control_plane_compute_cidr.is_some(),
            control_plane_setup_generation: 1,
            wireguard_enabled: false,
            wireguard_cidr: "10.201.0.0/16".into(),
            wireguard_port: 51820,
            control_plane_wg_public_key: None,
            control_plane_wg_endpoint: None,
            node_api_port: None,
            mesh_hub_node_id: None,
            mesh_hub_control_plane: false,
            compute_pool_confirmed_at: None,
            docker_network_name: "temps0".into(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn cluster_network_state_counts_control_plane_and_worker_allocations() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[network_config_row(24, Some("10.240.0.0/24"))]])
                .append_query_results([[count_row(2)]])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db);

        let state = svc
            .get_cluster_network_state()
            .await
            .expect("valid cluster network state should load");

        assert_eq!(state.compute_pool_cidr, "10.240.0.0/16");
        assert_eq!(state.subnet_prefix_len, 24);
        assert_eq!(state.allocation_count, 3);
    }

    #[tokio::test]
    async fn cluster_network_state_requires_the_singleton_row() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<network_config::Model>::new()])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));

        let error = svc
            .get_cluster_network_state()
            .await
            .expect_err("a missing singleton must be reported");

        assert!(matches!(
            error,
            ConfigServiceError::InvalidConfiguration { details }
                if details.contains("singleton row is missing")
        ));
    }

    #[tokio::test]
    async fn cluster_network_state_rejects_an_invalid_prefix() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[network_config_row(300, None)]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));

        let error = svc
            .get_cluster_network_state()
            .await
            .expect_err("an out-of-range prefix must be rejected");

        assert!(matches!(
            error,
            ConfigServiceError::InvalidConfiguration { details }
                if details.contains("outside the supported u8 range")
        ));
    }

    #[tokio::test]
    async fn cluster_network_state_propagates_database_errors() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom(
                "network configuration unavailable".to_string(),
            )])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));

        let error = svc
            .get_cluster_network_state()
            .await
            .expect_err("database errors must remain typed");

        assert!(matches!(error, ConfigServiceError::Database(_)));
    }

    #[test]
    fn compression_policy_sql_uses_an_integer_interval_and_idempotent_replace() {
        let sql = compression_policy_sql("proxy_logs", 24);
        assert!(sql.contains("remove_compression_policy('proxy_logs', if_exists => TRUE)"));
        assert!(sql.contains("make_interval(hours => 24)"));
        assert!(sql.contains("if_not_exists => TRUE"));
    }

    #[test]
    fn retention_policy_sql_uses_an_integer_interval_and_idempotent_replace() {
        let sql = retention_policy_sql("otel_spans", 90);
        assert!(sql.contains("remove_retention_policy('otel_spans', if_exists => TRUE)"));
        assert!(sql.contains("make_interval(days => 90)"));
        assert!(sql.contains("if_not_exists => TRUE"));
    }

    #[test]
    fn timescale_policy_rows_map_to_ui_units() {
        let rows = vec![
            TimescalePolicyRow {
                hypertable_name: "service_metrics".into(),
                proc_name: "policy_retention".into(),
                interval_seconds: 14 * SECONDS_PER_DAY,
            },
            TimescalePolicyRow {
                hypertable_name: "service_metrics_hourly".into(),
                proc_name: "policy_retention".into(),
                interval_seconds: 90 * SECONDS_PER_DAY,
            },
            TimescalePolicyRow {
                hypertable_name: "service_metrics_daily".into(),
                proc_name: "policy_retention".into(),
                interval_seconds: 730 * SECONDS_PER_DAY,
            },
            TimescalePolicyRow {
                hypertable_name: "proxy_logs".into(),
                proc_name: "policy_compression".into(),
                interval_seconds: 24 * SECONDS_PER_HOUR,
            },
            TimescalePolicyRow {
                hypertable_name: "otel_spans".into(),
                proc_name: "policy_compression".into(),
                interval_seconds: 12 * SECONDS_PER_HOUR,
            },
            TimescalePolicyRow {
                hypertable_name: "proxy_logs".into(),
                proc_name: "policy_retention".into(),
                interval_seconds: 30 * SECONDS_PER_DAY,
            },
            TimescalePolicyRow {
                hypertable_name: "otel_spans".into(),
                proc_name: "policy_retention".into(),
                interval_seconds: 60 * SECONDS_PER_DAY,
            },
            TimescalePolicyRow {
                hypertable_name: "otel_log_events".into(),
                proc_name: "policy_retention".into(),
                interval_seconds: 45 * SECONDS_PER_DAY,
            },
            TimescalePolicyRow {
                hypertable_name: "otel_metrics".into(),
                proc_name: "policy_retention".into(),
                interval_seconds: 90 * SECONDS_PER_DAY,
            },
        ];

        assert_eq!(
            policies_from_rows(rows),
            EffectiveTelemetryPolicies {
                metrics_raw_days: Some(14),
                metrics_hourly_days: Some(90),
                metrics_daily_years: Some(2),
                proxy_logs_compression_hours: Some(24),
                otel_spans_compression_hours: Some(12),
                proxy_logs_retention_days: Some(30),
                otel_spans_retention_days: Some(60),
                otel_logs_retention_days: Some(45),
                otel_metrics_retention_days: Some(90),
            }
        );
    }

    #[test]
    fn timescale_policy_rows_ignore_unknown_or_non_positive_intervals() {
        let rows = vec![
            TimescalePolicyRow {
                hypertable_name: "proxy_logs".into(),
                proc_name: "policy_compression".into(),
                interval_seconds: 0,
            },
            TimescalePolicyRow {
                hypertable_name: "unknown_table".into(),
                proc_name: "policy_retention".into(),
                interval_seconds: 30 * SECONDS_PER_DAY,
            },
        ];

        assert_eq!(
            policies_from_rows(rows),
            EffectiveTelemetryPolicies::default()
        );
    }

    #[test]
    fn timescale_policy_rows_do_not_round_partial_years() {
        let policies = policies_from_rows(vec![TimescalePolicyRow {
            hypertable_name: "service_metrics_daily".into(),
            proc_name: "policy_retention".into(),
            interval_seconds: 500 * SECONDS_PER_DAY,
        }]);

        assert_eq!(policies.metrics_daily_years, None);
    }

    #[tokio::test]
    async fn effective_policy_query_reads_timescale_metadata_without_telemetry_scan() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[
                    timescale_policy_row("proxy_logs", "policy_compression", 24 * SECONDS_PER_HOUR),
                    timescale_policy_row("otel_metrics", "policy_retention", 90 * SECONDS_PER_DAY),
                ]])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        let policies = svc
            .get_effective_telemetry_policies()
            .await
            .expect("Timescale metadata query should map active jobs");

        assert_eq!(policies.proxy_logs_compression_hours, Some(24));
        assert_eq!(policies.otel_metrics_retention_days, Some(90));
        drop(svc);
        let statements = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log();
        let sql = statements[0].statements()[0].to_string();
        assert!(sql.contains("timescaledb_information.jobs"));
        assert!(sql.contains("hypertable_schema = current_schema()"));
        assert!(!sql.contains("FROM proxy_logs"));
        assert!(!sql.contains("FROM otel_metrics"));
    }

    #[tokio::test]
    async fn monitored_service_count_matches_scraper_predicates() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[count_row(4)]])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        assert_eq!(svc.count_monitored_services().await.unwrap(), 4);
        drop(svc);
        let statements = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log();
        let sql = statements[0].statements()[0].to_string();
        assert!(sql.contains("metrics_enabled"));
        assert!(sql.contains("status"));
        assert!(sql.contains("running"));
    }

    // The proxy reads settings on the per-request hot path, so get_settings()
    // must serve from the in-memory cache and NOT hit the DB every call.
    #[tokio::test]
    async fn get_settings_serves_from_cache_after_first_load() {
        // Queue exactly ONE query result. A second DB read (cache miss) would
        // find no queued result and return AppSettings::default() instead.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row("cached.example.com")]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));

        let first = svc.get_settings().await.expect("first get_settings");
        assert_eq!(first.preview_domain, "cached.example.com");

        // Second call must return the SAME cached value despite no second
        // queued query result — proving it did not touch the DB.
        let second = svc.get_settings().await.expect("second get_settings");
        assert_eq!(
            second.preview_domain, "cached.example.com",
            "second call must be served from cache, not a fresh (empty) DB read"
        );
    }

    #[tokio::test]
    async fn external_tls_policy_reads_persisted_installation_metadata() {
        for (value, expected) in [
            (None, false),
            (Some(serde_json::json!(false)), false),
            (Some(serde_json::json!(true)), true),
        ] {
            let mut row = settings_row("apps.example.com");
            // Unrelated corrupt settings must not erase setup's TLS owner.
            row.data["rate_limiting"] = serde_json::json!("malformed");
            if let Some(value) = value {
                row.data["external_tls"] = value;
            }
            let rewritten = AppSettings::from_json(row.data.clone()).to_json_merged(&row.data);
            assert_eq!(rewritten.get("external_tls"), row.data.get("external_tls"));
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[row]])
                .into_connection();
            let service = ConfigService::new(test_config(), Arc::new(db));
            assert_eq!(service.external_tls_enabled().await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn external_tls_policy_rejects_corrupt_metadata_and_database_errors() {
        let mut row = settings_row("apps.example.com");
        row.data["external_tls"] = serde_json::json!("true");
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[row]])
            .into_connection();
        let service = ConfigService::new(test_config(), Arc::new(db));
        assert!(matches!(
            service.external_tls_enabled().await,
            Err(ConfigServiceError::InvalidConfiguration { .. })
        ));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("database unavailable".to_string())])
            .into_connection();
        let service = ConfigService::new(test_config(), Arc::new(db));
        assert!(matches!(
            service.external_tls_enabled().await,
            Err(ConfigServiceError::ExternalTlsSettingDatabase { .. })
        ));
    }

    // Admin updates must take effect immediately (write-through), not after TTL.
    #[tokio::test]
    async fn update_settings_refreshes_cache_write_through() {
        // 1 query result for the initial get; update_settings does a find_by_id
        // (returns the existing row) then an UPDATE exec.
        // Over-provision query results so the test asserts on cache behavior,
        // not on update_settings' exact internal query count: initial
        // get_settings, then update_settings' existence check, plus slack.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                vec![settings_row("old.example.com")],
                vec![settings_row("old.example.com")],
                vec![settings_row("old.example.com")],
                vec![settings_row("old.example.com")],
            ])
            .append_exec_results(vec![
                sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                },
                sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                },
            ])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));

        // Prime cache.
        assert_eq!(
            svc.get_settings().await.unwrap().preview_domain,
            "old.example.com"
        );

        // Write a new value.
        let updated = AppSettings {
            preview_domain: "new.example.com".to_string(),
            ..AppSettings::default()
        };
        svc.update_settings(updated).await.expect("update_settings");

        // get_settings must now return the new value WITHOUT another DB read
        // (no further query results are queued) — i.e. served from the
        // write-through-refreshed cache.
        assert_eq!(
            svc.get_settings().await.unwrap().preview_domain,
            "new.example.com",
            "update_settings must write through to the cache"
        );
    }

    #[tokio::test]
    async fn update_settings_applies_changed_observability_compression_policies() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                vec![settings_row("logs.example.com")],
                vec![settings_row("logs.example.com")],
                vec![settings_row("logs.example.com")],
            ])
            // proxy policy, span policy, settings row update
            .append_exec_results(vec![
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                },
            ])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let mut updated = AppSettings::default();
        updated.observability_compression.proxy_logs_after_hours = 12;
        updated.observability_compression.otel_spans_after_hours = 48;

        svc.update_settings(updated.clone())
            .await
            .expect("changed compression policies should be applied transactionally");

        let cached = svc.get_settings().await.expect("updated settings cache");
        assert_eq!(
            cached.observability_compression,
            updated.observability_compression
        );
    }

    #[tokio::test]
    async fn update_settings_recreates_a_missing_live_policy_even_when_json_matches() {
        let current = AppSettings::default();
        let live_rows = vec![
            timescale_policy_row(
                "service_metrics",
                "policy_retention",
                i64::from(current.monitoring.retention_raw_days) * SECONDS_PER_DAY,
            ),
            timescale_policy_row(
                "service_metrics_hourly",
                "policy_retention",
                i64::from(current.monitoring.retention_hourly_days) * SECONDS_PER_DAY,
            ),
            timescale_policy_row(
                "service_metrics_daily",
                "policy_retention",
                i64::from(current.monitoring.retention_daily_years) * 365 * SECONDS_PER_DAY,
            ),
            // proxy_logs compression is intentionally missing.
            timescale_policy_row(
                "otel_spans",
                "policy_compression",
                i64::from(current.observability_compression.otel_spans_after_hours)
                    * SECONDS_PER_HOUR,
            ),
            timescale_policy_row(
                "proxy_logs",
                "policy_retention",
                i64::from(current.observability_retention.proxy_logs_days) * SECONDS_PER_DAY,
            ),
            timescale_policy_row(
                "otel_spans",
                "policy_retention",
                i64::from(current.observability_retention.otel_spans_days) * SECONDS_PER_DAY,
            ),
            timescale_policy_row(
                "otel_log_events",
                "policy_retention",
                i64::from(current.observability_retention.otel_logs_days) * SECONDS_PER_DAY,
            ),
            timescale_policy_row(
                "otel_metrics",
                "policy_retention",
                i64::from(current.observability_retention.otel_metrics_days) * SECONDS_PER_DAY,
            ),
        ];
        let row = settings_row("localhost");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([live_rows])
                .append_query_results([[row.clone()], [row]])
                .append_exec_results([
                    sea_orm::MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    sea_orm::MockExecResult {
                        last_insert_id: 1,
                        rows_affected: 1,
                    },
                ])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        svc.update_settings(current)
            .await
            .expect("missing live policy should be recreated");

        drop(svc);
        let statements = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log();
        let sql = statements
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(sql.contains("add_compression_policy"));
        assert!(sql.contains("proxy_logs"));
    }

    #[tokio::test]
    async fn compression_policy_errors_include_table_and_requested_delay() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_errors(vec![sea_orm::DbErr::Custom("Timescale job error".into())])
            .into_connection();

        let error = replace_compression_policy(&db, "otel_spans", 12)
            .await
            .expect_err("policy error should be returned");

        assert!(matches!(
            error,
            ConfigServiceError::CompressionPolicyUpdate {
                table: "otel_spans",
                after_hours: 12,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn update_settings_applies_changed_observability_retention_policies() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                vec![settings_row("retention.example.com")],
                vec![settings_row("retention.example.com")],
                vec![settings_row("retention.example.com")],
            ])
            // Four telemetry retention policies, then the settings row update.
            .append_exec_results(vec![
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                };
                5
            ])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let mut updated = AppSettings::default();
        updated.observability_retention.proxy_logs_days = 14;
        updated.observability_retention.otel_spans_days = 60;
        updated.observability_retention.otel_logs_days = 45;
        updated.observability_retention.otel_metrics_days = 30;

        svc.update_settings(updated.clone())
            .await
            .expect("changed retention policies should be applied transactionally");

        let cached = svc.get_settings().await.expect("updated settings cache");
        assert_eq!(
            cached.observability_retention,
            updated.observability_retention
        );
    }

    #[tokio::test]
    async fn retention_policy_errors_include_table_and_requested_window() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_errors(vec![sea_orm::DbErr::Custom("Timescale job error".into())])
            .into_connection();

        let error = replace_retention_policy(&db, "otel_log_events", 45)
            .await
            .expect_err("policy error should be returned");

        assert!(matches!(
            error,
            ConfigServiceError::RetentionPolicyUpdate {
                table: "otel_log_events",
                after_days: 45,
                ..
            }
        ));
    }

    // A settings_change NOTIFY must force the next get_settings() to re-read
    // from the DB instead of serving the stale cached snapshot (the whole point
    // of the cross-process invalidation path; the listener calls this method).
    #[tokio::test]
    async fn invalidate_settings_cache_forces_db_reread() {
        // Two DIFFERENT query results: the first get_settings() consumes "v1"
        // and caches it; after invalidation the second get_settings() consumes
        // "v2". If invalidation failed, the second call would serve the cached
        // "v1" and never reach the queued "v2" result.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row("v1")], vec![settings_row("v2")]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));

        // First read populates the cache with "v1".
        assert_eq!(svc.get_settings().await.unwrap().preview_domain, "v1");

        // Simulate the listener firing on a cross-process write.
        svc.invalidate_settings_cache().await;

        // Next read must hit the DB again and return the new "v2" value.
        assert_eq!(
            svc.get_settings().await.unwrap().preview_domain,
            "v2",
            "invalidate_settings_cache must force a fresh DB read, not serve the cached v1"
        );
    }

    // The proxy reads settings on every request: a fresh snapshot must be
    // handed out as the same Arc, with no database query and no deep clone.
    #[tokio::test]
    async fn fresh_settings_snapshot_is_shared_without_a_db_query() {
        // One queued result: a second database read would fail the call.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row("shared")]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));

        let first = svc.settings().await.expect("first read loads the row");
        let second = svc
            .settings()
            .await
            .expect("second read must be served from the snapshot");

        assert_eq!(first.preview_domain, "shared");
        assert!(
            Arc::ptr_eq(&first, &second),
            "a fresh snapshot must be shared, not re-read or cloned"
        );
    }

    /// Callers parked on the refresh lock while the test holds it, so they
    /// all miss at once, as concurrent requests would.
    async fn settings_from_parked_callers(
        svc: &Arc<ConfigService>,
        callers: usize,
    ) -> Vec<Result<Arc<AppSettings>, ConfigServiceError>> {
        let refresh = svc.settings_refresh.lock().await;
        let tasks: Vec<_> = (0..callers)
            .map(|_| {
                let svc = Arc::clone(svc);
                tokio::spawn(async move { svc.settings().await })
            })
            .collect();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        drop(refresh);
        let mut results = Vec::new();
        for task in tasks {
            results.push(task.await.expect("caller task must not panic"));
        }
        results
    }

    // With no snapshot (startup, or after an invalidation) every proxy
    // thread misses at once. Only one may query the database; the rest wait
    // and reuse its result.
    #[tokio::test]
    async fn concurrent_cold_misses_load_settings_once() {
        // One queued result: a second database read would fail its caller.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row("loaded")]])
            .into_connection();
        let svc = Arc::new(ConfigService::new(test_config(), Arc::new(db)));

        let loaded: Vec<_> = settings_from_parked_callers(&svc, 8)
            .await
            .into_iter()
            .map(|result| result.expect("only one caller may query; the rest reuse its snapshot"))
            .collect();

        assert!(loaded.iter().all(|s| s.preview_domain == "loaded"));
        assert!(
            loaded.iter().all(|s| Arc::ptr_eq(s, &loaded[0])),
            "every waiting caller must receive the single loaded snapshot"
        );
    }

    // During a database outage, callers queued behind a failing reload must
    // fail with it, not each run their own query one connection timeout
    // after another.
    #[tokio::test]
    async fn callers_waiting_on_a_failed_reload_fail_without_querying_again() {
        // One queued error; any further query would fail with a different
        // ("buffer is empty") database error.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors(vec![sea_orm::DbErr::Custom("database is down".into())])
            .into_connection();
        let svc = Arc::new(ConfigService::new(test_config(), Arc::new(db)));

        let results = settings_from_parked_callers(&svc, 8).await;

        let database_errors = results
            .iter()
            .filter(|r| matches!(r, Err(ConfigServiceError::Database(e)) if e.to_string().contains("database is down")))
            .count();
        let failed_with_reload = results
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    Err(ConfigServiceError::SettingsReloadFailed { failed_reloads: 1 })
                )
            })
            .count();
        assert_eq!(
            database_errors, 1,
            "exactly one caller queries the database"
        );
        assert_eq!(
            failed_with_reload, 7,
            "the others fail with that reload: {results:?}"
        );
    }

    // An expired snapshot keeps being served while one caller reloads it, so
    // a slow settings query never stalls requests that already have settings.
    #[tokio::test]
    async fn expired_snapshot_is_served_while_another_caller_reloads() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row("v1")], vec![settings_row("v2")]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let initial = svc.settings().await.expect("initial load");
        let expired_at = std::time::Instant::now()
            .checked_sub(SETTINGS_CACHE_TTL + std::time::Duration::from_secs(1))
            .expect("the test clock is past the settings TTL");
        svc.settings_snapshot.store(Some(Arc::new(CachedSettings {
            settings: Arc::clone(&initial),
            fetched_at: expired_at,
        })));

        // Another caller is reloading: this one must not wait for it.
        let refresh = svc.settings_refresh.lock().await;
        let during = tokio::time::timeout(std::time::Duration::from_secs(1), svc.settings())
            .await
            .expect("an expired snapshot must be served without waiting for the reload")
            .expect("the expired snapshot");
        assert!(Arc::ptr_eq(&during, &initial));
        drop(refresh);

        // With no reload in flight, the next caller reloads it.
        assert_eq!(svc.settings().await.unwrap().preview_domain, "v2");
    }

    #[tokio::test]
    async fn settings_snapshot_refresh_recovers_without_an_http_request() {
        let mut row = settings_row("privacy");
        row.data["expose_platform_identity"] = serde_json::json!(true);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors(vec![sea_orm::DbErr::Custom(
                "temporary database outage".into(),
            )])
            .append_query_results(vec![vec![row]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        svc.refresh_settings_snapshot().await;
        assert!(!svc.expose_platform_identity());
        svc.refresh_settings_snapshot().await;
        assert!(svc.expose_platform_identity());
    }

    #[test]
    fn published_trusted_networks_skip_invalid_entries() {
        let settings = AppSettings {
            trusted_private_networks: vec!["10.0.0.0/8".to_string(), "8.8.8.0/24".to_string()],
            ..AppSettings::default()
        };
        let published: Vec<String> = trusted_networks_from_settings(&settings)
            .iter()
            .map(ToString::to_string)
            .collect();

        assert_eq!(
            published,
            vec!["10.0.0.0/8"],
            "a hand-edited public range must never be trusted"
        );
    }

    #[tokio::test]
    async fn stale_field_update_preserves_locked_private_network_trust() {
        // Startup has cached the old allowlist. An admin commits a removal
        // or replacement before startup saves its unrelated console version.
        for current_networks in [vec![], vec!["192.168.4.0/24".to_string()]] {
            let mut locked = settings_row("example.test");
            locked.data["trusted_private_networks"] = serde_json::json!(current_networks);
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Sqlite)
                    .append_query_results([
                        vec![locked.clone()],
                        vec![locked.clone()],
                        vec![locked.clone()],
                        vec![locked],
                    ])
                    .append_exec_results([sea_orm::MockExecResult {
                        last_insert_id: 1,
                        rows_affected: 1,
                    }])
                    .into_connection(),
            );
            let svc = ConfigService::new(test_config(), db.clone());
            {
                let cache = svc.settings_cache.write().await;
                svc.store_settings_snapshot(
                    &cache,
                    Arc::new(AppSettings {
                        trusted_private_networks: vec!["10.0.0.0/8".to_string()],
                        ..AppSettings::default()
                    }),
                );
            }

            svc.update_setting_field(|settings| {
                settings.console_version = Some("new-console".to_string());
            })
            .await
            .expect("startup field save");
            let saved = svc.get_settings().await.expect("rebased cache");
            assert_eq!(saved.console_version.as_deref(), Some("new-console"));
            assert_eq!(saved.trusted_private_networks, current_networks);

            drop(svc);
            let log = Arc::try_unwrap(db)
                .expect("released database")
                .into_transaction_log();
            let sql = log
                .iter()
                .flat_map(|txn| txn.statements())
                .map(ToString::to_string)
                .find(|sql| sql.starts_with("UPDATE "))
                .expect("persisted settings update");
            assert!(
                !sql.contains("10.0.0.0/8"),
                "revoked network restored: {sql}"
            );
            assert!(sql.contains("new-console"), "unrelated update lost: {sql}");
        }
    }

    /// A save merged onto an older read reports what it replaced in the
    /// locked row, not what its caller read, so the audit names the host a
    /// concurrent save added.
    #[tokio::test]
    async fn unrouted_hosts_are_reported_from_the_locked_row() {
        let mut locked = settings_row("example.test");
        locked.data["unrouted_hosts"] =
            serde_json::json!({ "block": true, "allowed_hosts": ["workers.example.test"] });
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results(vec![vec![locked]; 4])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db);
        let saved = service
            .update_settings_with_proxy_intent(
                AppSettings::default(),
                GeoLicenseKeyIntent::Unchanged,
                TrustedPrivateNetworksIntent::Unchanged,
                TrustedProxyRangesIntent::Unchanged,
            )
            .await
            .unwrap();
        assert_eq!(
            saved.previous_unrouted_hosts.allowed_hosts,
            ["workers.example.test"]
        );
        assert_eq!(saved.unrouted_hosts, crate::UnroutedHostSettings::default());
    }

    /// A save that turns a security setting off reports the value in the row
    /// it locked, even when its caller read the setting before another save
    /// turned it on: the audit must see that change.
    #[tokio::test]
    async fn security_settings_are_reported_from_the_locked_row() {
        let mut locked = settings_row("example.test");
        locked.data["require_mfa_for_admins"] = serde_json::json!(true);
        locked.data["require_mfa_for_all_users"] = serde_json::json!(true);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results(vec![vec![locked]; 4])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db);
        // The caller's copy, read before the other save, has it off.
        let stale = AppSettings::default();
        assert!(!stale.require_mfa_for_admins);
        assert!(!stale.require_mfa_for_all_users);
        let saved = service
            .update_settings_with_proxy_intent(
                stale,
                GeoLicenseKeyIntent::Unchanged,
                TrustedPrivateNetworksIntent::Unchanged,
                TrustedProxyRangesIntent::Unchanged,
            )
            .await
            .unwrap();
        assert!(saved.previous_security.require_mfa_for_admins);
        assert!(!saved.security.require_mfa_for_admins);
        assert!(saved.previous_security.require_mfa_for_all_users);
        assert!(!saved.security.require_mfa_for_all_users);
    }

    #[tokio::test]
    async fn proxy_trust_rebases_omissions_and_audits_locked_values() {
        for submitted in [None, Some(vec![]), Some(vec!["10.30.1.9/16".to_string()])] {
            let mut locked = settings_row("example.test");
            locked.data["trusted_proxy_cidrs"] = serde_json::json!(["10.20.0.0/16"]);
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Sqlite)
                    .append_query_results(vec![vec![locked]; 4])
                    .append_exec_results([sea_orm::MockExecResult {
                        last_insert_id: 1,
                        rows_affected: 1,
                    }])
                    .into_connection(),
            );
            let service = ConfigService::new(test_config(), db);
            let stale = AppSettings {
                trusted_proxy_cidrs: vec!["192.168.0.0/16".into()],
                ..AppSettings::default()
            };
            let intent = match submitted.clone() {
                None => TrustedProxyRangesIntent::Unchanged,
                Some(entries) => TrustedProxyRangesIntent::Replace(entries),
            };
            let saved = service
                .update_settings_with_proxy_intent(
                    stale,
                    GeoLicenseKeyIntent::Unchanged,
                    TrustedPrivateNetworksIntent::Unchanged,
                    intent,
                )
                .await
                .unwrap();
            let expected = match submitted {
                None => vec!["10.20.0.0/16".to_string()],
                Some(entries) if entries.is_empty() => vec![],
                Some(_) => vec!["10.30.0.0/16".to_string()],
            };
            assert_eq!(saved.previous_trusted_proxy_cidrs, ["10.20.0.0/16"]);
            assert_eq!(saved.trusted_proxy_cidrs, expected);
            assert_eq!(
                service.get_settings().await.unwrap().trusted_proxy_cidrs,
                expected
            );
        }
    }

    #[tokio::test]
    async fn invalid_proxy_trust_is_rejected_before_database_access() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Sqlite).into_connection());
        let service = ConfigService::new(test_config(), db);
        for cidr in ["invalid", "0.0.0.0/0"] {
            let error = service
                .update_settings_with_proxy_intent(
                    AppSettings::default(),
                    GeoLicenseKeyIntent::Unchanged,
                    TrustedPrivateNetworksIntent::Unchanged,
                    TrustedProxyRangesIntent::Replace(vec![cidr.into()]),
                )
                .await
                .err()
                .unwrap();
            assert!(matches!(
                error,
                ConfigServiceError::InvalidConfiguration { .. }
            ));
            assert!(error.to_string().contains(cidr));
        }
    }

    #[tokio::test]
    async fn explicit_private_network_update_reports_the_locked_audit_values() {
        for submitted in [vec![], vec!["192.168.4.0/24".to_string()]] {
            let mut locked = settings_row("example.test");
            locked.data["trusted_private_networks"] = serde_json::json!(["10.1.0.0/16"]);
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Sqlite)
                    .append_query_results([
                        vec![locked.clone()],
                        vec![locked.clone()],
                        vec![locked.clone()],
                        vec![locked],
                    ])
                    .append_exec_results([sea_orm::MockExecResult {
                        last_insert_id: 1,
                        rows_affected: 1,
                    }])
                    .into_connection(),
            );
            let svc = ConfigService::new(test_config(), db);
            let stale = AppSettings {
                trusted_private_networks: vec!["10.0.0.0/8".to_string()],
                ..AppSettings::default()
            };
            let saved = svc
                .update_settings_with_intents(
                    stale,
                    GeoLicenseKeyIntent::Unchanged,
                    TrustedPrivateNetworksIntent::Replace(submitted.clone()),
                )
                .await
                .expect("explicit trust update");
            assert_eq!(saved.previous_trusted_private_networks, vec!["10.1.0.0/16"]);
            assert_eq!(saved.trusted_private_networks, submitted);
            assert_eq!(
                svc.get_settings()
                    .await
                    .expect("committed cache")
                    .trusted_private_networks,
                submitted
            );
        }
    }

    /// A save prepared while the previous console ran waits for the row, and
    /// finds the new profile in it.
    #[tokio::test]
    async fn a_stale_settings_save_cannot_restore_the_previous_serve_profile() {
        let mut locked = settings_row("example.test");
        locked.data["serve_profile"] = serde_json::json!("control-plane");
        let db = MockDatabase::new(DatabaseBackend::Sqlite)
            .append_query_results([
                vec![locked.clone()],
                vec![locked.clone()],
                vec![locked.clone()],
                vec![locked],
            ])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        svc.update_settings(AppSettings {
            serve_profile: Some("full".to_string()),
            ..AppSettings::default()
        })
        .await
        .expect("stale save");
        assert_eq!(
            svc.get_settings()
                .await
                .expect("rebased cache")
                .serve_profile
                .as_deref(),
            Some("control-plane")
        );
    }

    /// The save keeps the recorded profile whatever its merge base says, so a
    /// console that starts meanwhile is no reason to refuse it.
    #[test]
    fn a_profile_recorded_during_a_settings_save_does_not_make_the_save_stale() {
        let base = AppSettings {
            serve_profile: Some("full".to_string()),
            ..AppSettings::default()
        };
        let mut locked = AppSettings {
            serve_profile: Some("control-plane".to_string()),
            ..base.clone()
        };
        assert!(!merge_base_is_stale(&base, &locked));

        locked.preview_domain = "changed.example.test".to_string();
        assert!(merge_base_is_stale(&base, &locked));
    }

    #[tokio::test]
    async fn postgres_the_recorded_serve_profile_is_the_last_console_start() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping serve profile test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("serve profile test database failed: {error}"),
        };
        let svc = ConfigService::new(test_config(), database.db.clone());
        let stored = || async {
            svc.get_settings_uncached()
                .await
                .expect("stored settings")
                .serve_profile
        };
        svc.record_serve_profile("full").await.expect("first start");
        assert_eq!(stored().await.as_deref(), Some("full"));

        let mut stale = svc.get_settings().await.expect("snapshot of a save");
        svc.record_serve_profile("control-plane")
            .await
            .expect("restart");
        stale.preview_domain = "saved.example.test".to_string();
        svc.update_settings(stale).await.expect("stale save");
        assert_eq!(stored().await.as_deref(), Some("control-plane"));
        assert_eq!(
            svc.get_settings().await.expect("cache").preview_domain,
            "saved.example.test",
            "the rest of the save is kept"
        );

        // Neither an unreadable record nor a bad value elsewhere keeps the
        // next start from recording its profile, and the bad value stays.
        let row = settings::Entity::find_by_id(1)
            .one(database.db.as_ref())
            .await
            .expect("read the row")
            .expect("settings row");
        let mut data = row.data.clone();
        data["serve_profile"] = serde_json::json!(7);
        data["trusted_proxy_cidrs"] = serde_json::json!(42);
        let mut row: settings::ActiveModel = row.into();
        row.data = Set(data);
        row.update(database.db.as_ref()).await.expect("break it");
        svc.record_serve_profile("full").await.expect("next start");
        let row = settings::Entity::find_by_id(1)
            .one(database.db.as_ref())
            .await
            .expect("read the row")
            .expect("settings row");
        assert_eq!(row.data["serve_profile"], serde_json::json!("full"));
        assert_eq!(row.data["trusted_proxy_cidrs"], serde_json::json!(42));
    }

    #[tokio::test]
    async fn postgres_stale_settings_save_cannot_restore_revoked_private_networks() {
        let mut database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping private-network race test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("private-network race test database failed: {error}"),
        };
        let svc = ConfigService::new(test_config(), database.db.clone());
        svc.update_settings_with_intents(
            AppSettings::default(),
            GeoLicenseKeyIntent::Unchanged,
            TrustedPrivateNetworksIntent::Replace(vec!["10.0.0.0/8".to_string()]),
        )
        .await
        .expect("initial trust");
        let mut startup_snapshot = svc.get_settings().await.expect("startup snapshot");

        svc.update_settings_with_intents(
            startup_snapshot.clone(),
            GeoLicenseKeyIntent::Unchanged,
            TrustedPrivateNetworksIntent::Replace(vec![]),
        )
        .await
        .expect("admin revokes trust");
        startup_snapshot.console_version = Some("new-console".to_string());
        svc.update_settings(startup_snapshot)
            .await
            .expect("stale startup save");

        let row = settings::Entity::find_by_id(1)
            .one(database.db.as_ref())
            .await
            .expect("database readback")
            .expect("settings row");
        let persisted = AppSettings::from_json(row.data);
        assert!(
            persisted.trusted_private_networks.is_empty(),
            "revoked trust must remain absent in PostgreSQL"
        );
        assert_eq!(persisted.console_version.as_deref(), Some("new-console"));
        assert!(svc
            .get_settings()
            .await
            .expect("committed cache")
            .trusted_private_networks
            .is_empty());
        drop(svc);
        database.cleanup().await;
    }

    fn settings_row_with_build_limits(limits: BuildLimitsSettings) -> settings::Model {
        let s = AppSettings {
            build_limits: limits,
            ..AppSettings::default()
        };
        settings::Model {
            id: 1,
            data: s.to_json(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn healthcheck_default_subscribers_see_loaded_and_changed_defaults_only() {
        let row = |interval_secs: Option<u32>, preview_domain: &str| {
            let mut s = AppSettings::default();
            s.managed_service_healthchecks.interval_secs = interval_secs;
            let mut data = s.to_json();
            data["preview_domain"] = serde_json::json!(preview_domain);
            settings::Model {
                id: 1,
                data,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                vec![row(Some(60), "one.example.com")],
                vec![row(Some(90), "one.example.com")],
                vec![row(Some(90), "two.example.com")],
            ])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let mut defaults = svc.subscribe_managed_service_healthchecks();
        assert_eq!(*defaults.borrow_and_update(), None, "nothing loaded yet");

        // Another process saved: its NOTIFY invalidates the cache, which
        // reloads the row.
        svc.invalidate_settings_cache().await;
        assert!(defaults.has_changed().expect("sender alive"));
        assert_eq!(
            defaults.borrow_and_update().and_then(|d| d.interval_secs),
            Some(60)
        );

        svc.invalidate_settings_cache().await;
        assert!(defaults.has_changed().expect("sender alive"));
        assert_eq!(
            defaults.borrow_and_update().and_then(|d| d.interval_secs),
            Some(90)
        );

        svc.invalidate_settings_cache().await;
        assert!(
            !defaults.has_changed().expect("sender alive"),
            "a save that leaves the healthcheck defaults alone must not wake subscribers"
        );
    }

    #[tokio::test]
    async fn screenshot_subscribers_see_loaded_and_changed_settings_only() {
        let row = |enabled: bool, preview_domain: &str| {
            let mut s = AppSettings::default();
            s.screenshots.enabled = enabled;
            let mut data = s.to_json();
            data["preview_domain"] = serde_json::json!(preview_domain);
            settings::Model {
                id: 1,
                data,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                vec![row(false, "one.example.com")],
                vec![row(true, "one.example.com")],
                vec![row(true, "two.example.com")],
            ])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let mut screenshots = svc.subscribe_screenshots();
        assert_eq!(*screenshots.borrow_and_update(), None, "nothing loaded yet");

        svc.invalidate_settings_cache().await;
        assert!(screenshots.has_changed().expect("sender alive"));
        assert_eq!(
            screenshots.borrow_and_update().as_ref().map(|s| s.enabled),
            Some(false)
        );

        // Another process switched screenshots on.
        svc.invalidate_settings_cache().await;
        assert!(screenshots.has_changed().expect("sender alive"));
        assert_eq!(
            screenshots.borrow_and_update().as_ref().map(|s| s.enabled),
            Some(true)
        );

        svc.invalidate_settings_cache().await;
        assert!(
            !screenshots.has_changed().expect("sender alive"),
            "a save that leaves the screenshot settings alone must not wake subscribers"
        );
    }

    #[tokio::test]
    async fn build_limit_subscribers_see_loaded_and_changed_limits_only() {
        let first = BuildLimitsSettings {
            max_concurrent: 3,
            cpu_limit_cores: 1.5,
            memory_limit_mb: 1024,
            ..BuildLimitsSettings::default()
        };
        let changed = BuildLimitsSettings {
            max_concurrent: 1,
            ..first.clone()
        };
        // The third row differs only in an unrelated field.
        let mut unrelated = settings_row_with_build_limits(changed.clone());
        unrelated.data["preview_domain"] = serde_json::json!("other.example.com");
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                vec![settings_row_with_build_limits(first.clone())],
                vec![settings_row_with_build_limits(changed.clone())],
                vec![unrelated],
            ])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let mut limits = svc.subscribe_build_limits();
        assert_eq!(*limits.borrow_and_update(), None, "nothing loaded yet");

        // Another process saved: its NOTIFY invalidates the cache, which
        // reloads the row.
        svc.invalidate_settings_cache().await;
        assert!(limits.has_changed().expect("sender alive"));
        assert_eq!(*limits.borrow_and_update(), Some(first));

        svc.invalidate_settings_cache().await;
        assert!(limits.has_changed().expect("sender alive"));
        assert_eq!(*limits.borrow_and_update(), Some(changed));

        svc.invalidate_settings_cache().await;
        assert!(
            !limits.has_changed().expect("sender alive"),
            "a save that leaves the build limits alone must not wake subscribers"
        );
    }

    #[tokio::test]
    async fn an_undecodable_settings_row_does_not_reset_published_build_limits() {
        let saved = BuildLimitsSettings {
            max_concurrent: 6,
            cpu_limit_cores: 4.0,
            memory_limit_mb: 8192,
            ..BuildLimitsSettings::default()
        };
        let mut malformed = settings_row_with_build_limits(saved.clone());
        malformed.data["build_limits"] = serde_json::json!("not-an-object");
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                vec![settings_row_with_build_limits(saved.clone())],
                vec![malformed],
            ])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let mut limits = svc.subscribe_build_limits();

        svc.invalidate_settings_cache().await;
        assert_eq!(*limits.borrow_and_update(), Some(saved.clone()));

        svc.invalidate_settings_cache().await;
        assert!(
            !limits.has_changed().expect("sender alive"),
            "the default fallback must not be published as the operator's limits"
        );
        assert_eq!(*limits.borrow(), Some(saved));
    }

    #[tokio::test]
    async fn build_limit_subscribers_see_a_local_save() {
        let saved = BuildLimitsSettings {
            max_concurrent: 4,
            cpu_limit_cores: 2.0,
            memory_limit_mb: 2048,
            ..BuildLimitsSettings::default()
        };
        let db = MockDatabase::new(DatabaseBackend::Sqlite)
            .append_query_results(vec![
                vec![settings_row("example.test")],
                vec![settings_row("example.test")],
                vec![settings_row("example.test")],
                vec![settings_row("example.test")],
            ])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let mut limits = svc.subscribe_build_limits();

        let settings = AppSettings {
            build_limits: saved.clone(),
            ..AppSettings::default()
        };
        svc.update_settings(settings).await.expect("settings save");

        assert!(limits.has_changed().expect("sender alive"));
        assert_eq!(*limits.borrow_and_update(), Some(saved));
    }

    #[tokio::test]
    async fn invalidation_rejects_a_stale_in_flight_cache_publication() {
        temps_core::tls::set_insecure_tls(false);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row("new.example.com")]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        let stale_generation = svc.settings_cache.read().await.generation;

        svc.invalidate_settings_cache().await;

        let stale = AppSettings {
            preview_domain: "old.example.com".to_string(),
            insecure_tls: true,
            ..AppSettings::default()
        };
        assert!(!svc.cache_settings_if_current(stale_generation, stale).await);
        assert!(
            !temps_core::tls::insecure_tls_enabled(),
            "rejected stale settings must not mutate process-wide TLS behavior"
        );
        assert_eq!(
            svc.get_settings().await.unwrap().preview_domain,
            "new.example.com",
            "a read started before invalidation must not republish stale settings"
        );
        temps_core::tls::set_insecure_tls(false);
    }

    #[tokio::test]
    async fn invalidation_serializes_cache_and_tls_publication() {
        temps_core::tls::set_insecure_tls(true);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row("strict.example.com")]])
            .into_connection();
        let svc = Arc::new(ConfigService::new(test_config(), Arc::new(db)));

        // Hold the cache-publication lock while invalidation starts. The
        // invalidator must not advance the generation or mutate TLS outside
        // that lock; this is the check-to-publication interleaving that used to
        // permit a stale insecure-TLS value to survive invalidation.
        let cache_guard = svc.settings_cache.write().await;
        let invalidation = tokio::spawn({
            let svc = svc.clone();
            async move { svc.invalidate_settings_cache().await }
        });
        tokio::task::yield_now().await;
        assert!(
            !invalidation.is_finished(),
            "invalidation must wait for the cache/TLS publication lock"
        );
        drop(cache_guard);

        invalidation.await.expect("invalidation task");
        assert!(
            !temps_core::tls::insecure_tls_enabled(),
            "invalidation must finish with the reloaded strict TLS setting"
        );
        assert_eq!(
            svc.get_settings().await.unwrap().preview_domain,
            "strict.example.com"
        );
        temps_core::tls::set_insecure_tls(false);
    }

    /// The `TEMPS_CLOUD_BACKEND_URL` bootstrap path's only write: confirms
    /// `set_cloud_backend_url` persists just that one field, round trips
    /// through the cache, and leaves unrelated settings (here, the preview
    /// domain) untouched.
    #[tokio::test]
    async fn set_cloud_backend_url_persists_and_round_trips() {
        let mut row = settings_row("example.test");
        let mut initial = AppSettings::from_json(row.data.clone());
        initial.cloud.backend_url = "https://app.temps.sh".to_string();
        row.data = initial.to_json();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results(vec![vec![row.clone()], vec![row]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        let returned = svc
            .set_cloud_backend_url("https://cloud.staging.example")
            .await
            .expect("set_cloud_backend_url");
        assert_eq!(returned.cloud.backend_url, "https://cloud.staging.example");
        assert_eq!(
            returned.preview_domain, "example.test",
            "unrelated settings must survive the targeted write"
        );

        drop(svc);
        let statements = Arc::try_unwrap(db)
            .expect("test should release database connection")
            .into_transaction_log();
        let update_sql = statements
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .find(|sql| sql.starts_with("UPDATE "))
            .expect("settings update statement");
        assert!(update_sql.contains("cloud.staging.example"), "{update_sql}");
    }

    #[tokio::test]
    async fn stateless_telemetry_id_is_random_stored_and_not_derived_from_instance_id() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!(
                    "Skipping stateless telemetry id integration test: Docker unavailable: {error}"
                );
                return;
            }
            Err(error) => panic!("stateless telemetry id test database failed: {error}"),
        };
        let db = database.db.as_ref();

        // Local installation: no binding row, so the data-directory file is used.
        assert_eq!(stateless_telemetry_anonymous_id(db).await.unwrap(), None);

        // Bind a stateless installation under a guessable operator-chosen name.
        db.execute_unprepared(
            "INSERT INTO stateless_control_plane \
             (id, instance_id, management_url, storage_identity, secret_verifier) \
             VALUES (1, 'production', 'https://console.example.test', \
             'bucket/prefix', 'verifier')",
        )
        .await
        .expect("bind stateless installation");

        let id = stateless_telemetry_anonymous_id(db)
            .await
            .expect("read telemetry id")
            .expect("stateless installations have a telemetry id");
        let hex = id.strip_prefix("inst_").expect("inst_ prefix");
        assert_eq!(hex.len(), 32, "{id}");
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()), "{id}");

        // Every replica reads the same stored value.
        assert_eq!(
            stateless_telemetry_anonymous_id(db)
                .await
                .unwrap()
                .as_deref(),
            Some(id.as_str())
        );

        // The old scheme was inst_ + hex(sha256(instance_id)[..16]), which anyone
        // could precompute from common names. The stored id must not match it.
        use sha2::{Digest, Sha256};
        let guessable = format!("inst_{}", hex::encode(&Sha256::digest(b"production")[..16]));
        assert_ne!(id, guessable);
    }

    #[tokio::test]
    async fn delivery_default_requires_a_usable_provider_and_profile() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping delivery default test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("delivery default test database failed: {error}"),
        };
        let db = database.db.clone();
        let service = ConfigService::new(test_config(), db.clone());

        let reason = service
            .delivery_default_unavailable_reason("cloudflare")
            .await
            .expect("query")
            .expect("no Cloudflare DNS provider yet");
        assert!(reason.contains("DNS Providers"), "{reason}");
        let reason = service
            .delivery_default_unavailable_reason("bunny")
            .await
            .expect("query")
            .expect("no Bunny profile yet");
        assert!(reason.contains("Bunny delivery profile"), "{reason}");

        temps_entities::dns_providers::ActiveModel {
            name: Set("Cloudflare".into()),
            provider_type: Set("cloudflare".into()),
            credentials: Set("{}".into()),
            is_active: Set(true),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert DNS provider");
        let reason = service
            .delivery_default_unavailable_reason("cloudflare")
            .await
            .expect("query")
            .expect("no Cloudflare profile yet");
        assert!(reason.contains("Cloudflare delivery profile"), "{reason}");

        for (name, kind) in [("Cloudflare", "cloudflare"), ("Bunny", "bunny")] {
            temps_entities::delivery_profiles::ActiveModel {
                name: Set(name.into()),
                provider_kind: Set(kind.into()),
                bunny_pull_zone_id: Set((kind == "bunny").then_some(42)),
                bunny_hostname: Set((kind == "bunny").then(|| "edge.example.com".into())),
                bunny_api_key_encrypted: Set((kind == "bunny").then(|| "encrypted".into())),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert delivery profile");
        }
        for provider in ["cloudflare", "bunny"] {
            assert_eq!(
                service
                    .delivery_default_unavailable_reason(provider)
                    .await
                    .expect("query"),
                None,
                "{provider} should be usable"
            );
        }
        assert!(service
            .delivery_default_unavailable_reason("other")
            .await
            .expect("query")
            .is_some());
    }

    fn settings_row_with_document(document: serde_json::Value) -> settings::Model {
        settings::Model {
            id: 1,
            data: document,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn set_console_access_enabled_persists_true_without_touching_other_cloud_fields() {
        let mut document = AppSettings::default().to_json();
        if let Some(cloud) = document
            .get_mut("cloud")
            .and_then(serde_json::Value::as_object_mut)
        {
            cloud.insert("telemetry_enabled".to_string(), serde_json::json!(true));
        }
        let row = settings_row_with_document(document);

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                // Locked read, then the row Sea-ORM re-selects after UPDATE
                // (same shape as `update_geo_settings`'s own test above).
                .append_query_results(vec![vec![row.clone()], vec![row]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db);

        let updated = svc
            .set_console_access_enabled(true)
            .await
            .expect("setting console access must succeed");

        assert!(updated.cloud.console_access_enabled);
        // Confirms this is a narrow, single-field update: an unrelated
        // consent flag already `true` in the stored document must survive
        // untouched, the same guarantee `update_cloud_features` gives the
        // fields it does not own.
        assert!(updated.cloud.telemetry_enabled);
    }

    #[tokio::test]
    async fn a_fresh_instance_defaults_console_access_to_off() {
        // The unattended first-boot bootstrap is the *only* path that turns
        // this on -- calling it is a distinct, explicit step
        // (`CloudService::enable_console_access_for_unattended_bootstrap`)
        // never reached merely by loading settings. An instance that has
        // never taken that step (including one enrolled by an operator
        // pasting a code) must read back `false`.
        assert!(!AppSettings::default().cloud.console_access_enabled);
    }

    #[tokio::test]
    async fn partial_cloud_update_preserves_unrelated_consent() {
        let mut settings = AppSettings::default();
        settings.cloud.telemetry_enabled = true;
        settings.cloud.console_access_enabled = true;
        let row = settings_row_with_document(settings.to_json());
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                .append_query_results(vec![vec![row.clone()], vec![row]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = ConfigService::new(test_config(), db);
        let updated = service
            .update_cloud_features(None, Some(true), None, None)
            .await
            .unwrap();
        assert!(updated.cloud.backups_enabled);
        assert!(updated.cloud.console_access_enabled);
        assert!(updated.cloud.telemetry_enabled);
    }

    #[tokio::test]
    async fn update_cloud_features_sets_console_access_enabled_explicitly() {
        let row = settings_row_with_document(AppSettings::default().to_json());
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Sqlite)
                // Locked read, then the row Sea-ORM re-selects after UPDATE
                // (same shape as `update_geo_settings`'s own test above).
                .append_query_results(vec![vec![row.clone()], vec![row]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 1,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db);

        let updated = svc
            .update_cloud_features(Some(false), Some(false), Some(false), Some(true))
            .await
            .expect("update_cloud_features must succeed");
        assert!(
            updated.cloud.console_access_enabled,
            "the 4th positional argument must map to console_access_enabled"
        );
    }

    fn config_with_listeners(admin: Option<&str>, ingress: Option<&str>) -> ServerConfig {
        let mut config = (*test_config()).clone();
        config.console_address = "127.0.0.1:8000".to_string();
        config.console_admin_address = admin.map(str::to_string);
        config.console_ingress_address = ingress.map(str::to_string);
        config
    }

    // ADR-051 D4: the public-only surface is a listener of its own in every
    // topology.
    #[test]
    fn single_listener_binds_a_dedicated_public_only_listener() {
        let config = config_with_listeners(None, Some("127.0.0.1:8002"));
        assert_eq!(config.public_surface_address(), Some("127.0.0.1:8002"));
    }

    // In dual-listener mode `console_address` has no admin routes but does
    // serve authenticated MCP. A request the admin gate denied must not land
    // there, so it is never the public-only surface.
    #[test]
    fn dual_listener_never_reuses_the_console_listener_as_the_public_surface() {
        let with_ingress = config_with_listeners(Some("127.0.0.1:8001"), Some("127.0.0.1:8002"));
        assert_eq!(
            with_ingress.public_surface_address(),
            Some("127.0.0.1:8002")
        );

        let without_ingress = config_with_listeners(Some("127.0.0.1:8001"), None);
        assert_eq!(
            without_ingress.public_surface_address(),
            None,
            "without a dedicated listener there is no public-only surface, \
             and the proxy keeps answering gate-denied requests itself"
        );
        assert_ne!(
            with_ingress.public_surface_address(),
            Some(with_ingress.console_address.as_str())
        );
    }

    #[test]
    fn no_public_only_listener_without_an_ingress_address() {
        for ingress in [None, Some("")] {
            let config = config_with_listeners(None, ingress);
            assert_eq!(config.public_surface_address(), None);
        }
    }

    #[test]
    fn default_ingress_listener_is_loopback_and_filled_in_both_listener_modes() {
        for admin in [None, Some("127.0.0.1:8001")] {
            let config = config_with_listeners(admin, None)
                .with_default_ingress_listener()
                .unwrap();
            let address = config
                .public_surface_address()
                .expect("the single-binary server gets a public-only listener");
            let socket: std::net::SocketAddr = address.parse().expect("a socket address");
            assert!(socket.ip().is_loopback(), "{address} must be loopback");
            assert_ne!(address, config.console_address);
            assert_ne!(Some(address), config.console_admin_address.as_deref());
        }

        // An explicit address is kept; an empty one counts as unset.
        let explicit = config_with_listeners(None, Some("127.0.0.1:8002"))
            .with_default_ingress_listener()
            .unwrap();
        assert_eq!(explicit.public_surface_address(), Some("127.0.0.1:8002"));
        let blank = config_with_listeners(None, Some(""))
            .with_default_ingress_listener()
            .unwrap();
        assert!(blank.public_surface_address().is_some());
    }

    #[test]
    fn a_random_console_port_stays_held_until_the_console_takes_it() {
        let config = ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgresql://test".to_string(),
            None,
            None,
        )
        .expect("ServerConfig::new");

        let error = std::net::TcpListener::bind(&config.console_address)
            .expect_err("the console's port must stay held");

        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        crate::loopback_reservation::take_reserved_socket(&config.console_address)
            .expect("the console takes the socket that holds its port");
    }

    #[test]
    fn a_random_ingress_port_stays_held_until_the_console_takes_it() {
        let config = config_with_listeners(None, None)
            .with_default_ingress_listener()
            .unwrap();
        let address = config.public_surface_address().unwrap();

        let error =
            std::net::TcpListener::bind(address).expect_err("the ingress port must stay held");

        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        crate::loopback_reservation::take_reserved_socket(address)
            .expect("the console takes the socket that holds its port");
    }

    #[test]
    fn a_named_console_address_is_not_reserved() {
        let config = test_config();

        assert!(
            crate::loopback_reservation::take_reserved_socket(&config.console_address).is_none()
        );
    }

    /// Count occurrences of `needle` in every `.rs` file under `dir`, keyed by
    /// path relative to `root`.
    fn count_in_sources(
        root: &std::path::Path,
        dir: &std::path::Path,
        needle: &str,
        counts: &mut BTreeMap<String, usize>,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                count_in_sources(root, &path, needle, counts);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let count = std::fs::read_to_string(&path)
                    .map(|source| source.matches(needle).count())
                    .unwrap_or(0);
                if count > 0 {
                    let relative = path.strip_prefix(root).unwrap_or(&path);
                    counts.insert(relative.to_string_lossy().replace('\\', "/"), count);
                }
            }
        }
    }

    // ADR-051 D2: every URL Temps emits is classified by who will request it.
    // A third party gets `get_public_ingress_url`; only links an operator's
    // own browser follows may use the external (console) URL.
    //
    // This fails when a crate that serves third-party receivers gains a new
    // `get_external_url*` call, so the author has to decide which it is: use
    // `get_public_ingress_url`, or add the site below with the reason it is
    // operator-facing. Getting it wrong is silent in production — the
    // callback simply never arrives when the console is restricted.
    #[test]
    fn external_url_use_in_receiver_crates_is_classified() {
        const RECEIVER_CRATES: &[&str] = &[
            "temps-ai-agents",
            "temps-analytics-events",
            "temps-analytics-performance",
            "temps-analytics-session-replay",
            "temps-email",
            "temps-email-tracking",
            "temps-error-tracking",
            "temps-git",
            "temps-otel",
            "temps-projects",
        ];
        // (file, call sites, why the console URL is right there)
        const OPERATOR_FACING: &[(&str, usize, &str)] = &[(
            "temps-git/src/handlers/github.rs",
            3,
            "GitHub redirects the operator's own browser back to the console \
             after creating, authorizing or installing the App",
        )];

        let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("temps-config lives in crates/");
        let mut found = BTreeMap::new();
        for name in RECEIVER_CRATES {
            count_in_sources(
                crates_dir,
                &crates_dir.join(name).join("src"),
                "get_external_url",
                &mut found,
            );
        }

        let expected: BTreeMap<String, usize> = OPERATOR_FACING
            .iter()
            .map(|(file, count, _reason)| (file.to_string(), *count))
            .collect();
        assert_eq!(
            found, expected,
            "a crate that serves third-party receivers changed how often it reads the \
             external (console) URL. A URL a third party will request must be built \
             from ConfigService::get_public_ingress_url (ADR-051 D2); if the new use \
             is a link an operator's browser follows, record it in OPERATOR_FACING \
             with the reason."
        );
    }

    fn settings_row_with_urls(external: Option<&str>, ingress: Option<&str>) -> settings::Model {
        let s = AppSettings {
            external_url: external.map(str::to_string),
            public_ingress_url: ingress.map(str::to_string),
            ..AppSettings::default()
        };
        settings::Model {
            id: 1,
            data: s.to_json(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn workload_api_address_says_whether_containers_can_use_the_external_url() {
        use temps_core::workload_api_address::WorkloadApiAddressProblem;

        // An unset external URL, or one naming the machine itself, would
        // point a container at itself: containers get the internal URL.
        let internal = "http://host.docker.internal:3000".to_string();
        let cases = [
            (None, format!("{internal}/api"), None),
            (
                Some("http://localhost:3000"),
                format!("{internal}/api"),
                None,
            ),
            (
                Some("http://app.localho.st:8080"),
                format!("{internal}/api"),
                None,
            ),
            (
                Some("https://console.example.com/"),
                "https://console.example.com/api".to_string(),
                None,
            ),
            (
                Some("not a url"),
                "not a url/api".to_string(),
                Some(WorkloadApiAddressProblem::Invalid),
            ),
        ];
        for (external, api_url, problem) in cases {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![settings_row_with_urls(external, None)]])
                .append_query_results(vec![vec![settings_row_with_urls(external, None)]])
                .into_connection();
            let svc = ConfigService::new(test_config(), Arc::new(db));

            let address = svc.workload_api_address().await.expect("address");
            assert_eq!(address.api_url, api_url, "external URL {external:?}");
            assert_eq!(address.problem, problem, "external URL {external:?}");

            let base = svc.workload_api_base_url().await.expect("base");
            assert_eq!(format!("{base}/api"), api_url, "external URL {external:?}");
        }
    }

    /// Telemetry and the server-side error-reporting DSN follow the public
    /// ingress URL, and fall back to the internal URL only when that would point a
    /// container at itself.
    #[tokio::test]
    async fn workload_reporting_base_url_replaces_only_unreachable_addresses() {
        let internal = "http://host.docker.internal:3000".to_string();
        let cases = [
            (None, None, internal.clone()),
            (Some("http://localho.st"), None, internal.clone()),
            (
                Some("http://localho.st"),
                Some("https://hooks.example.com"),
                "https://hooks.example.com".to_string(),
            ),
            (
                Some("https://console.example.com"),
                None,
                "https://console.example.com".to_string(),
            ),
            // A console only operators reach, with a public ingress.
            (
                Some("https://console.internal.example:8443"),
                Some("https://hooks.example.com"),
                "https://hooks.example.com".to_string(),
            ),
        ];
        for (external, ingress, expected) in cases {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![settings_row_with_urls(external, ingress)]])
                .into_connection();
            let svc = ConfigService::new(test_config(), Arc::new(db));

            assert_eq!(
                svc.workload_reporting_base_url().await.expect("base"),
                expected,
                "external {external:?}, ingress {ingress:?}"
            );
        }
    }

    #[tokio::test]
    async fn workload_api_address_reports_unreadable_settings() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection closed".into())])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));

        let error = svc
            .workload_api_address()
            .await
            .expect_err("settings could not be read");

        assert!(error.to_string().contains("connection closed"), "{error}");
    }

    // ADR-051 D1: one getter resolves the URL third parties are given.
    #[tokio::test]
    async fn public_ingress_url_prefers_the_explicit_setting() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row_with_urls(
                Some("https://console.example.com"),
                Some("https://hooks.example.com"),
            )]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));

        assert_eq!(
            svc.get_public_ingress_url().await.expect("ingress url"),
            "https://hooks.example.com"
        );
        // Operator-facing links are untouched by the ingress setting.
        assert_eq!(
            svc.get_external_url_or_default().await.expect("external"),
            "https://console.example.com"
        );
    }

    #[tokio::test]
    async fn public_ingress_url_falls_back_to_the_external_url_then_the_default() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row_with_urls(
                Some("https://console.example.com/"),
                None,
            )]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        assert_eq!(
            svc.get_public_ingress_url().await.expect("ingress url"),
            "https://console.example.com"
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row_with_urls(None, None)]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        assert_eq!(
            svc.get_public_ingress_url().await.expect("ingress url"),
            svc.get_external_url_or_default().await.expect("external"),
            "an unconfigured install must keep emitting the URLs it always has"
        );
    }

    #[tokio::test]
    async fn public_ingress_url_surfaces_a_database_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors(vec![sea_orm::DbErr::Custom("connection reset".into())])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        assert!(matches!(
            svc.get_public_ingress_url().await,
            Err(ConfigServiceError::Database(_))
        ));
    }

    #[tokio::test]
    async fn hostname_claimed_by_reports_a_free_hostname() {
        use temps_entities::{custom_routes, environment_domains, project_custom_domains};
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<project_custom_domains::Model>::new()])
            .append_query_results(vec![Vec::<environment_domains::Model>::new()])
            .append_query_results(vec![Vec::<custom_routes::Model>::new()])
            // A hostname attached to a status page (#1412).
            .append_query_results(vec![
                Vec::<temps_entities::status_page_domains::Model>::new(),
            ])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        assert_eq!(
            svc.hostname_claimed_by("hooks.example.com").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn hostname_claimed_by_names_the_record_that_routes_it() {
        use temps_entities::{environment_domains, project_custom_domains};
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![project_custom_domains::Model {
                id: 7,
                project_id: 3,
                environment_id: 4,
                domain: "hooks.example.com".into(),
                redirect_to: None,
                status_code: None,
                branch: None,
                status: "active".into(),
                message: None,
                created_at: Utc::now(),
                updated_at: Utc::now(),
                certificate_id: None,
                service_name: None,
                audience: "public".to_string(),
                private_range: None,
                private_node_id: None,
                private_listener: None,
                gate: None,
                gate_allow: None,
                gate_not_before: None,
                gate_access_provider_id: None,
                gate_access_app_id: None,
                gate_access_aud: None,
                private_via: None,
                private_service: None,
                http_policy: None,
            }]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        assert_eq!(
            svc.hostname_claimed_by(" Hooks.Example.com. ")
                .await
                .unwrap(),
            Some("a project custom domain")
        );

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<project_custom_domains::Model>::new()])
            .append_query_results(vec![vec![environment_domains::Model {
                id: 9,
                environment_id: 4,
                domain: "hooks.example.com".into(),
                created_at: Utc::now(),
                audience: "public".to_string(),
                private_range: None,
                private_node_id: None,
                private_listener: None,
                gate: None,
                gate_allow: None,
                gate_not_before: None,
                gate_access_provider_id: None,
                gate_access_app_id: None,
                gate_access_aud: None,
                private_via: None,
                private_service: None,
                generated_by_connector_id: None,
            }]])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        assert_eq!(
            svc.hostname_claimed_by("hooks.example.com").await.unwrap(),
            Some("an environment domain")
        );
    }

    // A wildcard record serves every name one label below it, so reserving
    // such a name would take the application behind the wildcard offline.
    #[tokio::test]
    async fn hostname_claimed_by_looks_for_the_wildcard_that_covers_the_host() {
        use temps_entities::project_custom_domains;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![project_custom_domains::Model {
                    id: 7,
                    project_id: 3,
                    environment_id: 4,
                    domain: "*.example.com".into(),
                    redirect_to: None,
                    status_code: None,
                    branch: None,
                    status: "active".into(),
                    message: None,
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                    certificate_id: None,
                    service_name: None,
                    audience: "public".to_string(),
                    private_range: None,
                    private_node_id: None,
                    private_listener: None,
                    gate: None,
                    gate_allow: None,
                    gate_not_before: None,
                    gate_access_provider_id: None,
                    gate_access_app_id: None,
                    gate_access_aud: None,
                    private_via: None,
                    private_service: None,
                    http_policy: None,
                }]])
                .into_connection(),
        );
        let svc = ConfigService::new(test_config(), db.clone());

        assert_eq!(
            svc.hostname_claimed_by("App.Example.com").await.unwrap(),
            Some("a project custom domain")
        );
        // The query asked for the exact name and for the wildcard one label up.
        drop(svc);
        let db = Arc::into_inner(db).expect("the service was the only other owner");
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("app.example.com"), "{log}");
        assert!(log.contains("*.example.com"), "{log}");
        assert!(
            !log.contains("*.com"),
            "a wildcard stands for exactly one label: {log}"
        );
    }

    #[tokio::test]
    async fn hostname_claimed_by_ignores_an_empty_hostname_without_querying() {
        // No query results are queued: touching the database would error.
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        assert_eq!(svc.hostname_claimed_by("  ").await.unwrap(), None);
    }

    #[tokio::test]
    async fn hostname_claimed_by_surfaces_a_database_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors(vec![sea_orm::DbErr::Custom("connection reset".into())])
            .into_connection();
        let svc = ConfigService::new(test_config(), Arc::new(db));
        assert!(matches!(
            svc.hostname_claimed_by("hooks.example.com").await,
            Err(ConfigServiceError::Database(_))
        ));
    }
}
