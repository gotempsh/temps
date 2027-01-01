// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Core utilities and types shared across all Temps crates

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests read fixture configuration (database/service URLs) from the environment"
    )
)]
pub mod acme_order_budget;
pub mod admin_gate;
pub mod ai_tool_call;
pub mod analytics_series;
pub mod api_problems;
pub mod audit;
pub mod certificate_names;
pub mod certificate_trust;
mod clickhouse_compression;
pub mod client_ip;
/// The seam the purchase-triggered Cloud telemetry activation crosses
/// (ADR-042 P3).
pub mod cloud_telemetry_activation;
pub mod completed_writes;
pub mod config;
pub mod console_startup;
pub mod credential_limits;
pub mod crypto;
pub mod deployment;
pub mod detached_write;
pub mod dns_automation;
pub mod env_vars_provider;
pub mod environment_address;
pub mod error;
pub mod error_builder;
pub mod error_metrics;
pub mod escape;
pub mod executor_endpoints;
pub mod feature_maturity;
pub mod flag_exposure;
pub mod gate;
pub mod gate_access;
pub mod handoff;
pub mod host_actor;
pub mod http_client;
/// Internal access grants on the route-sync wire (ADR 101).
pub mod internal_access;
pub mod jobs;
pub mod json_body_guard;
pub mod known_proxies;
pub mod log_series;
pub mod log_storage_config;
/// Log recurring conditions on state transitions instead of on every tick.
pub mod log_transitions;
pub mod managed_backup_schedule;
/// Cloud-minted, job-scoped credentials for worker nodes (ADR-102).
pub mod managed_backup_scoped_credentials;
pub mod managed_service_pki;
pub mod names;
pub mod node_address;
pub mod node_pki;
pub mod node_placement;
pub mod notifications;
pub mod nullable;
pub mod on_demand;
pub mod openapi;
pub mod outbound;
pub mod pagination;
pub mod payload_blobs;
pub mod plugin;
pub mod plugin_builder;
pub mod plugin_page;
pub mod plugin_secret;
pub mod private_ingress;
pub mod private_network;
pub mod problemdetails;
pub mod project_access;
pub mod project_deletion;
pub mod project_ip_gate;
pub mod project_metrics;
pub mod public_hostname;
pub mod public_hostname_resolver;
/// The host-level gate for public TCP and UDP ports (ADR-142).
pub mod public_ports;
pub mod public_status_page;
pub mod registry_prefix;
#[cfg(test)]
mod release_manifest;
pub mod request_policy_gate;
pub mod source_networks;
pub mod tls_provider;
pub mod topology;
pub mod trusted_proxies;
pub mod tunnel_origin;
pub mod workflow_ingress;
/// Immutable image references embedded at compile time in official releases.
pub mod release_images {
    pub const LOCAL_PREVIEW_GATEWAY_IMAGE: &str = "ghcr.io/gotempsh/temps-preview-gateway@sha256:b056d295c95489fd8d7fbaedec01aba51006f4161d80b0108b1d72ff58ce225a";
    include!(concat!(env!("OUT_DIR"), "/release_images.rs"));
}
pub mod change_approval;
pub mod clearance;
pub mod docker_handle;
/// Host-level grant of `/var/run/docker.sock` to named projects (ADR 045).
pub mod docker_socket_grant;
pub mod node_labels;
pub mod node_liveness;
pub mod retention;
pub mod retry;
pub mod revision;
pub mod runtime;
pub mod s3_endpoint;
pub mod same_origin;
pub mod sandbox_api_token;
pub mod sandbox_preview_relay;
pub mod sandbox_runtime;
pub mod scoped_route_guard;
pub mod secret_string;
pub mod secrets_manager;
pub mod security_events;
pub mod self_update;
pub mod sensitive_action;
pub mod serve_profile;
pub mod server_public_address;
pub mod settings_refusal;
pub mod source_control;
pub mod source_drop;
pub mod static_files;
pub mod tailnet;
pub mod telemetry;
pub mod time_window;
pub mod tls;
pub mod traces;
pub mod update_status;
pub mod uptime_monitor_ip_access;
pub mod ways_in;
pub mod websocket_origin;
pub mod worker_ingress;
pub mod worker_install;
pub mod worker_shield;
pub mod worker_sync;
pub mod workflow_control;
pub mod workflow_journal;
pub mod workload_source;
pub use docker_handle::{
    worker_node_required_problem, DockerHandle, DockerUnavailable, CONTROL_PLANE_DOCKER_REASON,
    WORKER_NODE_REQUIRED_ERROR_CODE, WORKER_NODE_REQUIRED_REMEDY, WORKER_NODE_REQUIRED_TITLE,
    WORKER_NODE_REQUIRED_TYPE, WORKER_NODE_SETUP_PATH,
};
pub use docker_socket_grant::{DockerSocketGrant, DOCKER_SOCKET_PROJECTS_ENV};
pub use handoff::{HandoffGates, ReleaseHold, ReleaseSignal, SHUTDOWN_DRAIN_TIMEOUT};
pub use pagination::PageQuery;
pub use problemdetails::ProblemDetails;
pub use self_update::{
    ReleaseCheckResult, ReleaseComparison, SelfUpdateAttempt, SelfUpdateBlocker,
    SelfUpdateCapability, SelfUpdateError, SelfUpdateHandoffBlocker, SelfUpdatePath,
    SelfUpdatePhase, SelfUpdatePolicy, SelfUpdateRestartMode, SelfUpdateStatus, SelfUpdater,
    StartedSelfUpdate, SupervisorKind, SELF_UPDATE_JOURNAL_FILE,
};
pub use serve_profile::{
    policy_or_default, LocalWorkloadPolicy, PROFILE_CONTROL_PLANE, PROFILE_FULL,
};
pub use update_status::{AvailableUpdate, UpdateStatusSlot, UPGRADE_DOCS_URL};
pub mod config_repo;
mod constants;
mod cookie_crypto;
#[allow(deprecated)] // generic-array 0.14.x deprecation in aes-gcm 0.10
pub mod ecies;
mod encryption;
pub mod preview_grant;
pub mod probe_auth;
pub mod repo_config;
mod request_metadata;
pub mod request_path;
pub mod route_policy;
pub mod route_table;
pub mod sealed_request;
pub mod stages;
pub mod types;
pub mod url_validation;
pub mod utils;
pub mod workload_api_address;
// Re-export commonly used types
pub use audit::*;
pub use change_approval::{
    state_fingerprint, ApprovalDetail, ApprovedChange, ChangeApprovalError, ChangeApprovals,
    ChangeRequestTicket, ChangeRequester, ChangeRequesterKind, IssuedCredential, NewChangeRequest,
    NoChangeApprovals, ReplayableRequest, RequesterRights, MAX_HELD_REQUEST_BYTES,
};
pub use clearance::{Clearance, ClearanceRefused, QueuedClearance};
pub use clickhouse_compression::{ClickHouseCompression, ParseClickHouseCompressionError};
pub use client_ip::{resolve_client_ip, resolve_client_ip_addr};
pub use cloud_telemetry_activation::{
    CloudTelemetryActivationTrigger, StartedTelemetryActivation, TelemetryActivationOutcome,
    TelemetryActivationSkipped,
};
pub use config::*;
pub use constants::*;
pub use credential_limits::{
    CredentialLimits, CredentialLimitsError, CredentialLimitsProvider, CredentialLimitsSlot,
    CREDENTIAL_LIMIT_MAX_DAYS, DEFAULT_UNUSED_WARNING_DAYS, ROTATED_WITHOUT_EXPIRY_DAYS,
};
pub use deployment::*;
pub use dns_automation::{
    DnsAutomationDecision, DnsAutomationError, DnsAutomationGate, DnsAutomationGateSlot,
    DnsAutomationMutation, DnsAutomationPurpose, DnsAutomationRequest, ZoneOptInPolicy,
};
pub use env_vars_provider::{
    flatten_integration_env_vars, IntegrationEnvVar, IntegrationServiceInfo,
    ProjectEnvVarsProvider, ProjectIntegrationEnvVars,
};
pub use error::*;
pub use error_builder::*;
pub use executor_endpoints::{
    ExecutorEndpoint, ExecutorEndpointSet, ExecutorEndpoints, ExecutorEndpointsError,
};
pub use jobs::*;
pub use log_storage_config::LogStorageConfig;
pub use managed_backup_schedule::{
    BackupScheduleAuthority, ManagedBackupArchiveConflict, ManagedBackupSchedule,
    ManagedBackupScheduleError, ManagedBackupScheduleProvisioner, ReleasedManagedBackupSchedules,
    DEFAULT_MANAGED_BACKUP_RETENTION_DAYS, MANAGED_BACKUP_SCHEDULE_EXPRESSION,
    MANAGED_BACKUP_SCHEDULE_NAME,
};
pub use managed_backup_scoped_credentials::{
    ManagedBackupScopedCredentials, ScopedS3Access, ScopedS3Credential, ScopedS3CredentialError,
    ScopedS3CredentialRequest, MANAGED_SCOPED_CREDENTIAL_MAX_LIFETIME,
};
pub use on_demand::*;
pub use payload_blobs::{PayloadBlobError, PayloadBlobStore};
pub use plugin_secret::{plugin_service_secret, PLUGIN_SECRET_ENV};
pub use project_access::{
    ApplicationDataNetworkReconciler, MembershipPermissionResolver, ProjectAccessChecker,
};
pub use project_deletion::{
    ProjectDeletionHook, ProjectDeletionHookError, ProjectDeletionHooks, ProjectDeletionHooksFailed,
};
pub use project_ip_gate::{OpenIpGate, ProjectIpGate, ProjectIpGateSlot};
pub use project_metrics::{
    NoopProjectMetricsSink, ProjectMetricKind, ProjectMetricSample, ProjectMetricsError,
    ProjectMetricsSink,
};
pub use public_hostname::{base_domain as public_base_domain, PublicHostnameStrategy};
pub use public_hostname_resolver::{
    match_strategy, PublicHostnameResolver, StandardHostnameResolver,
};
pub use request_policy_gate::{
    OpenRequestPolicyGate, RequestPolicyContext, RequestPolicyDecision, RequestPolicyGate,
    RequestPolicyGateSlot,
};
pub use retention::{
    FixedRetentionResolver, ObservabilityRetentionSettings, RetentionResolver,
    RetentionResolverSlot, RetentionTable, SettingsRetentionResolver, MAX_ANALYTICS_RETENTION_DAYS,
    MIN_ANALYTICS_RETENTION_DAYS,
};
pub use runtime::{
    initialize_process_runtime_context, ExecutionEnvironment, ExecutionEnvironmentSource,
    RuntimeConfigurationError, RuntimeContext, ServiceEndpoint, ServiceEndpointResolver,
    ServiceEndpointScheme, EXECUTION_ENVIRONMENT_VARIABLE, LEGACY_DEPLOYMENT_MODE_VARIABLE,
};
pub use sandbox_api_token::{
    IssuedSandboxApiToken, SandboxApiTokenError, SandboxApiTokenIssuer, SandboxApiTokenScope,
};
pub use sandbox_runtime::{
    sandbox_host_name, SandboxRuntimeCredentialsError, SandboxRuntimeCredentialsProvider,
    SandboxScope,
};
pub use secrets_manager::SecretsManagerResolver;
pub use sensitive_action::{
    SensitiveAction, SensitiveActionAuthorizationError, SensitiveActionAuthorizer,
    SensitiveActionDecision, SensitiveActionPrincipal,
};
pub use source_control::{
    IssueState, ProjectRepository, ProjectSourceControl, RepositoryCommit, RepositoryIssue,
    SourceControlError,
};
pub use source_drop::{
    SourceDropDeployer, SourceDropDeployment, SourceDropError, SourceDropRequest,
};
pub use telemetry::{NoopTelemetryReporter, TelemetryEvent, TelemetryEventKind, TelemetryReporter};
pub use traces::{
    TraceQueryFilter, TraceReader, TraceReaderError, TraceSpanDto, TraceSpanEventDto,
    TraceSummaryDto,
};
pub use utils::*;
pub use workflow_control::{
    ActiveWorkflowRuns, StartedWorkflowRun, WorkflowControl, WorkflowControlError, WorkflowDrain,
    WorkflowRunPhase, WorkflowRunState, WorkflowStart,
};
pub use workload_source::{
    FollowedImage, ImageRole, WorkloadSource, WorkloadSourceError, WorkloadSourceGate,
    WorkloadSourceScope, WorkloadSources,
};

// Re-export external dependencies
pub use anyhow;
pub use async_trait;
pub use chrono;
pub use cookie_crypto::{CookieCrypto, CryptoError};
pub use encryption::keys as data_keys;
pub use encryption::provider as key_provider;
pub use encryption::saves;
pub use encryption::stored as stored_encryption;
pub use encryption::{EncryptionError, EncryptionService, PasswordEncryptionError};
pub use preview_grant::{
    encode_preview_session_grant, sanitize_preview_next, sanitize_preview_next_ref,
    validate_preview_session_grant_envelope, verify_preview_session_grant, PreviewGrantError,
    PREVIEW_SESSION_GRANT_MAX_TTL, PREVIEW_SESSION_GRANT_TTL, PREVIEW_SESSION_GRANT_VERSION,
};
pub use repo_config::*;
pub use request_metadata::{
    build_from_request as build_request_metadata, declared_console_scheme, host_without_port,
    request_metadata_middleware, secure_cookie_for_request, set_declared_console_scheme,
    DeclaredConsoleScheme, RequestMetadata, RequestMetadataMiddleware,
};
pub use serde;
pub use serde_json;
pub use stages::*;
pub use thiserror;
pub use tokio;
pub use tracing;
pub use types::*;
pub use uuid;

// Re-export standard datetime type for use across all crates
pub use types::UtcDateTime;
pub mod archive_security;
pub mod drop_entries;

/// Lockfile guards for unmaintained crates ignored by `dependency-scan.yml`.
///
/// `serde_yaml` and its `unsafe-libyaml` parser are unmaintained
/// (RUSTSEC-2024-0449), so workspace crates use `yaml_serde` instead. The
/// advisory stays in `dependency-scan.yml`'s ignore list only because
/// pingora-core still depends on `serde_yaml` for a conf-file loader Temps
/// never calls. Likewise `bincode` (RUSTSEC-2025-0141) is ignored only
/// because the microsandbox SDK requires it. An ignore covers the whole
/// advisory, so it would also hide anything else starting to depend on these
/// crates; these tests fail on that instead. `ttf-parser` (RUSTSEC-2026-0192)
/// is not ignored at all: it is kept out of the lockfile entirely. `Cargo.lock` is embedded at
/// compile time, so they also run from prebuilt nextest archives.
#[cfg(test)]
mod unmaintained_dependency_guard_tests {
    const CARGO_LOCK: &str = include_str!("../../../Cargo.lock");

    /// The only packages allowed to depend on `bincode`; see the
    /// RUSTSEC-2025-0141 note in `.github/workflows/dependency-scan.yml`.
    const ALLOWED_BINCODE_DEPENDENTS: &[&str] = &[
        "microsandbox-filesystem",
        "msb_krun_devices",
        "msb_krun_vmm",
    ];

    /// The only packages allowed to depend on `astral-tokio-tar`; see the
    /// RUSTSEC-2026-0440 note in `.github/workflows/dependency-scan.yml`.
    const ALLOWED_ASTRAL_TOKIO_TAR_DEPENDENTS: &[&str] =
        &["microsandbox", "microsandbox-image", "testcontainers"];

    /// The only package allowed to depend on `serde_yaml`; see the
    /// RUSTSEC-2024-0449 note in `.github/workflows/dependency-scan.yml`.
    const ALLOWED_SERDE_YAML_DEPENDENTS: &[&str] = &["pingora-core"];

    /// The only packages allowed to depend on `i18n-config`, and through it on
    /// `basic-toml`: both are proc-macros. See the RUSTSEC-2026-0374 note in
    /// `.github/workflows/dependency-scan.yml`.
    const ALLOWED_I18N_CONFIG_DEPENDENTS: &[&str] = &["i18n-embed-fl", "i18n-embed-impl"];

    /// Names of locked packages whose `dependencies` list includes `dependency`.
    fn dependents_of<'a>(lock: &'a str, dependency: &str) -> Vec<&'a str> {
        lock.split("[[package]]")
            .skip(1)
            .filter(|block| {
                block.lines().map(str::trim).any(|line| {
                    line.strip_prefix('"')
                        .and_then(|l| l.trim_end_matches(',').strip_suffix('"'))
                        .and_then(|entry| entry.split_whitespace().next())
                        == Some(dependency)
                })
            })
            .filter_map(|block| {
                block.lines().map(str::trim).find_map(|line| {
                    line.strip_prefix("name = \"")
                        .and_then(|l| l.strip_suffix('"'))
                })
            })
            .collect()
    }

    /// Versions of every locked package named `name`, as `(major, minor, patch)`.
    /// Pre-release and build suffixes are dropped; they don't occur on the
    /// crates these guards check.
    fn locked_versions(lock: &str, name: &str) -> Vec<(u64, u64, u64)> {
        let name_line = format!("name = \"{name}\"");
        lock.split("[[package]]")
            .skip(1)
            .filter(|block| block.lines().map(str::trim).any(|line| line == name_line))
            .filter_map(|block| {
                block.lines().map(str::trim).find_map(|line| {
                    line.strip_prefix("version = \"")
                        .and_then(|l| l.strip_suffix('"'))
                })
            })
            .filter_map(|version| {
                let core = version.split(['-', '+']).next()?;
                let mut parts = core.split('.').map(str::parse::<u64>);
                match (parts.next(), parts.next(), parts.next()) {
                    (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch))) => {
                        Some((major, minor, patch))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    /// Whether an `arrow-data` version has the RUSTSEC-2026-0442 fix (bounds
    /// validation of RunEndEncoded arrays). Mirrors the advisory's
    /// `patched`/`unaffected` ranges: each supported major got its own fix.
    fn arrow_data_is_patched((major, minor, patch): (u64, u64, u64)) -> bool {
        match major {
            0..=32 => true,
            57 => (minor, patch) >= (3, 2),
            58 => (minor, patch) >= (4, 1),
            59 => (minor, patch) >= (3, 2),
            60 => (minor, patch) >= (1, 0),
            61.. => true,
            _ => false,
        }
    }

    #[test]
    fn locked_versions_reads_lockfile_entries() {
        let lock = "[[package]]\nname = \"a\"\nversion = \"60.1.0\"\n\n[[package]]\n\
                    name = \"a\"\nversion = \"2.0.0-rc.5\"\n\n[[package]]\nname = \"ab\"\n\
                    version = \"9.9.9\"\n";
        assert_eq!(locked_versions(lock, "a"), vec![(60, 1, 0), (2, 0, 0)]);
        assert!(locked_versions(lock, "missing").is_empty());
    }

    #[test]
    fn arrow_data_is_patched_follows_advisory_ranges() {
        for unpatched in [(60, 0, 0), (59, 3, 1), (58, 4, 0), (57, 3, 1), (40, 0, 0)] {
            assert!(!arrow_data_is_patched(unpatched), "{unpatched:?}");
        }
        for patched in [
            (60, 1, 0),
            (59, 3, 2),
            (58, 4, 1),
            (57, 3, 2),
            (32, 0, 0),
            (61, 0, 0),
        ] {
            assert!(arrow_data_is_patched(patched), "{patched:?}");
        }
    }

    /// RUSTSEC-2026-0442: `ArrayData::validate_values` accepted RunEndEncoded
    /// arrays whose run ends point past the values child, so a read such as
    /// `TypedRunArray::value` could go out of bounds. arrow is only in the
    /// graph through sea-orm 2's optional `sea-orm-arrow`, but the lockfile is
    /// what `dependency-scan.yml` audits, and a feature flip would compile it.
    #[test]
    fn locked_arrow_data_has_run_end_encoding_fix() {
        let unpatched: Vec<_> = locked_versions(CARGO_LOCK, "arrow-data")
            .into_iter()
            .filter(|version| !arrow_data_is_patched(*version))
            .collect();
        assert!(
            unpatched.is_empty(),
            "Cargo.lock pins arrow-data {unpatched:?}, which is affected by RUSTSEC-2026-0442 \
             (out-of-bounds read via unvalidated RunEndEncoded arrays). Run \
             `cargo update -p arrow-data` to move to a patched release (>= 60.1.0)."
        );
    }

    #[test]
    fn dependents_of_reads_lockfile_entries() {
        let lock = "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\ndependencies = [\n \
                    \"serde_yaml\",\n \"other 2.0.0\",\n]\n\n[[package]]\nname = \"b\"\n\
                    version = \"1.0.0\"\ndependencies = [\n \"serde_yaml_ng\",\n]\n";
        assert_eq!(dependents_of(lock, "serde_yaml"), vec!["a"]);
        assert_eq!(dependents_of(lock, "other"), vec!["a"]);
        assert!(dependents_of(lock, "missing").is_empty());
    }

    #[test]
    fn workspace_does_not_depend_on_unmaintained_serde_yaml() {
        let unexpected: Vec<_> = dependents_of(CARGO_LOCK, "serde_yaml")
            .into_iter()
            .filter(|name| !ALLOWED_SERDE_YAML_DEPENDENTS.contains(name))
            .collect();
        assert!(
            unexpected.is_empty(),
            "{unexpected:?} depend on serde_yaml, which is unmaintained and parses with \
             unsafe-libyaml (RUSTSEC-2024-0449). Use the workspace `yaml_serde` dependency \
             (same API) instead; see the note above it in the root Cargo.toml."
        );
    }

    #[test]
    fn unsafe_libyaml_is_only_reached_through_serde_yaml() {
        let dependents = dependents_of(CARGO_LOCK, "unsafe-libyaml");
        assert!(
            dependents.iter().all(|name| *name == "serde_yaml"),
            "unsafe-libyaml (RUSTSEC-2024-0449) is pulled in by {dependents:?}; only \
             pingora-core's serde_yaml is covered by the dependency-scan.yml exception"
        );
    }

    /// RUSTSEC-2026-0440: `astral-tokio-tar` is unmaintained, but the
    /// microsandbox SDK and testcontainers still require it. It must not gain
    /// new dependents, and the lock must stay on 0.6.4 or later: 0.6.3 added
    /// the parser hardening that matters for the OCI layers microsandbox-image
    /// unpacks.
    #[test]
    fn astral_tokio_tar_is_only_reached_through_microsandbox_and_testcontainers() {
        let unexpected: Vec<_> = dependents_of(CARGO_LOCK, "astral-tokio-tar")
            .into_iter()
            .filter(|name| !ALLOWED_ASTRAL_TOKIO_TAR_DEPENDENTS.contains(name))
            .collect();
        assert!(
            unexpected.is_empty(),
            "{unexpected:?} depend on astral-tokio-tar, which is unmaintained \
             (RUSTSEC-2026-0440). The dependency-scan.yml exception only covers the \
             microsandbox SDK and testcontainers; use the `tar` crate (or `tar-codec`) instead."
        );

        let outdated: Vec<_> = locked_versions(CARGO_LOCK, "astral-tokio-tar")
            .into_iter()
            .filter(|version| *version < (0, 6, 4))
            .collect();
        assert!(
            outdated.is_empty(),
            "Cargo.lock pins astral-tokio-tar {outdated:?}; keep it at 0.6.4 or later \
             (`cargo update -p astral-tokio-tar`) so the parser keeps 0.6.3's hardening."
        );
    }

    #[test]
    fn bincode_is_only_reached_through_microsandbox() {
        let unexpected: Vec<_> = dependents_of(CARGO_LOCK, "bincode")
            .into_iter()
            .filter(|name| !ALLOWED_BINCODE_DEPENDENTS.contains(name))
            .collect();
        assert!(
            unexpected.is_empty(),
            "{unexpected:?} depend on bincode, which is unmaintained (RUSTSEC-2025-0141). \
             The dependency-scan.yml exception only covers the microsandbox SDK's crates; \
             use postcard or serde_json instead of adding a new bincode user."
        );
    }

    /// RUSTSEC-2026-0374: `basic-toml` is unmaintained. The dependency-scan.yml
    /// exception rests on it running only inside the compiler: its sole
    /// dependent is `i18n-config`, which only the `i18n-embed-fl` and
    /// `i18n-embed-impl` proc-macros use (age, under the microsandbox SDK).
    /// Any other dependent of either crate could link it into a binary.
    #[test]
    fn basic_toml_is_only_reached_through_i18n_proc_macros() {
        let basic_toml_dependents = dependents_of(CARGO_LOCK, "basic-toml");
        assert!(
            basic_toml_dependents
                .iter()
                .all(|name| *name == "i18n-config"),
            "{basic_toml_dependents:?} depend on basic-toml, which is unmaintained \
             (RUSTSEC-2026-0374). The dependency-scan.yml exception only covers \
             i18n-config; parse TOML with the workspace `toml` dependency instead."
        );

        let unexpected: Vec<_> = dependents_of(CARGO_LOCK, "i18n-config")
            .into_iter()
            .filter(|name| !ALLOWED_I18N_CONFIG_DEPENDENTS.contains(name))
            .collect();
        assert!(
            unexpected.is_empty(),
            "{unexpected:?} depend on i18n-config, which pulls in the unmaintained \
             basic-toml (RUSTSEC-2026-0374). The dependency-scan.yml exception assumes \
             only the i18n-embed proc-macros use it, so basic-toml never reaches a binary; \
             re-check that before extending ALLOWED_I18N_CONFIG_DEPENDENTS."
        );
    }

    /// RUSTSEC-2026-0441: `pin-utils` is archived. The AWS smithy crates were
    /// its only users and dropped it (aws-smithy-types 1.9.0, -runtime 1.16.1,
    /// -http 0.64.2), so nothing needs it. Local pinning is `std::pin::pin!`;
    /// projection is `pin-project-lite`, already in the graph.
    #[test]
    fn workspace_does_not_depend_on_unmaintained_pin_utils() {
        let dependents = dependents_of(CARGO_LOCK, "pin-utils");
        assert!(
            dependents.is_empty(),
            "{dependents:?} depend on pin-utils, which is unmaintained (RUSTSEC-2026-0441). \
             Use `std::pin::pin!` instead of `pin_mut!`, or `pin-project-lite` for \
             projection; for a transitive dependency, update the crate that pulls it in."
        );
    }

    #[test]
    fn workspace_does_not_depend_on_unmaintained_ttf_parser() {
        let dependents = dependents_of(CARGO_LOCK, "ttf-parser");
        assert!(
            dependents.is_empty(),
            "{dependents:?} depend on ttf-parser, which is unmaintained (RUSTSEC-2026-0192). \
             lopdf 0.42 required it; lopdf 0.46+ only uses the maintained skrifa behind its \
             `font_embedding` feature. PDF text is read with lopdf directly in \
             temps-ai-chat's attachments.rs, not through pdf-extract, which pins lopdf 0.42."
        );
    }

    const RUST_TOOLCHAIN: &str = include_str!("../../../rust-toolchain.toml");

    /// Names of locked packages that depend on major version `major` of
    /// `dependency`. Cargo writes `"name version"` for a dependency locked at
    /// more than one version and a bare `"name"` when only one is locked.
    fn dependents_of_major<'a>(lock: &'a str, dependency: &str, major: u64) -> Vec<&'a str> {
        let only_one_locked = locked_versions(lock, dependency)
            .iter()
            .all(|(locked_major, _, _)| *locked_major == major);
        let qualified = format!("{dependency} {major}.");
        lock.split("[[package]]")
            .skip(1)
            .filter(|block| {
                block.lines().map(str::trim).any(|line| {
                    let Some(entry) = line
                        .strip_prefix('"')
                        .and_then(|l| l.trim_end_matches(',').strip_suffix('"'))
                    else {
                        return false;
                    };
                    entry.starts_with(&qualified) || (only_one_locked && entry == dependency)
                })
            })
            .filter_map(|block| {
                block.lines().map(str::trim).find_map(|line| {
                    line.strip_prefix("name = \"")
                        .and_then(|l| l.strip_suffix('"'))
                })
            })
            .collect()
    }

    /// RUSTSEC-2026-0620: `curve25519-dalek` up to 5.0.0 can compute wrong
    /// scalar multiplications on its AVX-512 backend; 5.1.0 fixes it. Every
    /// released `age` (0.11 and 0.12), which the microsandbox SDK's `local`
    /// feature needs, still requires `x25519-dalek 2` and so
    /// `curve25519-dalek 4`, which has no fixed release. On 4.x the AVX-512
    /// backend is only compiled under a nightly rustc (its build script sets
    /// `cfg(nightly)`), so the exception in `dependency-scan.yml` holds only
    /// while (a) the toolchain is a stable release, (b) the 4.x copy is
    /// reached through `x25519-dalek` alone and `x25519-dalek 2` through
    /// `age` alone, and (c) every other copy is 5.1.0 or later.
    #[test]
    fn curve25519_dalek_avx512_advisory_stays_unreachable() {
        let channel = RUST_TOOLCHAIN
            .lines()
            .map(str::trim)
            .find_map(|line| line.strip_prefix("channel"))
            .map(|rest| rest.trim_start_matches([' ', '=']).trim().trim_matches('"'))
            .expect("rust-toolchain.toml names a channel");
        assert!(
            channel.split('.').all(|part| part.parse::<u64>().is_ok()),
            "rust-toolchain.toml pins channel {channel:?}; the RUSTSEC-2026-0620 exception \
             relies on a stable release (curve25519-dalek 4.x compiles its affected AVX-512 \
             backend only under nightly). Pin a stable version, or drop the exception by \
             moving every curve25519-dalek copy to 5.1.0 or later."
        );

        let unexpected: Vec<_> = dependents_of_major(CARGO_LOCK, "curve25519-dalek", 4)
            .into_iter()
            .filter(|name| *name != "x25519-dalek")
            .chain(
                dependents_of_major(CARGO_LOCK, "x25519-dalek", 2)
                    .into_iter()
                    .filter(|name| *name != "age"),
            )
            .collect();
        assert!(
            unexpected.is_empty(),
            "{unexpected:?} depend on curve25519-dalek 4 or x25519-dalek 2, which carry \
             RUSTSEC-2026-0620. The dependency-scan.yml exception only covers the copy the \
             microsandbox SDK reaches through age; use curve25519-dalek 5.1+ / x25519-dalek 3."
        );

        let affected: Vec<_> = locked_versions(CARGO_LOCK, "curve25519-dalek")
            .into_iter()
            .filter(|version| version.0 != 4 && *version < (5, 1, 0))
            .collect();
        assert!(
            affected.is_empty(),
            "Cargo.lock pins curve25519-dalek {affected:?}, affected by RUSTSEC-2026-0620 \
             outside the 4.x exception; update it to 5.1.0 or later."
        );
    }

    #[test]
    fn dependents_of_major_tells_locked_versions_apart() {
        let lock = r#"
[[package]]
name = "dep"
version = "4.1.3"

[[package]]
name = "dep"
version = "5.1.0"

[[package]]
name = "old-user"
version = "1.0.0"
dependencies = [
 "dep 4.1.3",
]

[[package]]
name = "new-user"
version = "1.0.0"
dependencies = [
 "dep 5.1.0",
]
"#;
        assert_eq!(dependents_of_major(lock, "dep", 4), vec!["old-user"]);
        assert_eq!(dependents_of_major(lock, "dep", 5), vec!["new-user"]);

        let single = r#"
[[package]]
name = "dep"
version = "4.1.3"

[[package]]
name = "user"
version = "1.0.0"
dependencies = [
 "dep",
]
"#;
        assert_eq!(dependents_of_major(single, "dep", 4), vec!["user"]);
        assert!(dependents_of_major(single, "dep", 5).is_empty());
    }

    const DENY_TOML: &str = include_str!("../../../deny.toml");
    const DEPENDENCY_SCAN_WORKFLOW: &str =
        include_str!("../../../.github/workflows/dependency-scan.yml");

    /// Advisory IDs in `deny.toml`'s `[advisories] ignore` list
    /// (`{ id = "RUSTSEC-...", reason = "..." }` entries).
    fn deny_ignored_advisories(deny: &str) -> std::collections::BTreeSet<&str> {
        deny.lines()
            .map(str::trim)
            .skip_while(|line| *line != "[advisories]")
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .filter_map(|line| line.strip_prefix("{ id = \""))
            .filter_map(|rest| rest.split('"').next())
            .collect()
    }

    /// The value the cargo-audit step's `ignore:` input must have: the job's
    /// `AUDIT_IGNORE` list, which the step that reports PR audits reads too.
    const AUDIT_IGNORE_INPUT: &str = "${{ env.AUDIT_IGNORE }}";

    /// Advisory IDs cargo-audit ignores: the job's `AUDIT_IGNORE:` list.
    /// Panics unless the workflow has exactly one such list and exactly one
    /// `ignore:` input, and that input reads the list, so a second audit step,
    /// a renamed input or an input that stops using the list cannot make this
    /// guard compare the wrong IDs.
    fn cargo_audit_ignored_advisories(workflow: &str) -> std::collections::BTreeSet<&str> {
        let inputs: Vec<_> = workflow
            .lines()
            .filter_map(|line| line.trim().strip_prefix("ignore:"))
            .map(str::trim)
            .collect();
        assert_eq!(
            inputs.len(),
            1,
            "expected exactly one `ignore:` input in dependency-scan.yml, found {}",
            inputs.len()
        );
        assert_eq!(
            inputs[0], AUDIT_IGNORE_INPUT,
            "the cargo-audit step's `ignore:` input in dependency-scan.yml must be \
             `{AUDIT_IGNORE_INPUT}` so it ignores the same list this guard checks"
        );
        let lists: Vec<_> = workflow
            .lines()
            .filter_map(|line| line.trim().strip_prefix("AUDIT_IGNORE:"))
            .collect();
        assert_eq!(
            lists.len(),
            1,
            "expected exactly one `AUDIT_IGNORE:` list in dependency-scan.yml, found {}",
            lists.len()
        );
        lists[0]
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .collect()
    }

    #[test]
    fn advisory_ignore_parsers_read_both_formats() {
        let deny = "[graph]\nall-features = true\n\n[advisories]\nignore = [\n    \
                    { id = \"RUSTSEC-1\", reason = \"a\" },\n    { id = \"RUSTSEC-2\", reason = \"b\" },\n]\n\n\
                    [bans]\nskip = [\n    { id = \"NOT-AN-ADVISORY\" },\n]\n";
        assert_eq!(
            deny_ignored_advisories(deny)
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["RUSTSEC-1", "RUSTSEC-2"]
        );
        let workflow = "    env:\n      AUDIT_IGNORE: RUSTSEC-2,RUSTSEC-1\n      \
                        # ignore: commented out\n        run: echo \"$AUDIT_IGNORE\"\n        \
                        with:\n          ignore: ${{ env.AUDIT_IGNORE }}\n";
        assert_eq!(
            cargo_audit_ignored_advisories(workflow)
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["RUSTSEC-1", "RUSTSEC-2"]
        );
    }

    #[test]
    #[should_panic(expected = "`ignore:` input in dependency-scan.yml must be")]
    fn cargo_audit_parser_rejects_an_input_that_bypasses_the_list() {
        let workflow = "    env:\n      AUDIT_IGNORE: RUSTSEC-1\n        with:\n          \
                        ignore: RUSTSEC-1,RUSTSEC-2\n";
        cargo_audit_ignored_advisories(workflow);
    }

    #[test]
    #[should_panic(expected = "expected exactly one `AUDIT_IGNORE:` list")]
    fn cargo_audit_parser_rejects_a_missing_list() {
        let workflow = "        with:\n          ignore: ${{ env.AUDIT_IGNORE }}\n";
        cargo_audit_ignored_advisories(workflow);
    }

    /// `deny.toml` says its advisory ignore list mirrors the cargo-audit step's
    /// in `dependency-scan.yml` so the two gates cannot disagree. Nothing else
    /// checks that, and an exception added to one list only (RUSTSEC-2026-0440
    /// was, at first) leaves cargo-deny and cargo-audit judging the same
    /// lockfile differently.
    #[test]
    fn deny_toml_and_cargo_audit_ignore_the_same_advisories() {
        let deny = deny_ignored_advisories(DENY_TOML);
        let audit = cargo_audit_ignored_advisories(DEPENDENCY_SCAN_WORKFLOW);
        assert!(
            !deny.is_empty(),
            "no `{{ id = ... }}` entries found in deny.toml"
        );
        let only_in_deny: Vec<_> = deny.difference(&audit).collect();
        let only_in_audit: Vec<_> = audit.difference(&deny).collect();
        assert!(
            only_in_deny.is_empty() && only_in_audit.is_empty(),
            "advisory ignore lists disagree: only in deny.toml {only_in_deny:?}, only in \
             dependency-scan.yml's cargo-audit step {only_in_audit:?}. Add each exception, \
             with its reason, to both."
        );
    }
}
