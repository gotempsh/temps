// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Add a server over SSH (ADR 048 D2c).
//!
//! The operator first reads the server's host key (`POST /nodes/ssh/host-key`)
//! and confirms it, then starts the enrollment with credentials that are
//! used for it and dropped. The control plane logs in, makes sure `temps` is
//! installed, runs a pairing (D2b) on the server and starts its agent; the
//! enrollment's row shows each step and the server's output.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    extract::{FromRef, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use temps_auth::{permission_guard, require_sensitive_action, AuthContext, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use temps_core::{
    AuditContext, AuditLogger, RequestMetadata, SensitiveAction, SensitiveActionAuthorizer,
};
use temps_entities::node_ssh_enrollments;
use temps_network::mesh::MeshError;
use tracing::{debug, error, warn};
use utoipa::{IntoParams, ToSchema};
use zeroize::Zeroizing;

use crate::handlers::audit::{NodeSshEnrollmentStartedAudit, NodeSshHostKeyProbedAudit};
use crate::handlers::node_pairings::{pairing_problem, parse_node_endpoint, start_pairing_audited};
use crate::handlers::types::NodeAdminState;
use crate::services::node_pairing_admin as admin;
use crate::services::node_ssh::{self, Enrollment, SshAuth, SshError};
use crate::services::node_ssh_enrollment::{
    self as enrollment_service, EnrollmentJob, EnrollmentSummary, NewEnrollment,
    NodeSshEnrollmentError, NodeSshEnrollmentService, ReservedNetwork,
};

const DEFAULT_SSH_PORT: u16 = 22;
/// Enrollments per page unless asked otherwise, and at most.
const DEFAULT_PER_PAGE: u64 = 20;
const MAX_PER_PAGE: u64 = 100;
/// The host as recorded in a probe's audit entry is cut at this many
/// characters (a refused one can be anything the caller sent).
const AUDITED_HOST_CHARS: usize = 256;

/// A server to read the SSH host key of.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[schema(as = NodeSshHostKeyRequest)]
pub struct SshHostKeyRequest {
    /// Hostname or IP address.
    pub host: String,
    /// SSH port (default 22).
    pub port: Option<u16>,
}

/// The server's SSH host key. Compare the fingerprint with the server's
/// (`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on it) before
/// enrolling it.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[schema(as = NodeSshHostKeyResponse)]
pub struct SshHostKeyResponse {
    /// `ip:port` the control plane connected to.
    pub address: String,
    /// e.g. `ssh-ed25519`.
    pub algorithm: String,
    /// `SHA256:…`, as `ssh-keygen -l` prints it.
    pub fingerprint: String,
}

/// How to log in to the server. Used for this enrollment only, never stored.
/// Its `Debug` never prints the credentials.
#[derive(Clone, Deserialize, ToSchema)]
#[serde(tag = "method", rename_all = "snake_case")]
#[schema(as = NodeSshCredentials)]
pub enum SshCredentials {
    /// The user's password; also used for `sudo` if it asks for one.
    Password { password: String },
    /// An OpenSSH or PEM private key, with its passphrase if it has one.
    PrivateKey {
        private_key: String,
        passphrase: Option<String>,
    },
    /// The SSH agent of the control plane's `temps serve` process.
    Agent,
}

impl std::fmt::Debug for SshCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Password { .. } => "SshCredentials::Password",
            Self::PrivateKey { .. } => "SshCredentials::PrivateKey",
            Self::Agent => "SshCredentials::Agent",
        })
    }
}

/// Add a server over SSH.
#[derive(Clone, Deserialize, ToSchema)]
#[schema(as = NodeSshEnrollmentCreateRequest)]
pub struct CreateSshEnrollmentRequest {
    /// Hostname or IP address.
    pub host: String,
    /// SSH port (default 22).
    pub port: Option<u16>,
    /// User to log in as: root, or a user with sudo.
    pub user: String,
    pub credentials: SshCredentials,
    /// The host-key fingerprint the operator confirmed (from
    /// `POST /nodes/ssh/host-key`). The enrollment stops if the server
    /// presents another key.
    pub host_key_fingerprint: String,
    /// Name the node registers under. Defaults to `worker-<random>`.
    pub name: Option<String>,
    /// The server's public address for WireGuard, `ip` or `ip:port`, when it
    /// is not the address SSH connects to.
    pub node_address: Option<String>,
}

/// An "add server over SSH" as the Worker Nodes page shows it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NodeSshEnrollmentResponse {
    pub id: i32,
    pub name: String,
    pub host: String,
    pub ssh_address: String,
    pub ssh_user: String,
    /// `password`, `private_key` or `agent`.
    pub auth_method: String,
    pub host_key_fingerprint: String,
    /// The pairing it runs on the server.
    pub pairing_id: Option<i32>,
    /// `running`, `succeeded` or `failed`.
    pub status: String,
    /// What it is doing, or was doing when it stopped.
    pub step: String,
    /// What it did, with the server's output (its last 64 KiB).
    pub log: String,
    /// Why it failed, and what to do.
    pub error: Option<String>,
    /// `service` (systemd unit) or `detached` (started without a service
    /// manager: it does not come back after a reboot).
    pub agent_mode: Option<String>,
    pub node_id: Option<i32>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

impl From<node_ssh_enrollments::Model> for NodeSshEnrollmentResponse {
    fn from(model: node_ssh_enrollments::Model) -> Self {
        Self {
            id: model.id,
            name: model.name,
            host: model.host,
            ssh_address: model.ssh_address,
            ssh_user: model.ssh_user,
            auth_method: model.auth_method,
            host_key_fingerprint: model.host_key_fingerprint,
            pairing_id: model.pairing_id,
            status: model.status,
            step: model.step,
            log: model.log,
            error: model.error,
            agent_mode: model.agent_mode,
            node_id: model.node_id,
            created_at: model.created_at.to_rfc3339(),
            finished_at: model.finished_at.map(|at| at.to_rfc3339()),
        }
    }
}

/// An "add server over SSH" in a list: everything but its log, which
/// `GET /nodes/ssh/enrollments/{enrollment_id}` returns.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NodeSshEnrollmentSummary {
    pub id: i32,
    pub name: String,
    pub host: String,
    pub ssh_address: String,
    pub ssh_user: String,
    /// `password`, `private_key` or `agent`.
    pub auth_method: String,
    pub host_key_fingerprint: String,
    /// The pairing it runs on the server.
    pub pairing_id: Option<i32>,
    /// `running`, `succeeded` or `failed`.
    pub status: String,
    /// What it is doing, or was doing when it stopped.
    pub step: String,
    /// Why it failed, and what to do.
    pub error: Option<String>,
    /// `service` or `detached`.
    pub agent_mode: Option<String>,
    pub node_id: Option<i32>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

impl From<EnrollmentSummary> for NodeSshEnrollmentSummary {
    fn from(summary: EnrollmentSummary) -> Self {
        Self {
            id: summary.id,
            name: summary.name,
            host: summary.host,
            ssh_address: summary.ssh_address,
            ssh_user: summary.ssh_user,
            auth_method: summary.auth_method,
            host_key_fingerprint: summary.host_key_fingerprint,
            pairing_id: summary.pairing_id,
            status: summary.status,
            step: summary.step,
            error: summary.error,
            agent_mode: summary.agent_mode,
            node_id: summary.node_id,
            created_at: summary.created_at.to_rfc3339(),
            finished_at: summary.finished_at.map(|at| at.to_rfc3339()),
        }
    }
}

/// A page of servers added over SSH, newest first.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NodeSshEnrollmentListResponse {
    pub enrollments: Vec<NodeSshEnrollmentSummary>,
    /// Enrollments on every page.
    pub total: u64,
    pub page: u64,
    pub per_page: u64,
}

#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct NodeSshEnrollmentListQuery {
    /// Page, from 1 (default 1).
    pub page: Option<u64>,
    /// Enrollments per page (default 20, at most 100).
    pub per_page: Option<u64>,
}

/// A pairing started for an enrollment.
pub struct StartedPairing {
    pub id: i32,
    /// The name the node registers under.
    pub name: String,
    /// The `tpair1.` code; secret.
    pub code: Zeroizing<String>,
}

/// The mesh pairing (D2b) an enrollment runs on the server.
#[async_trait]
pub trait SshEnrollmentPairings: Send + Sync {
    /// The mesh's WireGuard port; a problem when the mesh is off.
    async fn mesh_port(&self) -> Result<u16, Problem>;
    /// Start a pairing, audited as done by `context`.
    async fn start(
        &self,
        context: AuditContext,
        node_endpoint: SocketAddr,
        name: Option<&str>,
    ) -> Result<StartedPairing, Problem>;
    /// The networks Temps addresses itself (the compute pool, the mesh
    /// pool): never a server to connect to over SSH.
    async fn reserved_networks(&self) -> Result<Vec<ReservedNetwork>, Problem>;
}

struct MeshPairings(Arc<NodeAdminState>);

#[async_trait]
impl SshEnrollmentPairings for MeshPairings {
    async fn mesh_port(&self) -> Result<u16, Problem> {
        self.0
            .node_pairing_admin
            .mesh_port()
            .await
            .map_err(pairing_problem)
    }

    async fn start(
        &self,
        context: AuditContext,
        node_endpoint: SocketAddr,
        name: Option<&str>,
    ) -> Result<StartedPairing, Problem> {
        let admin::StartedPairing { pairing, code } = start_pairing_audited(
            &self.0.node_pairing_admin,
            self.0.audit_service.as_ref(),
            context,
            node_endpoint,
            name,
        )
        .await?;
        Ok(StartedPairing {
            id: pairing.id,
            name: pairing.name,
            code,
        })
    }

    async fn reserved_networks(&self) -> Result<Vec<ReservedNetwork>, Problem> {
        enrollment_service::reserved_networks(self.0.db.as_ref())
            .await
            .map_err(enrollment_problem)
    }
}

/// What the SSH enrollment handlers use of the deployments state.
#[derive(Clone)]
pub struct NodeSshState {
    pub enrollments: NodeSshEnrollmentService,
    pub pairings: Arc<dyn SshEnrollmentPairings>,
    pub audit_service: Arc<dyn AuditLogger>,
    pub sensitive_action_authorizer: Arc<dyn SensitiveActionAuthorizer>,
}

impl FromRef<Arc<NodeAdminState>> for NodeSshState {
    fn from_ref(app_state: &Arc<NodeAdminState>) -> Self {
        Self {
            enrollments: NodeSshEnrollmentService::new(
                app_state.db.clone(),
                app_state.enrollment_token_service.clone(),
                app_state.audit_service.clone(),
                app_state.host_policy.clone(),
            ),
            pairings: Arc::new(MeshPairings(app_state.clone())),
            audit_service: app_state.audit_service.clone(),
            sensitive_action_authorizer: app_state.sensitive_action_authorizer.clone(),
        }
    }
}

/// The routes for adding a server over SSH, for any state the handlers' own
/// can be read from.
pub fn configure_ssh_routes<S>() -> axum::Router<S>
where
    S: Clone + Send + Sync + 'static,
    NodeSshState: FromRef<S>,
{
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/nodes/ssh/host-key", post(node_ssh_host_key))
        .route(
            "/nodes/ssh/enrollments",
            get(list_node_ssh_enrollments)
                .post(create_node_ssh_enrollment)
                // Starting an enrollment creates a pairing, its audit record,
                // the enrollment and its record, then starts the work. A
                // console that disconnects part-way must not leave a pairing
                // without its record or an enrollment nothing drives.
                .layer(axum::middleware::from_fn(
                    temps_core::completed_writes::run_writes_to_completion,
                )),
        )
        .route(
            "/nodes/ssh/enrollments/{enrollment_id}",
            get(get_node_ssh_enrollment),
        )
}

fn bad_request(title: &str, detail: impl Into<String>) -> Problem {
    problemdetails::new(StatusCode::BAD_REQUEST)
        .with_title(title)
        .with_detail(detail.into())
}

fn enrollment_problem(error: NodeSshEnrollmentError) -> Problem {
    match error {
        NodeSshEnrollmentError::Database { operation, source } => {
            error!("SSH enrollment: could not {operation}: {source}");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("SSH Enrollment Error")
                .with_detail(format!("Could not {operation}; see the server logs."))
        }
        NodeSshEnrollmentError::NotFound { id } => problemdetails::new(StatusCode::NOT_FOUND)
            .with_title("Enrollment Not Found")
            .with_detail(format!("No SSH enrollment with id {id}")),
        NodeSshEnrollmentError::TooManyRunning { running, limit } => {
            problemdetails::new(StatusCode::CONFLICT)
                .with_title("Too Many Enrollments Running")
                .with_detail(format!(
                    "{running} servers are already being added over SSH (at most {limit} at \
                     once); wait for one to finish."
                ))
        }
        // ADR-135: the typed refusal, naming the capability and this server.
        NodeSshEnrollmentError::DeniedByHostPolicy { source } => source.into(),
    }
}

/// The one message for every hostname that does not lead to a usable
/// address. Which of those it is (no such name, or a name for a loopback,
/// metadata or Temps-internal address) is logged, never returned: a caller
/// could otherwise map this control plane's DNS view and internal networks.
fn unusable_hostname(host: &str) -> Problem {
    bad_request(
        "Cannot Connect To This Host",
        format!(
            "'{host}' does not resolve to an address this control plane connects to over SSH. \
             Check the name, or use the server's IP address."
        ),
    )
}

/// Whether `host` is an IP address rather than a name.
fn is_ip_literal(host: &str) -> bool {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok()
}

/// The address to connect to for `host`. Hostnames are resolved; like node
/// endpoints, loopback, link-local and cloud metadata addresses are refused,
/// and private ones allowed (servers on a LAN or VPC are added by those).
async fn resolve(host: &str, port: Option<u16>) -> Result<SocketAddr, Problem> {
    let host = host.trim();
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let valid_hostname = (1..=253).contains(&bare.len())
        && bare
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
        && !bare.starts_with('-');
    if !valid_hostname {
        return Err(bad_request(
            "Invalid Host",
            format!("'{host}' is not a hostname or IP address"),
        ));
    }
    let port = port.unwrap_or(DEFAULT_SSH_PORT);
    if port == 0 {
        return Err(bad_request("Invalid Port", "The SSH port must not be 0."));
    }
    let literal = bare.parse::<IpAddr>().ok();
    let ip = match literal {
        Some(ip) => ip,
        None => {
            let looked_up = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((bare, port)),
            )
            .await;
            let addresses: Vec<SocketAddr> = match looked_up {
                Ok(Ok(addresses)) => addresses.collect(),
                Ok(Err(error)) => {
                    debug!(host = bare, %error, "SSH target hostname does not resolve");
                    return Err(unusable_hostname(bare));
                }
                Err(_) => {
                    debug!(host = bare, "resolving an SSH target hostname timed out");
                    return Err(unusable_hostname(bare));
                }
            };
            match addresses
                .iter()
                .find(|address| address.is_ipv4())
                .or_else(|| addresses.first())
            {
                Some(address) => address.ip(),
                None => {
                    debug!(host = bare, "SSH target hostname has no addresses");
                    return Err(unusable_hostname(bare));
                }
            }
        }
    };
    temps_network::mesh::parse_endpoint(&SocketAddr::new(ip.to_canonical(), port).to_string())
        .map_err(|error| match (error, literal) {
            (MeshError::InvalidEndpoint { reason, .. }, Some(_)) => {
                bad_request("Cannot Connect To This Host", format!("{ip} {reason}"))
            }
            (error, None) => {
                debug!(host = bare, %ip, %error, "SSH target hostname resolves to an unusable address");
                unusable_hostname(bare)
            }
            (other, Some(_)) => bad_request("Cannot Connect To This Host", other.to_string()),
        })
}

/// `resolve`, then refuse an address inside a network Temps addresses itself
/// (`reserved`): the control plane's SSH client must not be pointed at its
/// own containers or mesh. Ordinary private ranges stay allowed.
fn refuse_reserved(
    host: &str,
    address: SocketAddr,
    reserved: &[ReservedNetwork],
) -> Result<SocketAddr, Problem> {
    let Some(network) = ReservedNetwork::containing(reserved, address.ip()) else {
        return Ok(address);
    };
    if is_ip_literal(host) {
        Err(bad_request(
            "Cannot Connect To This Host",
            format!(
                "{} is in {} ({}), which Temps uses for its own addresses. Use the server's own \
                 address.",
                address.ip(),
                network.name,
                network.cidr
            ),
        ))
    } else {
        debug!(
            host = host.trim(),
            ip = %address.ip(),
            network = network.name,
            cidr = %network.cidr,
            "SSH target hostname resolves into a network Temps uses itself"
        );
        Err(unusable_hostname(host.trim()))
    }
}

/// The address to connect to for `host`: resolved, and outside the networks
/// Temps uses itself.
async fn resolve_target(
    pairings: &dyn SshEnrollmentPairings,
    host: &str,
    port: Option<u16>,
) -> Result<SocketAddr, Problem> {
    let address = resolve(host, port).await?;
    let reserved = pairings.reserved_networks().await?;
    refuse_reserved(host, address, &reserved)
}

/// Whether `auth` may log in to a server with the control plane's own SSH
/// agent: only the instance's full Admin, signed in to the console.
///
/// The agent offers every key loaded in the `temps serve` process to the
/// server, as any user the caller names, so it can reach everything those
/// keys open. API keys, CLI tokens and deployment tokens skip the
/// sensitive-action re-verification, and a platform admin is not meant to
/// hold the host's own credentials: none of them may use it.
fn may_use_control_plane_agent(auth: &AuthContext) -> bool {
    auth.is_session() && auth.is_admin()
}

fn agent_not_allowed(auth: &AuthContext) -> Problem {
    let principal = if auth.is_api_key() {
        "an API key"
    } else if auth.is_cli_token() {
        "a CLI token"
    } else if auth.is_deployment_token() {
        "a deployment token"
    } else {
        "a console session"
    };
    warn!(
        user = auth.user_id(),
        principal,
        role = %auth.effective_role,
        "refused adding a server over SSH with the control plane's SSH agent"
    );
    problemdetails::new(StatusCode::FORBIDDEN)
        .with_title("SSH Agent Not Allowed")
        .with_detail(format!(
            "Logging in with this control plane's SSH agent offers every key loaded in its \
             `temps serve` process to the server, so only an instance admin signed in to the \
             console may use it. This request is authenticated with {principal} (role {}). Use \
             a password or a private key instead.",
            auth.effective_role
        ))
}

fn ssh_problem(error: SshError) -> Problem {
    let status = match &error {
        // The credentials or the key the operator gave were refused.
        SshError::Auth(_) => StatusCode::BAD_REQUEST,
        // Not the key the operator confirmed.
        SshError::HostKeyChanged { .. } => StatusCode::CONFLICT,
        // The server could not be reached or talked to.
        SshError::Connect { .. }
        | SshError::Remote(_)
        | SshError::Session(_)
        | SshError::TimedOut { .. } => StatusCode::BAD_GATEWAY,
    };
    problemdetails::new(status)
        .with_title("SSH Connection Failed")
        .with_detail(error.to_string())
}

/// A login name as SSH carries it: no whitespace or control characters.
fn valid_user(user: &str) -> bool {
    (1..=64).contains(&user.len())
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'@'))
        && !user.starts_with('-')
}

/// `SHA256:` and 43 unpadded base64 characters.
fn valid_fingerprint(fingerprint: &str) -> bool {
    fingerprint.strip_prefix("SHA256:").is_some_and(|hash| {
        hash.len() == 43
            && hash
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
    })
}

/// Read a server's SSH host key, without logging in, so the operator can
/// confirm it before adding the server.
#[utoipa::path(
    tag = "Nodes",
    post,
    path = "/nodes/ssh/host-key",
    operation_id = "NodeSshHostKey",
    request_body = SshHostKeyRequest,
    responses(
        (status = 200, description = "The server's host key", body = SshHostKeyResponse),
        (status = 400, description = "Invalid or unusable host"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or this server's host policy denies `node_ssh_enrollment` (`code`: `host_policy_denied`)"),
        (status = 428, description = "Re-authentication required"),
        (status = 502, description = "The server could not be reached over SSH")
    ),
    security(("bearer_auth" = []))
)]
pub async fn node_ssh_host_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<NodeSshState>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<SshHostKeyRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    // ADR-135: reading the host key is the first step of adding a server
    // over SSH, so a host policy that denies it refuses this too, before any
    // step-up is asked for or any connection opened.
    state
        .enrollments
        .ensure_allowed()
        .map_err(enrollment_problem)?;
    // It opens a connection from this server to an address the caller
    // chooses: the same step-up as the enrollment it precedes.
    require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::AddNodeOverSsh,
    )
    .await?;
    let (address, read) =
        match resolve_target(state.pairings.as_ref(), &request.host, request.port).await {
            Ok(address) => (
                Some(address),
                node_ssh::host_key(address)
                    .await
                    .map(|key| (address, key))
                    .map_err(ssh_problem),
            ),
            Err(problem) => (None, Err(problem)),
        };

    // Every attempt is recorded, whatever came of it.
    let audit = NodeSshHostKeyProbedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        host: request
            .host
            .trim()
            .chars()
            .take(AUDITED_HOST_CHARS)
            .collect(),
        port: request.port.unwrap_or(DEFAULT_SSH_PORT),
        address: address.map(|address| address.to_string()),
        outcome: probe_outcome(&read).to_string(),
        fingerprint: read.as_ref().ok().map(|(_, key)| key.fingerprint.clone()),
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        error!(%error, host = %audit.host, "SSH host key read but its audit record failed");
    }

    let (address, key) = read?;
    Ok(Json(SshHostKeyResponse {
        address: address.to_string(),
        algorithm: key.algorithm,
        fingerprint: key.fingerprint,
    }))
}

/// What came of reading a host key, as its audit record names it.
fn probe_outcome<T>(read: &Result<T, Problem>) -> &'static str {
    match read {
        Ok(_) => "host_key_read",
        Err(problem) if problem.status_code == StatusCode::BAD_REQUEST => "refused_target",
        Err(problem) if problem.status_code == StatusCode::BAD_GATEWAY => "unreachable",
        Err(_) => "error",
    }
}

/// Add a server over SSH: log in with the given credentials, install `temps`
/// if needed, pair the server and start its agent. Runs in the background;
/// follow it with `GET /nodes/ssh/enrollments/{enrollment_id}`.
#[utoipa::path(
    tag = "Nodes",
    post,
    path = "/nodes/ssh/enrollments",
    operation_id = "NodeSshEnrollmentCreate",
    request_body = CreateSshEnrollmentRequest,
    responses(
        (status = 202, description = "Enrollment started", body = NodeSshEnrollmentResponse),
        (status = 400, description = "Invalid host, user, fingerprint or name"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or this server's host policy denies `node_ssh_enrollment` (`code`: `host_policy_denied`)"),
        (status = 409, description = "The mesh is off or not ready, or too many enrollments are running"),
        (status = 428, description = "Re-authentication required"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_node_ssh_enrollment(
    RequireAuth(auth): RequireAuth,
    State(state): State<NodeSshState>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateSshEnrollmentRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    // ADR-135: before step-up, a pairing or any connection.
    state
        .enrollments
        .ensure_allowed()
        .map_err(enrollment_problem)?;
    if matches!(request.credentials, SshCredentials::Agent) && !may_use_control_plane_agent(&auth) {
        return Err(agent_not_allowed(&auth));
    }
    require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::AddNodeOverSsh,
    )
    .await?;

    let user = request.user.trim().to_string();
    if !valid_user(&user) {
        return Err(bad_request(
            "Invalid User",
            "Use the login name only: letters, digits, '.', '_', '-' or '@'.",
        ));
    }
    let fingerprint = request.host_key_fingerprint.trim().to_string();
    if !valid_fingerprint(&fingerprint) {
        return Err(bad_request(
            "Invalid Host Key Fingerprint",
            "Expected SHA256:… as returned by POST /nodes/ssh/host-key.",
        ));
    }
    let mesh_port = state.pairings.mesh_port().await?;
    // A quick check before starting a pairing; `create` checks again under a
    // lock.
    let running = state
        .enrollments
        .running_count()
        .await
        .map_err(enrollment_problem)?;
    if running >= crate::services::node_ssh_enrollment::MAX_RUNNING {
        return Err(enrollment_problem(NodeSshEnrollmentError::TooManyRunning {
            running,
            limit: crate::services::node_ssh_enrollment::MAX_RUNNING,
        }));
    }
    let ssh_address = resolve_target(state.pairings.as_ref(), &request.host, request.port).await?;
    let node_endpoint = match request
        .node_address
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        Some(address) => parse_node_endpoint(address, mesh_port)?,
        None => parse_node_endpoint(&ssh_address.ip().to_string(), mesh_port)?,
    };
    let auth_method = match request.credentials {
        SshCredentials::Password { password } => SshAuth::Password(Zeroizing::new(password)),
        SshCredentials::PrivateKey {
            private_key,
            passphrase,
        } => SshAuth::PrivateKey {
            key: Zeroizing::new(private_key),
            passphrase: passphrase.filter(|p| !p.is_empty()).map(Zeroizing::new),
        },
        SshCredentials::Agent => SshAuth::Agent,
    };

    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    let pairing = state
        .pairings
        .start(context.clone(), node_endpoint, request.name.as_deref())
        .await?;
    let enrollment = match state
        .enrollments
        .create(NewEnrollment {
            name: pairing.name.clone(),
            host: request.host.trim().to_string(),
            ssh_address: ssh_address.to_string(),
            ssh_user: user.clone(),
            auth_method: auth_method.method().to_string(),
            host_key_fingerprint: fingerprint.clone(),
            pairing_id: pairing.id,
            created_by_user_id: Some(auth.user_id()),
        })
        .await
    {
        Ok(enrollment) => enrollment,
        Err(error) => {
            state.enrollments.abandon_pairing(pairing.id).await;
            return Err(enrollment_problem(error));
        }
    };

    let audit = NodeSshEnrollmentStartedAudit {
        context: context.clone(),
        enrollment_id: enrollment.id,
        pairing_id: pairing.id,
        name: enrollment.name.clone(),
        ssh_address: enrollment.ssh_address.clone(),
        ssh_user: enrollment.ssh_user.clone(),
        auth_method: enrollment.auth_method.clone(),
        host_key_fingerprint: enrollment.host_key_fingerprint.clone(),
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        error!(%error, "SSH enrollment started but audit record failed");
    }

    state.enrollments.spawn(EnrollmentJob {
        id: enrollment.id,
        pairing_id: pairing.id,
        name: enrollment.name.clone(),
        ssh_address: enrollment.ssh_address.clone(),
        request: Enrollment {
            address: ssh_address,
            user,
            auth: auth_method,
            host_key_fingerprint: fingerprint,
            pairing_code: pairing.code,
            pairing_timeout: node_ssh::PAIRING_TIMEOUT,
        },
        audit_context: context,
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(NodeSshEnrollmentResponse::from(enrollment)),
    ))
}

/// Servers added over SSH, newest first, a page at a time. Items leave out
/// the log; `GET /nodes/ssh/enrollments/{enrollment_id}` has it.
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/nodes/ssh/enrollments",
    operation_id = "NodeSshEnrollmentList",
    params(NodeSshEnrollmentListQuery),
    responses(
        (status = 200, description = "SSH enrollments", body = NodeSshEnrollmentListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_node_ssh_enrollments(
    RequireAuth(auth): RequireAuth,
    State(state): State<NodeSshState>,
    Query(query): Query<NodeSshEnrollmentListQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let page = temps_core::pagination::clamp_page(query.page);
    let per_page = query
        .per_page
        .unwrap_or(DEFAULT_PER_PAGE)
        .clamp(1, MAX_PER_PAGE);
    let listed = state
        .enrollments
        .list(page, per_page)
        .await
        .map_err(enrollment_problem)?;
    Ok(Json(NodeSshEnrollmentListResponse {
        enrollments: listed.enrollments.into_iter().map(Into::into).collect(),
        total: listed.total,
        page,
        per_page,
    }))
}

/// One server being added over SSH, with its progress and log.
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/nodes/ssh/enrollments/{enrollment_id}",
    operation_id = "NodeSshEnrollmentGet",
    params(("enrollment_id" = i32, Path, description = "Enrollment ID")),
    responses(
        (status = 200, description = "The enrollment", body = NodeSshEnrollmentResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such enrollment"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_node_ssh_enrollment(
    RequireAuth(auth): RequireAuth,
    State(state): State<NodeSshState>,
    Path(enrollment_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let enrollment = state
        .enrollments
        .get(enrollment_id)
        .await
        .map_err(enrollment_problem)?;
    Ok(Json(NodeSshEnrollmentResponse::from(enrollment)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::node_pairings::problem;
    use axum::body::Body;
    use axum::http::Request;
    use axum::Router;
    use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase, MockExecResult, Value};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use temps_auth::{AuthContext, Role};
    use temps_core::{
        SensitiveActionAuthorizationError, SensitiveActionDecision, SensitiveActionPrincipal,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn hosts_resolve_to_connectable_addresses() {
        assert_eq!(
            resolve("198.51.100.7", None).await.unwrap(),
            "198.51.100.7:22".parse().unwrap()
        );
        assert_eq!(
            resolve(" [2001:db8::1] ", Some(2222)).await.unwrap(),
            "[2001:db8::1]:2222".parse().unwrap()
        );
        for refused in [
            "127.0.0.1",
            "::ffff:127.0.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "localhost",
            "a b",
            "host;id",
            "-oProxyCommand=x",
        ] {
            assert!(resolve(refused, None).await.is_err(), "{refused}");
        }
        assert!(resolve("198.51.100.7", Some(0)).await.is_err());
    }

    #[test]
    fn credentials_never_reach_debug_output() {
        let credentials = SshCredentials::Password {
            password: "hunter2-password".to_string(),
        };
        assert!(!format!("{credentials:?}").contains("hunter2"));
    }

    #[test]
    fn users_are_plain_login_names() {
        assert!(valid_user("root"));
        assert!(valid_user("deploy-user.1"));
        assert!(!valid_user(""));
        assert!(!valid_user("-oProxyCommand"));
        assert!(!valid_user("a b"));
        assert!(!valid_user("root\n"));
    }

    #[test]
    fn fingerprints_are_openssh_sha256() {
        let fingerprint = format!("SHA256:{}", "A".repeat(43));
        assert!(valid_fingerprint(&fingerprint));
        assert!(valid_fingerprint(
            "SHA256:gGcMqXcQ/xFPz1fOY6ZhqcN0Un244iBB3Zkg5AcToJw"
        ));
        assert!(valid_fingerprint(&format!("SHA256:+/{}", "a".repeat(41))));
        assert!(!valid_fingerprint(&"A".repeat(43)));
        assert!(!valid_fingerprint("SHA256:short"));
        assert!(!valid_fingerprint(&format!("MD5:{}", "A".repeat(43))));
    }

    #[test]
    fn ssh_errors_map_to_what_the_operator_must_do() {
        let cases = [
            (SshError::Auth("refused".into()), StatusCode::BAD_REQUEST),
            (
                SshError::HostKeyChanged {
                    expected: "SHA256:a".into(),
                    presented: "SHA256:b".into(),
                },
                StatusCode::CONFLICT,
            ),
            (
                SshError::Connect {
                    address: "198.51.100.7:22".parse().unwrap(),
                    reason: "timed out".into(),
                },
                StatusCode::BAD_GATEWAY,
            ),
            (SshError::Remote("exit 1".into()), StatusCode::BAD_GATEWAY),
            (SshError::Session("reset".into()), StatusCode::BAD_GATEWAY),
        ];
        for (error, status) in cases {
            let detail = error.to_string();
            let problem = ssh_problem(error);
            assert_eq!(problem.status_code, status, "{detail}");
            assert_eq!(problem.body.get("detail"), Some(&serde_json::json!(detail)));
        }
    }

    #[test]
    fn enrollment_errors_map_to_statuses() {
        let problem = enrollment_problem(NodeSshEnrollmentError::NotFound { id: 4 });
        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
        let problem = enrollment_problem(NodeSshEnrollmentError::TooManyRunning {
            running: 5,
            limit: 5,
        });
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let problem = enrollment_problem(NodeSshEnrollmentError::Database {
            operation: "list enrollments",
            source: sea_orm::DbErr::Custom("secret connection detail".into()),
        });
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        // The database error stays in the server log.
        assert!(!format!("{:?}", problem.body).contains("secret connection detail"));
    }

    #[test]
    fn schemas_carry_a_node_ssh_prefix() {
        use utoipa::OpenApi;
        let doc = crate::handlers::nodes::NodesApiDoc::openapi();
        let schemas = doc.components.expect("components").schemas;
        for name in [
            "NodeSshCredentials",
            "NodeSshHostKeyRequest",
            "NodeSshHostKeyResponse",
            "NodeSshEnrollmentCreateRequest",
            "NodeSshEnrollmentResponse",
            "NodeSshEnrollmentListResponse",
            "NodeSshEnrollmentSummary",
        ] {
            assert!(schemas.contains_key(name), "{name} missing");
        }
        for old in [
            "SshCredentials",
            "SshHostKeyRequest",
            "SshHostKeyResponse",
            "CreateSshEnrollmentRequest",
        ] {
            assert!(!schemas.contains_key(old), "{old} still published");
        }
        let summary = serde_json::to_value(&schemas["NodeSshEnrollmentSummary"]).unwrap();
        assert!(summary["properties"].get("log").is_none());
    }

    // ── Handlers ─────────────────────────────────────────────────────────

    const FINGERPRINT: &str = "SHA256:gGcMqXcQ/xFPz1fOY6ZhqcN0Un244iBB3Zkg5AcToJw";

    struct Authorizer(SensitiveActionDecision);

    #[async_trait]
    impl SensitiveActionAuthorizer for Authorizer {
        async fn authorize(
            &self,
            _action: &SensitiveAction,
            _principal: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            Ok(self.0.clone())
        }
    }

    /// (operation, ip, user agent) of every audit record, and each record's
    /// serialized payload.
    #[derive(Default)]
    struct Audits(
        Mutex<Vec<(String, Option<String>, String)>>,
        Mutex<Vec<serde_json::Value>>,
    );

    #[async_trait]
    impl AuditLogger for Audits {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0.lock().unwrap().push((
                operation.operation_type(),
                operation.ip_address(),
                operation.user_agent().to_string(),
            ));
            self.1.lock().unwrap().push(
                serde_json::from_str(&operation.serialize()?)
                    .expect("audit operation serializes to valid JSON"),
            );
            Ok(())
        }
    }

    /// A mesh that is on, whose pairings always start.
    struct Pairings {
        mesh_on: bool,
        reserved: Vec<ReservedNetwork>,
    }

    #[async_trait]
    impl SshEnrollmentPairings for Pairings {
        async fn mesh_port(&self) -> Result<u16, Problem> {
            if self.mesh_on {
                Ok(51820)
            } else {
                Err(problem(MeshError::Disabled))
            }
        }
        async fn start(
            &self,
            _context: AuditContext,
            _node_endpoint: SocketAddr,
            _name: Option<&str>,
        ) -> Result<StartedPairing, Problem> {
            Ok(StartedPairing {
                id: 3,
                name: "worker-a".into(),
                code: Zeroizing::new("tpair1.test".into()),
            })
        }
        async fn reserved_networks(&self) -> Result<Vec<ReservedNetwork>, Problem> {
            Ok(self.reserved.clone())
        }
    }

    fn user(role_name: &str) -> temps_entities::users::Model {
        temps_entities::users::Model {
            id: 1,
            name: role_name.to_string(),
            email: "operator@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn admin() -> AuthContext {
        AuthContext::new_persisted_session(user("admin"), Role::Admin, 1)
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "203.0.113.9".to_string(),
            user_agent: "operator-browser/1.0".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://temps.example.com".to_string(),
            scheme: "https".to_string(),
            host: "temps.example.com".to_string(),
            is_secure: true,
        }
    }

    struct Harness {
        db: DatabaseConnection,
        decision: SensitiveActionDecision,
        mesh_on: bool,
        reserved: Vec<ReservedNetwork>,
        audits: Arc<Audits>,
        host_policy: temps_host_policy::LocalHostPolicy,
    }

    impl Harness {
        fn new(db: MockDatabase) -> Self {
            Self {
                db: db.into_connection(),
                decision: SensitiveActionDecision::Allow,
                mesh_on: true,
                reserved: Vec::new(),
                audits: Arc::new(Audits::default()),
                host_policy: temps_host_policy::LocalHostPolicy::unrestricted(),
            }
        }

        fn app(self, auth: Option<AuthContext>) -> (Router, Arc<Audits>) {
            let db = Arc::new(self.db);
            let audits = self.audits.clone();
            let state = NodeSshState {
                enrollments: NodeSshEnrollmentService::new(
                    db.clone(),
                    Arc::new(temps_config::EnrollmentTokenService::new(db)),
                    self.audits.clone(),
                    self.host_policy,
                ),
                pairings: Arc::new(Pairings {
                    mesh_on: self.mesh_on,
                    reserved: self.reserved,
                }),
                audit_service: self.audits,
                sensitive_action_authorizer: Arc::new(Authorizer(self.decision)),
            };
            let router = configure_ssh_routes()
                .layer(axum::middleware::from_fn(
                    move |mut request: axum::extract::Request, next: axum::middleware::Next| {
                        let auth = auth.clone();
                        async move {
                            if let Some(auth) = auth {
                                request.extensions_mut().insert(auth);
                            }
                            request.extensions_mut().insert(metadata());
                            next.run(request).await
                        }
                    },
                ))
                .with_state(state);
            (router, audits)
        }
    }

    fn empty_db() -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
    }

    mod disconnects;

    fn post_json(uri: &str, body: serde_json::Value) -> Request<Body> {
        Request::post(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn get_request(uri: &str) -> Request<Body> {
        Request::get(uri).body(Body::empty()).unwrap()
    }

    fn enrollment_body(host: &str) -> serde_json::Value {
        serde_json::json!({
            "host": host,
            "user": "root",
            "credentials": {"method": "password", "password": "hunter2-password"},
            "host_key_fingerprint": FINGERPRINT,
        })
    }

    async fn call(app: Router, request: Request<Body>) -> (StatusCode, serde_json::Value) {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, body)
    }

    fn sample_model(id: i32) -> node_ssh_enrollments::Model {
        let now = chrono::Utc::now();
        node_ssh_enrollments::Model {
            id,
            name: "worker-a".into(),
            host: "198.51.100.7".into(),
            ssh_address: "198.51.100.7:22".into(),
            ssh_user: "root".into(),
            auth_method: "password".into(),
            host_key_fingerprint: FINGERPRINT.into(),
            pairing_id: Some(3),
            status: "running".into(),
            step: "pairing".into(),
            log: "Connected.\n".into(),
            error: None,
            agent_mode: None,
            node_id: None,
            created_by_user_id: Some(1),
            created_at: now,
            updated_at: now,
            heartbeat_at: now,
            finished_at: None,
        }
    }

    fn count_row(column: &str, count: i64) -> BTreeMap<String, Value> {
        BTreeMap::from([(column.to_string(), Value::BigInt(Some(count)))])
    }

    fn exec(rows: u64) -> MockExecResult {
        MockExecResult {
            last_insert_id: 0,
            rows_affected: rows,
        }
    }

    /// Every route, and what each needs.
    fn routes() -> Vec<(&'static str, Request<Body>)> {
        vec![
            (
                "host-key",
                post_json(
                    "/nodes/ssh/host-key",
                    serde_json::json!({"host": "198.51.100.7"}),
                ),
            ),
            (
                "create",
                post_json("/nodes/ssh/enrollments", enrollment_body("198.51.100.7")),
            ),
            ("list", get_request("/nodes/ssh/enrollments")),
            ("get", get_request("/nodes/ssh/enrollments/1")),
        ]
    }

    #[tokio::test]
    async fn every_route_needs_a_login() {
        for (name, request) in routes() {
            let (app, _) = Harness::new(empty_db()).app(None);
            let (status, _) = call(app, request).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}");
        }
    }

    #[tokio::test]
    async fn every_route_needs_settings_permissions() {
        for (name, request) in routes() {
            let (app, _) = Harness::new(empty_db()).app(Some(AuthContext::new_persisted_session(
                user("user"),
                Role::User,
                1,
            )));
            let (status, _) = call(app, request).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{name}");
        }
    }

    #[tokio::test]
    async fn reading_a_host_key_and_enrolling_need_a_recent_verification() {
        for (name, request) in routes().into_iter().take(2) {
            let mut harness = Harness::new(empty_db());
            harness.decision = SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false,
            };
            let (app, audits) = harness.app(Some(admin()));
            let (status, body) = call(app, request).await;
            assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{name}");
            assert_eq!(body["error_code"], "STEP_UP_REQUIRED", "{name}");
            assert!(audits.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn reading_a_host_key_refuses_loopback_and_metadata_hosts() {
        for host in [
            "127.0.0.1",
            "169.254.169.254",
            "localhost",
            "-oProxyCommand=x",
        ] {
            let (app, _) = Harness::new(empty_db()).app(Some(admin()));
            let (status, body) = call(
                app,
                post_json("/nodes/ssh/host-key", serde_json::json!({"host": host})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{host}: {body}");
        }
    }

    #[tokio::test]
    async fn enrolling_refuses_loopback_and_metadata_hosts() {
        for host in ["127.0.0.1", "169.254.169.254", "[::1]"] {
            // The quick running count happens before the host is checked.
            let db = empty_db().append_query_results([vec![count_row("running", 0)]]);
            let (app, audits) = Harness::new(db).app(Some(admin()));
            let (status, body) = call(
                app,
                post_json("/nodes/ssh/enrollments", enrollment_body(host)),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{host}: {body}");
            assert_eq!(body["title"], "Cannot Connect To This Host", "{host}");
            assert!(audits.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn enrolling_refuses_bad_users_and_fingerprints() {
        let mut bad_user = enrollment_body("198.51.100.7");
        bad_user["user"] = serde_json::json!("root; id");
        let mut bad_fingerprint = enrollment_body("198.51.100.7");
        bad_fingerprint["host_key_fingerprint"] = serde_json::json!("MD5:ab:cd");
        for (body, title) in [
            (bad_user, "Invalid User"),
            (bad_fingerprint, "Invalid Host Key Fingerprint"),
        ] {
            let (app, _) = Harness::new(empty_db()).app(Some(admin()));
            let (status, problem) = call(app, post_json("/nodes/ssh/enrollments", body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(problem["title"], title);
        }
    }

    #[tokio::test]
    async fn enrolling_needs_the_mesh() {
        let mut harness = Harness::new(empty_db());
        harness.mesh_on = false;
        let (app, _) = harness.app(Some(admin()));
        let (status, _) = call(
            app,
            post_json("/nodes/ssh/enrollments", enrollment_body("198.51.100.7")),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn enrolling_past_the_limit_is_refused_before_a_pairing_starts() {
        let db = empty_db().append_query_results([vec![count_row("running", 5)]]);
        let (app, audits) = Harness::new(db).app(Some(admin()));
        let (status, body) = call(
            app,
            post_json("/nodes/ssh/enrollments", enrollment_body("198.51.100.7")),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["title"], "Too Many Enrollments Running");
        assert!(audits.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn enrolling_starts_and_audits_with_the_callers_address() {
        let db = empty_db()
            .append_query_results([vec![count_row("running", 1)]])
            .append_exec_results([exec(1), exec(0)])
            .append_query_results([vec![count_row("running", 1)]])
            .append_query_results([vec![sample_model(7)]]);
        let (app, audits) = Harness::new(db).app(Some(admin()));
        let (status, body) = call(
            app,
            post_json("/nodes/ssh/enrollments", enrollment_body("198.51.100.7")),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["id"], 7);
        assert_eq!(body["status"], "running");
        assert!(!body.to_string().contains("hunter2"));
        let audits = audits.0.lock().unwrap();
        assert_eq!(
            audits.first(),
            Some(&(
                "NODE_SSH_ENROLLMENT_STARTED".to_string(),
                Some("203.0.113.9".to_string()),
                "operator-browser/1.0".to_string()
            ))
        );
    }

    /// ADR-135: a host policy that denies `node_ssh_enrollment` refuses both
    /// steps with the typed 403, before step-up, a pairing, a connection or
    /// an audit record; the same requests succeed without it (above).
    #[tokio::test]
    async fn a_host_policy_that_denies_ssh_enrollment_refuses_both_steps() {
        for (name, request) in routes().into_iter().take(2) {
            let mut harness = Harness::new(empty_db());
            harness.host_policy = temps_host_policy::LocalHostPolicy::control_plane(Arc::new(
                temps_host_policy::HostPolicy::from_denials(
                    [temps_host_policy::HostCapability::NodeSshEnrollment],
                    temps_host_policy::ComposePins::default(),
                ),
            ));
            // Step-up would answer 428 if it were reached.
            harness.decision = SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false,
            };
            let (app, audits) = harness.app(Some(admin()));
            let (status, body) = call(app, request).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {body}");
            assert_eq!(body["code"], "host_policy_denied", "{name}");
            assert_eq!(body["capability"], "node_ssh_enrollment", "{name}");
            assert_eq!(body["node"], "control-plane", "{name}");
            assert!(audits.0.lock().unwrap().is_empty(), "{name}");
        }
    }

    #[tokio::test]
    async fn listing_pages_without_logs() {
        let db = empty_db()
            .append_exec_results([exec(0)])
            .append_query_results([vec![count_row("num_items", 42)]])
            .append_query_results([vec![sample_model(9), sample_model(8)]]);
        let (app, _) = Harness::new(db).app(Some(admin()));
        let (status, body) =
            call(app, get_request("/nodes/ssh/enrollments?page=2&per_page=2")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 42);
        assert_eq!(body["page"], 2);
        assert_eq!(body["per_page"], 2);
        let items = body["enrollments"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], 9);
        assert!(items[0].get("log").is_none());
    }

    #[tokio::test]
    async fn listing_defaults_and_caps_the_page_size() {
        for (query, page, per_page) in [
            ("", 1, 20),
            ("?per_page=1000", 1, 100),
            ("?page=0&per_page=0", 1, 1),
        ] {
            let db = empty_db()
                .append_exec_results([exec(0)])
                .append_query_results([vec![count_row("num_items", 0)]])
                .append_query_results([Vec::<node_ssh_enrollments::Model>::new()]);
            let (app, _) = Harness::new(db).app(Some(admin()));
            let (status, body) =
                call(app, get_request(&format!("/nodes/ssh/enrollments{query}"))).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(
                (body["page"].as_u64(), body["per_page"].as_u64()),
                (Some(page), Some(per_page)),
                "{query}"
            );
        }
    }

    #[tokio::test]
    async fn one_enrollment_comes_with_its_log() {
        let db = empty_db()
            .append_exec_results([exec(0)])
            .append_query_results([vec![sample_model(7)]]);
        let (app, _) = Harness::new(db).app(Some(admin()));
        let (status, body) = call(app, get_request("/nodes/ssh/enrollments/7")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], 7);
        assert_eq!(body["log"], "Connected.\n");
    }

    #[tokio::test]
    async fn a_missing_enrollment_is_404() {
        let db = empty_db()
            .append_exec_results([exec(0)])
            .append_query_results([Vec::<node_ssh_enrollments::Model>::new()]);
        let (app, _) = Harness::new(db).app(Some(admin()));
        let (status, body) = call(app, get_request("/nodes/ssh/enrollments/99")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["title"], "Enrollment Not Found");
    }

    // ── Logging in with the control plane's SSH agent ───────────────────

    fn agent_body() -> serde_json::Value {
        let mut body = enrollment_body("198.51.100.7");
        body["credentials"] = serde_json::json!({"method": "agent"});
        body
    }

    #[tokio::test]
    async fn the_control_plane_agent_is_refused_to_api_keys_cli_tokens_and_non_admins() {
        let principals = [
            (
                "admin API key",
                AuthContext::new_api_key(user("admin"), Some(Role::Admin), None, "ci".into(), 4),
            ),
            (
                "admin CLI token",
                AuthContext::new_cli_token(user("admin"), Role::Admin),
            ),
            (
                "platform admin session",
                AuthContext::new_persisted_session(user("platform"), Role::PlatformAdmin, 1),
            ),
        ];
        for (name, auth) in principals {
            let (app, audits) = Harness::new(empty_db()).app(Some(auth));
            let (status, body) = call(app, post_json("/nodes/ssh/enrollments", agent_body())).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {body}");
            assert_eq!(body["title"], "SSH Agent Not Allowed", "{name}");
            let detail = body["detail"].as_str().unwrap_or_default();
            assert!(
                detail.contains("password or a private key"),
                "{name}: {detail}"
            );
            assert!(audits.0.lock().unwrap().is_empty(), "{name}");
        }
    }

    #[tokio::test]
    async fn the_control_plane_agent_is_refused_before_the_step_up() {
        let mut harness = Harness::new(empty_db());
        harness.decision = SensitiveActionDecision::RequireVerification {
            mfa_setup_required: false,
        };
        let (app, _) = harness.app(Some(AuthContext::new_api_key(
            user("admin"),
            Some(Role::Admin),
            None,
            "ci".into(),
            4,
        )));
        let (status, body) = call(app, post_json("/nodes/ssh/enrollments", agent_body())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["title"], "SSH Agent Not Allowed");
    }

    #[tokio::test]
    async fn an_admin_console_session_may_use_the_control_plane_agent() {
        // Past the gate, the request goes on: here to the mesh being off.
        let mut harness = Harness::new(empty_db());
        harness.mesh_on = false;
        let (app, _) = harness.app(Some(admin()));
        let (status, body) = call(app, post_json("/nodes/ssh/enrollments", agent_body())).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    #[tokio::test]
    async fn other_credentials_are_not_gated_on_the_principal() {
        let mut harness = Harness::new(empty_db());
        harness.mesh_on = false;
        let (app, _) = harness.app(Some(AuthContext::new_api_key(
            user("admin"),
            Some(Role::Admin),
            None,
            "ci".into(),
            4,
        )));
        let (status, body) = call(
            app,
            post_json("/nodes/ssh/enrollments", enrollment_body("198.51.100.7")),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    // ── Reading a host key: no oracle, always audited ────────────────────

    fn mesh_pool() -> ReservedNetwork {
        ReservedNetwork {
            name: "the WireGuard mesh pool",
            cidr: "10.201.0.0/16".parse().unwrap(),
        }
    }

    #[tokio::test]
    async fn reading_a_host_key_refuses_the_networks_temps_uses_itself() {
        let mut harness = Harness::new(empty_db());
        harness.reserved = vec![mesh_pool()];
        let (app, audits) = harness.app(Some(admin()));
        let (status, body) = call(
            app,
            post_json(
                "/nodes/ssh/host-key",
                serde_json::json!({"host": "10.201.0.5", "port": 2222}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["title"], "Cannot Connect To This Host");
        assert!(body["detail"]
            .as_str()
            .unwrap()
            .contains("the WireGuard mesh pool"));

        let recorded = audits.1.lock().unwrap().clone();
        assert_eq!(audits.0.lock().unwrap()[0].0, "NODE_SSH_HOST_KEY_PROBED");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0]["host"], "10.201.0.5");
        assert_eq!(recorded[0]["port"], 2222);
        assert_eq!(recorded[0]["address"], serde_json::Value::Null);
        assert_eq!(recorded[0]["outcome"], "refused_target");
        assert_eq!(recorded[0]["fingerprint"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn enrolling_refuses_the_networks_temps_uses_itself() {
        let db = empty_db().append_query_results([vec![count_row("running", 0)]]);
        let mut harness = Harness::new(db);
        harness.reserved = vec![mesh_pool()];
        let (app, audits) = harness.app(Some(admin()));
        let (status, body) = call(
            app,
            post_json("/nodes/ssh/enrollments", enrollment_body("10.201.3.4")),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["title"], "Cannot Connect To This Host");
        assert!(audits.0.lock().unwrap().is_empty());
    }

    #[test]
    fn ordinary_private_addresses_are_not_reserved() {
        let reserved = [mesh_pool()];
        for host in ["10.0.0.5", "192.168.1.20", "172.16.4.2"] {
            let address = SocketAddr::new(host.parse().unwrap(), 22);
            assert_eq!(refuse_reserved(host, address, &reserved).unwrap(), address);
        }
    }

    #[tokio::test]
    async fn hostnames_never_reveal_what_they_resolve_to() {
        // `localhost` resolves to loopback; a name in the mesh pool is
        // refused the same way, and a name that does not resolve too.
        let detail_of = |problem: Problem| {
            problem.body["detail"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        let loopback = detail_of(resolve("localhost", None).await.unwrap_err());
        let missing = detail_of(resolve("no-such-host.invalid", None).await.unwrap_err());
        let reserved = detail_of(
            refuse_reserved(
                "worker.internal",
                "10.201.0.9:22".parse().unwrap(),
                &[mesh_pool()],
            )
            .unwrap_err(),
        );
        for (detail, host) in [
            (&loopback, "localhost"),
            (&missing, "no-such-host.invalid"),
            (&reserved, "worker.internal"),
        ] {
            assert_eq!(*detail, unusable_hostname_detail(host), "{host}");
            for leaked in ["127.0.0.1", "::1", "10.201", "mesh", "loopback"] {
                assert!(!detail.contains(leaked), "{host}: {detail}");
            }
        }
    }

    fn unusable_hostname_detail(host: &str) -> String {
        unusable_hostname(host).body["detail"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn a_connect_failure_reports_no_cause_or_address() {
        let problem = ssh_problem(SshError::Connect {
            address: "198.51.100.7:2222".parse().unwrap(),
            reason: "Connection refused (os error 61)".into(),
        });
        assert_eq!(problem.status_code, StatusCode::BAD_GATEWAY);
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        for leaked in ["refused (os", "198.51.100.7", "2222"] {
            assert!(!detail.contains(leaked), "{detail}");
        }
    }

    #[test]
    fn probe_outcomes_name_what_happened() {
        assert_eq!(probe_outcome::<()>(&Ok(())), "host_key_read");
        assert_eq!(
            probe_outcome::<()>(&Err(bad_request("Invalid Host", "x"))),
            "refused_target"
        );
        assert_eq!(
            probe_outcome::<()>(&Err(ssh_problem(SshError::Session("reset".into())))),
            "unreachable"
        );
        assert_eq!(
            probe_outcome::<()>(&Err(enrollment_problem(NodeSshEnrollmentError::Database {
                operation: "load the network configuration",
                source: sea_orm::DbErr::Custom("x".into()),
            }))),
            "error"
        );
    }
}
