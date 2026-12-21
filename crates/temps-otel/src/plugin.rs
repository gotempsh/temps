// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Plugin registration for the OTel subsystem.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use temps_config::EnvSettingMigration;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use tracing::{debug, error, info, warn};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::anomaly::detector::{AnomalyDetector, AnomalyDetectorConfig};
use crate::handlers;
use crate::handlers::cloud_backfill_handler;
use crate::handlers::cloud_bulk_activation_handler;
use crate::handlers::cloud_telemetry_handler;
use crate::handlers::dashboard_handler;
use crate::handlers::facet_handler;
use crate::handlers::ingest_handler;
use crate::handlers::metric_alert_handler;
use crate::handlers::query_handler;
use crate::ingest::auth::OtelAuthService;
use crate::ingest::rate_limit::RateLimiter;
use crate::memory::OtelMemoryProfile;
use crate::relay::OtelRelay;
use crate::services::cross_project::{prune_stale_hints, CrossProjectTraceService, TraceHintMsg};
use crate::services::facet_service::FacetService;
use crate::services::health_service::HealthComputeService;
use crate::services::OtelService;
use crate::storage::clickhouse::{ClickHouseOtelConfig, ClickHouseOtelStorage};
use crate::storage::timescaledb::TimescaleDbStorage;
use crate::OtelAppState;
use temps_metrics::{MetricsStore, TimescaleMetricsStore};

// ── Configuration ───────────────────────────────────────────────────

/// OTel subsystem configuration for one process run.
///
/// Built once at startup from the `otel_ingest` setting
/// ([`temps_config::OtelIngestSettings`]), with the S3 archive credentials
/// decrypted for the S3 client only. The single exception is the ingest
/// concurrency ceiling, a host-level memory knob (see
/// [`ingest_concurrency_override_from_env`]).
#[derive(Clone)]
pub struct OtelConfig {
    // S3 archival
    pub s3_region: Option<String>,
    pub s3_endpoint: Option<String>,
    pub s3_access_key: Option<String>,
    pub s3_secret_key: Option<String>,
    pub s3_bucket: Option<String>,
    pub s3_prefix: String,

    // Retention. The windows themselves come from the `observability_retention`
    // setting (TimescaleDB retention policies, ClickHouse per-row TTL).
    pub retention_check_interval_secs: u64,

    // Rate limiting
    pub rate_limit_requests: u32,
    pub rate_limit_window_secs: u64,

    // Quota. `None` (the default) disables per-project storage quotas
    // entirely — ingest skips the quota check and its expensive per-project
    // usage estimate. Set `otel_ingest.quota_gb_per_project` to opt in.
    pub quota_bytes_per_project: Option<u64>,

    // Background tasks
    pub enable_health_compute: bool,
    pub enable_anomaly_detection: bool,

    // Ingest backpressure. Process-wide operational tuning knob (not
    // per-tenant config) — see `crate::services::otel_service::DEFAULT_MAX_CONCURRENT_INGEST_REQUESTS`.
    pub max_concurrent_ingest_requests: usize,

    /// Startup-derived memory bounds shared by ingest and relay queues.
    pub memory_profile: OtelMemoryProfile,

    /// Whether the ingest concurrency was explicitly configured instead of
    /// selected from effective memory.
    pub ingest_concurrency_overridden: bool,
}

/// `Debug` never prints the S3 credentials.
impl std::fmt::Debug for OtelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OtelConfig")
            .field("s3_region", &self.s3_region)
            .field("s3_endpoint", &self.s3_endpoint)
            .field("s3_access_key_set", &self.s3_access_key.is_some())
            .field("s3_secret_key_set", &self.s3_secret_key.is_some())
            .field("s3_bucket", &self.s3_bucket)
            .field("s3_prefix", &self.s3_prefix)
            .field(
                "retention_check_interval_secs",
                &self.retention_check_interval_secs,
            )
            .field("rate_limit_requests", &self.rate_limit_requests)
            .field("rate_limit_window_secs", &self.rate_limit_window_secs)
            .field("quota_bytes_per_project", &self.quota_bytes_per_project)
            .field("enable_health_compute", &self.enable_health_compute)
            .field("enable_anomaly_detection", &self.enable_anomaly_detection)
            .field(
                "max_concurrent_ingest_requests",
                &self.max_concurrent_ingest_requests,
            )
            .field("memory_profile", &self.memory_profile)
            .field(
                "ingest_concurrency_overridden",
                &self.ingest_concurrency_overridden,
            )
            .finish()
    }
}

impl Default for OtelConfig {
    fn default() -> Self {
        Self {
            s3_region: None,
            s3_endpoint: None,
            s3_access_key: None,
            s3_secret_key: None,
            s3_bucket: None,
            s3_prefix: temps_config::DEFAULT_OTEL_S3_ARCHIVE_PREFIX.to_string(),
            retention_check_interval_secs: 3600, // 1 hour
            rate_limit_requests: temps_config::DEFAULT_OTEL_RATE_LIMIT_REQUESTS,
            rate_limit_window_secs: temps_config::DEFAULT_OTEL_RATE_LIMIT_WINDOW_SECS,
            quota_bytes_per_project: None, // quota disabled unless configured
            enable_health_compute: true,
            enable_anomaly_detection: true,
            max_concurrent_ingest_requests:
                crate::services::otel_service::DEFAULT_MAX_CONCURRENT_INGEST_REQUESTS,
            memory_profile: OtelMemoryProfile::fallback(),
            ingest_concurrency_overridden: false,
        }
    }
}

impl OtelConfig {
    /// Build the runtime configuration from the stored `otel_ingest`
    /// settings and their decrypted archive credentials, plus the detected
    /// memory profile and the host-level ingest concurrency override.
    pub fn from_settings(
        settings: &temps_config::OtelIngestSettings,
        credentials: Option<temps_config::OtelS3Credentials>,
        memory_profile: OtelMemoryProfile,
        ingest_concurrency_override: Option<usize>,
    ) -> Self {
        let archive = &settings.s3_archive;
        let (s3_access_key, s3_secret_key) = match credentials {
            Some(credentials) => (Some(credentials.access_key), Some(credentials.secret_key)),
            None => (None, None),
        };
        Self {
            s3_region: archive.region.clone(),
            s3_endpoint: archive.endpoint.clone(),
            s3_access_key,
            s3_secret_key,
            s3_bucket: archive.bucket.clone(),
            s3_prefix: archive.prefix.clone(),
            rate_limit_requests: settings.rate_limit_requests,
            rate_limit_window_secs: settings.rate_limit_window_secs,
            quota_bytes_per_project: settings.quota_bytes_per_project(),
            enable_health_compute: settings.enable_health_compute,
            enable_anomaly_detection: settings.enable_anomaly_detection,
            max_concurrent_ingest_requests: ingest_concurrency_override
                .unwrap_or(memory_profile.max_concurrent_ingest_requests),
            ingest_concurrency_overridden: ingest_concurrency_override.is_some(),
            memory_profile,
            ..Self::default()
        }
    }

    /// Returns true if S3 archival is fully configured.
    pub fn has_s3_config(&self) -> bool {
        self.s3_region.is_some()
            && self.s3_access_key.is_some()
            && self.s3_secret_key.is_some()
            && self.s3_bucket.is_some()
    }
}

/// `TEMPS_OTEL_MAX_CONCURRENT_INGEST_REQUESTS`, the one OTel knob that stays
/// in the environment.
///
/// It overrides a ceiling that is otherwise derived from *this host's*
/// effective memory ([`OtelMemoryProfile::detect`]), so it describes the
/// machine, not the installation: a settings row would carry one host's
/// memory budget to a replacement control plane with a different amount of
/// RAM. It is a process-wide operational knob in the sense of CLAUDE.md's
/// "Process-wide ops/debug toggles", read once at startup.
#[allow(
    clippy::disallowed_methods,
    reason = "host-level memory knob overriding the per-host detected ingest ceiling; read once \
              at startup (see doc comment)"
)]
fn ingest_concurrency_override_from_env() -> Option<usize> {
    let value = std::env::var("TEMPS_OTEL_MAX_CONCURRENT_INGEST_REQUESTS").ok()?;
    let parsed = parse_max_concurrent_ingest_requests(&value);
    if parsed.is_none() {
        warn!(
            value = %value,
            "TEMPS_OTEL_MAX_CONCURRENT_INGEST_REQUESTS is set but is not a positive \
             integer within the supported range; keeping the automatically selected ingest \
             concurrency ceiling"
        );
    }
    parsed
}

/// `TEMPS_OTEL_RETENTION_DAYS` was parsed by earlier releases but never
/// applied to any store. Only its presence is checked, to tell the operator.
#[allow(
    clippy::disallowed_methods,
    reason = "presence check only, to warn that a long-removed variable has no effect"
)]
fn warn_if_retention_days_env_set() {
    if std::env::var_os("TEMPS_OTEL_RETENTION_DAYS").is_some() {
        warn!(
            "TEMPS_OTEL_RETENTION_DAYS is set but has no effect. Configure OTel retention \
             in Settings > Monitoring (observability_retention.otel_spans_days, \
             otel_logs_days and otel_metrics_days) instead."
        );
    }
}

// ── One-release shim: TEMPS_OTEL_* -> otel_ingest ───────────────────

const OTEL_S3_ACCESS_KEY_SETTING: &str = "otel_ingest.s3_archive.access_key_encrypted";
const OTEL_S3_SECRET_KEY_SETTING: &str = "otel_ingest.s3_archive.secret_key_encrypted";

/// The deprecated `TEMPS_OTEL_*` variables, read once at startup.
#[derive(Default, Clone)]
struct OtelEnvSnapshot {
    s3_region: Option<String>,
    s3_endpoint: Option<String>,
    s3_access_key: Option<String>,
    s3_secret_key: Option<String>,
    s3_bucket: Option<String>,
    s3_prefix: Option<String>,
    rate_limit: Option<String>,
    rate_limit_window_secs: Option<String>,
    quota_gb: Option<String>,
    enable_health_compute: Option<String>,
    enable_anomaly_detection: Option<String>,
}

impl OtelEnvSnapshot {
    #[allow(
        clippy::disallowed_methods,
        reason = "one-release deprecation shim: read once at startup and persisted into the \
                  otel_ingest setting; never read again at runtime"
    )]
    fn from_process_env() -> Self {
        let read = |name: &str| std::env::var(name).ok();
        Self {
            s3_region: read("TEMPS_OTEL_S3_REGION"),
            s3_endpoint: read("TEMPS_OTEL_S3_ENDPOINT"),
            s3_access_key: read("TEMPS_OTEL_S3_ACCESS_KEY"),
            s3_secret_key: read("TEMPS_OTEL_S3_SECRET_KEY"),
            s3_bucket: read("TEMPS_OTEL_S3_BUCKET"),
            s3_prefix: read("TEMPS_OTEL_S3_PREFIX"),
            rate_limit: read("TEMPS_OTEL_RATE_LIMIT"),
            rate_limit_window_secs: read("TEMPS_OTEL_RATE_LIMIT_WINDOW_SECS"),
            quota_gb: read("TEMPS_OTEL_QUOTA_GB"),
            enable_health_compute: read("TEMPS_OTEL_ENABLE_HEALTH_COMPUTE"),
            enable_anomaly_detection: read("TEMPS_OTEL_ENABLE_ANOMALY_DETECTION"),
        }
    }
}

/// What each deprecated variable means for the stored `otel_ingest` section.
/// Built by [`plan_otel_env_migration`], which is pure.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OtelEnvMigrationPlan {
    s3_region: EnvSettingMigration<Option<String>>,
    s3_endpoint: EnvSettingMigration<Option<String>>,
    s3_bucket: EnvSettingMigration<Option<String>>,
    s3_prefix: EnvSettingMigration<String>,
    s3_access_key: EnvSettingMigration<temps_config::EnvSecret>,
    s3_secret_key: EnvSettingMigration<temps_config::EnvSecret>,
    rate_limit_requests: EnvSettingMigration<u32>,
    rate_limit_window_secs: EnvSettingMigration<u64>,
    quota_gb_per_project: EnvSettingMigration<Option<u64>>,
    enable_health_compute: EnvSettingMigration<bool>,
    enable_anomaly_detection: EnvSettingMigration<bool>,
}

/// The pre-settings truthiness rule: anything but `0`/`false` enabled it.
fn parse_otel_env_bool(raw: &str) -> Result<bool, String> {
    Ok(raw != "0" && raw != "false")
}

fn plan_otel_env_migration(
    env: &OtelEnvSnapshot,
    stored: &temps_config::OtelIngestSettings,
) -> OtelEnvMigrationPlan {
    use temps_config::decide_env_setting_migration as decide;
    use temps_config::decide_secret_env_migration;
    let defaults = temps_config::OtelIngestSettings::default();
    let some_string = |raw: &str| Ok::<_, String>(Some(raw.to_string()));
    OtelEnvMigrationPlan {
        s3_region: decide(
            env.s3_region.as_deref(),
            &stored.s3_archive.region,
            &None,
            some_string,
        ),
        s3_endpoint: decide(
            env.s3_endpoint.as_deref(),
            &stored.s3_archive.endpoint,
            &None,
            some_string,
        ),
        s3_bucket: decide(
            env.s3_bucket.as_deref(),
            &stored.s3_archive.bucket,
            &None,
            some_string,
        ),
        s3_prefix: decide(
            env.s3_prefix.as_deref(),
            &stored.s3_archive.prefix,
            &defaults.s3_archive.prefix,
            |raw| Ok(raw.to_string()),
        ),
        s3_access_key: decide_secret_env_migration(
            env.s3_access_key.as_deref(),
            stored.s3_archive.access_key_configured(),
        ),
        s3_secret_key: decide_secret_env_migration(
            env.s3_secret_key.as_deref(),
            stored.s3_archive.secret_key_configured(),
        ),
        rate_limit_requests: decide(
            env.rate_limit.as_deref(),
            &stored.rate_limit_requests,
            &defaults.rate_limit_requests,
            |raw| match raw.parse::<u32>() {
                Ok(limit) if limit > 0 => Ok(limit),
                _ => Err("expected a positive integer".to_string()),
            },
        ),
        rate_limit_window_secs: decide(
            env.rate_limit_window_secs.as_deref(),
            &stored.rate_limit_window_secs,
            &defaults.rate_limit_window_secs,
            |raw| match raw.parse::<u64>() {
                Ok(secs) if secs > 0 => Ok(secs),
                _ => Err("expected a positive number of seconds".to_string()),
            },
        ),
        quota_gb_per_project: decide(
            env.quota_gb.as_deref(),
            &stored.quota_gb_per_project,
            &defaults.quota_gb_per_project,
            // 0 keeps quotas disabled, same as leaving the variable unset.
            |raw| {
                raw.parse::<u64>()
                    .map(|gb| (gb > 0).then_some(gb))
                    .map_err(|_| "expected a non-negative integer number of GiB".to_string())
            },
        ),
        enable_health_compute: decide(
            env.enable_health_compute.as_deref(),
            &stored.enable_health_compute,
            &defaults.enable_health_compute,
            parse_otel_env_bool,
        ),
        enable_anomaly_detection: decide(
            env.enable_anomaly_detection.as_deref(),
            &stored.enable_anomaly_detection,
            &defaults.enable_anomaly_detection,
            parse_otel_env_bool,
        ),
    }
}

impl OtelEnvMigrationPlan {
    /// Ignore every variable an earlier start already acted on.
    fn unless_handled(self, ledger: &temps_config::EnvMigrationLedger) -> Self {
        Self {
            s3_region: self
                .s3_region
                .unless_handled(ledger, "TEMPS_OTEL_S3_REGION"),
            s3_endpoint: self
                .s3_endpoint
                .unless_handled(ledger, "TEMPS_OTEL_S3_ENDPOINT"),
            s3_bucket: self
                .s3_bucket
                .unless_handled(ledger, "TEMPS_OTEL_S3_BUCKET"),
            s3_prefix: self
                .s3_prefix
                .unless_handled(ledger, "TEMPS_OTEL_S3_PREFIX"),
            s3_access_key: self
                .s3_access_key
                .unless_handled(ledger, "TEMPS_OTEL_S3_ACCESS_KEY"),
            s3_secret_key: self
                .s3_secret_key
                .unless_handled(ledger, "TEMPS_OTEL_S3_SECRET_KEY"),
            rate_limit_requests: self
                .rate_limit_requests
                .unless_handled(ledger, "TEMPS_OTEL_RATE_LIMIT"),
            rate_limit_window_secs: self
                .rate_limit_window_secs
                .unless_handled(ledger, "TEMPS_OTEL_RATE_LIMIT_WINDOW_SECS"),
            quota_gb_per_project: self
                .quota_gb_per_project
                .unless_handled(ledger, "TEMPS_OTEL_QUOTA_GB"),
            enable_health_compute: self
                .enable_health_compute
                .unless_handled(ledger, "TEMPS_OTEL_ENABLE_HEALTH_COMPUTE"),
            enable_anomaly_detection: self
                .enable_anomaly_detection
                .unless_handled(ledger, "TEMPS_OTEL_ENABLE_ANOMALY_DETECTION"),
        }
    }

    /// Variables the shim is done with without writing them, to record in
    /// the ledger right away.
    fn settled_without_write(&self) -> Vec<&'static str> {
        [
            (
                self.s3_region.is_settled_without_write(),
                "TEMPS_OTEL_S3_REGION",
            ),
            (
                self.s3_endpoint.is_settled_without_write(),
                "TEMPS_OTEL_S3_ENDPOINT",
            ),
            (
                self.s3_bucket.is_settled_without_write(),
                "TEMPS_OTEL_S3_BUCKET",
            ),
            (
                self.s3_prefix.is_settled_without_write(),
                "TEMPS_OTEL_S3_PREFIX",
            ),
            (
                self.s3_access_key.is_settled_without_write(),
                "TEMPS_OTEL_S3_ACCESS_KEY",
            ),
            (
                self.s3_secret_key.is_settled_without_write(),
                "TEMPS_OTEL_S3_SECRET_KEY",
            ),
            (
                self.rate_limit_requests.is_settled_without_write(),
                "TEMPS_OTEL_RATE_LIMIT",
            ),
            (
                self.rate_limit_window_secs.is_settled_without_write(),
                "TEMPS_OTEL_RATE_LIMIT_WINDOW_SECS",
            ),
            (
                self.quota_gb_per_project.is_settled_without_write(),
                "TEMPS_OTEL_QUOTA_GB",
            ),
            (
                self.enable_health_compute.is_settled_without_write(),
                "TEMPS_OTEL_ENABLE_HEALTH_COMPUTE",
            ),
            (
                self.enable_anomaly_detection.is_settled_without_write(),
                "TEMPS_OTEL_ENABLE_ANOMALY_DETECTION",
            ),
        ]
        .into_iter()
        .filter_map(|(settled, env_var)| settled.then_some(env_var))
        .collect()
    }

    /// Emit the deprecation warning for every variable that was set.
    fn log(&self) {
        self.s3_region
            .log("TEMPS_OTEL_S3_REGION", "otel_ingest.s3_archive.region");
        self.s3_endpoint
            .log("TEMPS_OTEL_S3_ENDPOINT", "otel_ingest.s3_archive.endpoint");
        self.s3_bucket
            .log("TEMPS_OTEL_S3_BUCKET", "otel_ingest.s3_archive.bucket");
        self.s3_prefix
            .log("TEMPS_OTEL_S3_PREFIX", "otel_ingest.s3_archive.prefix");
        self.s3_access_key
            .log("TEMPS_OTEL_S3_ACCESS_KEY", OTEL_S3_ACCESS_KEY_SETTING);
        self.s3_secret_key
            .log("TEMPS_OTEL_S3_SECRET_KEY", OTEL_S3_SECRET_KEY_SETTING);
        self.rate_limit_requests
            .log("TEMPS_OTEL_RATE_LIMIT", "otel_ingest.rate_limit_requests");
        self.rate_limit_window_secs.log(
            "TEMPS_OTEL_RATE_LIMIT_WINDOW_SECS",
            "otel_ingest.rate_limit_window_secs",
        );
        self.quota_gb_per_project
            .log("TEMPS_OTEL_QUOTA_GB", "otel_ingest.quota_gb_per_project");
        self.enable_health_compute.log(
            "TEMPS_OTEL_ENABLE_HEALTH_COMPUTE",
            "otel_ingest.enable_health_compute",
        );
        self.enable_anomaly_detection.log(
            "TEMPS_OTEL_ENABLE_ANOMALY_DETECTION",
            "otel_ingest.enable_anomaly_detection",
        );
    }

    /// Apply every `Persist` outcome to `target`, with the credentials
    /// already encrypted by the caller. Returns the (variable, setting) pairs
    /// written, for the audit record.
    fn apply(
        self,
        target: &mut temps_config::OtelIngestSettings,
        access_key_encrypted: Option<String>,
        secret_key_encrypted: Option<String>,
    ) -> Vec<(&'static str, &'static str)> {
        let mut written = Vec::new();
        let mut record = |persisted: bool, env_var: &'static str, setting: &'static str| {
            if persisted {
                written.push((env_var, setting));
            }
        };
        if let Some(value) = self.s3_region.into_persist() {
            target.s3_archive.region = value;
            record(
                true,
                "TEMPS_OTEL_S3_REGION",
                "otel_ingest.s3_archive.region",
            );
        }
        if let Some(value) = self.s3_endpoint.into_persist() {
            target.s3_archive.endpoint = value;
            record(
                true,
                "TEMPS_OTEL_S3_ENDPOINT",
                "otel_ingest.s3_archive.endpoint",
            );
        }
        if let Some(value) = self.s3_bucket.into_persist() {
            target.s3_archive.bucket = value;
            record(
                true,
                "TEMPS_OTEL_S3_BUCKET",
                "otel_ingest.s3_archive.bucket",
            );
        }
        if let Some(value) = self.s3_prefix.into_persist() {
            target.s3_archive.prefix = value;
            record(
                true,
                "TEMPS_OTEL_S3_PREFIX",
                "otel_ingest.s3_archive.prefix",
            );
        }
        if let Some(ciphertext) = access_key_encrypted {
            target.s3_archive.access_key_encrypted = Some(ciphertext);
            record(true, "TEMPS_OTEL_S3_ACCESS_KEY", OTEL_S3_ACCESS_KEY_SETTING);
        }
        if let Some(ciphertext) = secret_key_encrypted {
            target.s3_archive.secret_key_encrypted = Some(ciphertext);
            record(true, "TEMPS_OTEL_S3_SECRET_KEY", OTEL_S3_SECRET_KEY_SETTING);
        }
        if let Some(value) = self.rate_limit_requests.into_persist() {
            target.rate_limit_requests = value;
            record(
                true,
                "TEMPS_OTEL_RATE_LIMIT",
                "otel_ingest.rate_limit_requests",
            );
        }
        if let Some(value) = self.rate_limit_window_secs.into_persist() {
            target.rate_limit_window_secs = value;
            record(
                true,
                "TEMPS_OTEL_RATE_LIMIT_WINDOW_SECS",
                "otel_ingest.rate_limit_window_secs",
            );
        }
        if let Some(value) = self.quota_gb_per_project.into_persist() {
            target.quota_gb_per_project = value;
            record(
                true,
                "TEMPS_OTEL_QUOTA_GB",
                "otel_ingest.quota_gb_per_project",
            );
        }
        if let Some(value) = self.enable_health_compute.into_persist() {
            target.enable_health_compute = value;
            record(
                true,
                "TEMPS_OTEL_ENABLE_HEALTH_COMPUTE",
                "otel_ingest.enable_health_compute",
            );
        }
        if let Some(value) = self.enable_anomaly_detection.into_persist() {
            target.enable_anomaly_detection = value;
            record(
                true,
                "TEMPS_OTEL_ENABLE_ANOMALY_DETECTION",
                "otel_ingest.enable_anomaly_detection",
            );
        }
        written
    }
}

/// Encrypt a credential the plan wants to persist. Without an
/// `EncryptionService`, or if encryption fails, the credential is not
/// persisted (never stored in plaintext) and the failure is logged.
fn encrypt_env_secret(
    plan: &EnvSettingMigration<temps_config::EnvSecret>,
    encryption: Option<&temps_core::EncryptionService>,
    env_var: &'static str,
) -> Option<String> {
    let EnvSettingMigration::Persist(secret) = plan else {
        return None;
    };
    let Some(encryption) = encryption else {
        error!(
            env_var,
            "{env_var} cannot be migrated: no EncryptionService is registered, and credentials \
             are never stored in plaintext. Enter it in Settings > Monitoring instead"
        );
        return None;
    };
    match encryption.encrypt_string(secret.expose()) {
        Ok(ciphertext) => Some(ciphertext),
        Err(e) => {
            error!(
                env_var,
                "Failed to encrypt {env_var} for migration; not persisted: {e}"
            );
            None
        }
    }
}

/// Load the `otel_ingest` settings, migrating any deprecated `TEMPS_OTEL_*`
/// variable into them once (persisted, audit-logged where an audit logger is
/// registered). Never blocks startup: a read failure falls back to the
/// defaults; a write failure applies the migrated values for this boot only.
async fn resolve_otel_ingest_settings(
    config_service: Option<&temps_config::ConfigService>,
    encryption: Option<&temps_core::EncryptionService>,
    audit: Option<&dyn temps_core::AuditLogger>,
) -> temps_config::OtelIngestSettings {
    let Some(config_service) = config_service else {
        warn!(
            "ConfigService unavailable; OTel ingest uses the default otel_ingest settings and any \
             TEMPS_OTEL_* variables are not migrated"
        );
        return temps_config::OtelIngestSettings::default();
    };
    let stored = match config_service.get_settings().await {
        Ok(settings) => settings.otel_ingest,
        Err(e) => {
            error!(
                "Failed to read otel_ingest settings; using the defaults: {}",
                e
            );
            return temps_config::OtelIngestSettings::default();
        }
    };

    let ledger = config_service.env_migration_ledger_or_empty().await;
    let plan = plan_otel_env_migration(&OtelEnvSnapshot::from_process_env(), &stored)
        .unless_handled(&ledger);
    plan.log();
    config_service
        .mark_env_migrations_handled(&plan.settled_without_write())
        .await;
    let access_ciphertext =
        encrypt_env_secret(&plan.s3_access_key, encryption, "TEMPS_OTEL_S3_ACCESS_KEY");
    let secret_ciphertext =
        encrypt_env_secret(&plan.s3_secret_key, encryption, "TEMPS_OTEL_S3_SECRET_KEY");

    // Dry run against the snapshot: nothing to write means no transaction.
    let mut migrated = stored.clone();
    let written = plan.clone().apply(
        &mut migrated,
        access_ciphertext.clone(),
        secret_ciphertext.clone(),
    );
    if written.is_empty() {
        return stored;
    }

    match config_service
        .update_otel_ingest_settings(move |section| {
            plan.apply(section, access_ciphertext, secret_ciphertext);
        })
        .await
    {
        Ok(saved) => {
            let written_env_vars: Vec<&str> = written.iter().map(|(env_var, _)| *env_var).collect();
            config_service
                .mark_env_migrations_handled(&written_env_vars)
                .await;
            for (env_var, setting) in written {
                temps_config::record_env_setting_persisted(audit, env_var, setting).await;
            }
            saved
        }
        Err(e) => {
            error!(
                "Failed to persist deprecated TEMPS_OTEL_* variables into otel_ingest; applying \
                 them for this boot only: {}",
                e
            );
            migrated
        }
    }
}

/// Parses `TEMPS_OTEL_MAX_CONCURRENT_INGEST_REQUESTS`. Returns `None` (caller
/// keeps the default) for anything that isn't a positive integer within
/// `Semaphore::MAX_PERMITS` — `Semaphore::new` asserts on that bound and would
/// otherwise panic the process at startup on a mistyped value.
///
/// A free function so this parsing/bounds logic is unit-testable without
/// mutating process-global environment variables.
fn parse_max_concurrent_ingest_requests(v: &str) -> Option<usize> {
    let limit = v.parse::<usize>().ok()?;
    (limit > 0 && limit <= tokio::sync::Semaphore::MAX_PERMITS).then_some(limit)
}

/// Number of counters the OTel pipeline-stats sampler publishes each cycle —
/// one per [`crate::types::PipelineStats`] field.
pub const OTEL_PIPELINE_STAT_COUNT: usize = 15;

/// How often the pipeline-stats sampler snapshots the counters, in seconds.
///
/// Public because a stored point is a *delta over this interval*, so any
/// reader charting the series has to state the unit — see
/// `PipelineHistoryResponse::sample_interval_seconds`. A chart that says
/// "12 dropped spans" without saying "per minute" is not interpretable.
pub const OTEL_STATS_SAMPLE_INTERVAL_SECS: u64 = 60;

/// Synthetic node ID of the control plane (mirrors the proxy metrics sampler).
///
/// The pipeline counters are process-wide, not per-node and not per-project,
/// so they are written against `SourceKind::Node` / id 0 — the same synthetic
/// source the `proxy.*` metrics use.
pub const CONTROL_PLANE_NODE_ID: i32 = 0;

/// Every metric name the pipeline-stats sampler writes, in display order.
///
/// The **single source of truth** shared by the writer
/// ([`pipeline_stat_deltas`]) and the reader
/// (`GET /otel/pipeline-history`). Without this, adding a counter to
/// [`crate::types::PipelineStats`] would mean editing the sampler, the query
/// handler and the UI separately — and the failure mode of forgetting one is
/// silent: a metric that is written but never charted, or charted but never
/// written. `pipeline_stat_deltas_match_metric_names` pins the two together.
///
/// Order is deliberate — received/stored/dropped triplets stay adjacent so the
/// UI can render them as one panel per signal.
pub const OTEL_PIPELINE_METRIC_NAMES: [&str; OTEL_PIPELINE_STAT_COUNT] = [
    "otel.rate_limited_requests",
    "otel.quota_exceeded_requests",
    "otel.metrics_received",
    "otel.metrics_stored",
    "otel.metrics_dropped",
    "otel.spans_received",
    "otel.spans_stored",
    "otel.spans_dropped",
    "otel.logs_received",
    "otel.logs_stored_db",
    "otel.logs_stored_s3",
    "otel.logs_dropped",
    "otel.ingest_errors",
    "otel.relay_dropped_batches",
    "otel.relay_dropped_items",
];

/// Turn a pipeline-stats snapshot plus the previous cycle's checkpoint into the
/// `(metric name, delta)` pairs the sampler writes to the metrics store.
///
/// Deltas rather than cumulative values, so a point reads as "events in the
/// last sample window" and an alert threshold like `> 10` means what an
/// operator expects. `saturating_sub` guards the one case where the sequence
/// is not monotonic: a process restart zeroes every atomic, which would
/// otherwise underflow into a nonsense value.
///
/// A free function so the naming and the arithmetic are unit-testable without
/// standing up the sampler task, a metrics store, or a 60-second timer.
fn pipeline_stat_deltas(
    snap: &crate::types::PipelineStats,
    prev: &crate::types::PipelineStats,
) -> [(&'static str, u64); OTEL_PIPELINE_STAT_COUNT] {
    [
        (
            "otel.rate_limited_requests",
            snap.rate_limited_requests
                .saturating_sub(prev.rate_limited_requests),
        ),
        (
            "otel.quota_exceeded_requests",
            snap.quota_exceeded_requests
                .saturating_sub(prev.quota_exceeded_requests),
        ),
        (
            "otel.metrics_received",
            snap.metrics_received.saturating_sub(prev.metrics_received),
        ),
        (
            "otel.metrics_stored",
            snap.metrics_stored.saturating_sub(prev.metrics_stored),
        ),
        (
            "otel.metrics_dropped",
            snap.metrics_dropped.saturating_sub(prev.metrics_dropped),
        ),
        (
            "otel.spans_received",
            snap.spans_received.saturating_sub(prev.spans_received),
        ),
        (
            "otel.spans_stored",
            snap.spans_stored.saturating_sub(prev.spans_stored),
        ),
        (
            "otel.spans_dropped",
            snap.spans_dropped.saturating_sub(prev.spans_dropped),
        ),
        (
            "otel.logs_received",
            snap.logs_received.saturating_sub(prev.logs_received),
        ),
        (
            "otel.logs_stored_db",
            snap.logs_stored_db.saturating_sub(prev.logs_stored_db),
        ),
        (
            "otel.logs_stored_s3",
            snap.logs_stored_s3.saturating_sub(prev.logs_stored_s3),
        ),
        (
            "otel.logs_dropped",
            snap.logs_dropped.saturating_sub(prev.logs_dropped),
        ),
        (
            "otel.ingest_errors",
            snap.ingest_errors.saturating_sub(prev.ingest_errors),
        ),
        (
            "otel.relay_dropped_batches",
            snap.relay_dropped_batches
                .saturating_sub(prev.relay_dropped_batches),
        ),
        (
            "otel.relay_dropped_items",
            snap.relay_dropped_items
                .saturating_sub(prev.relay_dropped_items),
        ),
    ]
}

// ── OpenAPI Schema ──────────────────────────────────────────────────

#[derive(OpenApiTrait)]
#[openapi(
    paths(
        ingest_handler::ingest_metrics,
        ingest_handler::ingest_traces,
        ingest_handler::ingest_logs,
        ingest_handler::ingest_metrics_by_path,
        ingest_handler::ingest_traces_by_path,
        ingest_handler::ingest_logs_by_path,
        query_handler::query_metrics,
        query_handler::list_metric_names,
        query_handler::list_metric_label_keys,
        query_handler::list_metric_label_values,
        query_handler::query_traces,
        query_handler::query_trace_summaries,
        crate::handlers::global_traces::query_global_trace_summaries,
        crate::handlers::global_traces::query_global_traces,
        query_handler::query_span_stats,
        query_handler::get_trace,
        query_handler::query_logs,
        query_handler::list_insights,
        query_handler::get_health,
        query_handler::get_quota,
        query_handler::has_traces,
        cloud_backfill_handler::get_cloud_backfill_status,
        cloud_telemetry_handler::get_cloud_telemetry_status,
        cloud_telemetry_handler::get_project_cloud_telemetry,
        cloud_telemetry_handler::update_project_cloud_telemetry,
        cloud_bulk_activation_handler::estimate_bulk_activation,
        cloud_bulk_activation_handler::create_bulk_activation_job,
        cloud_bulk_activation_handler::get_bulk_activation_job,
        cloud_bulk_activation_handler::get_current_bulk_activation_job,
        cloud_bulk_activation_handler::cancel_bulk_activation_job,
        query_handler::get_pipeline_stats,
        query_handler::get_ingest_errors,
        query_handler::get_pipeline_history,
        query_handler::query_genai_traces,
        query_handler::get_genai_trace,
        query_handler::get_cross_project_trace_siblings,
        query_handler::get_unified_trace,
        facet_handler::list_facets,
        facet_handler::create_facet,
        facet_handler::delete_facet,
        facet_handler::retry_facet_backfill,
        dashboard_handler::list_dashboards,
        dashboard_handler::create_dashboard,
        dashboard_handler::get_dashboard,
        dashboard_handler::update_dashboard,
        dashboard_handler::delete_dashboard,
        metric_alert_handler::list_alerts,
        metric_alert_handler::create_alert,
        metric_alert_handler::get_alert,
        metric_alert_handler::update_alert,
        metric_alert_handler::delete_alert,
        metric_alert_handler::preview_alert,
    ),
    components(
        schemas(
            query_handler::OtelMetricsResponse,
            query_handler::OtelMetricNamesResponse,
            query_handler::OtelMetricLabelKeysResponse,
            query_handler::OtelMetricLabelValuesResponse,
            query_handler::TracesResponse,
            query_handler::TraceSummariesResponse,
            crate::handlers::global_traces::GlobalTraceSummariesResponse,
            crate::handlers::global_traces::GlobalTracesResponse,
            crate::handlers::global_traces::TraceProject,
            crate::handlers::global_traces::GlobalTraceWindow,
            crate::storage::global_traces::GlobalTraceSummary,
            crate::types::TraceSummary,
            query_handler::SpanStatsResponse,
            crate::types::SpanStats,
            query_handler::LogsResponse,
            query_handler::InsightsResponse,
            query_handler::HealthResponse,
            query_handler::QuotaResponse,
            query_handler::HasTracesResponse,
            cloud_backfill_handler::CloudBackfillStatusResponse,
            temps_entities::cloud_telemetry_backfills::CloudTelemetryBackfillStatus,
            temps_entities::cloud_telemetry_fidelity::CloudTelemetryFidelity,
            query_handler::PipelineStatsResponse,
        query_handler::IngestErrorsResponse,
        crate::types::IngestErrorSummary,
        query_handler::PipelineHistoryResponse,
        query_handler::PipelineSeries,
        query_handler::PipelineHistoryPoint,
            crate::types::MetricBucket,
            crate::types::HistogramSummary,
            crate::types::MetricAggregation,
            crate::types::AggregationTemporality,
            crate::types::SpanRecord,
            crate::types::SpanEvent,
            crate::types::SpanKind,
            crate::types::SpanStatusCode,
            crate::types::LogRecord,
            crate::types::LogSeverity,
            crate::types::LogAttributeType,
            crate::types::LogAttributeOperator,
            crate::types::ResourceInfo,
            crate::types::MetricType,
            crate::types::Insight,
            crate::types::InsightSeverity,
            crate::types::InsightStatus,
            crate::types::HealthSummary,
            crate::types::HealthStatus,
            crate::types::StorageQuota,
            crate::types::PipelineStats,
            query_handler::GenAiTraceSummariesResponse,
            query_handler::GenAiTraceDetailResponse,
            crate::types::GenAiTraceSummary,
            crate::types::GenAiSpanDetail,
            crate::types::GenAiEvent,
            query_handler::CrossProjectSiblingRef,
            query_handler::CrossProjectTraceResponse,
            crate::services::cross_project::UnifiedTrace,
            crate::services::cross_project::AnnotatedSpan,
            crate::services::cross_project::ProjectRef,
            crate::services::cross_project::SiblingRef,
            crate::services::cross_project::TraceProjectRef,
            cloud_telemetry_handler::ProjectCloudTelemetryResponse,
            cloud_telemetry_handler::CloudTelemetryWriteStatusResponse,
            cloud_telemetry_handler::UpdateProjectCloudTelemetryRequest,
            cloud_telemetry_handler::TelemetryGapWindowResponse,
            cloud_telemetry_handler::CloudDeliveryGapResponse,
            cloud_telemetry_handler::TelemetryWriteIntervalResponse,
            temps_entities::cloud_telemetry_write_mode::CloudTelemetryWriteMode,
            temps_entities::project_telemetry_write_intervals::TelemetryWriteIntervalReason,
            cloud_bulk_activation_handler::EstimateBulkActivationRequest,
            cloud_bulk_activation_handler::BulkActivationEstimateResponse,
            cloud_bulk_activation_handler::BulkActivationProjectEstimateResponse,
            cloud_bulk_activation_handler::CreateBulkActivationJobRequest,
            cloud_bulk_activation_handler::BulkActivationJobResponse,
            cloud_bulk_activation_handler::BulkActivationJobProjectResponse,
            cloud_bulk_activation_handler::BulkActivationEtaState,
            temps_entities::cloud_telemetry_bulk_jobs::BulkJobStatus,
            temps_entities::cloud_telemetry_bulk_jobs::BulkJobTrigger,
            temps_entities::cloud_telemetry_bulk_job_projects::BulkJobProjectStatus,
            facet_handler::CreateFacetRequest,
            facet_handler::FacetsResponse,
            crate::services::facet_service::FacetCapability,
            crate::services::FacetInfo,
            crate::services::FacetStatus,
            crate::services::FacetBackendKind,
            dashboard_handler::CreateDashboardRequest,
            dashboard_handler::UpdateDashboardRequest,
            dashboard_handler::OtelDashboardResponse,
            dashboard_handler::OtelDashboardsResponse,
            crate::services::dashboard_service::DashboardLayout,
            crate::services::dashboard_service::DashboardSection,
            crate::services::dashboard_service::DashboardTile,
            crate::services::dashboard_service::DashboardTileSource,
            metric_alert_handler::CreateMetricAlertRequest,
            metric_alert_handler::UpdateMetricAlertRequest,
            metric_alert_handler::OtelMetricAlertRuleResponse,
            metric_alert_handler::OtelMetricAlertsResponse,
            crate::services::metric_alert_evaluator::SeriesStateEntry,
            crate::services::metric_alert_service::AlertSeriesSource,
            metric_alert_handler::AnomalyPreviewRequest,
            metric_alert_handler::AnomalyPreviewResponse,
            metric_alert_handler::AnomalyPreviewPointResponse,
            crate::detectors::DetectionConfig,
            crate::detectors::StaticParams,
            crate::detectors::AnomalyParams,
            crate::detectors::ForecastParams,
            crate::detectors::OutlierParams,
            crate::detectors::AutoWatchParams,
            crate::detectors::Comparator,
            crate::detectors::Direction,
            crate::detectors::Seasonality,
            crate::detectors::AnomalyAlgorithm,
            crate::detectors::ForecastAlgorithm,
            crate::detectors::OutlierAlgorithm,
        )
    ),
    info(
        title = "OTel API",
        description = "OpenTelemetry data collection, storage, and analysis endpoints",
        version = "1.0.0"
    ),
    tags(
        (name = "OTel Ingest", description = "OTLP/HTTP ingest endpoints (protobuf)"),
        (name = "OTel", description = "Query endpoints for the monitoring UI"),
        (name = "OTel Facets", description = "Span attribute facet registration (fast-filter slots)"),
        (name = "GenAI", description = "GenAI agent activity tracing endpoints")
    )
)]
pub struct OtelApiDoc;

// ── Plugin ──────────────────────────────────────────────────────────

/// OTel Plugin for Temps.
pub struct OtelPlugin {
    /// Handle to the ClickHouse storage's `RetentionResolver` slot, captured
    /// in `register_services` (before the storage is moved into `Arc<dyn
    /// OtelStorage>`) and written into from `initialize_plugin_services`,
    /// which runs only after every plugin has registered its services.
    /// `register_services` runs in plugin-registration order and this plugin
    /// registers before any later-registered plugin (e.g. one implementing
    /// per-project retention) gets a chance to provide a resolver — same
    /// two-phase handoff `DeploymentsPlugin` uses for `DeploymentGate`.
    retention_resolver_slot: tokio::sync::OnceCell<Arc<temps_core::RetentionResolverSlot>>,
    /// Handle to the `OtelRelaySlot` captured in `register_services` and
    /// written into from `initialize_plugin_services` — same two-phase
    /// handoff as `retention_resolver_slot`. The background relay consumer
    /// (spawned in `register_services`) holds its own `Arc` clone and calls
    /// `relay_slot.relay(msg)` for each batch received from `otel_relay_tx`.
    /// When no plugin provides an `Arc<dyn OtelRelay>`, the slot stays loaded
    /// with `NoopOtelRelay` and the relay loop is a cheap no-op.
    relay_slot: tokio::sync::OnceCell<Arc<crate::relay::OtelRelaySlot>>,
    /// The metric alert evaluator built in `register_services`. Its log and
    /// analytics series come from other plugins (the log aggregator,
    /// insights), which may register after this one, so they are handed to
    /// it in `initialize_plugin_services`, once every plugin has registered:
    /// the same two-phase handoff as `retention_resolver_slot`.
    metric_alert_evaluator: tokio::sync::OnceCell<Arc<crate::services::MetricAlertEvaluator>>,
}

impl OtelPlugin {
    pub fn new() -> Self {
        Self {
            retention_resolver_slot: tokio::sync::OnceCell::new(),
            relay_slot: tokio::sync::OnceCell::new(),
            metric_alert_evaluator: tokio::sync::OnceCell::new(),
        }
    }
}

/// Hand the evaluator the series sources other plugins register: log lines
/// (ADR 108 D1) and analytics visitors and conversions (ADR-126 D5). Called
/// once every plugin has registered, so the order plugins register in cannot
/// decide whether log or analytics alerts work. A source that is missing
/// leaves its rules unevaluated, and each tick says so.
fn wire_alert_series(evaluator: &crate::services::MetricAlertEvaluator, context: &PluginContext) {
    if !evaluator.evaluates_logs() {
        match context.get_service::<dyn temps_core::log_series::LogSeriesSource>() {
            Some(source) => evaluator.set_log_series(source),
            None => debug!("No log series source is registered; log alerts will not be evaluated"),
        }
    }
    match context.get_service::<dyn temps_core::analytics_series::AnalyticsSeriesSource>() {
        Some(source) => {
            evaluator.set_analytics_series(source);
            // Lets the insights capability endpoint report analytics alerts
            // as ready only once something evaluates them.
            if let Some(wiring) =
                context.get_service::<temps_core::analytics_series::AnalyticsAlertWiring>()
            {
                wiring.mark_wired();
            }
            debug!("otel: analytics series wired into the metric alert evaluator");
        }
        None => debug!(
            "No analytics series source is registered; analytics alerts will not be evaluated"
        ),
    }
}

impl Default for OtelPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for OtelPlugin {
    fn name(&self) -> &'static str {
        "otel"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Runtime OTel config comes from the `otel_ingest` setting. A
            // deprecated `TEMPS_OTEL_*` variable is migrated into it once.
            warn_if_retention_days_env_set();
            let otel_config_service = context.get_service::<temps_config::ConfigService>();
            let otel_encryption = context.get_service::<temps_core::EncryptionService>();
            let otel_audit = context.get_service::<dyn temps_core::AuditLogger>();
            let ingest_settings = resolve_otel_ingest_settings(
                otel_config_service.as_deref(),
                otel_encryption.as_deref(),
                otel_audit.as_deref(),
            )
            .await;
            let archive_credentials = if ingest_settings.s3_archive.is_configured() {
                match otel_encryption.as_deref() {
                    Some(encryption) => {
                        match ingest_settings.s3_archive.decrypt_credentials(encryption) {
                            Ok(credentials) => credentials,
                            Err(e) => {
                                error!("{}; OTel S3 log archival is disabled", e);
                                None
                            }
                        }
                    }
                    None => {
                        error!(
                            "OTel S3 log archival is configured but no EncryptionService is \
                             registered to decrypt its credentials; archival is disabled"
                        );
                        None
                    }
                }
            } else {
                None
            };
            let config = OtelConfig::from_settings(
                &ingest_settings,
                archive_credentials,
                OtelMemoryProfile::detect(),
                ingest_concurrency_override_from_env(),
            );
            info!(
                effective_memory_bytes = config.memory_profile.effective_memory_bytes,
                memory_limit_source = config.memory_profile.source.as_str(),
                max_concurrent_ingest_requests = config.max_concurrent_ingest_requests,
                ingest_concurrency_overridden = config.ingest_concurrency_overridden,
                relay_queue_max_bytes = config.memory_profile.relay_queue_max_bytes,
                external_relay_max_bytes = config.memory_profile.external_relay_max_bytes,
                "OTel startup memory limits selected"
            );
            context.register_service(Arc::new(config.memory_profile));
            let db = context.require_service::<sea_orm::DatabaseConnection>();

            // Create S3 archiver if configured
            let s3_client = if config.has_s3_config() {
                match crate::storage::timescaledb::S3LogArchiver::new(
                    config.s3_region.as_deref().unwrap_or("us-east-1"),
                    config.s3_endpoint.as_deref(),
                    config.s3_access_key.as_deref().unwrap_or_default(),
                    config.s3_secret_key.as_deref().unwrap_or_default(),
                    config.s3_bucket.clone().unwrap_or_default(),
                    config.s3_prefix.clone(),
                )
                .await
                {
                    Ok(archiver) => {
                        info!(
                            "OTel S3 log archiver configured (bucket: {})",
                            config.s3_bucket.as_deref().unwrap_or("?")
                        );
                        Some(Arc::new(archiver))
                    }
                    Err(e) => {
                        error!(
                            "Failed to create S3 log archiver: {}, log archival will be disabled",
                            e
                        );
                        None
                    }
                }
            } else {
                debug!(
                    "OTel S3 log archival not configured (set otel_ingest.s3_archive in Settings \
                     to enable)"
                );
                None
            };

            // ── Storage backend selection ────────────────────────────
            //
            // When all four TEMPS_CLICKHOUSE_* env vars are set,
            // ClickHouseOtelStorage is the backend for span telemetry.
            // Non-span methods (metrics, logs, insights, health, quota)
            // are always delegated to TimescaleDbStorage regardless.
            // When ClickHouse is not configured, TimescaleDbStorage is
            // used for everything — the default, unchanged path.
            // The wire-compression mode every ClickHouse client of this process
            // uses, resolved once from the stored `clickhouse.compression`
            // setting by `ConfigPlugin`. Without a ConfigService (a stripped
            // test context) the default applies, as it did before the mode
            // was configurable.
            let clickhouse_compression = match context.get_service::<temps_config::ConfigService>()
            {
                Some(config_service) => config_service.clickhouse_compression(),
                None => {
                    tracing::warn!(
                        "ConfigService unavailable; ClickHouse OTel clients use the default \
                         compression mode instead of the stored setting"
                    );
                    temps_clickhouse::ClickHouseCompression::default()
                }
            };
            let ch_config = read_clickhouse_otel_config_from_env()
                .map(|cfg| cfg.with_compression(clickhouse_compression));

            // ── Facet cache ──────────────────────────────────────────────────
            //
            // Created before both storage backends so ClickHouse, TimescaleDB
            // (whichever is the ingest/query fast-path) and FacetService
            // (create/delete) all share the same Arc. The cache starts empty;
            // FacetService loads initial data from Postgres below.
            let facet_cache: crate::services::FacetCache = Arc::new(
                arc_swap::ArcSwap::from_pointee(std::collections::HashMap::new()),
            );

            // TimescaleDbStorage is always constructed: it is the sole
            // backend when CH is disabled, and the inner delegate when
            // CH is enabled. It also needs the facet cache directly since
            // it's the default backend and handles its own slot-column
            // ingest/query when ClickHouse isn't configured.
            let timescale_storage = Arc::new(TimescaleDbStorage::with_config(
                db.clone(),
                s3_client,
                config.quota_bytes_per_project,
                Some(facet_cache.clone()),
            ));

            let storage: Arc<dyn crate::storage::OtelStorage> = if let Some(ch_cfg) = ch_config {
                info!(
                    url = %ch_cfg.url,
                    database = %ch_cfg.database,
                    "ClickHouse OTel backend enabled (ADR-016) — applying migrations"
                );
                // Rows are stamped from the `observability_retention` setting
                // (loaded before the first insert, refreshed in the
                // background), so `otel_spans_days` / `otel_metrics_days`
                // govern ClickHouse as they do TimescaleDB. A plugin (e.g. one
                // implementing per-project data retention policies) can still
                // replace it from `initialize_plugin_services` — see the
                // `retention_resolver_slot` field doc for why a direct
                // `get_service` call here would never find it.
                let default_resolver: Arc<dyn temps_core::RetentionResolver> =
                    match context.get_service::<temps_config::ConfigService>() {
                        Some(config_service) => {
                            temps_config::settings_retention_resolver(config_service).await
                        }
                        None => {
                            tracing::warn!(
                                "ConfigService unavailable; ClickHouse OTel rows use the \
                                 default retention instead of observability_retention"
                            );
                            Arc::new(temps_core::FixedRetentionResolver)
                        }
                    };
                let retention_slot = Arc::new(temps_core::RetentionResolverSlot::with_default(
                    default_resolver,
                ));
                let _ = self.retention_resolver_slot.set(retention_slot.clone());
                let ch_storage = Arc::new(ClickHouseOtelStorage::new(
                    ch_cfg.clone(),
                    timescale_storage,
                    retention_slot as Arc<dyn temps_core::RetentionResolver>,
                    Some(facet_cache.clone()),
                ));
                // Run migrations in a task: metric rows always carry
                // `retention_days` (0009), so a batch written before that
                // column exists would be rejected and lost. Until the
                // migrations a table's rows depend on have applied, the
                // storage refuses that table's writes with a 503 the exporter
                // retries; the others are written as soon as theirs land, so
                // a migration that keeps failing only holds what it breaks.
                // A failed run is retried with backoff rather than abandoned
                // (ClickHouse may simply still be starting).
                // Startup waits for the first attempt only, bounded by
                // `CLICKHOUSE_MIGRATION_STARTUP_WAIT`, so a reachable server
                // is migrated before ingest is served and an unreachable one
                // does not block startup.
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let client = ch_storage.ch_client().clone();
                    let database_name = ch_cfg.database.clone();
                    let write_hold = ch_storage.hold_writes_until_migrated();
                    let (first_attempt_tx, first_attempt_rx) = tokio::sync::oneshot::channel();
                    handle.spawn(async move {
                        // Tables are released as their migrations report in;
                        // dropping the hold (task end or panic) releases the
                        // rest.
                        let on_applied = |name| write_hold.migration_applied(name);
                        let report = crate::storage::clickhouse::migrations::retry_until_applied(
                            || {
                                crate::storage::clickhouse::migrations::apply_migrations_reporting(
                                    &client,
                                    &database_name,
                                    &on_applied,
                                )
                            },
                            Some(first_attempt_tx),
                        )
                        .await;
                        // The client caches each table's insert schema on
                        // first use. A table's writes are held until its own
                        // migrations land, but reads are not, so a cached
                        // pre-migration schema is still possible.
                        if !report.applied.is_empty() {
                            client.clear_cached_metadata().await;
                        }
                        info!(
                            applied = ?report.applied,
                            skipped_count = report.skipped.len(),
                            "ClickHouse OTel migrations applied"
                        );
                    });
                    match tokio::time::timeout(CLICKHOUSE_MIGRATION_STARTUP_WAIT, first_attempt_rx)
                        .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => tracing::error!(
                            "ClickHouse OTel migration task ended before its first attempt \
                             finished (panicked or cancelled)"
                        ),
                        Err(_) => tracing::warn!(
                            wait_secs = CLICKHOUSE_MIGRATION_STARTUP_WAIT.as_secs(),
                            "ClickHouse OTel migrations still running; starting without \
                             them. OTLP writes are answered 503 until they apply"
                        ),
                    }
                } else {
                    tracing::warn!(
                        "No tokio runtime available when initializing ClickHouse OTel \
                             backend; migrations will not run. This usually means the plugin \
                             was wired during a sync init path."
                    );
                }
                ch_storage as Arc<dyn crate::storage::OtelStorage>
            } else {
                debug!(
                    "ClickHouse OTel backend disabled (TEMPS_CLICKHOUSE_* unset) — \
                         using TimescaleDB"
                );
                timescale_storage as Arc<dyn crate::storage::OtelStorage>
            };

            // Per-project Temps Cloud telemetry fidelity *and* write mode
            // (ADR-040 §1, ADR-041 §1). Reads
            // `projects.cloud_telemetry_fidelity` /
            // `..._attribute_allowlist` / `..._write_mode` behind a short TTL
            // so a change takes effect without restarting the binary.
            // Registered as a service so the settings path can invalidate a
            // project's entry the moment the operator changes it.
            let cloud_policy_cache = Arc::new(crate::services::CloudPolicyCache::new(db.clone()));
            context.register_service(cloud_policy_cache.clone());

            // `local_storage` is kept separately for the callers that must
            // bypass routing on purpose: the disconnect, quota and
            // settings-change spills, which write previously-Cloud-bound spans
            // back to disk and would otherwise send them straight back out.
            let local_storage = storage.clone();
            let cloud_link = context.get_service::<temps_cloud_client::CloudLink>();
            // Mirror batches re-apply each project's current attribute consent
            // before they are sent, including a batch persisted before a
            // restart (ADR-040 §10).
            if let Some(link) = cloud_link.as_ref() {
                link.set_consent_source(cloud_policy_cache.clone());
            }

            // ── ADR-041 §3: the durable Cloud-primary span outbox ─────────
            //
            // Constructed whenever a Cloud link exists, and empty on every
            // instance where no project is Cloud-primary. Its byte cap comes
            // from the singleton `settings` row (never an environment
            // variable); the worker refreshes it so an operator watching a
            // queue fill up can raise it without restarting the binary.
            //
            // Built before the write-mode service because that service needs
            // the spiller: taking a project off Cloud-primary, or lowering its
            // fidelity, has to reach the spans already sitting in this queue,
            // not only the ones not yet captured.
            let span_outbox = match cloud_link.as_ref() {
                Some(_) => {
                    let cap = match context.get_service::<temps_config::ConfigService>() {
                        Some(config) => read_outbox_cap(&config).await,
                        None => temps_config::DEFAULT_CLOUD_TELEMETRY_OUTBOX_MAX_BYTES,
                    };
                    Some(Arc::new(temps_cloud_client::SpanOutbox::new(
                        db.clone(),
                        cap,
                    )))
                }
                None => None,
            };
            let outbox_spiller = span_outbox.clone().map(|outbox| {
                Arc::new(crate::services::OutboxSpiller::new(
                    outbox,
                    local_storage.clone(),
                    db.clone(),
                ))
            });

            // ── ADR-043 §3 Phase C1: the durable Cloud-primary metric outbox ──
            //
            // Same construction shape as `span_outbox` above, over the generic
            // accessor rather than a per-entity type. The byte cap reuses the
            // span cap setting for now — ADR-043 §2d's proposal of a dedicated
            // `max_pending_bytes_metric` operator setting (distinct from the
            // span cap, so a high-volume metric backlog cannot crowd out span
            // writes sharing the same table) has not shipped yet; this is a
            // known interim gap, not a design decision.
            let metric_outbox = match cloud_link.as_ref() {
                Some(_) => {
                    let cap = match context.get_service::<temps_config::ConfigService>() {
                        Some(config) => read_outbox_cap(&config).await,
                        None => temps_config::DEFAULT_CLOUD_TELEMETRY_OUTBOX_MAX_BYTES,
                    };
                    // `open` seeds the byte total from rows persisted before
                    // this start, before the worker drains or ingest enqueues.
                    Some(Arc::new(
                        temps_cloud_client::TelemetryOutbox::open(
                            db.clone(),
                            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
                            cap,
                        )
                        .await,
                    ))
                }
                None => None,
            };

            // ADR-041 §1: the write-mode gate and the interval ledger. Always
            // constructed, even with no Cloud link — the write-mode control
            // renders in every project's settings and must onboard rather than
            // disappear, which needs an endpoint that answers.
            // Shared by the metric outbox worker and the settings writes that
            // withdraw consent; see `MetricConsentGate`.
            let metric_consent_gate = crate::storage::MetricConsentGate::default();
            let telemetry_write_modes = Arc::new({
                let mut service = crate::services::TelemetryWriteModeService::new(db.clone())
                    .with_policy_cache(cloud_policy_cache.clone())
                    .with_metric_consent_gate(metric_consent_gate.clone());
                if let Some(outbox) = metric_outbox.clone() {
                    service = service.with_metric_outbox(outbox);
                }
                if let Some(spiller) = outbox_spiller.clone() {
                    service = service.with_spiller(
                        spiller as Arc<dyn crate::services::telemetry_write_mode::TelemetrySpiller>,
                    );
                }
                // Every switch to Cloud-primary is re-checked against the link
                // as it is when the row is written, so one racing a disconnect
                // or approved for an earlier credential is refused.
                if let Some(link) = cloud_link.clone() {
                    service = service.with_live_link(
                        link as Arc<dyn crate::services::telemetry_write_mode::LiveCloudLink>,
                    );
                }
                service
            });
            context.register_service(telemetry_write_modes.clone());

            // ── ADR-041 §8: install the routing decorator HERE ────────────
            //
            // At the `register_service` call site, not inside the three query
            // handlers that obviously need it. `HealthComputeService`,
            // `CrossProjectTraceService` (ADR-027), `TraceReader` (the AI
            // chat's trace tools) and `temps-observability` all read spans
            // through this same `Arc<dyn OtelStorage>`; installing the
            // decorator anywhere narrower leaves all four silently returning
            // nothing for a Cloud-primary project, with no error and no badge.
            let storage: Arc<dyn crate::storage::OtelStorage> = match cloud_link.clone() {
                Some(link) => {
                    info!(
                        "Cloud-primary telemetry read routing installed (ADR-041 §8) — health, \
                         cross-project traces, the AI chat's trace tools and the Observe page all \
                         inherit it"
                    );
                    Arc::new(
                        crate::storage::CloudRoutedOtelStorage::new(
                            storage,
                            Arc::new(crate::storage::CloudTelemetrySpanSource::new(link.clone())),
                            telemetry_write_modes.clone(),
                        )
                        // ADR-043 §3 Phase C1: metric reads route on the
                        // independent `cloud_analytics_write_mode` ledger.
                        // Installed unconditionally alongside the span source
                        // — an instance with no metrics ever Cloud-primary
                        // simply never resolves anything but `Local` for it.
                        .with_cloud_metrics(Arc::new(
                            crate::storage::CloudTelemetryMetricSource::new(link),
                        )),
                    )
                }
                // No Cloud integration on this instance: nothing to route to,
                // and wrapping would add a ledger lookup to every span read for
                // an answer that is always `Local`.
                None => storage,
            };
            context.register_service(storage.clone());
            // Control-plane metrics of a project (durable workflows, ADR-106)
            // go to the same store, so ordinary alert rules read them.
            context.register_service(Arc::new(
                crate::project_metrics_sink::OtelProjectMetricsSink::new(storage.clone()),
            ) as Arc<dyn temps_core::ProjectMetricsSink>);

            // Create auth service. Also registered in the context so
            // `configure_routes` can inject the ADR-028 ProjectAccessChecker
            // (registered by a later plugin) into the `tk_`-key ingest path.
            let auth_service = Arc::new(OtelAuthService::new(db.clone()));
            context.register_service(auth_service.clone());

            // Create rate limiter
            let rate_limiter = Arc::new(RateLimiter::new(
                config.rate_limit_requests,
                Duration::from_secs(config.rate_limit_window_secs),
            ));

            // Shared progress record for `temps backfill cloud-telemetry`. The
            // backfill itself runs out of process (ADR-040 §1), so this service
            // is read-only here — it exists so the Console can see a run the
            // CLI is driving instead of the operator having to watch a
            // terminal they may not have open.
            let cloud_backfill_progress = Arc::new(
                crate::services::CloudBackfillProgressService::new(db.clone()),
            );
            context.register_service(cloud_backfill_progress.clone());

            // Create the main OTel service
            let otel_service = Arc::new({
                // The service writes and reads through the **routed** storage
                // so every consumer sees one view; the ingest path never calls
                // `store_spans` for a Cloud-primary project anyway (ADR-041 §2).
                let mut service = OtelService::new(
                    storage.clone(),
                    auth_service,
                    rate_limiter,
                    config.max_concurrent_ingest_requests,
                )
                .with_cloud_link(context.require_service::<temps_cloud_client::CloudLink>())
                .with_cloud_policy_cache(cloud_policy_cache.clone())
                .with_write_mode_service(telemetry_write_modes.clone());
                if let Some(outbox) = span_outbox.clone() {
                    service = service.with_span_outbox(outbox);
                }
                if let Some(outbox) = metric_outbox.clone() {
                    service = service.with_metric_outbox(outbox);
                }
                service
            });
            context.register_service(otel_service.clone());
            // Also expose the same service behind the storage-agnostic read
            // contract so read-only consumers (e.g. the AI debugging chat in
            // `temps-ai-chat`) can query traces via `temps_core::TraceReader`
            // WITHOUT depending on this heavy crate. Absent → those consumers
            // simply offer no trace tools.
            context.register_service(otel_service.clone() as Arc<dyn temps_core::TraceReader>);

            // Build a MetricsStore pointing at the same TimescaleDB connection.
            // This forwards OTLP-pushed metrics into `service_metrics` alongside
            // scraper-collected DB/container/node metrics, unifying the data model.
            // We always create a TimescaleDB store here — if monitoring is disabled
            // the store is still valid but the scraper won't run, so no metrics
            // will appear in service_metrics from the scraper side.
            let metrics_store: Arc<dyn MetricsStore> =
                Arc::new(TimescaleMetricsStore::new(db.clone()));

            // Bounded channel for fire-and-forget MetricsStore writes from OTLP ingest.
            // The background consumer task (spawned below) drains the channel.
            // Capacity = 512 batches; try_send drops silently when full.
            let (metrics_write_tx, mut metrics_write_rx) =
                tokio::sync::mpsc::channel::<Vec<temps_metrics::MetricPoint>>(512);

            // ── ADR-027 Phase 0: Cross-project trace hint pipeline ───────────
            //
            // A bounded mpsc channel (capacity 1,000) decouples span ingest
            // latency from the hint write.  When the channel is full,
            // `do_ingest_traces` drops the hint (non-blocking try_send) and
            // warns.  The background consumer below drains the channel and
            // calls `record_hint`, which routes through the active storage
            // backend: a multi-row `INSERT … ON CONFLICT DO NOTHING` into the
            // Postgres control table, or a batched insert into the compressed
            // ClickHouse `cross_project_trace_refs` table when CH is enabled.
            let (trace_hint_tx, trace_hint_rx) = tokio::sync::mpsc::channel::<TraceHintMsg>(1000);

            // ── OtelRelay extension point ────────────────────────────────────
            //
            // Slot defaults to NoopOtelRelay; a plugin (e.g. one implementing
            // OTLP batch forwarding) is wired in later from
            // `initialize_plugin_services` — see `relay_slot` field doc for
            // why a direct `get_service` call here would never find it.
            let relay_slot = Arc::new(crate::relay::OtelRelaySlot::new_default());
            let _ = self.relay_slot.set(relay_slot.clone());

            // Count- and byte-bounded handoff for fire-and-forget relay of
            // decoded OTLP batches. Ingest handlers never wait for capacity.
            let (otel_relay_tx, mut otel_relay_rx) = crate::relay::bounded_relay_queue(
                crate::relay::RELAY_QUEUE_MAX_BATCHES,
                config.memory_profile.relay_queue_max_bytes,
            );

            let cross_project_service =
                Arc::new(CrossProjectTraceService::new(db.clone(), storage.clone()));
            context.register_service(cross_project_service.clone());

            // Metric dashboards + alert rules: Postgres-backed config/metadata
            // services plus the global audit logger for write operations.
            let dashboard_service =
                Arc::new(crate::services::MetricDashboardService::new(db.clone()));
            let metric_alert_service =
                Arc::new(crate::services::MetricAlertService::new(db.clone()));
            let audit_service = context.require_service::<dyn temps_core::AuditLogger>();

            // ── Facet service ────────────────────────────────────────────────
            //
            // Obtain a ClickHouse client for DDL mutations (backfill/clear).
            // When CH is not configured, `ch_client_for_facets` is None and
            // create/delete operations warn and skip the mutation step.
            let ch_client_for_facets: Option<::clickhouse::Client> = {
                read_clickhouse_otel_config_from_env()
                    .map(|cfg| cfg.with_compression(clickhouse_compression).client())
            };
            let facet_service = Arc::new(
                FacetService::new(db.clone(), ch_client_for_facets, facet_cache.clone())
                    // ADR-041 §8: facets are slot columns on the *local* span
                    // table and Cloud has no counterpart, so registering one for
                    // a Cloud-primary project would consume a shared slot and
                    // populate nothing. This is what lets the service refuse
                    // with a reason and a setup path instead.
                    .with_write_mode_service(telemetry_write_modes.clone()),
            );
            // Load initial facet→slot mapping from Postgres into the shared cache.
            // Non-fatal: if Postgres is unavailable at startup, the cache stays
            // empty and facet filtering falls back to JSONExtractString.
            if let Err(e) = facet_service.refresh_cache().await {
                warn!(
                    error = %e,
                    "Failed to load initial OTel facet cache from Postgres; \
                     facet-accelerated filtering will not be available until the next successful \
                     create/delete or server restart"
                );
            }
            context.register_service(facet_service.clone());

            // 5. Metric alert evaluator
            //
            // Builds its own AlarmService instance (separate from console.rs's)
            // wired to the same NotificationService + JobQueue, then spawns the
            // background evaluator. The two AlarmService instances keep
            // independent in-memory cooldown maps, but fire_alarm's actual
            // cooldown check queries the DB `alarms` table by type+deployment+
            // container, so duplicate suppression is still correct. OTEL rules
            // always set deployment_id=None, so collisions with the monitoring
            // evaluator are unlikely.
            let metric_alert_evaluator = {
                let notification_service =
                    context.require_service::<dyn temps_core::notifications::NotificationService>();
                let job_queue = context.require_service::<dyn temps_core::JobQueue>();
                let alarm_service = Arc::new(temps_alarms::AlarmService::new(
                    db.clone(),
                    notification_service.clone(),
                    job_queue.clone(),
                ));
                // Dynamic per-series alarms bypass the per-rule cooldown: the
                // evaluator's per-series state machine already guarantees
                // exactly-once firing per series until it resolves (ADR-026).
                let alarm_service_dynamic = Arc::new(
                    temps_alarms::AlarmService::new(db.clone(), notification_service, job_queue)
                        .with_cooldown(chrono::Duration::zero()),
                );
                // ADR-022: optional general AI foundation, registered by the AI
                // gateway plugin when present. Absent -> deterministic Tier-1 text.
                let ai = context.get_service::<dyn temps_ai::AiService>();
                // ADR 108 D1: the counter behind log alerts, registered by
                // the log aggregator plugin. Resolved again at
                // initialization, where every plugin has registered, so the
                // order of the two plugins cannot decide whether log alerts
                // work.
                let log_series =
                    context.get_service::<dyn temps_core::log_series::LogSeriesSource>();
                Arc::new(crate::services::MetricAlertEvaluator::new(
                    metric_alert_service.clone(),
                    otel_service.clone(),
                    alarm_service,
                    alarm_service_dynamic,
                    db.clone(),
                    ai,
                    log_series,
                ))
            };

            // ── ADR-042 §8/§9: bulk Cloud activation state ────────────────
            //
            // Registered unconditionally so P2's endpoints and P3's enroll hook
            // have a service to call, and so an instance can *read* a job's
            // history whether or not a link exists today. The worker below is
            // the part that needs a link.
            let bulk_activation = Arc::new(crate::services::CloudBulkActivationService::new(
                db.clone(),
                cloud_link.clone(),
            ));
            context.register_service(bulk_activation.clone());

            // The span source an activation estimate reads history from, and
            // the one its worker ships from — built once and shared, so a quote
            // and the shipment it authorizes can never disagree about which
            // table holds the history. Reading an empty `otel_spans` on a
            // ClickHouse instance would quote "0 spans" and look like success.
            //
            // Only with a Cloud link: without one there is nowhere to activate
            // to, and the estimate endpoint answers `configured: false`.
            let cloud_backfill_source = cloud_link.as_ref().map(|_| {
                Arc::new(match read_clickhouse_otel_config_from_env() {
                    Some(cfg) => crate::services::CloudBackfillSource::ClickHouse(Arc::new(
                        cfg.with_compression(clickhouse_compression).client(),
                    )),
                    None => crate::services::CloudBackfillSource::Timescale(db.clone()),
                })
            });

            // ── ADR-042 P3: the purchase-triggered activation seam ────────
            //
            // Registered as `Arc<dyn CloudTelemetryActivationTrigger>` so
            // `POST /cloud/enroll` can start the activation the customer just
            // paid for without `temps-cloud` depending on this crate. Registered
            // only alongside a link and a span source, which is exactly when
            // there is somewhere to activate to and something to ship — with
            // neither, enroll behaves precisely as it did before, which is what
            // ADR-042's enroll-path coupling risk requires.
            //
            // This is the **only** registration of the purchase path. There is
            // no HTTP route for it: the sole caller is enrollment itself
            // (ADR-042 §9), and the operator path keeps its `plan_token` gate.
            if let (Some(link), Some(source)) = (cloud_link.clone(), cloud_backfill_source.clone())
            {
                let trigger = Arc::new(crate::services::PurchaseActivationTrigger::new(
                    bulk_activation.clone(),
                    telemetry_write_modes.clone(),
                    cloud_policy_cache.clone(),
                    link,
                    source,
                    // The same "everything local storage holds" the operator
                    // path defaults to, from one place, so the two cannot
                    // disagree about how far back an activation reaches.
                    crate::handlers::cloud_telemetry_handler::local_retention_days(),
                ));
                context.register_service(
                    trigger as Arc<dyn temps_core::CloudTelemetryActivationTrigger>,
                );
            }

            // The `plan_token` signing key (ADR-042 §9). Its own `derive_subkey`
            // domain, so a signature minted for an activation plan can never be
            // confused with any other HMAC on this instance.
            let plan_signing_key = Arc::new(
                context
                    .require_service::<temps_core::EncryptionService>()
                    .derive_subkey(crate::services::PLAN_TOKEN_KEY_DOMAIN),
            );

            // Create app state for handlers. The `project_access_checker` is
            // injected in `configure_routes` (after all services register).
            let operation_trends = Arc::new(crate::services::OperationTrendService::new(
                db.clone(),
                storage.clone(),
            ));
            let app_state = OtelAppState {
                operation_trends: operation_trends.clone(),
                otel_service: otel_service.clone(),
                metrics_store: Some(metrics_store.clone()),
                metrics_write_tx: Some(metrics_write_tx),
                facet_service: facet_service.clone(),
                dashboard_service: dashboard_service.clone(),
                metric_alert_service: metric_alert_service.clone(),
                metric_alert_evaluator: metric_alert_evaluator.clone(),
                audit_service: audit_service.clone(),
                trace_hint_tx: Some(trace_hint_tx),
                cross_project_service: cross_project_service.clone(),
                otel_relay_tx: Some(otel_relay_tx),
                project_access_checker: None,
                cloud_backfill_progress: cloud_backfill_progress.clone(),
                telemetry_write_modes: telemetry_write_modes.clone(),
                cloud_link: cloud_link.clone(),
                bulk_activation: bulk_activation.clone(),
                cloud_backfill_source: cloud_backfill_source.clone(),
                plan_signing_key,
            };
            context.register_service(Arc::new(app_state.clone()));

            // ── ADR-041 §3b/§7c: the Cloud-primary outbox worker ──────────
            //
            // Spawned alongside — never instead of — the mirror flusher. The
            // two serve different projects: the flusher drains the in-memory
            // spool for `Local`-mode projects at its 15-second cadence, and
            // this drains the durable queue until idle for Cloud-primary ones.
            if let (Some(outbox), Some(link)) = (span_outbox.clone(), cloud_link.clone()) {
                // The link needs to be able to hand Cloud-primary projects back
                // to local storage when it goes away. Registered before the
                // worker starts so a disconnect during startup is still handled.
                let spiller = outbox_spiller.clone().unwrap_or_else(|| {
                    // Unreachable in practice — the spiller is built from the
                    // same `Some(outbox)` this branch matched on — but building
                    // a second one is strictly better than an `expect` on a
                    // startup path.
                    Arc::new(crate::services::OutboxSpiller::new(
                        outbox.clone(),
                        local_storage.clone(),
                        db.clone(),
                    ))
                });
                let worker_spill: Arc<dyn temps_cloud_client::outbox_worker::OutboxSpill> =
                    spiller.clone();
                link.set_telemetry_fallback(Arc::new(
                    crate::services::CloudPrimaryFallback::with_spiller(
                        telemetry_write_modes.clone(),
                        outbox.clone(),
                        spiller,
                        link.clone(),
                        cloud_policy_cache.clone(),
                    ),
                ));

                let cap_source: Option<Arc<dyn temps_cloud_client::OutboxCapSource>> = context
                    .get_service::<temps_config::ConfigService>()
                    .map(|config| {
                        Arc::new(SettingsOutboxCap { config })
                            as Arc<dyn temps_cloud_client::OutboxCapSource>
                    });

                // ADR-041 §7b: the worker moves rows and knows nothing about
                // projects. This is what turns a `QuotaExhausted` acceptance
                // into a ledger entry and a resumption of local span writes.
                let observer: Arc<dyn temps_cloud_client::DrainObserver> =
                    Arc::new(crate::services::CloudWriteSuspensionObserver::new(
                        telemetry_write_modes.clone(),
                    ));

                let (cancel, cancel_rx) = tokio::sync::watch::channel(false);
                let worker_link = link.clone();
                let worker_outbox = outbox.clone();
                // Queued spans are checked against each project's current
                // consent before they ship (ADR-040 §10).
                let worker_consent: Arc<dyn temps_cloud_client::ConsentReprojector> =
                    cloud_policy_cache.clone();
                tokio::spawn(async move {
                    // The sender is moved into the task so it lives exactly as
                    // long as the loop that reads it. Dropping it out here would
                    // signal an immediate shutdown; forgetting it would leak.
                    // This background task is process-lifetime, like the
                    // retention loop below.
                    let _cancel = cancel;
                    temps_cloud_client::outbox_worker::run(
                        worker_link,
                        worker_outbox,
                        worker_consent,
                        worker_spill,
                        cap_source,
                        Some(observer),
                        cancel_rx,
                    )
                    .await;
                });
            }

            // ── ADR-043 §2b/§4: the Cloud-primary metric outbox worker ─────
            //
            // Sibling of the span outbox worker above, not a replacement —
            // spans and metrics have independent write-mode switches
            // (`cloud_telemetry_write_mode` vs `cloud_analytics_write_mode`)
            // and independent outbox rows (`entity_type = 'metric'`), so they
            // drain on independent loops. The concrete insert logic lives in
            // `temps-otel` (see `storage::cloud_metrics`) rather than
            // `temps_cloud_client::outbox_worker` because shipping a metric
            // batch needs the concrete `CloudMetricRow` type that
            // `temps-cloud-client` cannot depend on without creating a
            // circular crate dependency.
            if let (Some(outbox), Some(link)) = (metric_outbox.clone(), cloud_link.clone()) {
                let (cancel, cancel_rx) = tokio::sync::watch::channel(false);
                let worker_link = link.clone();
                let worker_outbox = outbox.clone();
                // Queued metrics are checked against each project's current
                // consent before they ship, like queued spans.
                let worker_consent: Arc<dyn temps_cloud_client::ConsentReprojector> =
                    cloud_policy_cache.clone();
                let worker_gate = metric_consent_gate.clone();
                tokio::spawn(async move {
                    let _cancel = cancel;
                    crate::storage::run_metric_outbox_worker(
                        worker_link,
                        worker_outbox,
                        worker_consent,
                        worker_gate,
                        cancel_rx,
                    )
                    .await;
                });
            }

            // ── ADR-042 §2: the bulk Cloud activation worker ───────────────
            //
            // Spawned alongside — never instead of — the outbox worker above.
            // The two never overlap on the wire: the link hands out one
            // submission scope at a time, globally (ADR-042 P0), so a bulk
            // backfill and the live Cloud-primary drain interleave between
            // chunks rather than competing (ADR-042 §3, "the live outbox always
            // wins").
            //
            // Only with a Cloud link: without one there is nowhere to activate
            // to, and a poll loop that can never find eligible work is pure
            // cost on a 4 GB box.
            if let (Some(link), Some(backfill_source)) =
                (cloud_link.clone(), cloud_backfill_source.clone())
            {
                let mut worker = crate::services::CloudBulkActivationWorker::new(
                    bulk_activation.clone(),
                    link,
                    telemetry_write_modes.clone(),
                    cloud_policy_cache.clone(),
                    cloud_backfill_progress.clone(),
                    backfill_source,
                );

                // ADR-042 §3: `rate_limit_spans_per_sec` lives on the singleton
                // `settings` row, and the worker re-reads it per project. That
                // is the whole point of it not being an environment variable —
                // an operator who finds an activation competing with their own
                // read IO can throttle it without stopping a job they have
                // already paid for.
                if let Some(config) = context.get_service::<temps_config::ConfigService>() {
                    worker = worker
                        .with_rate_limits(Arc::new(SettingsBulkRateLimit {
                            config: config.clone(),
                        }))
                        // ADR-042 §6.3: the byte-budget guard, on the same
                        // runtime-settable footing. Its *absence* is never a
                        // state the worker can be in — a missing settings
                        // service leaves the compiled default in place, not "no
                        // budget" — but wiring it is what lets an operator widen
                        // a budget that is wrong for their spans without
                        // stopping an activation they have already paid for.
                        .with_anomaly_factors(Arc::new(SettingsBulkAnomalyFactor { config }));
                }

                let (cancel, cancel_rx) = tokio::sync::watch::channel(false);
                tokio::spawn(async move {
                    // Same ownership shape as the outbox worker: the sender
                    // lives exactly as long as the loop that reads it.
                    let _cancel = cancel;
                    crate::services::cloud_bulk_activation_worker::run(worker, cancel_rx).await;
                });
            }

            // ── ADR-041 §3a: purge a deleted project's queued telemetry ───
            //
            // `cloud_span_outbox` deliberately has no foreign key to `projects`
            // (a project deleted mid-outage must not wedge the queue), which
            // also means `ON DELETE CASCADE` does not reach it. Without this,
            // deleting a project leaves its already-serialized spans queued and
            // the worker keeps exporting them to Cloud afterwards.
            //
            // Spawned whether or not a Cloud link exists: the rows outlive the
            // link that created them, so an instance that linked, queued spans
            // and later disconnected still has them on disk and still has to
            // clean them up.
            {
                let job_queue = context.require_service::<dyn temps_core::JobQueue>();
                let purge_db = db.clone();
                let purge_outbox = span_outbox.clone();
                let mut receiver = job_queue.subscribe();
                tokio::spawn(async move {
                    loop {
                        match receiver.recv().await {
                            Ok(temps_core::Job::ProjectDeleted(job)) => {
                                match temps_cloud_client::SpanOutbox::purge_project_rows(
                                    purge_db.as_ref(),
                                    job.project_id,
                                )
                                .await
                                {
                                    Ok(0) => {}
                                    Ok(rows) => {
                                        info!(
                                            project_id = job.project_id,
                                            rows,
                                            "Removed queued Temps Cloud telemetry for a deleted \
                                             project"
                                        );
                                        // Free the byte cap immediately rather
                                        // than waiting for the worker's next
                                        // idle resync.
                                        if let Some(outbox) = purge_outbox.as_ref() {
                                            if let Err(e) = outbox.resync().await {
                                                debug!(
                                                    error = %e,
                                                    "Could not re-read the Cloud telemetry queue \
                                                     size after purging a deleted project"
                                                );
                                            }
                                        }
                                    }
                                    Err(e) => error!(
                                        project_id = job.project_id,
                                        error = %e,
                                        "Failed to remove queued Temps Cloud telemetry for a \
                                         deleted project; the rows are skipped by the shipping \
                                         worker and will be swept on its next idle cycle"
                                    ),
                                }
                            }
                            Ok(_) => {}
                            Err(e) => {
                                error!(
                                    error = %e,
                                    "Cloud telemetry outbox purge listener lost its job \
                                     subscription; retrying"
                                );
                                tokio::time::sleep(Duration::from_secs(1)).await;
                            }
                        }
                    }
                });
            }

            // ── Background Tasks ────────────────────────────────────

            // 1. Retention: the hypertables expire through their TimescaleDB policies; this hourly pass sweeps otel_trace_summaries on the otel_spans window, after skipping the immediate first tick.
            let retention_storage = storage.clone();
            let retention_interval = config.retention_check_interval_secs;
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(retention_interval));
                interval.tick().await; // discard the immediate first tick
                loop {
                    interval.tick().await;
                    debug!("Running OTel data retention cleanup");
                    if let Err(e) = apply_retention_all(&retention_storage).await {
                        error!(error = %e, "OTel retention cleanup failed");
                    }
                }
            });

            // 1a2. Facet backfill/clear poller.
            //
            // Advances every non-terminal facet (pending/running/deleting) by
            // one bounded unit of work per tick — see
            // `FacetService::advance_pending_facets` for why this is a poller
            // rather than a task spawned from the create/delete HTTP handlers
            // (a handler-spawned task's progress would be lost on a process
            // restart; this poller's progress lives entirely in the
            // `otel_span_facets` row, so a restart just resumes).
            //
            // 5s keeps facet creation feeling responsive (an admin pinning an
            // attribute sees `running` within a few seconds) without adding
            // meaningful load: each tick is a handful of cheap Postgres/CH
            // status queries plus at most one bounded batch/mutation per
            // in-flight facet, and there are at most 20 facets ever (one per
            // slot).
            const FACET_POLL_INTERVAL_SECS: u64 = 5;
            let facet_poller_service = facet_service.clone();
            tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(Duration::from_secs(FACET_POLL_INTERVAL_SECS));
                interval.tick().await; // discard the immediate first tick
                loop {
                    interval.tick().await;
                    facet_poller_service.advance_pending_facets().await;
                }
            });

            // 1b. Background consumer for bounded OTLP → MetricsStore writes.
            // Drains the metrics_write_rx channel and calls write_batch one
            // batch at a time, consuming at most 1 DB connection continuously.
            // If the channel is drained and the sender is dropped, this task
            // exits cleanly.
            {
                let write_store = metrics_store.clone();
                tokio::spawn(async move {
                    info!("OTLP metrics write consumer started");
                    while let Some(batch) = metrics_write_rx.recv().await {
                        if let Err(e) = write_store.write_batch(batch).await {
                            tracing::warn!("OTLP metrics store write failed (non-fatal): {e}");
                        }
                    }
                    info!("OTLP metrics write consumer stopped (channel closed)");
                });
            }

            // 1c. ADR-027 Phase 0: cross-project trace hint writer consumer.
            //
            // Drains `trace_hint_rx` and coalesces hints for up to
            // `TRACE_HINT_FLUSH_INTERVAL` (or `TRACE_HINT_FLUSH_REFS` refs)
            // before writing them with one `record_hints` call. Each OTLP
            // batch carries 1-3 trace ids, so writing per message meant one
            // tiny insert — and on ClickHouse one new part — per ingested
            // batch. Memory is bounded by the flush threshold. Errors are
            // warned and the loop continues — hint loss is tolerable, and the
            // next ingest of the same trace re-records it.
            {
                let hint_svc = cross_project_service.clone();
                tokio::spawn(async move {
                    info!("Cross-project trace hint writer consumer started");
                    run_trace_hint_writer(
                        trace_hint_rx,
                        TRACE_HINT_FLUSH_INTERVAL,
                        TRACE_HINT_FLUSH_REFS,
                        |hints| {
                            let hint_svc = hint_svc.clone();
                            async move { hint_svc.record_hints(hints).await }
                        },
                    )
                    .await;
                    info!("Cross-project trace hint writer consumer stopped (channel closed)");
                });
            }

            // 1c-relay. Background consumer for the OtelRelay extension point.
            //
            // Drains `otel_relay_rx` and calls `relay_slot.relay(msg)` for
            // each batch, dispatching to whichever `OtelRelay` implementation
            // was registered by a plugin (NoopOtelRelay when none registered).
            // Errors are not possible here (relay is infallible by contract).
            // The task exits cleanly when all senders drop.
            {
                tokio::spawn(async move {
                    info!("OTel relay consumer started");
                    while let Some(msg) = otel_relay_rx.recv().await {
                        relay_slot.relay(msg).await;
                    }
                    info!("OTel relay consumer stopped (channel closed)");
                });
            }

            // 1c-stats. Background sampler: OTel pipeline stats → MetricsStore.
            //
            // Reads `otel_service.pipeline_stats()` every 60 seconds, computes
            // the delta since the previous sample, and writes one counter point
            // per field to the unified MetricsStore (SourceKind::Node, node_id 0):
            //
            //   otel.rate_limited_requests   — ingest rejections from the rate limiter
            //   otel.quota_exceeded_requests — ingest rejections from quota enforcement
            //   otel.metrics_received / _stored / _dropped
            //   otel.spans_received   / _stored / _dropped
            //   otel.logs_received    / _stored_db / _stored_s3 / _dropped
            //   otel.ingest_errors    — storage writes that failed after retries
            //
            // The received/stored/dropped triplets are what make a data-loss
            // incident visible: `dropped > 0` (or `received - stored` drifting)
            // is the signal that batches are being thrown away, which was
            // previously only observable by reading the process's own logs.
            //
            // Using delta values (not cumulative) matches the proxy metrics sampler
            // pattern: each store point represents "events in the last N seconds"
            // so the AlertEvaluator threshold (e.g. "> 10") is intuitive to an
            // operator ("more than 10 dropped spans this sample window").
            //
            // The 60-second interval is independent of `monitoring.scrape_interval_secs`
            // because the pipeline stats are process-internal counters rather than
            // externally-scraped ones; re-reading the config each cycle would add an
            // unnecessary DB round-trip on an ingest-hot path.
            //
            // Every cycle writes every point, even when the delta is zero. The
            // AlertEvaluator's `query_latest` only looks back 15 minutes
            // (`LATEST_WINDOW`), so if a burst of drops is followed by
            // silence, skipping the zero-delta write would leave that burst's
            // non-zero point as the "latest" value for up to 15 minutes,
            // keeping the alarm falsely active. Always writing — including
            // zeros — lets the metric self-resolve on the next cycle, exactly
            // like the proxy sampler's fixed-size point set does. The storage
            // cost is a fixed 18 rows per minute (15 counters plus three
            // resource-limit gauges) regardless of ingest volume.
            {
                let stats_otel_service = otel_service.clone();
                let stats_metrics_store = metrics_store.clone();
                let stats_memory_profile = config.memory_profile;
                let stats_ingest_limit = config.max_concurrent_ingest_requests;
                tokio::spawn(async move {
                    use chrono::Utc;
                    use temps_metrics::{MetricKind, MetricPoint, SourceKind};

                    info!(
                        "OTel pipeline stats sampler started (interval={}s)",
                        OTEL_STATS_SAMPLE_INTERVAL_SECS
                    );
                    let mut interval =
                        tokio::time::interval(Duration::from_secs(OTEL_STATS_SAMPLE_INTERVAL_SECS));
                    interval.tick().await; // discard the immediate first tick

                    // Previous-cycle checkpoint for every sampled counter. Held
                    // in one struct so `PipelineStats` and the checkpoints can
                    // never drift apart field-by-field.
                    let mut prev = crate::types::PipelineStats::default();

                    loop {
                        interval.tick().await;
                        let snap = stats_otel_service.pipeline_stats();

                        let deltas = pipeline_stat_deltas(&snap, &prev);

                        let now = Utc::now();
                        let mut points: Vec<MetricPoint> = deltas
                            .iter()
                            .map(|(name, delta)| MetricPoint {
                                time: now,
                                source_kind: SourceKind::Node,
                                source_id: CONTROL_PLANE_NODE_ID,
                                name: (*name).to_string(),
                                value: *delta as f64,
                                kind: MetricKind::Counter,
                                engine: Some("otel".to_string()),
                                environment: None,
                                node_id: Some(CONTROL_PLANE_NODE_ID),
                                labels: HashMap::new(),
                            })
                            .collect();
                        points.extend([
                            MetricPoint {
                                time: now,
                                source_kind: SourceKind::Node,
                                source_id: CONTROL_PLANE_NODE_ID,
                                name: "otel.effective_memory_limit_bytes".to_string(),
                                value: stats_memory_profile.effective_memory_bytes as f64,
                                kind: MetricKind::Gauge,
                                engine: Some("otel".to_string()),
                                environment: None,
                                node_id: Some(CONTROL_PLANE_NODE_ID),
                                labels: HashMap::new(),
                            },
                            MetricPoint {
                                time: now,
                                source_kind: SourceKind::Node,
                                source_id: CONTROL_PLANE_NODE_ID,
                                name: "otel.ingest_concurrency_limit".to_string(),
                                value: stats_ingest_limit as f64,
                                kind: MetricKind::Gauge,
                                engine: Some("otel".to_string()),
                                environment: None,
                                node_id: Some(CONTROL_PLANE_NODE_ID),
                                labels: HashMap::new(),
                            },
                            MetricPoint {
                                time: now,
                                source_kind: SourceKind::Node,
                                source_id: CONTROL_PLANE_NODE_ID,
                                name: "otel.relay_buffer_limit_bytes".to_string(),
                                value: stats_memory_profile.relay_queue_max_bytes as f64,
                                kind: MetricKind::Gauge,
                                engine: Some("otel".to_string()),
                                environment: None,
                                node_id: Some(CONTROL_PLANE_NODE_ID),
                                labels: HashMap::new(),
                            },
                        ]);
                        let point_count = points.len();

                        // Only advance the checkpoints once the write actually lands.
                        // Advancing them unconditionally would discard this cycle's
                        // deltas forever on a transient store failure; leaving them
                        // in place means the next successful write's delta widens to
                        // cover the missed cycle too, so no rejection is lost from
                        // the series.
                        if let Err(e) = stats_metrics_store.write_batch(points).await {
                            warn!(
                                error = %e,
                                "OTel pipeline stats write failed (non-fatal); \
                                 checkpoints held back so the next successful write \
                                 includes this cycle's deltas"
                            );
                        } else {
                            let spans_dropped =
                                snap.spans_dropped.saturating_sub(prev.spans_dropped);
                            let ingest_errors =
                                snap.ingest_errors.saturating_sub(prev.ingest_errors);
                            prev = snap;
                            debug!(
                                points = point_count,
                                spans_dropped,
                                ingest_errors,
                                "OTel pipeline stats sampled and written"
                            );
                        }
                    }
                });
            }

            // 1d. ADR-027 Phase 0: daily prune of POSTGRES cross_project_trace_refs
            //     rows older than 90 days (matching the OTel span TTL on both
            //     backends). Runs unconditionally: on the TimescaleDB backend it
            //     is the retention mechanism; on the ClickHouse backend (where
            //     new refs expire via native per-row TTL) it drains the legacy
            //     Postgres rows written before the cutover and becomes a no-op
            //     after one retention window.
            //
            // Deliberately uses a periodic tokio::spawn loop rather than a
            // Job enum variant to keep the scheduler dependency minimal.
            // First run is after a 24-hour delay so it doesn't compete with
            // startup DB activity.
            {
                let prune_db = db.clone();
                tokio::spawn(async move {
                    let interval = Duration::from_secs(24 * 60 * 60); // 24 hours
                    loop {
                        tokio::time::sleep(interval).await;
                        match prune_stale_hints(&prune_db).await {
                            Ok(deleted) => info!(
                                deleted,
                                "Cross-project trace hint prune completed \
                                 (rows older than 90 days removed)"
                            ),
                            Err(e) => tracing::warn!(
                                error = %e,
                                "Cross-project trace hint prune failed (non-fatal); \
                                 will retry in 24 hours"
                            ),
                        }
                    }
                });
            }

            // 2. Health compute service
            if config.enable_health_compute {
                let health_service = Arc::new(HealthComputeService::new(storage.clone()));
                tokio::spawn(async move {
                    info!("Starting OTel health compute service");
                    // Start with empty project list; the service will discover projects
                    // from stored data. In a future iteration, we could query the projects table.
                    health_service.start(vec![]).await;
                });
            }

            // 4. Anomaly detector
            if config.enable_anomaly_detection {
                let detector = Arc::new(AnomalyDetector::new(
                    storage.clone(),
                    AnomalyDetectorConfig::default(),
                ));
                tokio::spawn(async move {
                    info!("Starting OTel anomaly detector");
                    detector.start(vec![]).await;
                });
            }

            // Per-operation hourly rollups behind trends and regressions after
            // a deployment (ADR 111, D2): a bounded job every 10 minutes.
            tokio::spawn(operation_trends.run());

            // Spawn the metric alert evaluator run loop (evaluator already
            // created above). Its log and analytics series are handed over in
            // `initialize_plugin_services`, once every plugin has registered;
            // until then a tick skips those rules and says so.
            {
                let evaluator = metric_alert_evaluator;
                let _ = self.metric_alert_evaluator.set(evaluator.clone());
                tokio::spawn(async move {
                    evaluator.run().await;
                });
            }

            debug!(
                rate_limit = config.rate_limit_requests,
                s3_enabled = config.has_s3_config(),
                "OTel plugin services registered successfully"
            );
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Runs after every plugin has registered its services, so this is
            // the first point at which an optional plugin-provided
            // RetentionResolver (e.g. from a plugin implementing per-project
            // retention) can actually be found.
            if let Some(slot) = self.retention_resolver_slot.get() {
                if let Some(resolver) = context.get_service::<dyn temps_core::RetentionResolver>() {
                    if slot.set(resolver) {
                        debug!("otel: RetentionResolver wired in from a registered plugin");
                    } else {
                        tracing::warn!(
                            "otel: RetentionResolver slot was already claimed; \
                             this plugin's resolver was NOT installed. \
                             Check plugin registration order."
                        );
                    }
                }
            }

            if let Some(evaluator) = self.metric_alert_evaluator.get() {
                wire_alert_series(evaluator, context);
            }

            // Wire in an optional OtelRelay implementation registered by a
            // plugin. When no plugin registers one, the slot stays loaded with
            // NoopOtelRelay and the relay background consumer is a cheap no-op.
            if let Some(slot) = self.relay_slot.get() {
                if let Some(relay) = context.get_service::<dyn crate::relay::OtelRelay>() {
                    if slot.set(relay) {
                        debug!("otel: OtelRelay wired in from a registered plugin");
                    } else {
                        tracing::warn!(
                            "otel: OtelRelay slot was already claimed; \
                             this plugin's relay was NOT installed. \
                             Check plugin registration order."
                        );
                    }
                }
            }

            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let router = handlers::configure_routes().with_state(routes_app_state(context));

        Some(PluginRoutes::new(router))
    }

    /// OTLP ingest is public, like the Sentry envelope endpoint: the proxy
    /// forwards `/api/otel` to the public listener. The handlers authenticate
    /// their own ingest tokens. Registered here only, never also in
    /// `configure_routes`: single-listener mode merges both routers, and a
    /// duplicate method + path panics at startup.
    fn configure_public_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let router = handlers::configure_ingest_routes().with_state(routes_app_state(context));

        Some(PluginRoutes::new(router))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        let mut doc = <OtelApiDoc as OpenApiTrait>::openapi();
        doc.merge(
            <crate::handlers::operation_trends_handler::OperationTrendsApiDoc as OpenApiTrait>::openapi(),
        );
        Some(doc)
    }
}

/// How long plugin init waits for the first ClickHouse OTel migration
/// attempt before starting without it. Applying them is metadata-only, so a
/// reachable server finishes well within this.
const CLICKHOUSE_MIGRATION_STARTUP_WAIT: Duration = Duration::from_secs(30);

/// Longest a cross-project trace hint waits before it is written.
const TRACE_HINT_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// Distinct pending `(project, trace_id)` refs that trigger an early flush.
const TRACE_HINT_FLUSH_REFS: usize = 5_000;

/// The cross-project trace hint writer loop: coalesce hints per project
/// (deduplicating trace ids) and hand them to `record` every
/// `flush_interval`, as soon as `flush_refs` distinct refs are pending, and
/// once more when the channel closes. A failed write is warned about and
/// dropped; the loop carries on.
async fn run_trace_hint_writer<F, Fut, E>(
    mut receiver: tokio::sync::mpsc::Receiver<TraceHintMsg>,
    flush_interval: Duration,
    flush_refs: usize,
    mut record: F,
) where
    F: FnMut(HashMap<i32, HashSet<String>>) -> Fut,
    Fut: Future<Output = Result<u64, E>>,
    E: std::fmt::Display,
{
    let mut pending: HashMap<i32, HashSet<String>> = HashMap::new();
    let mut pending_refs = 0usize;
    // Starts one interval out: `interval`'s immediate first tick would flush
    // whatever had arrived by then, ahead of both the timer and threshold.
    let mut ticker =
        tokio::time::interval_at(tokio::time::Instant::now() + flush_interval, flush_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let closed = tokio::select! {
            msg = receiver.recv() => match msg {
                Some(msg) => {
                    let ids = pending.entry(msg.project_id).or_default();
                    for id in msg.trace_ids {
                        if ids.insert(id) {
                            pending_refs += 1;
                        }
                    }
                    if pending_refs < flush_refs {
                        continue;
                    }
                    false
                }
                None => true,
            },
            _ = ticker.tick() => false,
        };
        if pending_refs > 0 {
            let projects = pending.len();
            if let Err(e) = record(std::mem::take(&mut pending)).await {
                tracing::warn!(
                    projects,
                    refs = pending_refs,
                    error = %e,
                    "Cross-project trace hint write failed (non-fatal); \
                     subsequent ingests will re-record these traces"
                );
            }
            pending_refs = 0;
        }
        if closed {
            break;
        }
    }
}

/// Handler state for both route hooks, with the ADR-028 project access checker
/// injected (it is registered by a later plugin, so it is only available once
/// routes are configured). The same checker feeds the `tk_`-key ingest auth
/// path, so team-based project access is enforced on writes exactly as on
/// reads, whichever hook runs first.
fn routes_app_state(context: &PluginContext) -> OtelAppState {
    let mut app_state: OtelAppState = context.require_service::<OtelAppState>().as_ref().clone();
    app_state.project_access_checker =
        context.get_service::<dyn temps_core::ProjectAccessChecker>();

    if let Some(checker) = app_state.project_access_checker.clone() {
        context
            .require_service::<OtelAuthService>()
            .set_project_access_checker(checker);
    }

    app_state
}

/// The Cloud-primary telemetry outbox's byte cap, from the singleton `settings`
/// row (ADR-041 §3d).
///
/// **Deliberately not an environment variable.** CLAUDE.md forbids new
/// environment variables for configuration, and this one in particular is a
/// value the operator needs to change *while watching a queue fill up* — which
/// is exactly when restarting the binary is the worst available option.
///
/// A read failure falls back to the compiled default rather than to "no limit":
/// an unbounded queue on a 4 GB box is an outage, and a default cap that is
/// briefly wrong is visible in the same status view that shows the depth.
async fn read_outbox_cap(config: &Arc<temps_config::ConfigService>) -> u64 {
    match config.get_settings().await {
        Ok(settings) => settings.cloud.effective_outbox_max_bytes(),
        Err(error) => {
            warn!(
                %error,
                default_bytes = temps_config::DEFAULT_CLOUD_TELEMETRY_OUTBOX_MAX_BYTES,
                "Could not read the Cloud telemetry outbox byte cap from settings; \
                 using the default until the next refresh"
            );
            temps_config::DEFAULT_CLOUD_TELEMETRY_OUTBOX_MAX_BYTES
        }
    }
}

/// Feeds the outbox worker the current cap so a change takes effect without a
/// restart.
struct SettingsOutboxCap {
    config: Arc<temps_config::ConfigService>,
}

#[async_trait::async_trait]
impl temps_cloud_client::OutboxCapSource for SettingsOutboxCap {
    async fn outbox_max_bytes(&self) -> Option<u64> {
        // `None` on failure keeps whatever cap the worker already has. Silently
        // widening or narrowing a data-loss boundary because a database read
        // blipped would be worse than being briefly stale.
        self.config
            .get_settings()
            .await
            .ok()
            .map(|settings| settings.cloud.effective_outbox_max_bytes())
    }
}

/// ADR-042 §3's bulk-activation throttle, read from the singleton `settings`
/// row each time the worker picks up a project.
struct SettingsBulkRateLimit {
    config: Arc<temps_config::ConfigService>,
}

#[async_trait::async_trait]
impl crate::services::BulkRateLimitSource for SettingsBulkRateLimit {
    async fn bulk_rate_limit_spans_per_sec(&self) -> Option<u32> {
        // A failed read yields `None`, which the worker treats as "unthrottled"
        // — the same answer a fresh instance gives. Inventing a throttle
        // because a database read blipped would silently change how fast the
        // customer's money is being spent.
        self.config
            .get_settings()
            .await
            .ok()
            .and_then(|settings| settings.cloud.effective_bulk_rate_limit_spans_per_sec())
    }
}

/// ADR-042 §6.3's byte-budget anomaly factor, read from the singleton `settings`
/// row each time the worker picks up a project.
struct SettingsBulkAnomalyFactor {
    config: Arc<temps_config::ConfigService>,
}

#[async_trait::async_trait]
impl crate::services::BulkAnomalyFactorSource for SettingsBulkAnomalyFactor {
    async fn bulk_anomaly_factor(&self) -> Option<f32> {
        // `None` means "could not read", and the worker answers that by keeping
        // its configured factor. It must never mean "no guard": a database blip
        // is not consent to spend without a budget on a path that has no human
        // confirm behind it.
        self.config
            .get_settings()
            .await
            .ok()
            .map(|settings| settings.cloud.effective_bulk_anomaly_factor())
    }
}

/// Read the ClickHouse connection config for the OTel backend from the same
/// `TEMPS_CLICKHOUSE_*` environment variables that `ServerConfig` uses.
///
/// Returns `Some(config)` only when all four variables are set and non-empty
/// (fail-closed: partial configuration is treated as disabled). Returns `None`
/// when ClickHouse is not configured, preserving the default TimescaleDB path.
#[allow(
    clippy::disallowed_methods,
    reason = "bootstrap: the ClickHouse connection is server-level infrastructure config read \
              alongside TEMPS_DATABASE_URL before the settings row exists (ServerConfig reads \
              the same variables)"
)]
fn read_clickhouse_otel_config_from_env() -> Option<ClickHouseOtelConfig> {
    let url = std::env::var("TEMPS_CLICKHOUSE_URL")
        .ok()
        .filter(|s| !s.is_empty())?;
    // Database name defaults to "temps" (consistent with ServerConfig) so all
    // ClickHouse-backed telemetry shares one database. Operators set only
    // URL/USER/PASSWORD; TEMPS_CLICKHOUSE_DATABASE overrides the name if desired.
    let database = std::env::var("TEMPS_CLICKHOUSE_DATABASE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "temps".to_string());
    let user = std::env::var("TEMPS_CLICKHOUSE_USER")
        .ok()
        .filter(|s| !s.is_empty())?;
    let password = std::env::var("TEMPS_CLICKHOUSE_PASSWORD")
        .ok()
        .filter(|s| !s.is_empty())?;
    Some(ClickHouseOtelConfig::new(url, database, user, password))
}

/// Run the storage's retention hook with `project_id = 0`: hypertables expire by their policies and ClickHouse TTL, trace summaries by this sweep.
async fn apply_retention_all(
    storage: &Arc<dyn crate::storage::OtelStorage>,
) -> Result<(), crate::error::OtelError> {
    let deleted = storage.apply_retention(0).await?;
    if deleted > 0 {
        info!(deleted, "OTel retention cleanup completed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Alert series wiring (ADR-126 D5) ────────────────────────────────

    struct NoSeries;

    #[async_trait::async_trait]
    impl temps_core::analytics_series::AnalyticsSeriesSource for NoSeries {
        async fn value(
            &self,
            _scope: temps_core::analytics_series::AnalyticsSeriesScope,
            _series: temps_core::analytics_series::AnalyticsSeriesKind,
            _goal_id: Option<i32>,
            _start: chrono::DateTime<chrono::Utc>,
            _end: chrono::DateTime<chrono::Utc>,
        ) -> Result<f64, temps_core::analytics_series::AnalyticsSeriesError> {
            Ok(0.0)
        }

        async fn buckets(
            &self,
            _scope: temps_core::analytics_series::AnalyticsSeriesScope,
            _series: temps_core::analytics_series::AnalyticsSeriesKind,
            _goal_id: Option<i32>,
            _start: chrono::DateTime<chrono::Utc>,
            _end: chrono::DateTime<chrono::Utc>,
            _bucket_secs: i64,
        ) -> Result<
            Vec<(chrono::DateTime<chrono::Utc>, f64)>,
            temps_core::analytics_series::AnalyticsSeriesError,
        > {
            Ok(Vec::new())
        }
    }

    /// The insights plugin registers after this one, so its analytics
    /// series only exists once every plugin has registered: initialization
    /// must hand it to the evaluator and mark analytics alerts as wired.
    #[tokio::test]
    async fn initialization_wires_a_series_registered_by_a_later_plugin() {
        let plugin = OtelPlugin::new();
        let evaluator =
            Arc::new(crate::services::metric_alert_evaluator::tests::offline_evaluator());
        assert!(plugin.metric_alert_evaluator.set(evaluator.clone()).is_ok());
        assert!(!evaluator.evaluates_analytics());

        // What a plugin registered after OTel provides.
        let registry = ServiceRegistrationContext::new();
        registry.register_service(
            Arc::new(NoSeries) as Arc<dyn temps_core::analytics_series::AnalyticsSeriesSource>
        );
        let wiring = Arc::new(temps_core::analytics_series::AnalyticsAlertWiring::new());
        registry.register_service(wiring.clone());

        plugin
            .initialize_plugin_services(&registry.create_plugin_context())
            .await
            .expect("initialization succeeds");

        assert!(evaluator.evaluates_analytics());
        assert!(wiring.is_wired());
    }

    /// Without an analytics source nothing is marked wired, so the
    /// capability endpoint does not report analytics alerts as ready.
    #[tokio::test]
    async fn without_a_series_analytics_alerts_stay_unwired() {
        let plugin = OtelPlugin::new();
        let evaluator =
            Arc::new(crate::services::metric_alert_evaluator::tests::offline_evaluator());
        assert!(plugin.metric_alert_evaluator.set(evaluator.clone()).is_ok());
        let registry = ServiceRegistrationContext::new();
        let wiring = Arc::new(temps_core::analytics_series::AnalyticsAlertWiring::new());
        registry.register_service(wiring.clone());

        plugin
            .initialize_plugin_services(&registry.create_plugin_context())
            .await
            .expect("initialization succeeds");

        assert!(!evaluator.evaluates_analytics());
        assert!(!wiring.is_wired());
    }

    // ── Cross-project trace hint writer ─────────────────────────────────

    type Flushes = Arc<std::sync::Mutex<Vec<HashMap<i32, HashSet<String>>>>>;

    fn hint(project_id: i32, ids: &[&str]) -> TraceHintMsg {
        TraceHintMsg {
            project_id,
            trace_ids: ids.iter().map(|id| id.to_string()).collect(),
        }
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    /// Spawn the writer with a recording sink; the first `failures` flushes
    /// fail.
    fn spawn_writer(
        flush_interval: Duration,
        flush_refs: usize,
        failures: usize,
    ) -> (
        tokio::sync::mpsc::Sender<TraceHintMsg>,
        Flushes,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let flushes: Flushes = Arc::default();
        let recorded = flushes.clone();
        let failures = Arc::new(std::sync::Mutex::new(failures));
        let task = tokio::spawn(run_trace_hint_writer(
            rx,
            flush_interval,
            flush_refs,
            move |hints| {
                let recorded = recorded.clone();
                let failures = failures.clone();
                async move {
                    recorded.lock().expect("flush log").push(hints);
                    let failing = {
                        let mut left = failures.lock().expect("failure budget");
                        let failing = *left > 0;
                        *left = left.saturating_sub(1);
                        failing
                    };
                    if failing {
                        Err("hint store unavailable")
                    } else {
                        Ok(0u64)
                    }
                }
            },
        ));
        (tx, flushes, task)
    }

    #[tokio::test(start_paused = true)]
    async fn trace_hints_are_deduplicated_per_project_and_flushed_on_close() {
        let (tx, flushes, task) = spawn_writer(Duration::from_secs(5), 100, 0);
        tx.send(hint(1, &["a", "b"])).await.expect("send");
        tx.send(hint(1, &["a"])).await.expect("send");
        // The same trace id in another project is its own ref.
        tx.send(hint(2, &["a"])).await.expect("send");
        drop(tx);
        task.await.expect("writer exits once the channel closes");

        let flushes = flushes.lock().expect("flush log");
        assert_eq!(flushes.len(), 1, "{flushes:?}");
        assert_eq!(flushes[0].get(&1), Some(&set(&["a", "b"])));
        assert_eq!(flushes[0].get(&2), Some(&set(&["a"])));
    }

    #[tokio::test(start_paused = true)]
    async fn trace_hints_flush_early_at_the_ref_threshold() {
        let (tx, flushes, _task) = spawn_writer(Duration::from_secs(3600), 3, 0);
        tx.send(hint(1, &["a", "b"])).await.expect("send");
        // A duplicate does not count towards the threshold.
        tx.send(hint(1, &["b"])).await.expect("send");
        tokio::task::yield_now().await;
        assert!(flushes.lock().expect("flush log").is_empty());

        tx.send(hint(1, &["c"])).await.expect("send");
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        let flushes = flushes.lock().expect("flush log");
        assert_eq!(flushes.len(), 1, "flushed without waiting for the timer");
        assert_eq!(flushes[0].get(&1), Some(&set(&["a", "b", "c"])));
    }

    #[tokio::test(start_paused = true)]
    async fn trace_hints_flush_on_the_timer_and_survive_a_failed_write() {
        let (tx, flushes, _task) = spawn_writer(Duration::from_secs(5), 100, 1);
        tx.send(hint(1, &["a"])).await.expect("send");
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(
            flushes.lock().expect("flush log").len(),
            1,
            "one interval flushes what is pending"
        );

        // That write failed; the writer keeps going and flushes the next one.
        tx.send(hint(2, &["b"])).await.expect("send");
        tokio::time::sleep(Duration::from_secs(6)).await;
        let flushes = flushes.lock().expect("flush log");
        assert_eq!(flushes.len(), 2, "{flushes:?}");
        assert_eq!(flushes[1].get(&2), Some(&set(&["b"])));
        assert!(
            !flushes[1].contains_key(&1),
            "a failed batch is not retried"
        );
    }

    #[test]
    fn test_otel_plugin_name() {
        let plugin = OtelPlugin::new();
        assert_eq!(plugin.name(), "otel");
    }

    // ── Pipeline-stats sampler ──────────────────────────────────────────

    /// Every counter in `PipelineStats` must get a series; a field added to
    /// the struct without a matching entry here is a metric that silently
    /// never gets published.
    #[test]
    fn test_pipeline_stat_deltas_covers_every_counter() {
        let zero = crate::types::PipelineStats::default();
        let snap = crate::types::PipelineStats {
            metrics_received: 1,
            metrics_stored: 2,
            metrics_dropped: 3,
            spans_received: 4,
            spans_stored: 5,
            spans_dropped: 6,
            logs_received: 7,
            logs_stored_db: 8,
            logs_stored_s3: 9,
            logs_dropped: 10,
            ingest_errors: 11,
            rate_limited_requests: 12,
            quota_exceeded_requests: 13,
            relay_dropped_batches: 14,
            relay_dropped_items: 15,
        };

        let deltas = pipeline_stat_deltas(&snap, &zero);
        assert_eq!(deltas.len(), OTEL_PIPELINE_STAT_COUNT);

        let by_name: std::collections::HashMap<&str, u64> = deltas.iter().copied().collect();
        assert_eq!(by_name.len(), OTEL_PIPELINE_STAT_COUNT, "duplicate names");
        assert_eq!(by_name["otel.metrics_received"], 1);
        assert_eq!(by_name["otel.metrics_stored"], 2);
        assert_eq!(by_name["otel.metrics_dropped"], 3);
        assert_eq!(by_name["otel.spans_received"], 4);
        assert_eq!(by_name["otel.spans_stored"], 5);
        assert_eq!(by_name["otel.spans_dropped"], 6);
        assert_eq!(by_name["otel.logs_received"], 7);
        assert_eq!(by_name["otel.logs_stored_db"], 8);
        assert_eq!(by_name["otel.logs_stored_s3"], 9);
        assert_eq!(by_name["otel.logs_dropped"], 10);
        assert_eq!(by_name["otel.ingest_errors"], 11);
        assert_eq!(by_name["otel.rate_limited_requests"], 12);
        assert_eq!(by_name["otel.quota_exceeded_requests"], 13);
        assert_eq!(by_name["otel.relay_dropped_batches"], 14);
        assert_eq!(by_name["otel.relay_dropped_items"], 15);
    }

    /// The writer's names and the reader's published list must be identical,
    /// in the same order. If this fails, the sampler is writing a series the
    /// history endpoint will never chart (or vice versa) — silently.
    #[test]
    fn test_pipeline_stat_deltas_match_metric_names() {
        let zero = crate::types::PipelineStats::default();
        let written: Vec<&str> = pipeline_stat_deltas(&zero, &zero)
            .iter()
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(written, OTEL_PIPELINE_METRIC_NAMES.to_vec());
    }

    /// Names must all share the existing `otel.` prefix so the series sit
    /// together in the metric picker alongside the two originals.
    #[test]
    fn test_pipeline_stat_delta_names_share_the_otel_prefix() {
        let zero = crate::types::PipelineStats::default();
        for (name, _) in pipeline_stat_deltas(&zero, &zero) {
            assert!(name.starts_with("otel."), "unprefixed metric name: {name}");
        }
    }

    /// Deltas are relative to the previous checkpoint, not cumulative.
    #[test]
    fn test_pipeline_stat_deltas_are_relative_to_checkpoint() {
        let prev = crate::types::PipelineStats {
            spans_received: 100,
            spans_dropped: 10,
            ..Default::default()
        };
        let snap = crate::types::PipelineStats {
            spans_received: 175,
            spans_dropped: 12,
            ..Default::default()
        };

        let by_name: std::collections::HashMap<&str, u64> =
            pipeline_stat_deltas(&snap, &prev).iter().copied().collect();
        assert_eq!(by_name["otel.spans_received"], 75);
        assert_eq!(by_name["otel.spans_dropped"], 2);
    }

    /// A quiet window must still produce a full set of zero-valued points so
    /// the AlertEvaluator's 15-minute lookback can self-resolve rather than
    /// keeping a stale burst as the "latest" value.
    #[test]
    fn test_pipeline_stat_deltas_emit_zeros_when_idle() {
        let snap = crate::types::PipelineStats {
            spans_received: 500,
            spans_stored: 500,
            ..Default::default()
        };
        let deltas = pipeline_stat_deltas(&snap, &snap);
        assert_eq!(deltas.len(), OTEL_PIPELINE_STAT_COUNT);
        assert!(deltas.iter().all(|(_, delta)| *delta == 0));
    }

    /// A process restart zeroes the atomics while the checkpoint still holds
    /// the pre-restart totals; that must clamp to 0, never underflow.
    #[test]
    fn test_pipeline_stat_deltas_clamp_on_counter_reset() {
        let prev = crate::types::PipelineStats {
            spans_received: 9_000,
            ingest_errors: 42,
            ..Default::default()
        };
        let snap = crate::types::PipelineStats::default();

        let by_name: std::collections::HashMap<&str, u64> =
            pipeline_stat_deltas(&snap, &prev).iter().copied().collect();
        assert_eq!(by_name["otel.spans_received"], 0);
        assert_eq!(by_name["otel.ingest_errors"], 0);
    }

    #[test]
    fn test_otel_plugin_default() {
        let plugin = OtelPlugin::default();
        assert_eq!(plugin.name(), "otel");
    }

    #[test]
    fn test_otel_config_default() {
        let config = OtelConfig::default();
        assert_eq!(config.rate_limit_requests, 1000);
        assert_eq!(config.rate_limit_window_secs, 60);
        assert_eq!(config.quota_bytes_per_project, None);
        assert!(!config.has_s3_config());
        assert!(config.enable_health_compute);
        assert!(config.enable_anomaly_detection);
        assert_eq!(
            config.max_concurrent_ingest_requests,
            crate::services::otel_service::DEFAULT_MAX_CONCURRENT_INGEST_REQUESTS
        );
    }

    #[test]
    fn test_parse_max_concurrent_ingest_requests_accepts_positive_integers() {
        assert_eq!(parse_max_concurrent_ingest_requests("1"), Some(1));
        assert_eq!(parse_max_concurrent_ingest_requests("128"), Some(128));
    }

    #[test]
    fn test_parse_max_concurrent_ingest_requests_rejects_zero_and_garbage() {
        assert_eq!(parse_max_concurrent_ingest_requests("0"), None);
        assert_eq!(parse_max_concurrent_ingest_requests("-1"), None);
        assert_eq!(parse_max_concurrent_ingest_requests("not-a-number"), None);
        assert_eq!(parse_max_concurrent_ingest_requests(""), None);
    }

    #[test]
    fn test_parse_max_concurrent_ingest_requests_rejects_values_above_semaphore_max() {
        // A value that parses as `usize` but exceeds `Semaphore::MAX_PERMITS`
        // must fall back to the default rather than panicking `Semaphore::new`
        // at startup — the regression this fix targets.
        let too_large = (tokio::sync::Semaphore::MAX_PERMITS as u128 + 1).to_string();
        assert_eq!(parse_max_concurrent_ingest_requests(&too_large), None);
        assert_eq!(
            parse_max_concurrent_ingest_requests(&usize::MAX.to_string()),
            None
        );
        assert_eq!(
            parse_max_concurrent_ingest_requests(&tokio::sync::Semaphore::MAX_PERMITS.to_string()),
            Some(tokio::sync::Semaphore::MAX_PERMITS)
        );
    }

    fn full_otel_env() -> OtelEnvSnapshot {
        OtelEnvSnapshot {
            s3_region: Some("eu-west-1".into()),
            s3_endpoint: Some("http://minio:9000".into()),
            s3_access_key: Some("env-access".into()),
            s3_secret_key: Some("env-secret".into()),
            s3_bucket: Some("otel-archive".into()),
            s3_prefix: Some("archived".into()),
            rate_limit: Some("50".into()),
            rate_limit_window_secs: Some("30".into()),
            quota_gb: Some("3".into()),
            enable_health_compute: Some("false".into()),
            enable_anomaly_detection: Some("0".into()),
        }
    }

    #[test]
    fn otel_env_is_persisted_into_unset_settings() {
        let stored = temps_config::OtelIngestSettings::default();
        let plan = plan_otel_env_migration(&full_otel_env(), &stored);
        let mut migrated = stored.clone();
        let written = plan.apply(
            &mut migrated,
            Some("access-ct".into()),
            Some("secret-ct".into()),
        );
        assert_eq!(written.len(), 11);
        assert_eq!(migrated.rate_limit_requests, 50);
        assert_eq!(migrated.rate_limit_window_secs, 30);
        assert_eq!(migrated.quota_gb_per_project, Some(3));
        assert!(!migrated.enable_health_compute);
        assert!(!migrated.enable_anomaly_detection);
        assert_eq!(migrated.s3_archive.region.as_deref(), Some("eu-west-1"));
        assert_eq!(migrated.s3_archive.prefix, "archived");
        assert_eq!(
            migrated.s3_archive.secret_key_encrypted.as_deref(),
            Some("secret-ct")
        );
        assert!(migrated.s3_archive.is_configured());
    }

    #[test]
    fn otel_env_is_ignored_where_the_setting_is_already_set() {
        let mut stored = temps_config::OtelIngestSettings {
            rate_limit_requests: 200,
            ..Default::default()
        };
        stored.s3_archive.secret_key_encrypted = Some("stored-ct".into());
        stored.s3_archive.region = Some("us-east-1".into());
        let plan = plan_otel_env_migration(&full_otel_env(), &stored);
        assert_eq!(
            plan.rate_limit_requests,
            EnvSettingMigration::SettingAlreadySet
        );
        assert_eq!(plan.s3_secret_key, EnvSettingMigration::SettingAlreadySet);
        assert_eq!(plan.s3_region, EnvSettingMigration::SettingAlreadySet);
        assert!(matches!(
            plan.s3_access_key,
            EnvSettingMigration::Persist(_)
        ));
    }

    #[test]
    fn otel_env_unset_changes_nothing() {
        let stored = temps_config::OtelIngestSettings::default();
        let plan = plan_otel_env_migration(&OtelEnvSnapshot::default(), &stored);
        let mut migrated = stored.clone();
        assert!(plan.apply(&mut migrated, None, None).is_empty());
        assert_eq!(migrated, stored);
    }

    #[test]
    fn otel_env_zero_quota_and_invalid_numbers() {
        let stored = temps_config::OtelIngestSettings::default();
        let env = OtelEnvSnapshot {
            quota_gb: Some("0".into()),
            rate_limit: Some("fast".into()),
            rate_limit_window_secs: Some("0".into()),
            ..Default::default()
        };
        let plan = plan_otel_env_migration(&env, &stored);
        // 0 means "disabled", which is what the default already says.
        assert_eq!(
            plan.quota_gb_per_project,
            EnvSettingMigration::AlreadyPersisted
        );
        assert!(matches!(
            plan.rate_limit_requests,
            EnvSettingMigration::Invalid { .. }
        ));
        assert!(matches!(
            plan.rate_limit_window_secs,
            EnvSettingMigration::Invalid { .. }
        ));
    }

    #[test]
    fn otel_secret_is_never_persisted_without_encryption() {
        let plan = plan_otel_env_migration(
            &full_otel_env(),
            &temps_config::OtelIngestSettings::default(),
        );
        assert_eq!(
            encrypt_env_secret(&plan.s3_secret_key, None, "TEMPS_OTEL_S3_SECRET_KEY"),
            None
        );
        let encryption = temps_core::EncryptionService::new(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();
        let ciphertext = encrypt_env_secret(
            &plan.s3_secret_key,
            Some(&encryption),
            "TEMPS_OTEL_S3_SECRET_KEY",
        )
        .expect("encrypted");
        assert!(!ciphertext.contains("env-secret"));
        assert_eq!(
            encryption.decrypt_string(&ciphertext).unwrap(),
            "env-secret"
        );
        assert!(!format!("{plan:?}").contains("env-secret"));
    }

    #[test]
    fn otel_config_from_settings_maps_every_field() {
        let mut settings = temps_config::OtelIngestSettings {
            rate_limit_requests: 10,
            quota_gb_per_project: Some(1),
            enable_anomaly_detection: false,
            ..Default::default()
        };
        settings.s3_archive.region = Some("r".into());
        settings.s3_archive.bucket = Some("b".into());
        let config = OtelConfig::from_settings(
            &settings,
            Some(temps_config::OtelS3Credentials {
                access_key: "a".into(),
                secret_key: "s".into(),
            }),
            OtelMemoryProfile::fallback(),
            Some(7),
        );
        assert_eq!(config.rate_limit_requests, 10);
        assert_eq!(config.quota_bytes_per_project, Some(1024 * 1024 * 1024));
        assert!(!config.enable_anomaly_detection);
        assert!(config.has_s3_config());
        assert_eq!(config.max_concurrent_ingest_requests, 7);
        assert!(config.ingest_concurrency_overridden);
        assert!(!format!("{config:?}").contains("\"s\""));

        let auto = OtelConfig::from_settings(&settings, None, OtelMemoryProfile::fallback(), None);
        assert!(!auto.has_s3_config());
        assert!(!auto.ingest_concurrency_overridden);
        assert_eq!(
            auto.max_concurrent_ingest_requests,
            OtelMemoryProfile::fallback().max_concurrent_ingest_requests
        );
    }

    #[test]
    fn test_otel_config_has_s3_config() {
        let mut config = OtelConfig::default();
        assert!(!config.has_s3_config());

        config.s3_region = Some("us-east-1".into());
        assert!(!config.has_s3_config());

        config.s3_access_key = Some("AKIA...".into());
        config.s3_secret_key = Some("secret".into());
        assert!(!config.has_s3_config());

        config.s3_bucket = Some("my-bucket".into());
        assert!(config.has_s3_config());
    }

    #[test]
    fn test_otel_openapi_schema_is_some() {
        let plugin = OtelPlugin::new();
        let schema = plugin.openapi_schema();
        assert!(schema.is_some());
    }
}
