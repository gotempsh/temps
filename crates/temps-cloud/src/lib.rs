// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Optional managed-control-plane integration for a self-hosted Temps instance.

#![forbid(unsafe_code)]

mod backup_credential_rotation;
mod backup_mirror;
mod bootstrap_app_domain;
mod bootstrap_external_url;
mod bootstrap_file;
/// ADR-045 §4: the `ConsoleOidcSink` adapter provisioning the managed
/// console-access OIDC provider. See the module doc for the wiring point
/// once `temps-cloud-client`'s console-proxy worker exists.
pub mod console_oidc;
mod console_oidc_bootstrap;
pub mod console_sessions;
mod handler;
mod lifecycle_notify;
mod plugin;
mod scoped_credentials;
mod security_recipient;
mod service;

pub use bootstrap_app_domain::{apply_supplied_app_domain, SuppliedAppDomain};
pub use bootstrap_external_url::SuppliedExternalUrl;
pub use console_oidc::ConsoleOidcAdapter;
pub use console_oidc_bootstrap::{
    parse_console_oidc_bootstrap_file, ConsentTrace, ConsoleAccessConsent, ConsoleOidcApplyFailure,
    ConsoleOidcBootstrapError, ConsoleOidcBootstrapOutcome, ConsoleOidcBootstrapParseError,
    TelemetryConsent, CONSOLE_OIDC_BOOTSTRAP_FILENAME,
};
pub use handler::{
    cloud_routes, record_app_domain_bootstrap_audit, record_backend_url_bootstrapped_audit,
    record_backup_outcome_audit, record_console_oidc_bootstrap_failure_audit,
    record_console_oidc_bootstrap_outcome_audit, record_enrollment_audit,
    record_external_url_bootstrap_audit, record_link_connected_audit,
    record_telemetry_bootstrap_audit, CloudApiDoc, CloudEnrollmentActor, CLOUD_APP_DOMAIN_SUPPLIED,
    CLOUD_CONSOLE_ACCESS_BOOTSTRAP_FAILED, CLOUD_CONSOLE_ACCESS_ENABLED_BY_BOOTSTRAP,
    CLOUD_CONSOLE_OIDC_BOOTSTRAPPED, CLOUD_EXTERNAL_URL_SUPPLIED,
    CLOUD_TELEMETRY_ENABLED_BY_BOOTSTRAP, UNATTENDED_ENROLLMENT_USER_AGENT,
};
pub use plugin::CloudPlugin;
pub use scoped_credentials::{CloudScopedCredentialMinter, MAX_SCOPED_CREDENTIAL_LIFETIME};
pub use security_recipient::CloudSecurityRecipient;
pub use service::{
    BootstrapBackendUrlOutcome, CloudAiCapability, CloudCapability, CloudDisconnectFailure,
    CloudDisconnection, CloudFeatureChange, CloudService, CloudServiceError, CloudStatus,
    LinkedOrganization, ManagedBackupOutcome, ManagedBackupSetup, ManagedBackupSetupAction,
    ManagedBackupSetupStatus,
};
