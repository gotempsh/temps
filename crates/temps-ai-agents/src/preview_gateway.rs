// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Preview gateway supervisor.
//!
//! Reconciles this instance's preview-gateway container on the local Docker
//! host. Called from `temps serve` startup, but always runs in a background
//! task — the proxy server (80/443) MUST NOT be blocked on this.
//!
//! The container is named `temps-preview-gateway` by default, which is right
//! for a normal install that owns the whole host. It is a *setting* rather
//! than a constant so that several Temps instances can share one Docker
//! daemon — see `PreviewGatewaySettings::container_name` for why sharing the
//! name silently breaks previews.
//!
//! What it guarantees, in order:
//! 1. An internal control network and a dedicated ingress network exist.
//! 2. The pinned routing-gateway image is present. The ingress relay runs
//!    the same image in its `relay` mode, so serving previews never pulls the
//!    sandbox image (only a gateway image that predates that mode still
//!    needs it; see [`IngressRelay`]).
//! 3. The routing gateway runs only on internal networks. A separate,
//!    hardened TCP relay owns the `127.0.0.1:<port>` publish and connects to
//!    the router over the internal control network. Any drift recreates both.
//!
//! Failure mode: log loudly, return Err. The caller will log the error and
//! continue serving. The workspace preview feature is degraded until the
//! gateway is up, but the rest of Temps keeps running.

use anyhow::{anyhow, Result};
use bollard::models::{
    ContainerCreateBody, HostConfig, NetworkCreateRequest, PortBinding, RestartPolicy,
    RestartPolicyNameEnum,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, InspectContainerOptions, ListContainersOptions,
    ListNetworksOptions, LogsOptions, RemoveContainerOptions, StartContainerOptions,
};
use bollard::Docker;
use futures::StreamExt;
use futures::TryStreamExt;
use regex::Regex;
use sea_orm::{DatabaseConnection, EntityTrait, QuerySelect, TransactionTrait};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use temps_config::settings_guard::{store_settings_document, StoreSettingsError};
use temps_config::PreviewGatewaySettings;
use temps_sandbox_providers::preview_gateway::PREVIEW_GATEWAY_LABEL;
pub use temps_sandbox_providers::preview_gateway::{GatewayName, PREVIEW_GATEWAY_CONTAINER};
use tracing::{debug, info, warn};

use temps_sandbox_providers::docker_network_isolation::{
    create_host_isolated_network, has_host_isolation, missing_host_isolation_reason,
    with_host_isolation,
};
#[cfg(test)]
use temps_sandbox_providers::docker_network_isolation::{
    BRIDGE_GATEWAY_MODE_IPV4_OPTION, BRIDGE_INHIBIT_IPV4_OPTION,
};

/// Immutable multi-platform manifest reference. Bumped per release.
pub const PREVIEW_GATEWAY_IMAGE: &str = match temps_core::release_images::PREVIEW_GATEWAY {
    Some(image) => image,
    None => temps_core::release_images::LOCAL_PREVIEW_GATEWAY_IMAGE,
};

fn resolved_gateway_image(configured: &str) -> String {
    // Only an empty or whitespace-only setting follows the release. A
    // substantive value, including an older default digest, may be an
    // intentional operator pin and must remain byte-for-byte unchanged.
    if configured.trim().is_empty() {
        PREVIEW_GATEWAY_IMAGE.to_string()
    } else {
        configured.to_string()
    }
}

/// Filename inside `TEMPS_DATA_DIR` that holds the gateway shared secret.
/// The file is created with 0600 perms on first boot if missing; the same
/// value is then injected into (a) the gateway container env and (b) the
/// `PREVIEW_GATEWAY_SHARED_SECRET` env of the current process so the
/// host-side Pingora can pick it up and inject the `X-Temps-Preview-Token`
/// header on every forwarded preview request.
const PREVIEW_GATEWAY_SECRET_FILE: &str = "preview_gateway.secret";

/// Ensure a shared-secret file exists under `data_dir`, generating a fresh
/// 32-byte random secret (hex-encoded) if missing. Sets restrictive perms on
/// first write. Returns the secret as a hex string.
///
/// Also exports the secret into `PREVIEW_GATEWAY_SHARED_SECRET` for the
/// current process so in-process subsystems (notably the Pingora proxy's
/// preview route) can read it via `std::env::var` without plumbing state.
pub fn ensure_shared_secret(data_dir: &std::path::Path) -> Result<String> {
    let path = data_dir.join(PREVIEW_GATEWAY_SECRET_FILE);

    let secret = match std::fs::read_to_string(&path) {
        Ok(existing) => {
            let trimmed = existing.trim().to_string();
            if trimmed.is_empty() {
                return Err(anyhow!(
                    "preview gateway secret file {} is empty",
                    path.display()
                ));
            }
            trimmed
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Generate a fresh 32-byte random secret.
            use rand::Rng;
            let mut bytes = [0u8; 32];
            rand::rng().fill_bytes(&mut bytes);
            let hex = hex::encode(bytes);

            // Make sure the parent dir exists.
            if !data_dir.exists() {
                std::fs::create_dir_all(data_dir).map_err(|e| {
                    anyhow!("failed to create data dir {}: {e}", data_dir.display())
                })?;
            }
            std::fs::write(&path, &hex).map_err(|e| {
                anyhow!(
                    "failed to write preview gateway secret {}: {e}",
                    path.display()
                )
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
            info!(
                path = %path.display(),
                "generated new preview gateway shared secret"
            );
            hex
        }
        Err(e) => {
            return Err(anyhow!(
                "failed to read preview gateway secret file {}: {}",
                path.display(),
                e
            ));
        }
    };

    // Export for the in-process proxy to pick up at request time.
    // SAFETY: set_var is marked unsafe on newer Rust due to multi-threaded
    // env races. We call this only during single-threaded startup before
    // the proxy begins serving, so it is safe in practice.
    #[allow(unused_unsafe)]
    unsafe {
        std::env::set_var("PREVIEW_GATEWAY_SHARED_SECRET", &secret);
    }

    Ok(secret)
}

/// Internal control network between the host-published ingress relay and the
/// routing gateway. The routing gateway also joins each per-sandbox internal
/// network, but never receives an externally routed interface.
pub const PREVIEW_GATEWAY_NETWORK: &str = "temps-preview-gateway-control-v7";
const PREVIEW_GATEWAY_INGRESS_NETWORK: &str = "temps-preview-gateway-ingress-v3";

#[derive(Debug, thiserror::Error)]
pub(crate) enum PreviewGatewayOwnershipError {
    #[error("failed to load instance-owned sandboxes for preview gateway reconciliation")]
    LoadSandboxes {
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("failed to count this instance's sandboxes before renaming the preview gateway")]
    CountSandboxes {
        #[source]
        source: sea_orm::DbErr,
    },
    #[error(
        "failed to list Docker networks to find this instance's sandbox networks before renaming the preview gateway"
    )]
    ListSandboxNetworks {
        #[source]
        source: bollard::errors::Error,
    },
}

/// A Docker request about one of the preview gateway's containers failed.
/// Names the container; the error that caused it is the source, so render
/// it with [`error_chain`].
#[derive(Debug, thiserror::Error)]
pub enum PreviewGatewayError {
    #[error("failed to read the preview gateway settings (settings row 1)")]
    ReadSettings {
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("the preview gateway settings stored in settings row 1 are invalid")]
    InvalidSettings {
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to list Docker containers to look up preview gateway container {container}")]
    ListContainers {
        container: String,
        #[source]
        source: bollard::errors::Error,
    },
    #[error("failed to inspect preview gateway container {container}")]
    InspectContainer {
        container: String,
        #[source]
        source: bollard::errors::Error,
    },
    #[error("failed to remove preview gateway container {container}")]
    RemoveContainer {
        container: String,
        #[source]
        source: bollard::errors::Error,
    },
    /// Reconciliation could not inspect the gateway, so it removed it: a
    /// router whose configuration cannot be read may be a legacy one.
    #[error("removed preview gateway container {container} because it could not be inspected")]
    RemovedUninspectable {
        container: String,
        #[source]
        inspection: Box<PreviewGatewayError>,
    },
    /// Reconciliation could not inspect the gateway, and removing it failed
    /// too, so that router may still be serving.
    #[error(
        "preview gateway container {container} could not be inspected ({}), and removing it failed",
        error_chain(.inspection)
    )]
    UninspectableNotRemoved {
        container: String,
        inspection: Box<PreviewGatewayError>,
        #[source]
        removal: Box<PreviewGatewayError>,
    },
    /// Reconciliation found a gateway under this instance's container name
    /// that another Temps instance created, and left it in place.
    #[error(
        "preview gateway container {container} was created by another Temps instance on this \
         Docker host (it carries a different shared secret), so it was left running and this \
         instance's previews are not served. Set a different container name and host port in \
         the preview gateway settings, or, if that container is left over from an earlier \
         install, restart the gateway from its settings to replace it"
    )]
    OwnedByAnotherInstance { container: String },
}

const PREVIEW_GATEWAY_NETWORK_LABEL: &str = "sh.temps.preview-gateway-control";
const PREVIEW_GATEWAY_NETWORK_POLICY_VERSION: &str = "2";
const PREVIEW_GATEWAY_INGRESS_LABEL: &str = "sh.temps.preview-gateway-ingress";
const PREVIEW_GATEWAY_SECURITY_PROTOCOL_LABEL: &str = "sh.temps.preview-gateway-security-protocol";
const PREVIEW_GATEWAY_SECURITY_PROTOCOL_VERSION: &str = "strip-token-v1";
const BRIDGE_ENABLE_ICC_OPTION: &str = "com.docker.network.bridge.enable_icc";
const BRIDGE_ENABLE_MASQUERADE_OPTION: &str = "com.docker.network.bridge.enable_ip_masquerade";
const SANDBOX_NETWORK_OWNER_LABEL: &str = "sh.temps.sandbox-network-for";
/// Label a gateway image carries when its binary also runs the ingress relay
/// (`temps-preview-gateway relay`), with the relay protocol it speaks.
const PREVIEW_GATEWAY_RELAY_LABEL: &str = "sh.temps.preview-gateway-relay";
const PREVIEW_GATEWAY_RELAY_VERSION: &str = "tcp-relay-v1";
/// Where the gateway image installs its binary.
const PREVIEW_GATEWAY_BINARY: &str = "/usr/local/bin/temps-preview-gateway";
/// The ingress relay that predates the gateway's relay mode, kept only for
/// gateway images without it (see [`IngressRelay::LegacyNode`]).
const PREVIEW_GATEWAY_INGRESS_SCRIPT: &str = r#"
const net = require("net");
const upstreamHost = process.env.PREVIEW_GATEWAY_UPSTREAM;
if (!upstreamHost || !/^[A-Za-z0-9][A-Za-z0-9_.-]*$/.test(upstreamHost)) {
  throw new Error("PREVIEW_GATEWAY_UPSTREAM must be a Docker DNS name");
}
const server = net.createServer((client) => {
  const upstream = net.connect({ host: upstreamHost, port: 8080 });
  const close = () => { client.destroy(); upstream.destroy(); };
  client.on("error", close);
  upstream.on("error", close);
  client.pipe(upstream);
  upstream.pipe(client);
});
server.listen(8080, "0.0.0.0");
"#;

/// The container name this instance's gateway uses: the configured one, or
/// the default. Every code path that names the container goes through here,
/// so `inspect`, `reconcile`, `status` and `logs` can never disagree about
/// which container they are talking about.
pub fn container_name(settings: &PreviewGatewaySettings) -> String {
    let name = settings.container_name.trim();
    if name.is_empty() {
        PREVIEW_GATEWAY_CONTAINER.to_string()
    } else {
        name.to_string()
    }
}

/// Longest gateway container name accepted. The ingress relay reaches the
/// router by this name through Docker's DNS, where a label holds 63 bytes.
const MAX_CONTAINER_NAME_LEN: usize = 63;

/// A container name the settings UI submitted that the gateway cannot use.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("Invalid preview gateway container name {name:?}: {reason}")]
pub struct InvalidContainerName {
    pub name: String,
    pub reason: &'static str,
}

/// Check a submitted container name. Surrounding whitespace is ignored and
/// an empty name means the default one.
pub fn validated_container_name(submitted: &str) -> Result<String, InvalidContainerName> {
    let name = submitted.trim();
    if name.is_empty() {
        return Ok(PREVIEW_GATEWAY_CONTAINER.to_string());
    }
    let invalid = |reason| InvalidContainerName {
        name: name.to_string(),
        reason,
    };
    if name.len() > MAX_CONTAINER_NAME_LEN {
        return Err(invalid(
            "use at most 63 characters, so the ingress relay can resolve it through Docker's DNS",
        ));
    }
    let mut characters = name.chars();
    let starts_alphanumeric = characters
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric());
    let rest_allowed = characters
        .clone()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if !starts_alphanumeric || !rest_allowed || characters.next().is_none() {
        return Err(invalid(
            "Docker requires at least two characters, starting with a letter or digit, using only letters, digits, '_', '.' and '-'",
        ));
    }
    Ok(name.to_string())
}

/// Default host port the gateway publishes to. Bound on 127.0.0.1 only —
/// the host-side Pingora reaches it via this port after authenticating.
pub const DEFAULT_PREVIEW_GATEWAY_HOST_PORT: u16 = PreviewGatewaySettings::DEFAULT_HOST_PORT;

/// Internal port the gateway listens on inside its container.
const GATEWAY_CONTAINER_PORT: u16 = 8080;

const MAX_GATEWAY_DIAGNOSTIC_CHARS: usize = 4_000;

/// Redact credential-shaped values and bound Docker diagnostics before they
/// cross an HTTP or log boundary. The complete safe context/source chain is
/// retained so operational failures remain diagnosable.
pub(crate) fn sanitize_gateway_diagnostic(diagnostic: &str, sensitive_values: &[&str]) -> String {
    let mut sanitized = diagnostic.to_string();
    for value in sensitive_values {
        if !value.is_empty() {
            sanitized = sanitized.replace(value, "[redacted]");
        }
    }

    for (pattern, replacement) in [
        (
            r#"(?i)(bearer\s+)[A-Za-z0-9._~+/-]+={0,2}"#,
            "${1}[redacted]",
        ),
        (
            r#"(?i)((?:authorization|proxy-authorization|x-registry-auth)\s*[:=]\s*)[^\r\n,;]+"#,
            "${1}[redacted]",
        ),
        (r#"(://)[^\s/@]+@"#, "${1}[redacted]@"),
        (
            r#"\b[^\s/:@]+:[^\s/@]+@([A-Za-z0-9.-]+)"#,
            "[redacted]@${1}",
        ),
        (
            r#"(?i)([a-z][a-z0-9+.-]*://[^\s?]+)\?[^\s]+"#,
            "${1}?[redacted]",
        ),
        (
            r#"(?i)([\"']?\b[a-z0-9_-]*(?:password|passwd|token|secret|api[_-]?key|authorization)[a-z0-9_-]*[\"']?\s*[:=]\s*)(?:\"[^\"]*\"|'[^']*'|[^\s,;}\]]+)"#,
            "${1}[redacted]",
        ),
    ] {
        if let Ok(regex) = Regex::new(pattern) {
            sanitized = regex.replace_all(&sanitized, replacement).into_owned();
        }
    }

    let mut chars = sanitized.chars();
    let bounded: String = chars.by_ref().take(MAX_GATEWAY_DIAGNOSTIC_CHARS).collect();
    if chars.next().is_some() {
        format!("{bounded}\n… diagnostic truncated; inspect authenticated server logs for more")
    } else {
        bounded
    }
}

fn docker_operation_error(
    context: impl Into<String>,
    error: bollard::errors::Error,
) -> anyhow::Error {
    anyhow::Error::new(error).context(context.into())
}

/// `error` followed by every error that caused it, separated by `: ` — what
/// `{:#}` prints for an `anyhow::Error`. A [`PreviewGatewayError`] names the
/// failed operation and its container; the Docker error comes after it.
pub(crate) fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut rendered = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        rendered.push_str(": ");
        rendered.push_str(&next.to_string());
        cause = next.source();
    }
    rendered
}

#[derive(Debug, Clone)]
pub struct PreviewGatewaySpec {
    pub image: String,
    pub container_name: String,
    pub network: String,
    pub host_port: u16,
    /// Shared secret the gateway will require on every request via the
    /// `X-Temps-Preview-Token` header. When empty, the gateway is started
    /// in legacy open mode — callers SHOULD always pass a non-empty value.
    pub shared_secret: String,
}

impl Default for PreviewGatewaySpec {
    fn default() -> Self {
        Self {
            image: PREVIEW_GATEWAY_IMAGE.to_string(),
            container_name: PREVIEW_GATEWAY_CONTAINER.to_string(),
            network: PREVIEW_GATEWAY_NETWORK.to_string(),
            host_port: DEFAULT_PREVIEW_GATEWAY_HOST_PORT,
            shared_secret: String::new(),
        }
    }
}

impl PreviewGatewaySpec {
    /// Build a spec from persisted settings, falling back to compile-time
    /// constants for any field that hasn't been customised. Does NOT enforce
    /// `auto_upgrade` semantics — that's the caller's job.
    pub fn from_settings(settings: &PreviewGatewaySettings) -> Self {
        let image = resolved_gateway_image(&settings.image);
        Self {
            image,
            container_name: container_name(settings),
            network: PREVIEW_GATEWAY_NETWORK.to_string(),
            host_port: settings.effective_host_port(),
            shared_secret: own_shared_secret(settings).to_string(),
        }
    }
}

/// Read the persisted `preview_gateway` settings from the DB, for display.
/// Falls back to defaults if the row or field is missing or the read fails —
/// never errors. Anything that changes containers uses [`read_settings`]: the
/// defaults say the gateway is on, under the default name.
pub async fn load_settings(db: &DatabaseConnection) -> PreviewGatewaySettings {
    read_settings(db).await.unwrap_or_else(|error| {
        warn!(%error, "failed to load preview gateway settings");
        PreviewGatewaySettings::default()
    })
}

/// A write must know the previous port and container before modifying Docker.
pub(crate) async fn read_settings(db: &DatabaseConnection) -> Result<PreviewGatewaySettings> {
    let row = temps_entities::settings::Entity::find_by_id(1)
        .one(db)
        .await?;
    match row.and_then(|row| row.data.get("preview_gateway").cloned()) {
        Some(value) => Ok(serde_json::from_value(value)?),
        None => Ok(PreviewGatewaySettings::default()),
    }
}

fn should_reconcile(settings: &PreviewGatewaySettings) -> bool {
    settings.enabled
}

/// Serializes everything in this process that changes the gateway's settings
/// or containers: the startup reconciliation, and the settings UI's save,
/// restart and upgrade. Each one reads the settings while holding it, so none
/// can act on an `enabled` that has changed since — a gateway disabled while
/// another operation runs is removed once that operation finishes, and is not
/// recreated by it.
static OPERATIONS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The exclusive right to change the gateway's settings and containers, from
/// [`lock_operations`]. [`reconcile`], [`force_restart`] and [`disable`]
/// require it, so they cannot run beside another gateway operation.
pub struct OperationsLock {
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

/// Wait until no other gateway operation is running in this process, then
/// take the right to run one. Read the settings the operation acts on after
/// this returns, and hold the lock until the operation finishes.
pub async fn lock_operations() -> OperationsLock {
    OperationsLock {
        _guard: OPERATIONS.lock().await,
    }
}

/// Why the gateway could not be set up the last time this process tried,
/// and when the supervisor ([`spawn_reconcile`]) tries again. Shown on the
/// gateway's status, so a missing gateway says why instead of only
/// "missing".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileFailure {
    /// The failed step and Docker's answer, with credentials redacted.
    pub error: String,
    pub failed_at: chrono::DateTime<chrono::Utc>,
    /// `None` until the supervisor schedules the retry; a failure of a
    /// restart or save from the settings UI is retried by the supervisor's
    /// next health check.
    pub next_attempt_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The last reconciliation outcome of this process: `Some` from a failure
/// until the next success, or until the gateway is switched off.
#[derive(Debug, Default)]
struct FailureRecord(std::sync::Mutex<Option<ReconcileFailure>>);

impl FailureRecord {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(None))
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<ReconcileFailure>> {
        // Holds plain data, so a panic elsewhere cannot leave it half-written.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn failed(&self, error: String, at: chrono::DateTime<chrono::Utc>) {
        *self.slot() = Some(ReconcileFailure {
            error,
            failed_at: at,
            next_attempt_at: None,
        });
    }

    fn retry_at(&self, at: chrono::DateTime<chrono::Utc>) {
        if let Some(failure) = self.slot().as_mut() {
            failure.next_attempt_at = Some(at);
        }
    }

    fn clear(&self) {
        *self.slot() = None;
    }

    fn get(&self) -> Option<ReconcileFailure> {
        self.slot().clone()
    }
}

static LAST_FAILURE: FailureRecord = FailureRecord::new();

/// Why the gateway is not set up, if the last attempt in this process failed.
pub fn last_reconcile_failure() -> Option<ReconcileFailure> {
    LAST_FAILURE.get()
}

/// Record `result` of setting the gateway up from `spec`, so its status can
/// say why it is missing. The error is redacted the way every other gateway
/// diagnostic is before it leaves the server.
fn record_outcome<T>(result: &Result<T>, spec: &PreviewGatewaySpec) {
    record_outcome_in(&LAST_FAILURE, result, spec);
}

fn record_outcome_in<T>(record: &FailureRecord, result: &Result<T>, spec: &PreviewGatewaySpec) {
    match result {
        Ok(_) => record.clear(),
        Err(error) => record.failed(
            sanitize_gateway_diagnostic(&format!("{error:#}"), &[&spec.shared_secret]),
            chrono::Utc::now(),
        ),
    }
}

/// How often the supervisor checks that the gateway it set up still runs.
/// One `docker inspect` of each half: cheap enough for a small host.
const GATEWAY_HEALTH_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The supervisor's wait after `failures` failed attempts in a row: 5 s,
/// doubling, at most 5 minutes. A registry hiccup or a slow image pull
/// recovers within seconds; a lasting fault costs one attempt per 5 minutes.
fn retry_delay(failures: u32) -> std::time::Duration {
    const FIRST: u64 = 5;
    const MAX: u64 = 300;
    let doublings = failures.saturating_sub(1).min(16);
    std::time::Duration::from_secs(FIRST.saturating_mul(1 << doublings).min(MAX))
}

/// How often a failure that keeps repeating is logged at WARN again.
const REPEATED_FAILURE_WARN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

/// Decides which failed supervisor passes are logged at WARN. A lasting fault
/// (an image that cannot be pulled, Docker down) is retried every few
/// minutes for as long as it lasts; warning on every attempt would fill an
/// idle host's logs with the same line. The first failure, a failure for a
/// different reason, and a reminder once per
/// [`REPEATED_FAILURE_WARN_INTERVAL`] warn; the attempts in between log at
/// DEBUG. The settings page shows the latest failure either way.
#[derive(Debug, Default)]
struct FailureWarnings {
    last: Option<(String, std::time::Instant)>,
}

impl FailureWarnings {
    /// Whether the failure `reason`, seen at `now`, should be logged at WARN.
    fn should_warn(&mut self, reason: &str, now: std::time::Instant) -> bool {
        let warn = match &self.last {
            Some((last, warned_at)) => {
                last != reason
                    || now.saturating_duration_since(*warned_at) >= REPEATED_FAILURE_WARN_INTERVAL
            }
            None => true,
        };
        if warn {
            self.last = Some((reason.to_string(), now));
        }
        warn
    }

    /// The gateway recovered: its next failure is news again.
    fn reset(&mut self) {
        self.last = None;
    }
}

/// Whether Docker reports a gateway container (or its ingress relay) that
/// serves, or will again on its own: running, or being restarted by its
/// restart policy. A missing, exited or created-but-never-started one does
/// not, and needs a reconciliation.
fn container_serves(state: Option<&bollard::models::ContainerState>) -> bool {
    state.is_some_and(|state| state.running == Some(true) || state.restarting == Some(true))
}

/// Stop serving workspace previews: remove the gateway and its ingress
/// companion, the containers preview traffic reaches. Nothing else changes —
/// the image, the networks and the shared secret stay — so [`reconcile`]
/// recreates the gateway when it is enabled again. Idempotent.
///
/// A gateway another Temps instance on the same Docker daemon created under
/// this name is left in place (see [`created_by_another_instance`]).
pub async fn disable(
    _held: &OperationsLock,
    docker: &Docker,
    settings: &PreviewGatewaySettings,
) -> Result<(), PreviewGatewayError> {
    remove_own_gateway(docker, settings, "it is disabled in settings").await?;
    // Switched off on purpose: there is nothing left to explain or retry.
    LAST_FAILURE.clear();
    Ok(())
}

/// Remove the gateway this instance ran under the container name in
/// `previous`, before the gateway is renamed: that pair still publishes the
/// host port the renamed gateway needs. Idempotent, and like [`disable`] it
/// leaves in place a gateway another Temps instance created under that name.
pub async fn remove_renamed(
    _held: &OperationsLock,
    docker: &Docker,
    previous: &PreviewGatewaySettings,
) -> Result<(), PreviewGatewayError> {
    remove_own_gateway(docker, previous, "its container is being renamed").await
}

async fn remove_own_gateway(
    docker: &Docker,
    settings: &PreviewGatewaySettings,
    reason: &str,
) -> Result<(), PreviewGatewayError> {
    let name = container_name(settings);
    let existing = inspect(docker, &name).await?;
    if existing.is_some_and(|existing| {
        created_by_another_instance(
            existing.shared_secret_env.as_deref(),
            own_shared_secret(settings),
        )
    }) {
        info!(
            container = %name,
            "leaving preview gateway in place although {reason}: another Temps instance created it"
        );
        return Ok(());
    }
    info!(container = %name, "removing the preview gateway: {reason}");
    remove_gateway_pair(docker, &name).await
}

/// Whether a gateway container was created by another Temps instance sharing
/// the Docker daemon: it carries a shared secret, and not this instance's.
/// When either secret is missing the container counts as this instance's,
/// since the configured name is.
fn created_by_another_instance(container_secret: Option<&str>, own_secret: &str) -> bool {
    match container_secret {
        Some(secret) if !secret.is_empty() && !own_secret.is_empty() => secret != own_secret,
        Some(_) | None => false,
    }
}

/// How the gateway container named by a just-restored control plane relates
/// to it, so `temps backup restore` can say whether previews will work once
/// the restored server starts. Reading it changes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoredGatewayState {
    /// The restored settings turn the gateway off.
    Disabled,
    /// No container has the configured name: the restored server creates
    /// one when it starts.
    Absent { container_name: String },
    /// The container carries the restored shared secret, or there is no
    /// secret to compare: the restored server adopts it.
    Matches { container_name: String },
    /// The container carries a different shared secret. The restored server
    /// treats it as another instance's, leaves it running and serves no
    /// previews until an operator replaces it or picks another name.
    OtherSecret { container_name: String },
}

/// Classify the container named by `settings`. `existing` is `None` when no
/// such container exists, and otherwise holds the secret it carries.
pub fn classify_restored_gateway(
    settings: &PreviewGatewaySettings,
    existing: Option<Option<&str>>,
) -> RestoredGatewayState {
    if !settings.enabled {
        return RestoredGatewayState::Disabled;
    }
    let container_name = container_name(settings);
    match existing {
        None => RestoredGatewayState::Absent { container_name },
        Some(secret) if created_by_another_instance(secret, &settings.shared_secret) => {
            RestoredGatewayState::OtherSecret { container_name }
        }
        Some(_) => RestoredGatewayState::Matches { container_name },
    }
}

/// Read the restored settings from `db` and inspect the container they name.
pub async fn restored_gateway_state(
    db: &DatabaseConnection,
    docker: &Docker,
) -> Result<RestoredGatewayState, PreviewGatewayError> {
    let row = temps_entities::settings::Entity::find_by_id(1)
        .one(db)
        .await
        .map_err(|source| PreviewGatewayError::ReadSettings { source })?;
    let settings = match row.and_then(|row| row.data.get("preview_gateway").cloned()) {
        Some(value) => serde_json::from_value::<PreviewGatewaySettings>(value)
            .map_err(|source| PreviewGatewayError::InvalidSettings { source })?,
        None => PreviewGatewaySettings::default(),
    };
    if !settings.enabled {
        return Ok(RestoredGatewayState::Disabled);
    }
    let existing = inspect(docker, &container_name(&settings)).await?;
    Ok(classify_restored_gateway(
        &settings,
        existing
            .as_ref()
            .map(|container| container.shared_secret_env.as_deref()),
    ))
}

/// Reconcile the gateway to match `spec`. Idempotent. The outcome is what
/// the gateway's status reports (see [`last_reconcile_failure`]).
pub async fn reconcile(
    held: &OperationsLock,
    docker: Arc<Docker>,
    db: &DatabaseConnection,
    spec: PreviewGatewaySpec,
) -> Result<()> {
    if let Some(image_id) = stage_reconcile(held, docker.clone(), db, spec).await? {
        remove_superseded_gateway_image(&docker, &image_id).await;
    }
    Ok(())
}

/// Keep the replaced image available until the caller commits the new settings.
/// A failed save can then restore the gateway using its original image ID.
pub(crate) async fn stage_reconcile(
    held: &OperationsLock,
    docker: Arc<Docker>,
    db: &DatabaseConnection,
    spec: PreviewGatewaySpec,
) -> Result<Option<String>> {
    let result = reconcile_unrecorded(held, docker, db, &spec).await;
    record_outcome(&result, &spec);
    result
}

async fn reconcile_unrecorded(
    _held: &OperationsLock,
    docker: Arc<Docker>,
    db: &DatabaseConnection,
    spec: &PreviewGatewaySpec,
) -> Result<Option<String>> {
    info!(
        image = %spec.image,
        container = %spec.container_name,
        network = %spec.network,
        host_port = spec.host_port,
        "reconciling preview gateway"
    );
    refuse_another_instances_gateway(&docker, spec).await?;
    disable_unsafe_existing_gateway(&docker, &spec.container_name).await?;
    let legacy_owned_networks = owned_legacy_sandbox_networks(db).await?;
    ensure_network(&docker, &spec.network).await?;
    ensure_ingress_network(&docker).await?;
    let desired_image_id = match ensure_image(&docker, &spec.image).await {
        Ok(image_id) => image_id,
        Err(error) => {
            // An older router forwards the node-wide authentication token into a
            // tenant sandbox. Leaving that container reachable after rejecting
            // its image would not be a real fail-closed policy, so remove both
            // halves before surfacing the incompatibility.
            remove_gateway_pair(&docker, &spec.container_name)
                .await
                .map_err(|e| {
                    anyhow!(
                        "failed to disable unverified preview gateway {}: {}",
                        spec.container_name,
                        error_chain(&e)
                    )
                })?;
            return Err(error.context("preview gateway disabled because its image is unverified"));
        }
    };
    let relay = ensure_ingress_relay(&docker, &desired_image_id).await?;

    let replaced_image = match inspect(&docker, &spec.container_name).await? {
        Some(existing)
            if container_matches(&existing, spec, &desired_image_id)
                && existing.running
                && ingress_matches(&docker, spec, &relay).await? =>
        {
            debug!("preview gateway already running with desired spec");
            None
        }
        Some(existing) => {
            info!(
                running = existing.running,
                image_match = existing.image == spec.image,
                "preview gateway drift detected — recreating"
            );
            remove_gateway_pair(&docker, &spec.container_name).await?;
            create_and_start(&docker, spec, &relay, &legacy_owned_networks).await?;
            superseded_gateway_image(&existing.image, &existing.image_id, &desired_image_id)
                .map(str::to_owned)
        }
        None => {
            info!("preview gateway not present — creating");
            remove_if_present(&docker, &ingress_container_name(&spec.container_name)).await?;
            create_and_start(&docker, spec, &relay, &legacy_owned_networks).await?;
            None
        }
    };

    connect_sandbox_networks(&docker, &spec.container_name, &legacy_owned_networks).await?;

    info!(
        "preview gateway ready on 127.0.0.1:{} → {}:{}",
        spec.host_port, spec.container_name, GATEWAY_CONTAINER_PORT
    );
    Ok(replaced_image)
}

/// Capture the running image before moving its port. A port change should work
/// with an unavailable registry and preserve a manually managed image.
pub(crate) async fn running_spec(
    docker: &Docker,
    settings: &PreviewGatewaySettings,
) -> PreviewGatewaySpec {
    let mut spec = PreviewGatewaySpec::from_settings(settings);
    if let Ok(Some(existing)) = inspect(docker, &spec.container_name).await {
        if let Ok(image_id) = verified_gateway_image_id(docker, &existing.image_id).await {
            spec.image = image_id;
        }
    }
    spec
}

/// Undo the Docker side of a rejected settings change while the operation lock
/// is still held. The proxy continues to use the previously committed port.
pub async fn restore_after_failed_save(
    held: &OperationsLock,
    docker: Arc<Docker>,
    db: &DatabaseConnection,
    previous: &PreviewGatewaySettings,
    requested: &PreviewGatewaySettings,
    previous_spec: PreviewGatewaySpec,
) -> Result<()> {
    if !previous.enabled || container_name(previous) != container_name(requested) {
        remove_own_gateway(&docker, requested, "its settings change failed").await?;
    }
    if previous.enabled {
        reconcile(held, docker, db, previous_spec).await?;
    }
    Ok(())
}

/// Stop an unattended reconciliation before it touches a gateway another
/// Temps instance created under this name: every removal below would take that
/// instance's previews down, and it would then take the name back the same
/// way. The error reaches the gateway's status through [`record_outcome`].
///
/// A container that cannot be inspected carries no evidence of who owns it, so
/// it is left to [`disable_unsafe_existing_gateway`].
async fn refuse_another_instances_gateway(
    docker: &Docker,
    spec: &PreviewGatewaySpec,
) -> Result<(), PreviewGatewayError> {
    let Ok(Some(existing)) = inspect(docker, &spec.container_name).await else {
        return Ok(());
    };
    if created_by_another_instance(existing.shared_secret_env.as_deref(), &spec.shared_secret) {
        return Err(PreviewGatewayError::OwnedByAnotherInstance {
            container: spec.container_name.clone(),
        });
    }
    Ok(())
}

async fn connect_sandbox_networks(
    docker: &Docker,
    container_name: &str,
    legacy_owned_networks: &HashSet<String>,
) -> Result<()> {
    let networks = docker
        .list_networks(None::<ListNetworksOptions>)
        .await
        .map_err(|e| {
            docker_operation_error(
                format!("failed to discover isolated sandbox networks for {container_name}"),
                e,
            )
        })?;
    for network in networks {
        let Some(network_name) = managed_sandbox_network_name(
            &network,
            container_name,
            legacy_owned_networks.contains(network.name.as_deref().unwrap_or_default()),
        ) else {
            continue;
        };
        let request = bollard::models::NetworkConnectRequest {
            container: container_name.to_string(),
            endpoint_config: None,
        };
        if let Err(error) = docker.connect_network(network_name, request).await {
            let message = error.to_string();
            if !message.contains("already exists") && !message.contains("already connected") {
                return Err(anyhow!(
                    "failed to attach preview gateway to isolated sandbox network {network_name}: {message}"
                ));
            }
        }
    }
    Ok(())
}

fn managed_sandbox_network_name<'a>(
    network: &'a bollard::models::Network,
    gateway_container_name: &str,
    legacy_owned_by_instance: bool,
) -> Option<&'a str> {
    let network_name = network.name.as_deref()?;
    let owner = network
        .labels
        .as_ref()
        .and_then(|labels| labels.get(SANDBOX_NETWORK_OWNER_LABEL))?;
    let labels = network.labels.as_ref()?;
    let gateway_matches = labels
        .get(crate::sandbox::docker::SANDBOX_PREVIEW_GATEWAY_LABEL)
        .map_or(
            // The historical singleton owned every legacy network. A custom
            // gateway may adopt one only when this instance's sandbox table
            // identifies the exact network owner; Docker attachment is not
            // ownership evidence because older releases attached all managed
            // gateways to all sandbox networks on a shared daemon.
            gateway_container_name == PREVIEW_GATEWAY_CONTAINER || legacy_owned_by_instance,
            |value| value == gateway_container_name,
        );
    (!owner.is_empty()
        && network_name == crate::sandbox::docker::sandbox_network_name(owner)
        && gateway_matches)
        .then_some(network_name)
}

async fn owned_legacy_sandbox_networks(
    db: &DatabaseConnection,
) -> std::result::Result<HashSet<String>, PreviewGatewayOwnershipError> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let rows = temps_entities::sandboxes::Entity::find()
        .filter(temps_entities::sandboxes::Column::Status.ne("destroyed"))
        .all(db)
        .await
        .map_err(|source| PreviewGatewayOwnershipError::LoadSandboxes { source })?;

    Ok(rows
        .into_iter()
        .map(|sandbox| crate::sandbox::docker::sandbox_network_name(&sandbox.name))
        .collect())
}

/// How many of this instance's sandboxes on this host still exist. Each
/// one's network is labelled with the gateway's current name (see
/// [`GatewayName`]). Sandboxes on worker nodes are left out: their networks
/// belong to the node's own Docker daemon, which this gateway never joins.
pub(crate) async fn count_live_sandboxes(
    db: &DatabaseConnection,
) -> std::result::Result<u64, PreviewGatewayOwnershipError> {
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};

    temps_entities::sandboxes::Entity::find()
        .filter(temps_entities::sandboxes::Column::Status.ne("destroyed"))
        .filter(temps_entities::sandboxes::Column::NodeId.is_null())
        .count(db)
        .await
        .map_err(|source| PreviewGatewayOwnershipError::CountSandboxes { source })
}

/// Of the sandbox networks the provider set up in this process (see
/// [`GatewayName::networks_set_up`]), those Docker still has.
pub(crate) async fn sandbox_networks_still_present(
    docker: &Docker,
    set_up: Vec<String>,
) -> std::result::Result<Vec<String>, PreviewGatewayOwnershipError> {
    if set_up.is_empty() {
        return Ok(set_up);
    }
    let networks = docker
        .list_networks(None::<ListNetworksOptions>)
        .await
        .map_err(|source| PreviewGatewayOwnershipError::ListSandboxNetworks { source })?;
    Ok(still_present(set_up, &networks))
}

fn still_present(set_up: Vec<String>, networks: &[bollard::models::Network]) -> Vec<String> {
    let present: HashSet<&str> = networks
        .iter()
        .filter_map(|network| network.name.as_deref())
        .collect();
    set_up
        .into_iter()
        .filter(|name| present.contains(name.as_str()))
        .collect()
}

async fn ensure_network(docker: &Docker, name: &str) -> Result<()> {
    let (network, created) = match docker
        .inspect_network(
            name,
            None::<bollard::query_parameters::InspectNetworkOptions>,
        )
        .await
    {
        Ok(network) => (network, false),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => {
            info!(network = %name, "creating internal preview gateway control network");
            create_host_isolated_network(docker, preview_gateway_network_request(name))
                .await
                .map_err(|error| {
                    docker_operation_error(
                        format!("failed to create preview gateway control network {name}"),
                        error,
                    )
                })?;
            let network = docker
                .inspect_network(
                    name,
                    None::<bollard::query_parameters::InspectNetworkOptions>,
                )
                .await
                .map_err(|error| {
                    docker_operation_error(
                        format!("failed to verify preview gateway control network {name}"),
                        error,
                    )
                })?;
            (network, true)
        }
        Err(error) => {
            return Err(docker_operation_error(
                format!("failed to inspect preview gateway control network {name}"),
                error,
            ));
        }
    };
    if !preview_gateway_network_matches_policy(&network) {
        let state = if created { "newly created" } else { "existing" };
        let cause = missing_host_isolation_reason(network.options.as_ref())
            .map(|cause| format!(": {cause}"))
            .unwrap_or_default();
        return Err(anyhow!(
            "{state} preview network {name} does not match the managed internal control policy{cause}"
        ));
    }
    Ok(())
}

fn preview_gateway_network_request(name: &str) -> NetworkCreateRequest {
    with_host_isolation(NetworkCreateRequest {
        name: name.to_string(),
        driver: Some("bridge".to_string()),
        internal: Some(true),
        enable_ipv6: Some(false),
        labels: Some(HashMap::from([(
            PREVIEW_GATEWAY_NETWORK_LABEL.to_string(),
            PREVIEW_GATEWAY_NETWORK_POLICY_VERSION.to_string(),
        )])),
        // The relay and router must be able to communicate on this private
        // network, so ICC remains enabled. Host isolation removes the bridge
        // address as well as external routing; disabled masquerading remains
        // an explicit defense-in-depth policy.
        options: Some(HashMap::from([(
            BRIDGE_ENABLE_MASQUERADE_OPTION.to_string(),
            "false".to_string(),
        )])),
        ..Default::default()
    })
}

fn preview_gateway_network_matches_policy(network: &bollard::models::NetworkInspect) -> bool {
    let options = network.options.as_ref();
    network.driver.as_deref() == Some("bridge")
        && network.internal == Some(true)
        && network.enable_ipv6 == Some(false)
        && network
            .labels
            .as_ref()
            .and_then(|labels| labels.get(PREVIEW_GATEWAY_NETWORK_LABEL))
            .is_some_and(|value| value == PREVIEW_GATEWAY_NETWORK_POLICY_VERSION)
        && options
            .and_then(|options| options.get(BRIDGE_ENABLE_MASQUERADE_OPTION))
            .is_some_and(|value| value == "false")
        && has_host_isolation(options)
}

async fn ensure_ingress_network(docker: &Docker) -> Result<()> {
    ensure_ingress_network_named(docker, PREVIEW_GATEWAY_INGRESS_NETWORK).await
}

async fn ensure_ingress_network_named(docker: &Docker, network_name: &str) -> Result<()> {
    let networks = docker
        .list_networks(None::<ListNetworksOptions>)
        .await
        .map_err(|e| {
            docker_operation_error(
                format!("failed to list Docker networks for preview ingress {network_name}"),
                e,
            )
        })?;
    if let Some(network) = networks
        .iter()
        .find(|network| network.name.as_deref() == Some(network_name))
    {
        let policy_matches = network
            .labels
            .as_ref()
            .and_then(|labels| labels.get(PREVIEW_GATEWAY_INGRESS_LABEL))
            .is_some_and(|value| value == PREVIEW_GATEWAY_NETWORK_POLICY_VERSION);
        let options = network.options.as_ref();
        if network.driver.as_deref() != Some("bridge")
            || network.internal != Some(false)
            || network.enable_ipv6 != Some(false)
            || !policy_matches
            || options
                .and_then(|value| value.get(BRIDGE_ENABLE_ICC_OPTION))
                .map(String::as_str)
                != Some("false")
            || options
                .and_then(|value| value.get(BRIDGE_ENABLE_MASQUERADE_OPTION))
                .map(String::as_str)
                != Some("false")
        {
            return Err(anyhow!(
                "existing preview ingress network {} does not match the managed bridge policy",
                network_name
            ));
        }
        return Ok(());
    }

    docker
        .create_network(preview_gateway_ingress_network_request_named(network_name))
        .await
        .map_err(|e| {
            docker_operation_error(
                format!("failed to create preview gateway ingress network {network_name}"),
                e,
            )
        })?;
    Ok(())
}

#[cfg(test)]
fn preview_gateway_ingress_network_request() -> NetworkCreateRequest {
    preview_gateway_ingress_network_request_named(PREVIEW_GATEWAY_INGRESS_NETWORK)
}

fn preview_gateway_ingress_network_request_named(network_name: &str) -> NetworkCreateRequest {
    NetworkCreateRequest {
        name: network_name.to_string(),
        driver: Some("bridge".to_string()),
        internal: Some(false),
        enable_ipv6: Some(false),
        labels: Some(HashMap::from([(
            PREVIEW_GATEWAY_INGRESS_LABEL.to_string(),
            PREVIEW_GATEWAY_NETWORK_POLICY_VERSION.to_string(),
        )])),
        options: Some(HashMap::from([
            (BRIDGE_ENABLE_ICC_OPTION.to_string(), "false".to_string()),
            (
                BRIDGE_ENABLE_MASQUERADE_OPTION.to_string(),
                "false".to_string(),
            ),
        ])),
        ..Default::default()
    }
}

async fn ensure_image(docker: &Docker, image: &str) -> Result<String> {
    // Locally-built dev tags and immutable local image IDs are inspected in
    // place. Docker's image-create endpoint cannot pull a bare `sha256:…` ID.
    if !should_pull_gateway_image(image) {
        debug!(image = %image, "using locally available gateway image");
    } else {
        pull_image(docker, image).await?;
    }
    verified_gateway_image_id(docker, image).await
}

fn should_pull_gateway_image(image: &str) -> bool {
    !image.ends_with(":dev") && !image.starts_with("sha256:")
}

/// Pull an arbitrary image without applying preview-gateway-specific policy.
/// Supporting images do not and should not carry the gateway protocol label.
async fn pull_image(docker: &Docker, image: &str) -> Result<()> {
    info!(image = %image, "pulling container image (if needed)");
    temps_docker_util::pull_image(docker, temps_docker_util::PullSpec::new(image))
        .await
        .map_err(|error| match error.into_docker_source() {
            Ok(source) => docker_operation_error(format!("failed to pull image {image}"), source),
            Err(other) => other.into(),
        })
}

async fn verified_gateway_image_id(docker: &Docker, image: &str) -> Result<String> {
    let inspected = docker.inspect_image(image).await.map_err(|error| {
        docker_operation_error(format!("failed to inspect gateway image {image}"), error)
    })?;
    if !has_required_gateway_protocol(
        inspected
            .config
            .as_ref()
            .and_then(|config| config.labels.as_ref()),
    ) {
        return Err(anyhow!(
            "preview gateway image {image} does not declare {PREVIEW_GATEWAY_SECURITY_PROTOCOL_LABEL}={PREVIEW_GATEWAY_SECURITY_PROTOCOL_VERSION}; refusing to expose the proxy authentication token to an unverified router"
        ));
    }
    inspected
        .id
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("preview gateway image {image} has no content-addressable image ID"))
}

fn has_required_gateway_protocol(labels: Option<&HashMap<String, String>>) -> bool {
    labels
        .and_then(|labels| labels.get(PREVIEW_GATEWAY_SECURITY_PROTOCOL_LABEL))
        .is_some_and(|value| value == PREVIEW_GATEWAY_SECURITY_PROTOCOL_VERSION)
}

fn should_preserve_existing_image(auto_upgrade: bool, protocol_verified: bool) -> bool {
    !auto_upgrade && protocol_verified
}

/// What runs the host-published ingress relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IngressRelay {
    /// The gateway binary's own `relay` mode, on the very image (by ID) the
    /// router runs: nothing else is pulled, and a gateway update replaces both
    /// halves together.
    GatewayImage { image_id: String },
    /// A gateway image that predates the relay mode (an operator pin, or a
    /// running image kept because automatic upgrades are off): the former
    /// Node.js relay, on the node sandbox image.
    LegacyNode { image: String },
}

/// The relay a gateway image with these labels supports, if it has one.
fn gateway_image_relay(
    labels: Option<&HashMap<String, String>>,
    gateway_image_id: &str,
) -> Option<IngressRelay> {
    labels
        .and_then(|labels| labels.get(PREVIEW_GATEWAY_RELAY_LABEL))
        .filter(|version| version.as_str() == PREVIEW_GATEWAY_RELAY_VERSION)
        .map(|_| IngressRelay::GatewayImage {
            image_id: gateway_image_id.to_string(),
        })
}

/// Pick the ingress relay for the verified gateway image `gateway_image_id`,
/// and make sure its image is present. Only a gateway image without the relay
/// mode makes the host pull the node sandbox image, and that is logged.
async fn ensure_ingress_relay(docker: &Docker, gateway_image_id: &str) -> Result<IngressRelay> {
    let inspected = docker
        .inspect_image(gateway_image_id)
        .await
        .map_err(|error| {
            docker_operation_error(
                format!("failed to inspect gateway image {gateway_image_id}"),
                error,
            )
        })?;
    let labels = inspected
        .config
        .as_ref()
        .and_then(|config| config.labels.as_ref());
    if let Some(relay) = gateway_image_relay(labels, gateway_image_id) {
        return Ok(relay);
    }
    let image = crate::sandbox::docker::image_name_for_runtime("node");
    warn!(
        gateway_image_id = %gateway_image_id,
        relay_image = %image,
        "preview gateway image {gateway_image_id} has no built-in ingress relay \
         ({PREVIEW_GATEWAY_RELAY_LABEL}={PREVIEW_GATEWAY_RELAY_VERSION}), so the relay runs on the \
         node sandbox image {image}, which is pulled if missing. To stop needing it, run the \
         gateway image an official release pins: leave the image setting empty and turn \
         automatic upgrades on"
    );
    ensure_image_present(docker, &image).await?;
    Ok(IngressRelay::LegacyNode { image })
}

/// Ensure a supporting image exists without refreshing a tag that is already
/// usable locally. A registry outage must not break previews on an otherwise
/// self-contained host that already has that image.
async fn ensure_image_present(docker: &Docker, image: &str) -> Result<()> {
    match docker.inspect_image(image).await {
        Ok(_) => {
            debug!(image = %image, "supporting preview image already exists");
            Ok(())
        }
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => pull_image(docker, image).await,
        Err(error) => Err(docker_operation_error(
            format!("failed to inspect supporting preview image {image}"),
            error,
        )),
    }
}

/// The image a gateway update replaced, when it may be removed: only a
/// different image than the one now running, and only one from Temps'
/// own gateway repository (never a locally built `:dev` tag, a bare image ID
/// the operator configured, or anything else they pointed the gateway at).
fn superseded_gateway_image<'a>(
    previous_image: &str,
    previous_image_id: &'a str,
    desired_image_id: &str,
) -> Option<&'a str> {
    if previous_image_id.is_empty() || previous_image_id == desired_image_id {
        return None;
    }
    // A tag the gateway never pulls (a local `:dev` build, a bare ID) could
    // not be restored by switching back, whatever repository it names.
    if !should_pull_gateway_image(previous_image) {
        return None;
    }
    let ours = temps_docker_housekeeping::services::image_repository(previous_image).is_some_and(
        |repository| {
            repository == temps_docker_housekeeping::services::TEMPS_PREVIEW_GATEWAY_REPOSITORY
        },
    );
    ours.then_some(previous_image_id)
}

/// Whether the image's *current* references let it go: it must be pullable
/// again (a registry digest) and carry no tag the gateway never pulls. The
/// container recorded only the reference it was created from; since then a
/// `:dev` tag may have been put on the same image, and a removal by ID drops
/// every reference in the repository, that tag included.
fn replaced_gateway_image_is_disposable(repo_tags: &[String], repo_digests: &[String]) -> bool {
    !repo_digests.is_empty() && repo_tags.iter().all(|tag| should_pull_gateway_image(tag))
}

/// Remove the gateway image an update just replaced, so every Temps update
/// stops leaving the previous (digest-pinned, so never "dangling") version
/// on disk. Removal is by image ID and never forced: Docker refuses while
/// any container, running or stopped, still uses it, and that refusal is
/// expected rather than an error. Failures never fail the reconcile; the
/// nightly cleanup retries superseded infrastructure images.
pub(crate) async fn remove_superseded_gateway_image(docker: &Docker, image_id: &str) {
    use temps_docker_housekeeping::services::{ImageDeleteStatus, ImageRemovalOutcome};

    match docker.inspect_image(image_id).await {
        Ok(inspected) => {
            let tags = inspected.repo_tags.unwrap_or_default();
            let digests = inspected.repo_digests.unwrap_or_default();
            if !replaced_gateway_image_is_disposable(&tags, &digests) {
                debug!(
                    image_id = %image_id,
                    tags = ?tags,
                    "kept the replaced preview gateway image: it cannot be pulled again"
                );
                return;
            }
        }
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => {
            debug!(image_id = %image_id, "replaced preview gateway image already removed");
            return;
        }
        Err(error) => {
            // Without its current tags, removing it could drop one nothing
            // can bring back; the nightly cleanup decides with a full listing.
            warn!(
                image_id = %image_id,
                error = %error,
                "could not inspect the replaced preview gateway image; leaving it in place"
            );
            return;
        }
    }
    let result = docker
        .remove_image(
            image_id,
            Some(bollard::query_parameters::RemoveImageOptions {
                force: false,
                ..Default::default()
            }),
            None,
        )
        .await;
    match ImageRemovalOutcome::from_docker(image_id, result).status {
        ImageDeleteStatus::Deleted | ImageDeleteStatus::Untagged => info!(
            image_id = %image_id,
            "removed the preview gateway image this update replaced"
        ),
        ImageDeleteStatus::Retained { reason } => debug!(
            image_id = %image_id,
            reason = %reason,
            "kept the replaced preview gateway image: still in use"
        ),
        ImageDeleteStatus::NotFound => debug!(
            image_id = %image_id,
            "replaced preview gateway image already removed"
        ),
        ImageDeleteStatus::Failed { reason } => warn!(
            image_id = %image_id,
            error = %reason,
            "could not remove the replaced preview gateway image; the nightly cleanup will retry"
        ),
    }
}

#[derive(Debug)]
struct ExistingContainer {
    image: String,
    image_id: String,
    running: bool,
    directly_published: bool,
    network_attached: bool,
    shared_secret_env: Option<String>,
}

async fn inspect(
    docker: &Docker,
    name: &str,
) -> Result<Option<ExistingContainer>, PreviewGatewayError> {
    // list_containers with `all=true` and a name filter — we need stopped
    // containers too so we can recreate them with the right config.
    let mut filters: HashMap<String, Vec<String>> = HashMap::new();
    filters.insert("name".to_string(), vec![format!("^/{}$", name)]);
    let listed = docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        }))
        .await
        .map_err(|source| PreviewGatewayError::ListContainers {
            container: name.to_string(),
            source,
        })?;
    if listed.is_empty() {
        return Ok(None);
    }

    let inspected = docker
        .inspect_container(name, None::<InspectContainerOptions>)
        .await
        .map_err(|source| PreviewGatewayError::InspectContainer {
            container: name.to_string(),
            source,
        })?;

    let image = inspected
        .config
        .as_ref()
        .and_then(|c| c.image.clone())
        .unwrap_or_default();
    let image_id = inspected.image.clone().unwrap_or_default();
    let running = inspected
        .state
        .as_ref()
        .and_then(|s| s.running)
        .unwrap_or(false);
    let directly_published = inspected
        .host_config
        .as_ref()
        .and_then(|config| config.port_bindings.as_ref())
        .is_some_and(|bindings| {
            bindings.values().any(|bindings| {
                bindings
                    .as_ref()
                    .is_some_and(|bindings| !bindings.is_empty())
            })
        });

    let network_attached = inspected
        .network_settings
        .as_ref()
        .and_then(|ns| ns.networks.as_ref())
        .map(|nets| nets.contains_key(PREVIEW_GATEWAY_NETWORK))
        .unwrap_or(false);

    let shared_secret_env = inspected
        .config
        .as_ref()
        .and_then(|c| c.env.as_ref())
        .and_then(|env| {
            env.iter().find_map(|v| {
                v.strip_prefix("PREVIEW_GATEWAY_SHARED_SECRET=")
                    .filter(|val| !val.is_empty())
                    .map(|val| val.to_string())
            })
        });

    Ok(Some(ExistingContainer {
        image,
        image_id,
        running,
        directly_published,
        network_attached,
        shared_secret_env,
    }))
}

/// Remove any pre-split or unverified router before performing other
/// reconciliation work. This must run before network creation or image pulls:
/// otherwise a failure in those steps can leave a legacy token-forwarding
/// router reachable through its old host port.
async fn disable_unsafe_existing_gateway(
    docker: &Docker,
    name: &str,
) -> Result<(), PreviewGatewayError> {
    let existing = match inspect(docker, name).await {
        Ok(existing) => existing,
        Err(inspection) => {
            let inspection = Box::new(inspection);
            return Err(match remove_gateway_pair(docker, name).await {
                Ok(()) => PreviewGatewayError::RemovedUninspectable {
                    container: name.to_string(),
                    inspection,
                },
                Err(removal) => PreviewGatewayError::UninspectableNotRemoved {
                    container: name.to_string(),
                    inspection,
                    removal: Box::new(removal),
                },
            });
        }
    };
    let Some(existing) = existing else {
        return Ok(());
    };

    let protocol_verified = !existing.image_id.is_empty()
        && verified_gateway_image_id(docker, &existing.image_id)
            .await
            .is_ok();
    if existing.directly_published || !protocol_verified {
        warn!(
            image = %existing.image,
            image_id = %existing.image_id,
            directly_published = existing.directly_published,
            protocol_verified,
            "disabling legacy or unverified preview gateway before reconciliation"
        );
        remove_gateway_pair(docker, name).await?;
    }
    Ok(())
}

fn container_matches(
    existing: &ExistingContainer,
    spec: &PreviewGatewaySpec,
    desired_image_id: &str,
) -> bool {
    if !running_image_matches(&existing.image_id, desired_image_id) {
        return false;
    }
    if !existing.network_attached {
        return false;
    }
    // The running container's actual secret must equal the one this instance
    // is about to inject, not merely be present. Presence-only matching can
    // never detect drift: a container created (or last reconciled) by a
    // different Temps instance/database keeps whatever secret it was born
    // with forever, so this instance's proxy injects its own DB secret, the
    // gateway compares against a different one, and every preview request
    // gets rejected with "missing or invalid X-Temps-Preview-Token" even
    // though a secret genuinely is configured — just the wrong one.
    if !spec.shared_secret.is_empty()
        && existing.shared_secret_env.as_deref() != Some(spec.shared_secret.as_str())
    {
        return false;
    }
    true
}

fn running_image_matches(running_image_id: &str, desired_image_id: &str) -> bool {
    !running_image_id.is_empty()
        && !desired_image_id.is_empty()
        && running_image_id == desired_image_id
}

fn ingress_container_name(router_name: &str) -> String {
    format!("{router_name}-ingress")
}

async fn ingress_matches(
    docker: &Docker,
    spec: &PreviewGatewaySpec,
    relay: &IngressRelay,
) -> Result<bool> {
    let name = ingress_container_name(&spec.container_name);
    let inspected = match docker
        .inspect_container(&name, None::<InspectContainerOptions>)
        .await
    {
        Ok(inspected) => inspected,
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => return Ok(false),
        Err(error) => {
            return Err(docker_operation_error(
                "failed to inspect preview gateway ingress",
                error,
            ))
        }
    };
    let networks = inspected
        .network_settings
        .as_ref()
        .and_then(|settings| settings.networks.as_ref());
    let networks_match = networks.is_some_and(|networks| {
        networks.len() == 2
            && networks.contains_key(PREVIEW_GATEWAY_INGRESS_NETWORK)
            && networks.contains_key(&spec.network)
    });
    let binding_matches = ingress_binds_port(&inspected, spec.host_port);
    let expected = ingress_container_body(spec, relay, PREVIEW_GATEWAY_INGRESS_NETWORK);
    let config_matches = ingress_config_matches(inspected.config.as_ref(), &expected);
    let running = inspected
        .state
        .as_ref()
        .and_then(|state| state.running)
        .unwrap_or(false);

    Ok(config_matches && networks_match && binding_matches && running)
}

/// Whether a relay container's configuration is the one `expected` would
/// create: same image, entrypoint, command and user, and every environment
/// entry set (Docker adds the image's own to the ones given). A relay left on
/// another image, such as the Node.js relay on the sandbox image, does not
/// match, so reconciliation replaces it.
fn ingress_config_matches(
    config: Option<&bollard::models::ContainerConfig>,
    expected: &ContainerCreateBody,
) -> bool {
    let Some(config) = config else {
        return false;
    };
    let environment = config.env.as_deref().unwrap_or_default();
    config.image == expected.image
        && config.entrypoint == expected.entrypoint
        && config.cmd == expected.cmd
        && config.user == expected.user
        && expected
            .env
            .iter()
            .flatten()
            .all(|entry| environment.contains(entry))
}

fn ingress_binds_port(inspected: &bollard::models::ContainerInspectResponse, port: u16) -> bool {
    let expected_host_port = port.to_string();
    inspected
        .host_config
        .as_ref()
        .and_then(|config| config.port_bindings.as_ref())
        .and_then(|bindings| bindings.get(&format!("{GATEWAY_CONTAINER_PORT}/tcp")))
        .and_then(|bindings| bindings.as_ref())
        .and_then(|bindings| bindings.first())
        .is_some_and(|binding| {
            binding.host_ip.as_deref() == Some("127.0.0.1")
                && binding.host_port.as_deref() == Some(expected_host_port.as_str())
        })
}

async fn remove_if_present(docker: &Docker, name: &str) -> Result<(), PreviewGatewayError> {
    let result = docker
        .remove_container(
            name,
            Some(RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await;
    match result {
        Ok(())
        | Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        Err(source) => Err(PreviewGatewayError::RemoveContainer {
            container: name.to_string(),
            source,
        }),
    }
}

async fn remove_gateway_pair(
    docker: &Docker,
    router_name: &str,
) -> Result<(), PreviewGatewayError> {
    remove_if_present(docker, &ingress_container_name(router_name)).await?;
    remove_if_present(docker, router_name).await
}

async fn create_and_start(
    docker: &Docker,
    spec: &PreviewGatewaySpec,
    relay: &IngressRelay,
    legacy_owned_networks: &HashSet<String>,
) -> Result<()> {
    create_and_start_on_ingress(
        docker,
        spec,
        relay,
        legacy_owned_networks,
        PREVIEW_GATEWAY_INGRESS_NETWORK,
    )
    .await
}

async fn create_and_start_on_ingress(
    docker: &Docker,
    spec: &PreviewGatewaySpec,
    relay: &IngressRelay,
    legacy_owned_networks: &HashSet<String>,
    ingress_network: &str,
) -> Result<()> {
    let container_port_key = format!("{}/tcp", GATEWAY_CONTAINER_PORT);
    let exposed_ports: Vec<String> = vec![container_port_key.clone()];

    let host_config = HostConfig {
        network_mode: Some(spec.network.clone()),
        cap_drop: Some(vec!["ALL".to_string()]),
        security_opt: Some(vec!["no-new-privileges:true".to_string()]),
        readonly_rootfs: Some(true),
        memory: Some(128 * 1024 * 1024),
        memory_swap: Some(128 * 1024 * 1024),
        pids_limit: Some(64),
        nano_cpus: Some(500_000_000),
        init: Some(true),
        restart_policy: Some(RestartPolicy {
            name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
            maximum_retry_count: None,
        }),
        ..Default::default()
    };

    let body = ContainerCreateBody {
        image: Some(spec.image.clone()),
        exposed_ports: Some(exposed_ports),
        user: Some("65532:65532".to_string()),
        host_config: Some(host_config),
        labels: Some(HashMap::from([(
            PREVIEW_GATEWAY_LABEL.to_string(),
            "true".to_string(),
        )])),
        env: Some({
            let mut e = vec![
                // The router is reachable only from the internal control and
                // per-sandbox networks. Host loopback reaches it through the
                // separate hardened ingress relay below.
                format!("LISTEN_ADDR=0.0.0.0:{}", GATEWAY_CONTAINER_PORT),
                "RUST_LOG=info".to_string(),
            ];
            if !spec.shared_secret.is_empty() {
                e.push(format!(
                    "PREVIEW_GATEWAY_SHARED_SECRET={}",
                    spec.shared_secret
                ));
            }
            e
        }),
        ..Default::default()
    };

    docker
        .create_container(
            Some(
                CreateContainerOptionsBuilder::new()
                    .name(&spec.container_name)
                    .build(),
            ),
            body,
        )
        .await
        .map_err(|e| {
            docker_operation_error(
                format!("failed to create container {}", spec.container_name),
                e,
            )
        })?;

    docker
        .start_container(&spec.container_name, None::<StartContainerOptions>)
        .await
        .map_err(|e| {
            docker_operation_error(
                format!("failed to start container {}", spec.container_name),
                e,
            )
        })?;

    // A recreated gateway starts with only its control-network attachment.
    // Restore every existing workspace route as part of creation so callers
    // cannot accidentally leave already-running sandboxes unreachable. Keep
    // the gateway pair fail-closed if Docker cannot restore every owned route.
    if let Err(error) =
        connect_sandbox_networks(docker, &spec.container_name, legacy_owned_networks).await
    {
        let _ = remove_gateway_pair(docker, &spec.container_name).await;
        return Err(error);
    }

    if let Err(error) = create_and_start_ingress(docker, spec, relay, ingress_network).await {
        let _ = remove_gateway_pair(docker, &spec.container_name).await;
        return Err(error);
    }

    Ok(())
}

/// The relay container's create request. Both relays get the same hardening,
/// port publish and networks; they differ in image, user and command.
fn ingress_container_body(
    spec: &PreviewGatewaySpec,
    relay: &IngressRelay,
    ingress_network: &str,
) -> ContainerCreateBody {
    let container_port_key = format!("{GATEWAY_CONTAINER_PORT}/tcp");
    let port_bindings = HashMap::from([(
        container_port_key.clone(),
        Some(vec![PortBinding {
            host_ip: Some("127.0.0.1".to_string()),
            host_port: Some(spec.host_port.to_string()),
        }]),
    )]);
    let upstream = format!("PREVIEW_GATEWAY_UPSTREAM={}", spec.container_name);
    let (image, user, entrypoint, cmd, env) = match relay {
        IngressRelay::GatewayImage { image_id } => (
            image_id.clone(),
            "65532:65532",
            PREVIEW_GATEWAY_BINARY.to_string(),
            vec!["relay".to_string()],
            vec![
                upstream,
                format!("LISTEN_ADDR=0.0.0.0:{GATEWAY_CONTAINER_PORT}"),
                "RUST_LOG=info".to_string(),
            ],
        ),
        IngressRelay::LegacyNode { image } => (
            image.clone(),
            "1000:1000",
            "node".to_string(),
            vec!["-e".to_string(), PREVIEW_GATEWAY_INGRESS_SCRIPT.to_string()],
            vec![upstream],
        ),
    };
    ContainerCreateBody {
        image: Some(image),
        user: Some(user.to_string()),
        entrypoint: Some(vec![entrypoint]),
        cmd: Some(cmd),
        env: Some(env),
        exposed_ports: Some(vec![container_port_key]),
        labels: Some(HashMap::from([(
            PREVIEW_GATEWAY_INGRESS_LABEL.to_string(),
            PREVIEW_GATEWAY_NETWORK_POLICY_VERSION.to_string(),
        )])),
        host_config: Some(HostConfig {
            network_mode: Some(ingress_network.to_string()),
            port_bindings: Some(port_bindings),
            cap_drop: Some(vec!["ALL".to_string()]),
            security_opt: Some(vec!["no-new-privileges:true".to_string()]),
            readonly_rootfs: Some(true),
            memory: Some(64 * 1024 * 1024),
            memory_swap: Some(64 * 1024 * 1024),
            pids_limit: Some(32),
            nano_cpus: Some(250_000_000),
            init: Some(true),
            restart_policy: Some(RestartPolicy {
                name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                maximum_retry_count: None,
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn create_and_start_ingress(
    docker: &Docker,
    spec: &PreviewGatewaySpec,
    relay: &IngressRelay,
    ingress_network: &str,
) -> Result<()> {
    let name = ingress_container_name(&spec.container_name);
    let body = ingress_container_body(spec, relay, ingress_network);

    docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(&name).build()),
            body,
        )
        .await
        .map_err(|e| {
            docker_operation_error(
                format!("failed to create preview ingress container {name}"),
                e,
            )
        })?;
    docker
        .connect_network(
            &spec.network,
            bollard::models::NetworkConnectRequest {
                container: name.clone(),
                endpoint_config: None,
            },
        )
        .await
        .map_err(|e| {
            docker_operation_error(
                format!(
                    "failed to attach preview ingress {name} to control network {}",
                    spec.network
                ),
                e,
            )
        })?;
    docker
        .start_container(&name, None::<StartContainerOptions>)
        .await
        .map_err(|e| {
            docker_operation_error(
                format!("failed to start preview ingress container {name}"),
                e,
            )
        })?;
    Ok(())
}

/// Ensure the shared secret is persisted in the DB, generating one if missing.
///
/// Precedence:
/// 1. If `settings.preview_gateway.shared_secret` is non-empty → use it.
/// 2. Else, if a legacy `preview_gateway.secret` file exists under `data_dir`
///    → adopt its contents, persist to DB (backwards-compat migration).
/// 3. Else, generate a fresh 32-byte hex secret and persist it.
///
/// Always exports the secret into `PREVIEW_GATEWAY_SHARED_SECRET` for the
/// current process so the in-process Pingora can read it via `std::env::var`.
///
/// Never fails hard: on any DB error we fall back to the legacy file helper
/// so workspace previews keep working even if the settings row is unreachable.
pub async fn ensure_shared_secret_db(
    db: &DatabaseConnection,
    data_dir: &std::path::Path,
) -> String {
    let unstored = match stored_or_new_shared_secret(db, data_dir).await {
        Ok(secret) => {
            export_env(&secret);
            return secret;
        }
        Err(SharedSecretError::NotRead(e)) => {
            warn!(
                "failed to load settings row for preview-gateway secret: {} — falling back to file",
                e
            );
            ensure_shared_secret(data_dir).unwrap_or_default()
        }
        Err(SharedSecretError::NotStored { secret, source }) => {
            warn!(
                error = %source,
                "failed to persist preview-gateway secret to DB — continuing with in-memory value"
            );
            secret
        }
    };
    if unstored.is_empty() {
        return unstored;
    }
    let secret = UNSTORED_SECRET.get_or_init(|| unstored).clone();
    export_env(&secret);
    secret
}

/// The secret this process runs the gateway with because the settings could not
/// be read or it could not be stored. See [`own_shared_secret`].
static UNSTORED_SECRET: OnceLock<String> = OnceLock::new();

/// The secret of this instance's gateway: the stored one, or the one this
/// process could not store. A gateway made without it does not start, and
/// without it another instance's gateway looks like this one's.
fn own_shared_secret(settings: &PreviewGatewaySettings) -> &str {
    if settings.shared_secret.is_empty() {
        UNSTORED_SECRET.get().map_or("", String::as_str)
    } else {
        &settings.shared_secret
    }
}

enum SharedSecretError {
    NotRead(sea_orm::DbErr),
    /// The secret was made or adopted, and is only known to this process.
    NotStored {
        secret: String,
        source: StoreSecretError,
    },
}

#[derive(Debug, thiserror::Error)]
enum StoreSecretError {
    #[error("the preview_gateway section could not be written as JSON: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("settings row 1 is not a JSON object")]
    NotAnObject,
    #[error(transparent)]
    Store(#[from] StoreSettingsError),
    #[error("the settings could not be committed: {0}")]
    Commit(#[source] sea_orm::DbErr),
}

/// The stored secret, or a new one that is stored under the settings-row lock:
/// a settings save at the same moment can neither lose it nor be lost.
async fn stored_or_new_shared_secret(
    db: &DatabaseConnection,
    data_dir: &std::path::Path,
) -> Result<String, SharedSecretError> {
    let transaction = db.begin().await.map_err(SharedSecretError::NotRead)?;
    let row = temps_entities::settings::Entity::find_by_id(1)
        .lock_exclusive()
        .one(&transaction)
        .await
        .map_err(SharedSecretError::NotRead)?;

    let mut document = row
        .as_ref()
        .map(|r| r.data.clone())
        .unwrap_or_else(|| serde_json::json!({}));
    let mut gateway: PreviewGatewaySettings = document
        .get("preview_gateway")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    if !gateway.shared_secret.is_empty() {
        return Ok(gateway.shared_secret);
    }

    let secret = legacy_file_secret(data_dir).unwrap_or_else(generate_secret);
    gateway.shared_secret = secret.clone();
    let not_stored = |source: StoreSecretError| SharedSecretError::NotStored {
        secret: secret.clone(),
        source,
    };
    let section = serde_json::to_value(&gateway).map_err(|e| not_stored(e.into()))?;
    document
        .as_object_mut()
        .ok_or_else(|| not_stored(StoreSecretError::NotAnObject))?
        .insert("preview_gateway".into(), section);
    store_settings_document(&transaction, row, document)
        .await
        .map_err(|e| not_stored(e.into()))?;
    transaction
        .commit()
        .await
        .map_err(|e| not_stored(StoreSecretError::Commit(e)))?;
    Ok(secret)
}

/// The secret file an older version left. Only read: no new file is created.
fn legacy_file_secret(data_dir: &std::path::Path) -> Option<String> {
    let path = data_dir.join(PREVIEW_GATEWAY_SECRET_FILE);
    let secret = std::fs::read_to_string(&path).ok()?.trim().to_string();
    if secret.is_empty() {
        return None;
    }
    info!(
        path = %path.display(),
        "adopting legacy preview gateway secret file into DB"
    );
    Some(secret)
}

fn generate_secret() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn export_env(secret: &str) {
    #[allow(unused_unsafe)]
    unsafe {
        std::env::set_var("PREVIEW_GATEWAY_SHARED_SECRET", secret);
    }
}

/// Spawn the gateway's supervisor on the given runtime. Logs failures but
/// never panics. Returns immediately — the supervisor runs in the background
/// so the caller (the proxy server bootstrap) is never blocked.
///
/// Behavior:
/// - Ensures the gateway shared secret exists in the DB (generating one on
///   first boot, adopting the legacy file if present).
/// - Reads PreviewGatewaySettings from the DB (or defaults if missing) on
///   every pass, so a change saved from the settings UI is what it acts on.
/// - If `auto_upgrade = true` (default), applies the settings image directly.
/// - If `auto_upgrade = false`, leaves the *image* of an existing compatible
///   container alone. Images predating the required token-stripping protocol
///   are never preserved; reconciliation uses the configured image instead
///   and fails closed if that image is also unverified.
/// - A failed reconciliation is retried with backoff ([`retry_delay`])
///   instead of leaving previews down until the next restart: the first one
///   runs while the host may still be pulling images or bringing Docker up.
/// - Once the gateway is up, it is checked every
///   [`GATEWAY_HEALTH_CHECK_INTERVAL`] and set up again if a container went
///   missing or stopped.
/// - While the settings cannot be read, nothing is changed: defaults would
///   start a gateway the operator switched off or renamed.
pub fn spawn_reconcile(
    rt: &tokio::runtime::Runtime,
    docker: Arc<Docker>,
    db: Arc<DatabaseConnection>,
    data_dir: std::path::PathBuf,
) {
    rt.spawn(async move {
        // DB-backed secret so the value is stable across restarts, cwd
        // changes, and `TEMPS_DATA_DIR` overrides. Falls back to the legacy
        // file path for migration. Resolved even while the gateway is
        // disabled, so enabling it later finds the secret in place.
        let shared_secret = {
            // Taken before the secret is read: a settings save from the UI
            // waits for it instead of racing it.
            let _held = lock_operations().await;
            ensure_shared_secret_db(&db, &data_dir).await
        };
        if shared_secret.is_empty() {
            warn!(
                "❌ preview gateway shared secret is empty after DB+file resolution — workspace previews disabled"
            );
        }

        let mut pass = SupervisorPass::Startup;
        let mut failures = 0u32;
        let mut warnings = FailureWarnings::default();
        loop {
            let delay = match supervise_once(&docker, &db, &shared_secret, pass).await {
                PassOutcome::Healthy => {
                    if failures > 0 {
                        info!("✅ preview gateway recovered after {failures} failed attempt(s)");
                    }
                    failures = 0;
                    warnings.reset();
                    pass = SupervisorPass::HealthCheck;
                    GATEWAY_HEALTH_CHECK_INTERVAL
                }
                PassOutcome::Failed(reason) => {
                    failures = failures.saturating_add(1);
                    pass = SupervisorPass::Retry;
                    let delay = retry_delay(failures);
                    let next = chrono::Utc::now()
                        + chrono::Duration::from_std(delay).unwrap_or(chrono::Duration::MAX);
                    LAST_FAILURE.retry_at(next);
                    if warnings.should_warn(&reason, std::time::Instant::now()) {
                        warn!(
                            failures,
                            retry_in_secs = delay.as_secs(),
                            "❌ preview gateway is not running: {reason} \
                             — workspace preview URLs will not work until this is fixed; \
                             retrying in the background (repeats of this failure are \
                             logged at DEBUG for the next hour). Other Temps functionality \
                             is unaffected."
                        );
                    } else {
                        debug!(
                            failures,
                            retry_in_secs = delay.as_secs(),
                            "preview gateway is still not running: {reason}; retrying"
                        );
                    }
                    delay
                }
                // The same pass runs again: a startup pass still has to
                // remove a gateway that is switched off.
                PassOutcome::SettingsUnreadable(reason) => {
                    let delay = retry_delay(failures.saturating_add(1));
                    if warnings.should_warn(&reason, std::time::Instant::now()) {
                        warn!(retry_in_secs = delay.as_secs(), "{reason}; trying again");
                    } else {
                        debug!(retry_in_secs = delay.as_secs(), "{reason}; trying again");
                    }
                    delay
                }
            };
            tokio::time::sleep(delay).await;
        }
    });
}

/// What one supervisor pass is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupervisorPass {
    /// The first pass of this process: set the gateway up, or remove it
    /// when it is switched off (an earlier run may have left it running).
    Startup,
    /// After a failed pass: set it up again.
    Retry,
    /// While it runs: set it up again only if a container is gone or stopped.
    HealthCheck,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PassOutcome {
    /// Running as configured, or switched off.
    Healthy,
    /// Should run and does not, for the reason given; retried with backoff.
    Failed(String),
    /// Whether it should run is unknown, so nothing was changed.
    SettingsUnreadable(String),
}

async fn supervise_once(
    docker: &Arc<Docker>,
    db: &DatabaseConnection,
    shared_secret: &str,
    pass: SupervisorPass,
) -> PassOutcome {
    // Held until this pass is done, from before the settings are read: a
    // settings save, restart or upgrade from the UI waits for it instead of
    // racing it.
    let held = lock_operations().await;
    let settings = match read_settings(db).await {
        Ok(settings) => settings,
        Err(error) => {
            return PassOutcome::SettingsUnreadable(format!(
                "could not read the preview gateway settings, so the gateway was left as it is: \
                 {error:#}"
            ))
        }
    };

    if !should_reconcile(&settings) {
        LAST_FAILURE.clear();
        if pass == SupervisorPass::Startup {
            // A gateway an earlier run started would keep serving previews
            // (its restart policy brings it back with Docker), so disabled
            // means removed, not merely left alone.
            match disable(&held, docker, &settings).await {
                Ok(()) => info!(
                    "preview gateway is disabled in settings; workspace preview URLs are not served"
                ),
                Err(error) => warn!(
                    "❌ preview gateway is disabled in settings, but removing its containers failed: {} — workspace preview URLs may still be served",
                    error_chain(&error)
                ),
            }
        }
        return PassOutcome::Healthy;
    }

    let mut spec = PreviewGatewaySpec::from_settings(&settings);
    spec.shared_secret = shared_secret.to_string();

    if pass == SupervisorPass::HealthCheck {
        match gateway_serves(docker, &spec).await {
            Ok(true) => return PassOutcome::Healthy,
            Ok(false) => warn!(
                container = %spec.container_name,
                "preview gateway is missing, stopped or bound to a different port; setting it up again"
            ),
            Err(error) => {
                let reason = format!(
                    "could not check the preview gateway container {}: {error:#}",
                    spec.container_name
                );
                record_outcome(&Err::<(), _>(error), &spec);
                return PassOutcome::Failed(reason);
            }
        }
    }

    if !settings.auto_upgrade {
        // Honor a compatible image currently running. A legacy image may
        // forward the global gateway token into tenant code, so it can
        // never be retained merely because automatic upgrades are off.
        if let Ok(Some(existing)) = inspect(docker, &spec.container_name).await {
            if !existing.image_id.is_empty() {
                match verified_gateway_image_id(docker, &existing.image_id).await {
                    Ok(image_id) => {
                        if should_preserve_existing_image(settings.auto_upgrade, true) {
                            debug!(
                                running_image = %existing.image,
                                running_image_id = %image_id,
                                settings_image = %spec.image,
                                "auto_upgrade=false — keeping compatible running image"
                            );
                            // Pin this reconciliation to the immutable image
                            // which actually backs the running container.
                            spec.image = image_id;
                        }
                    }
                    Err(error) => warn!(
                        running_image = %existing.image,
                        %error,
                        "auto_upgrade=false could not verify the running gateway image; using configured image"
                    ),
                }
            }
        }
    }

    match reconcile(&held, docker.clone(), db, spec).await {
        Ok(()) => {
            info!("✅ preview gateway reconciled");
            PassOutcome::Healthy
        }
        // Logged by the supervisor loop, which knows whether this failure
        // is news or the same one again.
        Err(e) => PassOutcome::Failed(format!("reconcile failed: {e:#}")),
    }
}

/// Whether both halves of the gateway named `name` serve (see
/// [`container_serves`]).
async fn gateway_serves(docker: &Docker, spec: &PreviewGatewaySpec) -> Result<bool> {
    let ingress = ingress_container_name(&spec.container_name);
    for container in [&spec.container_name, &ingress] {
        let state = match docker
            .inspect_container(container, None::<InspectContainerOptions>)
            .await
        {
            Ok(inspected)
                if container == &ingress && !ingress_binds_port(&inspected, spec.host_port) =>
            {
                return Ok(false)
            }
            Ok(inspected) => inspected.state,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => None,
            Err(error) => {
                return Err(docker_operation_error(
                    format!("failed to inspect preview gateway container {container}"),
                    error,
                ))
            }
        };
        if !container_serves(state.as_ref()) {
            return Ok(false);
        }
    }
    Ok(true)
}

// ────────────────────────────────────────────────────────────────────────────
// Status + logs helpers used by the settings UI handlers
// ────────────────────────────────────────────────────────────────────────────

/// Detailed gateway container status surfaced to the settings UI.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct GatewayStatus {
    /// Whether the container exists at all.
    pub present: bool,
    /// Whether the container is currently running.
    pub running: bool,
    /// Higher-level health label: "running" | "restarting" | "crash_looping"
    /// | "stopped" | "missing". UI should prefer this over `running`.
    pub health: String,
    /// Image reference the container was created with (e.g. an immutable
    /// `ghcr.io/gotempsh/temps-preview-gateway@sha256:…` reference).
    pub image: Option<String>,
    /// Image digest if available (e.g. `sha256:…`).
    pub image_digest: Option<String>,
    /// Container name.
    pub container_name: String,
    /// Trusted control network the gateway starts on. It is additionally attached
    /// to each per-sandbox isolated network during reconciliation.
    pub network: Option<String>,
    /// Host port that the ingress relay's :8080 is published on.
    pub host_port: Option<u16>,
    /// ISO 8601 timestamp the container was started at, if running.
    pub started_at: Option<String>,
    /// Number of times Docker has restarted the container.
    pub restart_count: Option<i64>,
    /// Exit code of the last run, if the container is not currently running.
    pub last_exit_code: Option<i64>,
    /// Error string Docker recorded for the container (e.g. startup failure).
    pub last_error: Option<String>,
    /// The image the supervisor *expects* (from settings/constant). If this
    /// differs from `image`, the UI shows a "drift" badge.
    pub expected_image: String,
    /// True when `image != expected_image` and the container is present.
    pub drift: bool,
    /// True if `auto_upgrade` is enabled in settings.
    pub auto_upgrade: bool,
    /// Why Temps could not set the gateway up the last time it tried, until
    /// an attempt succeeds. Names the failed step and Docker's answer, with
    /// credentials redacted. Usually why `health` is "missing".
    pub setup_error: Option<String>,
    /// ISO 8601 time of that failure.
    pub setup_failed_at: Option<String>,
    /// ISO 8601 time Temps tries again on its own, when it has scheduled it.
    pub next_setup_attempt_at: Option<String>,
}

/// The `setup_*` fields of [`GatewayStatus`] for `failure`.
fn setup_failure_fields(
    failure: Option<ReconcileFailure>,
) -> (Option<String>, Option<String>, Option<String>) {
    let iso =
        |at: chrono::DateTime<chrono::Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    match failure {
        Some(failure) => (
            Some(failure.error),
            Some(iso(failure.failed_at)),
            failure.next_attempt_at.map(iso),
        ),
        None => (None, None, None),
    }
}

/// Gather a complete status snapshot for the gateway container.
pub async fn inspect_status(
    docker: &Docker,
    settings: &PreviewGatewaySettings,
) -> Result<GatewayStatus> {
    let expected_image = resolved_gateway_image(&settings.image);
    let (setup_error, setup_failed_at, next_setup_attempt_at) =
        setup_failure_fields(last_reconcile_failure());

    let name = container_name(settings);
    let inspected = docker
        .inspect_container(&name, None::<InspectContainerOptions>)
        .await;

    let inspected = match inspected {
        Ok(c) => c,
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => {
            return Ok(GatewayStatus {
                present: false,
                running: false,
                health: "missing".to_string(),
                image: None,
                image_digest: None,
                container_name: name,
                network: None,
                host_port: None,
                started_at: None,
                restart_count: None,
                last_exit_code: None,
                last_error: None,
                expected_image,
                drift: false,
                auto_upgrade: settings.auto_upgrade,
                setup_error,
                setup_failed_at,
                next_setup_attempt_at,
            });
        }
        Err(e) => return Err(docker_operation_error("docker inspect failed", e)),
    };

    let image = inspected.config.as_ref().and_then(|c| c.image.clone());
    let image_digest = inspected.image.clone();
    let running = inspected
        .state
        .as_ref()
        .and_then(|s| s.running)
        .unwrap_or(false);
    let restarting = inspected
        .state
        .as_ref()
        .and_then(|s| s.restarting)
        .unwrap_or(false);
    let started_at = inspected
        .state
        .as_ref()
        .and_then(|s| s.started_at.clone())
        .filter(|s| !s.is_empty() && s != "0001-01-01T00:00:00Z");
    let restart_count = inspected.restart_count;
    let last_exit_code = inspected.state.as_ref().and_then(|s| s.exit_code);
    let router_last_error = inspected
        .state
        .as_ref()
        .and_then(|s| s.error.clone())
        .filter(|s| !s.is_empty());

    let network = inspected
        .network_settings
        .as_ref()
        .and_then(|ns| ns.networks.as_ref())
        .and_then(|networks| {
            networks
                .contains_key(PREVIEW_GATEWAY_NETWORK)
                .then(|| PREVIEW_GATEWAY_NETWORK.to_string())
        });

    let ingress_name = ingress_container_name(&name);
    let ingress = match docker
        .inspect_container(&ingress_name, None::<InspectContainerOptions>)
        .await
    {
        Ok(container) => Some(container),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => None,
        Err(error) => {
            return Err(docker_operation_error(
                format!("failed to inspect preview gateway ingress {ingress_name}"),
                error,
            ))
        }
    };
    let ingress_running = ingress
        .as_ref()
        .and_then(|container| container.state.as_ref())
        .and_then(|state| state.running)
        .unwrap_or(false);
    let ingress_restarting = ingress
        .as_ref()
        .and_then(|container| container.state.as_ref())
        .and_then(|state| state.restarting)
        .unwrap_or(false);
    let ingress_restart_count = ingress
        .as_ref()
        .and_then(|container| container.restart_count);
    let ingress_exit_code = ingress
        .as_ref()
        .and_then(|container| container.state.as_ref())
        .and_then(|state| state.exit_code);
    let ingress_last_error = ingress
        .as_ref()
        .and_then(|container| container.state.as_ref())
        .and_then(|state| state.error.clone())
        .filter(|error| !error.is_empty());
    let host_port = ingress
        .as_ref()
        .and_then(|container| container.host_config.as_ref())
        .and_then(|config| config.port_bindings.as_ref())
        .and_then(|bindings| bindings.get(&format!("{GATEWAY_CONTAINER_PORT}/tcp")))
        .and_then(|bindings| bindings.as_ref())
        .and_then(|bindings| bindings.first())
        .and_then(|binding| binding.host_port.as_deref())
        .and_then(|port| port.parse::<u16>().ok());

    let drift = image
        .as_deref()
        .map(|img| img != expected_image)
        .unwrap_or(false);

    let combined_health = if restarting || ingress_restarting {
        "restarting"
    } else if !running || !ingress_running {
        let crash_looping = matches!((restart_count, last_exit_code), (Some(n), Some(code)) if n > 0 && code != 0)
            || matches!((ingress_restart_count, ingress_exit_code), (Some(n), Some(code)) if n > 0 && code != 0);
        if crash_looping {
            "crash_looping"
        } else {
            "stopped"
        }
    } else {
        "running"
    };
    let last_error = router_last_error
        .or_else(|| {
            (!running).then(|| {
                format!(
                    "preview routing container {name} is not running (last exit code {})",
                    last_exit_code.unwrap_or(-1)
                )
            })
        })
        .or(ingress_last_error)
        .or_else(|| {
            ingress.as_ref().and_then(|_| {
                (!ingress_running).then(|| {
                    format!(
                        "preview ingress container {ingress_name} is not running (last exit code {})",
                        ingress_exit_code.unwrap_or(-1)
                    )
                })
            })
        })
        .or_else(|| {
            ingress
                .is_none()
                .then(|| format!("preview gateway ingress container {ingress_name} is missing"))
        });

    Ok(GatewayStatus {
        present: true,
        running: running && ingress_running,
        health: combined_health.to_string(),
        image,
        image_digest,
        container_name: name,
        network,
        host_port,
        started_at,
        restart_count,
        last_exit_code,
        last_error,
        expected_image,
        drift,
        auto_upgrade: settings.auto_upgrade,
        setup_error,
        setup_failed_at,
        next_setup_attempt_at,
    })
}

/// Force-restart the gateway: ensures network/image, then removes any
/// existing container and recreates it fresh. Unlike `reconcile`, this
/// always replaces the container even if it already matches the spec.
pub async fn force_restart(
    held: &OperationsLock,
    docker: Arc<Docker>,
    db: &DatabaseConnection,
    spec: PreviewGatewaySpec,
) -> Result<()> {
    let result = force_restart_unrecorded(held, docker, db, &spec).await;
    record_outcome(&result, &spec);
    result
}

async fn force_restart_unrecorded(
    _held: &OperationsLock,
    docker: Arc<Docker>,
    db: &DatabaseConnection,
    spec: &PreviewGatewaySpec,
) -> Result<()> {
    info!(
        image = %spec.image,
        container = %spec.container_name,
        "force-restarting preview gateway"
    );
    disable_unsafe_existing_gateway(&docker, &spec.container_name).await?;
    let legacy_owned_networks = owned_legacy_sandbox_networks(db).await?;
    ensure_network(&docker, &spec.network).await?;
    ensure_ingress_network(&docker).await?;
    let image_id = ensure_image(&docker, &spec.image).await?;
    let relay = ensure_ingress_relay(&docker, &image_id).await?;

    remove_gateway_pair(&docker, &spec.container_name).await?;
    create_and_start(&docker, spec, &relay, &legacy_owned_networks).await?;
    info!("preview gateway restarted");
    Ok(())
}

/// Tail the gateway container's stdout+stderr. `tail` caps the number of
/// lines returned (e.g. 200). Returns lines newest-last.
pub async fn tail_logs(docker: &Docker, container: &str, tail: usize) -> Result<Vec<String>> {
    let stream = docker.logs(
        container,
        Some(LogsOptions {
            stdout: true,
            stderr: true,
            tail: tail.to_string(),
            timestamps: false,
            ..Default::default()
        }),
    );

    let chunks: Vec<_> = stream
        .map(|chunk| chunk.map(|c| String::from_utf8_lossy(&c.into_bytes()).to_string()))
        .try_collect()
        .await
        .map_err(|e| docker_operation_error("failed to tail gateway logs", e))?;

    let joined = chunks.join("");
    Ok(joined.lines().map(|l| l.to_string()).collect())
}

#[cfg(test)]
mod tests;
