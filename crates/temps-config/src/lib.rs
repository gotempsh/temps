// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

mod app_settings;
pub mod cluster_ca;
pub mod data_keys;
pub mod deployment_config;
pub mod disk_status;
pub mod domain_ownership;
pub mod enrollment_tokens;
mod installation_key_check;
mod installation_key_doubt;
mod installation_secrets;
pub mod key_provider_file;
pub mod key_provider_wait;
pub mod loopback_reservation;
mod missing_key;
pub mod node_client;
pub mod onboarding;
pub mod otel_export;
pub mod plugin_rules;
pub mod private_ingress;
pub mod private_server;
pub mod public_ingress;
mod retention;
mod saves;
mod service;
pub mod settings_guard;
pub mod vault_key_provider;

pub use app_settings::{
    decide_env_setting_migration, decide_secret_env_migration, is_public_app_domain,
    normalize_loopback_ja4_header, record_env_setting_persisted, respelled_in_zone, zone_admits,
    AgentSandboxSettings, AiChatLimitsSettings, AiConfigSettings, AiWorkspaceFileLimitsSettings,
    AnalyticsRetentionSettings, AppSettings, BackupExecutorSettings, BlobSettings,
    BuildLimitsSettings, CeilingEnforcement, CertificateKeyAlgorithm, ClickHouseSettings,
    CloudSettings, ClusterDnsSettings, ConnectionLimitSettings, ContainerLogSettings,
    ControlPlaneResourceSettings, DiskSpaceAlertSettings, DnsProviderSettings,
    DockerRegistrySettings, EnvMigrationLedger, EnvSecret, EnvSettingMigratedAudit,
    EnvSettingMigration, ErrorIngestSettings, GeoLicenseKeyIntent, GeoSettings, GeoSettingsError,
    ImageRetentionSettings, KvSettings, LetsEncryptSettings, LoopbackJa4HeaderError,
    ManagedServiceHealthcheckSettings, McpServerSettings, MetricsStoreKind, MonitoringSettings,
    MultiNodeSettings, ObservabilityCompressionSettings, OnDemandTlsSettings,
    OnDemandZoneUnavailable, OtelIngestSettings, OtelIngestSettingsError, OtelS3ArchiveSettings,
    OtelS3Credentials, PreviewGatewaySettings, ProviderConfig, RateLimitSettings,
    RequestTimeoutSettings, ScreenshotSettings, SecurityHeadersSettings, SelfUpdateSettings,
    ShieldAutoBanSettings, ShieldSettings, TenantResourceCeilings, UnroutedHostSettings,
    UnroutedHostSettingsError, UpdateShieldAutoBanRequest, UpdateShieldSettingsRequest,
    VaultAgentProxySettings, DEFAULT_ANALYTICS_EVENTS_RETENTION_DAYS,
    DEFAULT_BACKUP_EXECUTOR_MAX_CONCURRENT, DEFAULT_CLOUD_TELEMETRY_BULK_ANOMALY_FACTOR,
    DEFAULT_CLOUD_TELEMETRY_OUTBOX_MAX_BYTES, DEFAULT_GEO_REFRESH_INTERVAL_HOURS,
    DEFAULT_GEO_STALE_LOOKUP_DAYS, DEFAULT_OTEL_RATE_LIMIT_REQUESTS,
    DEFAULT_OTEL_RATE_LIMIT_WINDOW_SECS, DEFAULT_OTEL_S3_ARCHIVE_PREFIX,
    DEFAULT_SESSION_LIFETIME_HOURS, DEFAULT_STOPPED_SANDBOX_RETENTION_DAYS,
    DEFAULT_UNREFERENCED_IP_RETENTION_DAYS, DEFAULT_VAULT_AGENT_PROXY_PORT,
    ENV_MIGRATION_LEDGER_KEY, GEO_CHECK_STATUS_ERROR, GEO_CHECK_STATUS_OK,
    GEO_CHECK_STATUS_SKIPPED_NO_LICENSE_KEY, GEO_CHECK_STATUS_SKIPPED_PRIVATE_SERVER,
    GEO_SOURCE_BUNDLED_GITHUB, GEO_SOURCE_MAXMIND_OFFICIAL, IP_REFERENCE_SLACK_DAYS,
    MAX_BACKUP_EXECUTOR_MAX_CONCURRENT, MAX_CLOUD_TELEMETRY_BULK_ANOMALY_FACTOR,
    MAX_GEO_REFRESH_INTERVAL_HOURS, MAX_GEO_STALE_LOOKUP_DAYS, MAX_SCRAPE_INTERVAL_SECS,
    MAX_STOPPED_SANDBOX_RETENTION_DAYS, MIN_CLOUD_TELEMETRY_BULK_ANOMALY_FACTOR,
    MIN_CLOUD_TELEMETRY_OUTBOX_MAX_BYTES, MIN_GEO_REFRESH_INTERVAL_HOURS,
    MIN_GEO_STALE_LOOKUP_DAYS, SESSION_IDLE_MINUTES_MAX, SESSION_IDLE_MINUTES_MIN,
    SESSION_LIFETIME_HOURS_MAX, SESSION_LIFETIME_HOURS_MIN,
};
pub use disk_status::{
    collect_disk_status, disk_for_path, get_disk_info, DiskInfo, DiskSpaceAlert,
    DiskSpaceCheckResult, DiskStatusError,
};
pub use enrollment_tokens::{EnrollmentError, EnrollmentTokenService, MintParams};
pub use installation_key_check::{try_installation_key, KeyEvidence, Unclear};
pub use installation_key_doubt::{
    installation_key_is_doubted, installation_key_is_recorded, replaceable_values,
    InstallationKeyStatus, ReplaceableValues,
};
pub use installation_secrets::{
    bootstrap_stateless_requested, inspect_installation_secrets_with, installation_key_source,
    resolve_installation_secrets, InspectedSecret, InstallationSecrets,
    InstallationSecretsInspection, SecretSource, AUTH_SECRET_ENV, AUTH_SECRET_FILE_ENV,
    ENCRYPTION_KEY_ENV, ENCRYPTION_KEY_FILE_ENV, STATELESS_ENV,
};
pub use missing_key::{
    refuse_new_key_over_encrypted_values, refuse_new_key_over_encrypted_values_in,
    would_create_key, MissingKeyError,
};
pub use retention::{settings_retention_resolver, RETENTION_REFRESH_INTERVAL};
pub use saves::settle_for_command;
pub use service::{
    anonymous_telemetry_preference, data_dir_from_environment, installation_mode,
    stateless_instance_id, stateless_telemetry_anonymous_id, stored_clickhouse_compression,
    CloudAppDomain, CloudExternalUrl, ClusterCaRotationResult, ClusterNetworkState, ConfigService,
    ConfigServiceError, EffectiveTelemetryPolicies, InstallationMode, RetentionPolicy,
    SecuritySettingValues, SecuritySettingsRecorder, ServerConfig, SettingsRevisionCheck,
    SettingsUnavailableReason, SettingsUpdateResult, TrustedPrivateNetworksIntent,
    TrustedProxyRangesIntent, AUTH_SECRET_FILE, ENCRYPTION_KEY_FILE, PIPELINE_LOGS_DIR_NAME,
};
// Used by the settings handlers in `temps-config-handlers`.
pub use service::{
    another_administrator_has_mfa, is_unset_preview_domain, keep_certificate_contact,
    preserve_provider_credential_proof, rebase_on_cloud_app_domain, rebase_on_cloud_external_url,
    store_new_installation_rules, turn_on_awaited_second_factor_rule,
    NEW_INSTALLATION_SESSION_IDLE_MINUTES,
};
