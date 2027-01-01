// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub(crate) mod admin_gate;
mod admin_gate_handler;
pub(crate) mod admin_gate_service;
mod cloud_app_domain;
pub mod console;
mod env_var_encryption;
mod exit_signal;
mod git_credential_encryption;
mod internal_routing;
mod listener_probe;
mod node_api;
pub(crate) mod on_demand_cert;
mod private_ingress;
pub(crate) mod proxy;
pub(crate) mod self_update;
mod shutdown;
mod split_restart;
pub(crate) mod startup_failure;
pub(crate) mod stateless;
mod static_files;
mod topology;
mod tunnel_connectors;
pub(crate) mod upgrade_telemetry;

use clap::{Args, ValueEnum};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{debug, info, warn};

pub use console::start_console_api;
pub use proxy::start_proxy_server;

const POST_MIGRATION_INDEX_INITIAL_RETRY: std::time::Duration = std::time::Duration::from_secs(5);
const POST_MIGRATION_INDEX_MAX_RETRY: std::time::Duration = std::time::Duration::from_secs(300);

/// Compatibility bound for extra-plugin callers that have not migrated to
/// independent proxy gate builders. Pending slots deny traffic after this
/// interval rather than delaying the proxy indefinitely or becoming open.
const PROJECT_IP_GATE_STARTUP_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// How long the `READY=1` notification waits for this process to be serving
/// before it is sent anyway.
///
/// Sent late rather than never: a `Type=notify` unit that never gets it is
/// killed at `TimeoutStartSec`, so a listener that is slow to bind must not
/// turn a working server into a failed start. Shorter than systemd's 90 s
/// default so the notification still lands inside it.
const READY_NOTIFY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

type ResolvedProxyGates = (
    Option<Arc<dyn temps_core::ProjectIpGate>>,
    Option<Arc<dyn temps_core::RequestPolicyGate>>,
);

fn independent_proxy_gate_mode(
    has_extra_plugins: bool,
    has_ip_gate_builder: bool,
    has_request_policy_gate_builder: bool,
) -> anyhow::Result<bool> {
    if has_extra_plugins && has_ip_gate_builder != has_request_policy_gate_builder {
        anyhow::bail!(
            "Combined serve startup with extra plugins requires both proxy security gate \
             builders or neither; provide an explicit open builder for an unsupported gate"
        );
    }
    Ok(!has_extra_plugins || (has_ip_gate_builder && has_request_policy_gate_builder))
}

fn resolve_independent_proxy_gates(
    db: Arc<temps_database::DbConnection>,
    runtime: &tokio::runtime::Handle,
    use_independent_proxy_gates: bool,
    ip_gate_builder: Option<crate::commands::proxy::FallibleProjectIpGateBuilder>,
    request_policy_gate_builder: Option<crate::commands::proxy::RequestPolicyGateBuilder>,
) -> anyhow::Result<ResolvedProxyGates> {
    let project_ip_gate = match ip_gate_builder {
        Some(build) => Some(build(db.clone(), runtime).map_err(|error| {
            anyhow::anyhow!("Failed to initialize the proxy project IP gate: {error}")
        })?),
        // OSS default: the built-in per-project / per-environment allow and
        // deny lists. Hydrated here so a load failure aborts startup instead
        // of serving a protected project through an open gate.
        None if use_independent_proxy_gates => Some(
            temps_proxy::ip_access::ProjectIpAccessGate::start_blocking(db.clone(), runtime)
                .map_err(|error| {
                    anyhow::anyhow!("Failed to initialize the proxy project IP gate: {error}")
                })? as Arc<dyn temps_core::ProjectIpGate>,
        ),
        None => None,
    };
    let request_policy_gate = match request_policy_gate_builder {
        Some(build) => Some(build(db, runtime).map_err(|error| {
            anyhow::anyhow!("Failed to initialize the proxy request policy gate: {error}")
        })?),
        None if use_independent_proxy_gates => {
            Some(Arc::new(temps_core::OpenRequestPolicyGate)
                as Arc<dyn temps_core::RequestPolicyGate>)
        }
        None => None,
    };
    Ok((project_ip_gate, request_policy_gate))
}

/// Copies the access data that predates the access data model foundation
/// (ADR-131) into its tables, then fills the consumer reference of older
/// sessions and grants and validates phase 2's references, each step once the
/// one before is complete, in committed batches, retrying until it all
/// completes. Readers derive a session's or grant's consumer from its sandbox
/// until its reference is filled.
///
/// Sequenced by the handoff like the other maintenance tasks: a successor does
/// not write before it is released. It is not dropped at handover or at a
/// plain shutdown, which could leave a batch's `COMMIT` in flight after the
/// hold is gone; it watches both the handover's stop signal and the
/// shutdown's drain signal and returns between batches (cancelling a
/// constraint validation under way), so each hold lasts until the
/// transaction under way has committed or rolled back.
fn access_foundation_backfill(
    gates: &temps_core::HandoffGates,
    db: Arc<sea_orm::DatabaseConnection>,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    const NAME: &str = "access data model backfill";
    let stop = gates.stop.clone();
    let drain = gates.drain.clone();
    self_update::handoff::gated(gates, NAME, async move {
        let _drain_hold = drain.hold(NAME);
        let stopping = || stop.is_fired() || drain.is_fired();
        let mut retry_delay = POST_MIGRATION_INDEX_INITIAL_RETRY;
        loop {
            match temps_schema::run_access_data_model_backfill_until(db.as_ref(), &stopping).await {
                Ok(summary) => {
                    let foundation = summary.foundation;
                    if foundation.batches > 0 {
                        tracing::info!(
                            batches = foundation.batches,
                            rows = foundation.rows,
                            complete = foundation.complete,
                            "Copied existing access consumers, revisions and vault members into \
                             the access data model"
                        );
                    }
                    if let Some(consumers) = summary
                        .consumers
                        .filter(|consumers| consumers.sessions > 0 || consumers.grants > 0)
                    {
                        tracing::info!(
                            batches = consumers.batches,
                            sessions = consumers.sessions,
                            grants = consumers.grants,
                            "Filled the consumer reference of existing access sessions and grants"
                        );
                    }
                    if summary.stopped {
                        tracing::info!(
                            task = NAME,
                            "Stopped between transactions so the new version can take it over, \
                             or this process can shut down"
                        );
                    } else if !summary.references_validated {
                        tracing::info!(
                            task = NAME,
                            "The access data model copy started again meanwhile; the next start finishes it"
                        );
                    }
                    return;
                }
                Err(e) => {
                    if stopping() {
                        return;
                    }
                    tracing::warn!(
                        retry_in = ?retry_delay,
                        error = %e,
                        "Access data model backfill failed; retrying"
                    );
                    tokio::select! {
                        () = tokio::time::sleep(retry_delay) => {}
                        () = stop.wait() => return,
                        () = drain.wait() => return,
                    }
                    retry_delay = next_post_migration_index_retry(retry_delay);
                }
            }
        }
    })
}

fn next_post_migration_index_retry(current: std::time::Duration) -> std::time::Duration {
    current
        .saturating_mul(2)
        .min(POST_MIGRATION_INDEX_MAX_RETRY)
}

#[derive(Debug, thiserror::Error)]
enum LocalStartupMigrationError {
    #[error(transparent)]
    InstallationMode(#[from] stateless::StatelessStartupError),
    #[error(transparent)]
    UpgradeSafety(#[from] crate::commands::schema_upgrade::SchemaUpgradeError),
    #[error(
        "Local startup database migration failed after installation-mode validation: {source}"
    )]
    Migration {
        #[source]
        source: temps_core::ServiceError,
    },
}

/// Open the pool every subsystem of `temps serve` shares, sized by `TEMPS_DB_*`.
/// Migrations run later, once startup has decided they may.
async fn connect_server_database(
    database_url: &str,
) -> temps_core::ServiceResult<Arc<temps_database::DbConnection>> {
    temps_database::connect_pooled(database_url)
        .await
        .map(Arc::new)
}

async fn run_local_mode_migrations(
    db: &sea_orm::DatabaseConnection,
    database_url: &str,
    data_dir: &std::path::Path,
    backup_policy: crate::commands::schema_upgrade::BackupPolicy,
) -> Result<Option<upgrade_telemetry::UpgradeProbe>, LocalStartupMigrationError> {
    stateless::reject_local_mode_for_managed_database(db).await?;
    // Schema guard + pre-migration backup: before the first migration, and
    // after the installation-mode check so a refused start writes nothing.
    crate::commands::schema_upgrade::prepare_schema_upgrade(
        db,
        database_url,
        data_dir,
        backup_policy,
    )
    .await?;
    upgrade_telemetry::run_migrations_reporting_upgrade(db, data_dir)
        .await
        .map_err(|source| LocalStartupMigrationError::Migration { source })
}

/// Which halves of the control plane this `temps serve` process runs.
///
/// The default (`All`) is the single-binary control plane that has always
/// existed: the Pingora proxy (:80/:443) and the console (API + web + plugins +
/// background workers) run together in one process. `Console` runs only the
/// console half, leaving the proxy to a separate `temps proxy` process, so the
/// console can be upgraded/restarted without dropping production traffic on
/// :80/:443 (see ADR-017). There is intentionally no `Proxy` role here — the
/// proxy half is the existing standalone `temps proxy` command, not a role of
/// `serve`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum ServeRole {
    /// Run both the proxy and the console in one process (the default,
    /// backwards-compatible single-binary control plane).
    #[default]
    All,
    /// Run only the console (API + web + plugins + background workers); do NOT
    /// bind :80/:443 and do NOT start the on-demand wake manager (those belong
    /// to the proxy process). Pair with a separate `temps proxy`.
    Console,
}

fn effective_proxy_listeners(
    role: ServeRole,
    address: &str,
    tls_address: Option<&str>,
    proxy_address: Option<&str>,
    proxy_tls_address: Option<&str>,
) -> anyhow::Result<(String, Option<String>)> {
    match role {
        ServeRole::All => Ok((address.to_string(), tls_address.map(str::to_string))),
        ServeRole::Console => {
            let proxy_address = proxy_address.ok_or_else(|| {
                anyhow::anyhow!(
                    "`temps serve --role=console` requires the sibling proxy address.\n\n\
                     Set --proxy-address (or TEMPS_PROXY_ADDRESS), e.g. \
                     `--proxy-address 127.0.0.1:8080`. Managed uptime checks and \
                     plugin callback URLs need a proxy endpoint reachable from the console."
                )
            })?;
            Ok((
                proxy_address.to_string(),
                proxy_tls_address.map(str::to_string),
            ))
        }
    }
}

/// How much of the platform this `temps serve` process runs itself.
///
/// Orthogonal to [`ServeRole`], which only decides which listeners this
/// process binds. The profile decides whether this host runs *workloads*:
/// application containers, image builds, managed databases, agent sandboxes
/// and local backups. Splitting the two matters because the combinations are
/// all legitimate — a control-plane-profile process can still be `--role=all`
/// and serve :80/:443 for applications running on worker nodes.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum ServeProfile {
    /// The single-binary default: this host runs the console AND the
    /// workloads — containers, builds, managed services, sandboxes, local
    /// backups. Requires a reachable Docker daemon.
    #[default]
    Full,
    /// Hosted control plane: console, API, analytics, error tracking, OTel,
    /// monitoring, alerts, domains/ACME, auth, teams, notifications, email,
    /// webhooks, flags, queue, AI gateway and the proxy — but no local
    /// workloads. Applications run on worker nodes that joined with
    /// `temps join`. Docker is not required, which is what lets this profile
    /// run in a container with no Docker socket mounted.
    ControlPlane,
}

impl ServeProfile {
    /// Whether this process may run containers, builds and managed services
    /// on its own host.
    pub fn local_workloads_enabled(self) -> bool {
        matches!(self, ServeProfile::Full)
    }

    /// Stable identifier used in logs and by `GET /api/platform/features`.
    pub fn as_str(self) -> &'static str {
        match self {
            ServeProfile::Full => temps_core::PROFILE_FULL,
            ServeProfile::ControlPlane => temps_core::PROFILE_CONTROL_PLANE,
        }
    }
}

/// `PR_SET_DUMPABLE(0)`. Failure is logged, never fatal: the process is still
/// what it was before this existed.
fn make_process_non_dumpable() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: prctl with integer arguments has no memory preconditions.
        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
            warn!(
                "Could not mark the Temps process non-dumpable; other processes of this user \
                 can still read its environment: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

#[derive(Args)]
pub struct ServeCommand {
    /// Address to bind the server to
    #[arg(long, default_value = "127.0.0.1:3000", env = "TEMPS_ADDRESS")]
    pub address: String,

    /// TLS address to bind the server to
    #[arg(long, env = "TEMPS_TLS_ADDRESS")]
    pub tls_address: Option<String>,

    /// Reachable address of the sibling proxy in split console mode.
    ///
    /// Required with `--role=console` so console-side services such as managed
    /// uptime monitors do not mistake the console's unused `--address` value
    /// for the application proxy listener.
    #[arg(long, env = "TEMPS_PROXY_ADDRESS")]
    pub proxy_address: Option<String>,

    /// Reachable TLS address of the sibling proxy in split console mode.
    #[arg(long, env = "TEMPS_PROXY_TLS_ADDRESS")]
    pub proxy_tls_address: Option<String>,

    /// Database connection URL. Prefer TEMPS_DATABASE_URL (or TEMPS_DATABASE_URL_FILE / the systemd credential temps_database_url): the flag form puts the password in the process command line
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,

    /// Seconds to wait for the database at startup before giving up. While
    /// it is unreachable (refused, no route, still starting up) the server
    /// retries with exponential backoff (1 s, 2 s, 4 s, ... up to 30 s) and
    /// logs each attempt with its reason. Wrong credentials or a missing
    /// database fail at once. 0 makes a single attempt.
    #[arg(
        long,
        env = "TEMPS_DB_STARTUP_WAIT",
        value_name = "SECONDS",
        default_value_t = temps_database::DEFAULT_DATABASE_STARTUP_WAIT.as_secs()
    )]
    pub database_startup_wait: u64,

    #[command(flatten)]
    pub data_keys: crate::key_providers::DataKeyArgs,

    /// Data directory for storing configuration and runtime files
    #[arg(long, env = "TEMPS_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// No longer used. A plugin runs only as a Temps service, so Temps starts
    /// no plugin executable and needs no launcher. Still accepted, and
    /// ignored with a warning, so a host that passes it keeps starting.
    #[arg(long, env = "TEMPS_PLUGIN_LAUNCHER", hide = true)]
    pub plugin_launcher: Option<PathBuf>,

    /// Console/Admin address (defaults to random port on localhost).
    ///
    /// When `--console-admin-address` is unset, this address serves both public
    /// ingest endpoints (event tracking, AI gateway, etc.) and admin routes.
    /// When the admin address is set, this listener only serves public routes.
    #[arg(long, env = "TEMPS_CONSOLE_ADDRESS")]
    pub console_address: Option<String>,

    /// Optional dedicated address for admin/management routes. When set, the
    /// `--console-address` listener only serves public ingest routes and the
    /// admin/UI surface (auth, projects, settings, dashboard) binds here.
    ///
    /// Combine with the admin access gate (Settings → Security → Admin
    /// access gate, or the TEMPS_ADMIN_ALLOWED_IPS /
    /// TEMPS_ADMIN_ALLOWED_HOSTS environment variables) to add a
    /// defense-in-depth allowlist on top of the network-layer isolation.
    /// See https://temps.sh/docs/admin-listener#admin-gate.
    #[arg(long, env = "TEMPS_CONSOLE_ADMIN_ADDRESS")]
    pub console_admin_address: Option<String>,

    /// Address of a listener that serves only the console's public routes
    /// (email tracking, provider webhooks, ingest) and nothing else.
    ///
    /// The proxy sends third-party callbacks here, so they can arrive while
    /// the console itself stays restricted. The single-binary server picks a
    /// loopback port for this automatically. Set it only in split topology
    /// (`--role=console`), together with the same value on
    /// `temps proxy --console-ingress-address`. It must be an address of its
    /// own, also when `--console-admin-address` is set: `--console-address`
    /// has no admin routes then, but still serves the authenticated MCP
    /// endpoint.
    #[arg(long, env = "TEMPS_CONSOLE_INGRESS_ADDRESS")]
    pub console_ingress_address: Option<String>,

    /// Forbid applying release updates from the console, permanently for the
    /// lifetime of this process.
    ///
    /// The console also has a Settings toggle for the same thing, but that one
    /// lives in the database and can be switched back on by anyone who can
    /// write settings. This flag cannot: it is set at launch, so an operator
    /// who keeps upgrades under configuration management (or policy) can rule
    /// the API path out entirely. The update banner still appears and still
    /// shows the manual command — only the "Update now" action is refused.
    ///
    /// Also settable with `TEMPS_DISABLE_SELF_UPDATE=true`, for launchers that
    /// can only pass environment variables.
    #[arg(
        long,
        env = "TEMPS_DISABLE_SELF_UPDATE",
        value_parser = crate::commands::parse_bool_setting
    )]
    pub disable_self_update: bool,

    /// Path of this machine's host policy file: the capabilities and Compose
    /// security exceptions it refuses whatever the API is asked (ADR-135).
    ///
    /// Without the flag, /etc/temps/host-policy.toml is read if it exists and
    /// its absence means no restrictions. With the flag, the file must exist.
    /// A file this binary cannot understand in full (a parse error, an unknown
    /// key, capability or Compose check, a newer `version`, or one that group
    /// or others can write) stops the server from starting. The file is read
    /// once: a change takes effect at the next restart. Test one first with
    /// `temps host-policy check`.
    ///
    /// A flag only, with no environment variable: the file itself is the one
    /// place host-level denials live.
    #[arg(long, value_name = "PATH")]
    pub host_policy: Option<PathBuf>,

    /// Before applying pending database migrations, dump the database to
    /// `<data dir>/backups/pre-migration/` so you can roll back to the
    /// previous release, and refuse to migrate if that dump fails.
    ///
    /// Off by default: an upgrade migrates straight away. A restart with
    /// nothing to migrate never takes the backup, so this can stay in a
    /// service unit permanently. Also forwarded to the `temps migrate` run
    /// started by the console's "Update now".
    ///
    /// Also settable with `TEMPS_PRE_MIGRATION_BACKUP=true`.
    #[arg(
        long,
        env = "TEMPS_PRE_MIGRATION_BACKUP",
        value_parser = crate::commands::parse_bool_setting,
        conflicts_with = "skip_pre_migration_backup"
    )]
    pub pre_migration_backup: bool,

    /// No-op, kept so existing service units keep starting: the
    /// pre-migration backup is now off unless `--pre-migration-backup` is
    /// passed.
    #[arg(long, hide = true)]
    pub skip_pre_migration_backup: bool,

    /// Screenshot provider to use: "local" (headless Chrome), "remote", or "noop" (disabled)
    /// Use "noop" on servers without Chrome installed to skip screenshot functionality
    #[arg(long, env = "TEMPS_SCREENSHOT_PROVIDER", value_parser = ["local", "remote", "noop", "disabled", "none"])]
    pub screenshot_provider: Option<String>,

    /// Additional template YAML files to load (can be specified multiple times)
    /// Templates are merged with the bundled defaults; validation errors will prevent startup
    #[arg(long = "templates", env = "TEMPS_ADDITIONAL_TEMPLATES")]
    pub additional_templates: Vec<PathBuf>,

    /// Disable HTTP-to-HTTPS redirect (useful for local development without TLS)
    #[arg(long, env = "TEMPS_DISABLE_HTTPS_REDIRECT")]
    pub disable_https_redirect: bool,

    /// Private/WireGuard IP address of this control plane node.
    /// Worker nodes use this address to reach services (databases, etc.) on the control plane.
    #[arg(long, env = "TEMPS_PRIVATE_ADDRESS")]
    pub private_address: Option<String>,

    /// `ip:port` workers dial for this control plane's end of the WireGuard
    /// mesh. Only used when the cluster runs the managed mesh. Defaults to
    /// `--private-address` on the mesh port; set it when workers reach this
    /// server through a different IP or a forwarded port (NAT). The mesh
    /// still listens on its own port. Must be an IP literal, not a hostname.
    #[arg(long, env = "TEMPS_WG_ENDPOINT", value_parser = parse_wg_endpoint)]
    pub wg_endpoint: Option<std::net::SocketAddr>,

    /// Which halves of the control plane to run in this process.
    ///
    /// `all` (default) runs the proxy (:80/:443) and the console together —
    /// the single-binary control plane. `console` runs only the console so it
    /// can be upgraded independently of the proxy; pair it with a separate
    /// `temps proxy` process (ADR-017 split topology). In `console` mode a
    /// stable `--console-address` / `TEMPS_CONSOLE_ADDRESS` is REQUIRED so the
    /// sibling proxy has a fixed address to forward console traffic to.
    #[arg(long, value_enum, default_value_t = ServeRole::All, env = "TEMPS_ROLE")]
    pub role: ServeRole,

    /// How much of the platform this process runs itself.
    ///
    /// `full` (default) is the single-binary control plane: it runs the
    /// console AND application containers, image builds, managed databases,
    /// agent sandboxes and local backups on this host, and requires a
    /// reachable Docker daemon.
    ///
    /// `control-plane` runs the console, API, proxy and every observability
    /// subsystem, but no workloads: applications run on worker nodes that
    /// joined with `temps join`. Docker is optional, so this profile runs in a
    /// container with no Docker socket mounted. Plugins that only exist to
    /// manage local containers are not constructed at all, and their
    /// background loops never start. `GET /api/platform/features` reports
    /// exactly what the running process provides.
    #[arg(long, value_enum, default_value_t = ServeProfile::Full, env = "TEMPS_SERVE_PROFILE")]
    pub profile: ServeProfile,

    /// Export this server's own traces over OpenTelemetry (OTLP). Disabled
    /// unless `--otel-export` is given; see docs/howto/export-server-traces.
    #[command(flatten)]
    pub otel: crate::otel_export::OtelArgs,

    /// Internal: take over from the `temps serve` that is still running
    /// (ADR-130). Not for operators — a self-update passes it, with the
    /// directory holding that handoff's control socket.
    ///
    /// A process started with it loads its pools, plugins and routing tables
    /// and then WAITS: it binds no listener of its own, runs no scheduler,
    /// takes no leader election and writes nothing until the process it is
    /// taking over from has released them. Starting one by hand would leave a
    /// server that never finishes starting.
    #[arg(long, hide = true, value_name = "DIR")]
    pub successor: Option<PathBuf>,
}

/// Name the flag whose address the public-only listener would collide with,
/// if any. Blank values count as unset.
fn ingress_listener_clash(
    ingress: Option<&str>,
    console: Option<&str>,
    admin: Option<&str>,
) -> Option<&'static str> {
    let ingress = ingress
        .map(str::trim)
        .filter(|address| !address.is_empty())?;
    let same = |other: Option<&str>| other.map(str::trim) == Some(ingress);
    if same(console) {
        Some("--console-address")
    } else if same(admin) {
        Some("--console-admin-address")
    } else {
        None
    }
}

/// Record a setting that a `temps serve` flag changed.
async fn audit_serve_setting(db: &sea_orm::DatabaseConnection, setting: &str) {
    crate::host_audit::record(
        db,
        &crate::host_audit::operations::SettingsUpdatedAudit {
            actor: crate::host_audit::operations::SERVE,
            changed_settings: vec![setting.to_string()],
        },
    )
    .await;
}

/// Save the value a start was given for a multi-node setting. A flag is saved
/// on every start; only one that changes the stored value, read under the lock
/// it is written with, is audited.
async fn save_multi_node_flag(
    config: &temps_config::ConfigService,
    db: &sea_orm::DatabaseConnection,
    setting: &str,
    field: fn(&mut temps_config::MultiNodeSettings) -> &mut Option<String>,
    value: Option<String>,
) -> Result<(), temps_config::ConfigServiceError> {
    let mut changed = false;
    config
        .update_multi_node_settings(|multi_node| {
            let stored = field(multi_node);
            changed = *stored != value;
            *stored = value;
        })
        .await?;
    if changed {
        audit_serve_setting(db, setting).await;
    }
    Ok(())
}

/// `--wg-endpoint` / `TEMPS_WG_ENDPOINT`: a literal `ip:port` other machines
/// can dial, held to the rules a node's endpoint is (no hostnames, no
/// loopback, link-local, multicast or metadata addresses, no port 0).
fn parse_wg_endpoint(value: &str) -> Result<std::net::SocketAddr, String> {
    temps_network::mesh::parse_endpoint(value).map_err(|error| error.to_string())
}

impl ServeCommand {
    /// Run `temps serve` with the OSS-only plugin set.
    pub fn execute(self) -> anyhow::Result<()> {
        self.execute_with_gates(Vec::new(), None, None)
    }

    /// Run `temps serve` with additional plugins registered alongside the
    /// OSS ones. This is the entrypoint used by EE-bundled binaries (per
    /// ADR 0001 §"Extension points exposed by OSS"); pass a fresh
    /// `vec![Box::new(TeamsPlugin::new()), ...]` and the extra plugins are
    /// registered just before `initialize_plugins`, so they observe the
    /// full OSS service registry.
    pub fn execute_with_extra_plugins(
        self,
        extra_plugins: Vec<Box<dyn temps_core::plugin::TempsPlugin>>,
    ) -> anyhow::Result<()> {
        self.execute_with_gates(extra_plugins, None, None)
    }

    /// Run `temps serve` with proxy security gates constructed independently
    /// of console plugin initialization.
    ///
    /// A bundled binary should pass builders for every gate supplied by its
    /// extra plugins. The builders run on the proxy's long-lived runtime before
    /// the console task is spawned, so a slow or failed console cannot delay
    /// deployed application traffic or leave a protected application open.
    /// Existing extra-plugin callers that do not yet pass builders retain the
    /// legacy, fail-closed console handoff until they migrate.
    pub fn execute_with_gates(
        self,
        extra_plugins: Vec<Box<dyn temps_core::plugin::TempsPlugin>>,
        ip_gate_builder: Option<crate::commands::proxy::FallibleProjectIpGateBuilder>,
        request_policy_gate_builder: Option<crate::commands::proxy::RequestPolicyGateBuilder>,
    ) -> anyhow::Result<()> {
        // ADR-135: read once, before anything the policy governs exists. A
        // file that cannot be understood in full stops the server here.
        let host_policy = crate::commands::host_policy::load_for_process(
            self.host_policy.as_deref(),
            "temps serve",
        )?;
        // ADR-142: whether this host may publish ports to the internet. A
        // value that is not a boolean stops the server rather than being read
        // as off.
        temps_core::public_ports::init_process(
            host_policy.denies(temps_host_policy::HostCapability::PublicPorts),
        )
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .log_startup("temps serve");
        // Only this process's own sources: the server never adopts another
        // service definition's URL. Missing, this lists what was checked.
        let database_url = crate::database_url_source::resolve_database_url(
            self.database_url.as_deref(),
            crate::database_url_source::UrlDiscovery::ThisProcess,
        )?
        .into_url();
        let has_extra_plugins = !extra_plugins.is_empty();
        let has_ip_gate_builder = ip_gate_builder.is_some();
        let has_request_policy_gate_builder = request_policy_gate_builder.is_some();
        let use_independent_proxy_gates = independent_proxy_gate_mode(
            has_extra_plugins,
            has_ip_gate_builder,
            has_request_policy_gate_builder,
        )?;
        let runtime_context = Arc::new(temps_core::initialize_process_runtime_context()?.clone());
        if runtime_context.source() == temps_core::ExecutionEnvironmentSource::Legacy {
            warn!(
                legacy_variable = temps_core::LEGACY_DEPLOYMENT_MODE_VARIABLE,
                canonical_variable = temps_core::EXECUTION_ENVIRONMENT_VARIABLE,
                execution_environment = %runtime_context.execution_environment(),
                "Using deprecated execution-environment configuration; migrate to TEMPS_EXECUTION_ENV"
            );
        }

        // Install the rustls crypto provider once at startup, before any
        // dependency (e.g. temps-domains) constructs a rustls client.
        crate::install_crypto_provider();

        // No other process of this user may read this one's environment or
        // memory (`/proc/<pid>/environ`, `/proc/<pid>/mem`, ptrace): it holds
        // the database URL, the encryption key and the Cloud credential.
        // Children reset this on exec, so plugins and builds are unaffected.
        make_process_non_dumpable();

        if self.plugin_launcher.is_some() {
            tracing::warn!(
                "--plugin-launcher (TEMPS_PLUGIN_LAUNCHER) is ignored: a plugin runs only as a Temps service, and Temps starts no plugin executable"
            );
        }

        // Set screenshot provider from CLI flag (takes precedence over env var)
        // This allows: temps serve --screenshot-provider=noop
        if let Some(ref provider) = self.screenshot_provider {
            std::env::set_var("TEMPS_SCREENSHOT_PROVIDER", provider);
            debug!("Screenshot provider set to '{}' from CLI flag", provider);
        }

        // Bridge the optional CLI flag into the env var so ServerConfig::new
        // picks it up regardless of which path the operator used.
        if let Some(ref admin) = self.console_admin_address {
            std::env::set_var("TEMPS_CONSOLE_ADMIN_ADDRESS", admin);
        }
        if let Some(ref ingress) = self.console_ingress_address {
            std::env::set_var("TEMPS_CONSOLE_INGRESS_ADDRESS", ingress);
        }

        // Same bridge for the data directory. `ServerConfig::new` resolves it
        // from TEMPS_DATA_DIR or falls back to ~/.temps, and never saw this
        // flag — so `--data-dir /srv/temps` was silently ignored and the
        // server wrote its encryption key, auth secret, logs and plugin data
        // to the home directory instead. Two instances started with different
        // `--data-dir` values would quietly share one directory.
        if let Some(ref dir) = self.data_dir {
            std::env::set_var("TEMPS_DATA_DIR", dir);
            debug!("Data directory set to '{}' from CLI flag", dir.display());
        }

        // In split (`--role=console`) mode the console must bind a STABLE,
        // known address: the sibling `temps proxy` forwards console/UI traffic
        // to it (proxy `ProxyConfig.console_address`). The default is a random
        // localhost port (`ServerConfig::get_random_console_address`), which a
        // separate proxy process cannot discover — so require it explicitly and
        // fail fast with a clear message rather than binding an ephemeral port
        // the proxy will never find. (In `all` mode the proxy is in-process and
        // reads the resolved address directly, so the random default is fine.)
        if self.role == ServeRole::Console && self.console_address.is_none() {
            anyhow::bail!(
                "`temps serve --role=console` requires a stable console address.\n\n\
                 Set --console-address (or TEMPS_CONSOLE_ADDRESS), e.g. \
                 `--console-address 127.0.0.1:8081`, and point the sibling \
                 `temps proxy --console-address <same>` at it. Without it the \
                 console would bind a random port the proxy process cannot find."
            );
        }

        // The public-only listener exists so that a request may reach the
        // public routes and nothing else. Pointing it at a listener that
        // serves more would quietly remove that guarantee (and fail to bind).
        if let Some(clash) = ingress_listener_clash(
            self.console_ingress_address.as_deref(),
            self.console_address.as_deref(),
            self.console_admin_address.as_deref(),
        ) {
            anyhow::bail!(
                "--console-ingress-address must be an address of its own, but it is the same \
                 as {clash}.\n\nThat listener serves more than the public callback routes, so \
                 requests the admin gate denies would reach it. Give the public-only listener \
                 a separate loopback port, e.g. `--console-ingress-address 127.0.0.1:8082`, or \
                 omit the flag to let `temps serve` pick one."
            );
        }

        // A successor exists to take ports 80/443 over from a process that
        // holds them, which only `--role=all` does. Elsewhere it would wait
        // for a release that can never come.
        if self.successor.is_some() && self.role != ServeRole::All {
            anyhow::bail!(
                "`temps serve --successor` only makes sense with --role=all: a successor takes \
                 the public listeners over from the process that holds them, and in \
                 --role=console those belong to a separate `temps proxy`."
            );
        }
        // ADR-130: a successor holds every listener and background task back
        // until the process it is taking over from has released them. Every
        // ordinary start has them already released, so nothing waits.
        let handoff_attempt = self
            .successor
            .clone()
            .map(self_update::handoff::HandoffPaths::at);
        let handoff_gates = match &handoff_attempt {
            Some(_) => temps_core::HandoffGates::successor(),
            None => temps_core::HandoffGates::standalone(),
        };
        if handoff_gates.is_successor() {
            warn!(
                "Starting as a self-update successor: this process will take ports 80/443 over \
                 from the Temps that is still serving them, and starts nothing of its own until \
                 that process releases it"
            );
        }

        let (effective_proxy_address, effective_proxy_tls_address) = effective_proxy_listeners(
            self.role,
            &self.address,
            self.tls_address.as_deref(),
            self.proxy_address.as_deref(),
            self.proxy_tls_address.as_deref(),
        )?;

        let external_plugin_registry = temps_external_plugins::catalog::RegistryConfig::default();

        let serve_config = crate::server_secrets::checking_for_a_missing_key(
            &database_url,
            std::time::Duration::from_secs(self.database_startup_wait),
            || {
                temps_config::ServerConfig::new(
                    effective_proxy_address,
                    database_url.clone(),
                    effective_proxy_tls_address,
                    self.console_address.clone(),
                )
            },
        )?;
        // ADR-051: the in-process proxy is handed the public-only listener's
        // address directly, so it can live on a random loopback port. A split
        // console only binds one when `--console-ingress-address` names it,
        // because the sibling `temps proxy` could not discover a random port.
        let serve_config = Arc::new(if self.role == ServeRole::Console {
            serve_config
        } else {
            serve_config.with_default_ingress_listener()?
        });
        // Before anything is opened or changed: a key provider this program
        // does not have stops the start here.
        let mut server_keys = crate::key_providers::ServerKeys::new(
            "temps serve",
            &serve_config.data_dir,
            self.data_keys,
        )?;
        if server_keys.provider_name() != temps_core::key_provider::LOCAL_KEY_PROVIDER {
            warn!(
                key_provider = server_keys.provider_name(),
                "The key provider protects the data keys, but this release still encrypts stored \
                 values with the installation key: keep protecting it as before"
            );
        }
        let encryption_service = Arc::new(temps_core::EncryptionService::new(
            &serve_config.encryption_key,
        )?);

        let cookie_crypto = Arc::new(temps_core::CookieCrypto::new(&serve_config.auth_secret)?);

        debug!("Initializing database connection...");
        // THE long-lived runtime for this process. It runs the startup
        // `block_on`s just below, and later the index build, the backfill, the
        // listeners and the console (`rt.spawn` further down). It stays alive
        // until `serve` returns: under `--role=all` that is when pingora stops
        // blocking this thread, and under `--role=console` when the console
        // future it is blocking on finishes.
        //
        // It is deliberately built HERE, *before* the pool, rather than as a
        // second runtime after startup: the pool has to be created on the
        // runtime that will keep driving it. sqlx spawns a pool-maintenance
        // task when the pool is constructed, and every socket the pool opens
        // (`min_connections`, plus the connection migrations run on) registers
        // with the creating runtime's IO driver. A startup-only runtime would
        // leave both stranded -- the maintenance task unpolled and the pooled
        // sockets bound to a driver nothing runs -- and the first query issued
        // from the main runtime would hang forever.
        // Declare the owner before the runtime so the runtime (including all
        // detached plugin tasks) shuts down before the ownership guard drops.
        let _control_plane_owner;
        let rt = tokio::runtime::Runtime::new()?;
        let key_provider = rt.block_on(server_keys.build(&encryption_service))?;
        // Before anything opens a connection: a database that is briefly or
        // slowly unavailable (started alongside this server, a short outage)
        // is waited for here, instead of exiting and letting a supervisor's
        // restart policy turn it into a restart loop.
        rt.block_on(temps_database::wait_for_database(
            &database_url,
            std::time::Duration::from_secs(self.database_startup_wait),
        ))?;
        let bootstrap_stateless = temps_config::bootstrap_stateless_requested()?;
        _control_plane_owner = if bootstrap_stateless {
            stateless::validate_profile(self.profile, self.role)?;
            stateless::validate_scratch_directory(&serve_config.data_dir)?;
            Some(rt.block_on(stateless::ControlPlaneOwner::acquire(&database_url))?)
        } else {
            None
        };
        let db = rt.block_on(connect_server_database(&database_url))?;
        // Before the first encrypted value is read, which stateless mode does
        // to check this installation's identity.
        let data_keys = temps_config::data_keys::DataKeys::new(
            db.clone(),
            encryption_service.clone(),
            key_provider,
        );
        rt.block_on(server_keys.open(&data_keys))?;
        let persisted_mode = rt.block_on(temps_config::installation_mode(db.as_ref()))?;
        if persisted_mode.is_stateless() && !bootstrap_stateless {
            rt.block_on(stateless::reject_local_mode_for_managed_database(
                db.as_ref(),
            ))?;
        }
        let stateless_mode = bootstrap_stateless || persisted_mode.is_stateless();
        let storage_identity = if stateless_mode {
            Some(stateless::storage_identity()?)
        } else {
            None
        };
        let upgrade_probe = if stateless_mode {
            rt.block_on(stateless::preflight_identity(
                db.as_ref(),
                serve_config.as_ref(),
                encryption_service.as_ref(),
                storage_identity
                    .as_ref()
                    .map(|(instance, storage)| (instance.as_str(), storage.as_str())),
            ))?;
            rt.block_on(stateless::prepare_storage())?;
            // Stateless mode follows the same opt-in backup policy; its data
            // dir may be temporary, so copy a dump to durable storage.
            rt.block_on(crate::commands::schema_upgrade::prepare_schema_upgrade(
                db.as_ref(),
                &database_url,
                &serve_config.data_dir,
                crate::commands::schema_upgrade::BackupPolicy::from_flag(self.pre_migration_backup),
            ))?;
            rt.block_on(upgrade_telemetry::run_migrations_reporting_upgrade(
                db.as_ref(),
                &serve_config.data_dir,
            ))?
        } else if handoff_gates.is_successor() {
            // ADR-130 step 3: the process this one is taking over from
            // already applied this binary's migrations with this binary,
            // before it started this process. Running them again would be the
            // first write a successor makes, and a successor writes nothing
            // until it is released.
            info!(
                "Successor start: the previous version already applied this release's \
                 migrations, so none are run here"
            );
            None
        } else {
            // This guard must remain before every migration and startup write.
            // A local process pointed at a stateless-bound database must leave
            // even pending schema/data migrations untouched when it refuses to
            // start.
            rt.block_on(run_local_mode_migrations(
                db.as_ref(),
                &database_url,
                &serve_config.data_dir,
                crate::commands::schema_upgrade::BackupPolicy::from_flag(self.pre_migration_backup),
            ))?
        };
        if let Some((instance_id, storage_identity)) = storage_identity {
            rt.block_on(stateless::verify_identity(
                db.clone(),
                serve_config.clone(),
                encryption_service.as_ref(),
                &instance_id,
                &storage_identity,
            ))?;
        }
        // A successor writes nothing until it is released (ADR-130), and does
        // this then, before anything else.
        let keys_after_handoff = data_keys.clone();
        if !handoff_gates.is_successor() {
            rt.block_on(server_keys.ensure_derivation_key(&data_keys))?;
            rt.block_on(server_keys.audit(&crate::commands::recovery::audit_logger(db.clone())));
        }
        rt.spawn(data_keys.clone().keep_open());
        // From this point onward runtime behavior follows only the durable
        // database binding. The environment value above was consumed solely
        // to bootstrap or authenticate adoption/replacement.
        let stateless_mode = rt
            .block_on(temps_config::installation_mode(db.as_ref()))?
            .is_stateless();
        if bootstrap_stateless && !stateless_mode {
            anyhow::bail!(
                "Stateless bootstrap completed without a persisted installation identity"
            );
        }

        // Update private address setting from CLI flag
        if let Some(ref private_address) = self.private_address {
            info!("Private address set to: {}", private_address);
            let db_for_settings = db.clone();
            let private_addr = private_address.clone();
            let serve_config_for_addr = serve_config.clone();
            rt.block_on(async move {
                let config_service = temps_config::ConfigService::new(
                    serve_config_for_addr,
                    db_for_settings.clone(),
                );
                if let Err(e) = save_multi_node_flag(
                    &config_service,
                    db_for_settings.as_ref(),
                    "multi_node.private_address",
                    |multi_node| &mut multi_node.private_address,
                    Some(private_addr),
                )
                .await
                {
                    tracing::error!("Failed to update private address setting: {}", e);
                }
            });
        }

        // `--wg-endpoint` belongs to the flag: record it, or clear a value an
        // earlier start recorded, so the mesh setup (deployer plugin and
        // `temps network setup-multi-node`) publishes exactly what this
        // process was started with. Written only when it changes.
        {
            let wg_endpoint = self.wg_endpoint.map(|endpoint| endpoint.to_string());
            if let Some(ref endpoint) = wg_endpoint {
                info!(
                    wg_endpoint = %endpoint,
                    "Advertising this WireGuard endpoint to workers"
                );
            }
            let config_service = temps_config::ConfigService::new(serve_config.clone(), db.clone());
            let db_for_audit = db.clone();
            rt.block_on(async move {
                match config_service.get_settings().await {
                    Ok(settings) if settings.multi_node.wg_endpoint == wg_endpoint => {}
                    Ok(_) => {
                        if let Err(e) = save_multi_node_flag(
                            &config_service,
                            db_for_audit.as_ref(),
                            "multi_node.wg_endpoint",
                            |multi_node| &mut multi_node.wg_endpoint,
                            wg_endpoint,
                        )
                        .await
                        {
                            tracing::error!(
                                "Failed to record the --wg-endpoint setting: {}; workers keep \
                                 the previously published WireGuard endpoint",
                                e
                            );
                        }
                    }
                    Err(e) => tracing::error!(
                        "Failed to read settings to record --wg-endpoint: {}; workers keep the \
                         previously published WireGuard endpoint",
                        e
                    ),
                }
            });
        }

        // ADR-045 Amendment 4: before the route table and the proxy, which
        // read the preview domain and the certificate zone once. A successor
        // writes nothing until it is released (ADR-130), so its console does
        // this, before it consumes the file.
        if !handoff_gates.is_successor() {
            let config_service = temps_config::ConfigService::new(serve_config.clone(), db.clone());
            let bootstrap_file = serve_config
                .data_dir
                .join(temps_cloud::CONSOLE_OIDC_BOOTSTRAP_FILENAME);
            rt.block_on(cloud_app_domain::apply(
                &config_service,
                &crate::commands::recovery::audit_logger(db.clone()),
                &bootstrap_file,
            ));
        }

        // ADR-017 Phase 3: record the console's binary version so a sibling
        // standalone `temps proxy` can WARN on version skew during a rolling
        // upgrade. This runs for BOTH ServeRole::All and ServeRole::Console —
        // the role branches happen later, so this single write covers both.
        // Best-effort: skew detection is advisory and must never fail startup.
        //
        // The serve profile is recorded first, on its own: that proxy reads it
        // before it wakes or sleeps a local container (ADR-134). Under
        // `control-plane` a stale `full` left in the row would let it start
        // workloads here, so there a failed write stops the start.
        {
            let db_for_version = db.clone();
            let serve_config_for_version = serve_config.clone();
            let console_version = crate::commands::upgrade::current_version_tag();
            let profile = self.profile;
            rt.block_on(async move {
                let config_service =
                    temps_config::ConfigService::new(serve_config_for_version, db_for_version);
                if let Err(e) = config_service.record_serve_profile(profile.as_str()).await {
                    if !profile.local_workloads_enabled() {
                        return Err(anyhow::anyhow!(
                            "Failed to record the serve profile '{}': {}. A separate `temps proxy` \
                             could still start application containers on this machine. Check the \
                             database and start again.",
                            profile.as_str(),
                            e
                        ));
                    }
                    tracing::warn!(
                        "Failed to record the serve profile: {}. A separate `temps proxy` keeps \
                         following the last recorded profile",
                        e
                    );
                }
                if let Err(e) = config_service
                    .update_setting_field(|settings| {
                        settings.console_version = Some(console_version);
                    })
                    .await
                {
                    tracing::warn!(
                        "Failed to record the console version: {}. A separate `temps proxy` \
                         cannot warn about a version difference",
                        e
                    );
                }
                Ok(())
            })?;
        }

        info!(
            "Starting Temps server on {} and {}",
            self.address,
            self.tls_address
                .as_ref()
                .unwrap_or(&"no tls address".to_string())
        );

        // Services are now available for use
        debug!("Cookie crypto and encryption services initialized");

        // Create the shared job queue FIRST — it is used by route table listeners
        // (to publish RouteTableUpdated) and by the console API (for all other jobs).
        let (queue, _keep_alive_receiver): (Arc<dyn temps_core::JobQueue>, _) = if stateless_mode {
            (
                rt.block_on(temps_queue::DurableBroadcastQueue::create(db.clone(), 1000))?,
                None,
            )
        } else {
            let (queue, receiver) =
                temps_queue::BroadcastQueueService::create_job_queue_arc_with_receiver(1000);
            (queue, Some(receiver))
        };

        // Create shared route table instance (used by both console API and proxy)
        let route_table = Arc::new(temps_proxy::CachedPeerTable::new_with_runtime_context(
            db.clone(),
            runtime_context.clone(),
        ));

        // On a host running its own workloads, the proxy dials a container at
        // its address on its Docker network, skipping Docker's userland proxy
        // or NAT for the published port, once the watcher started below has
        // connected to that address itself. Until then, and wherever the host
        // cannot reach container networks, requests use the published port.
        // Set before the initial route load so the first routes carry it.
        // Only with a daemon on this machine: a remote daemon's container
        // addresses would be dialled here, where they could reach a local
        // service instead of the container. The watcher further requires the
        // daemon to share this host's kernel, which rules out a VM behind a
        // local socket.
        let docker_endpoint = crate::docker_context::docker_endpoint();
        let runs_local_workloads = self.profile.local_workloads_enabled()
            && runtime_context.execution_environment() == temps_core::ExecutionEnvironment::Host;
        if runs_local_workloads && !docker_endpoint.is_local_socket() {
            info!(
                docker_endpoint = %docker_endpoint.describe(),
                "Reaching containers through their published ports: the Docker daemon is not on a local socket"
            );
        }
        let direct_dial = (runs_local_workloads && docker_endpoint.is_local_socket()).then(|| {
            let registry = Arc::new(temps_routes::direct_dial::DirectDialRegistry::new());
            route_table.set_direct_dial(registry.clone());
            registry
        });

        // Resolve Traefik label discovery config here — BEFORE the route table
        // listener's initial load is kicked off below — and tell the route
        // table which Docker network (if any) this process may serve adopted
        // containers from. The watcher itself is started much later (it needs
        // the Docker handle), but the *reader* side has to know from the very
        // first load: without this, previously adopted `traefik_discovered_routes`
        // rows would keep routing after an operator turned discovery off or
        // repointed it at a different network, since nothing would ever delete
        // rows the (now stopped) reconciler owns.
        let traefik_discovery_config =
            temps_deployer::traefik_discovery::TraefikDiscoveryConfig::from_env("temps");
        route_table.set_traefik_discovery_network(
            traefik_discovery_config
                .enabled
                .then(|| traefik_discovery_config.network.clone()),
        );

        // The control-plane resolver's gateway, published by the DNS
        // bootstrap loop and read by the deployer (ADR-024).
        let overlay_dns_slot: temps_dns::OverlayDnsSlot = Arc::new(std::sync::RwLock::new(None));
        // The same gateway, set only while the control plane's internal
        // proxy serves its port 80 and no worker can: where the deployment
        // DNS publisher points the internal names (ADR-104 D3).
        let internal_names_slot: temps_dns::OverlayDnsSlot = Arc::new(std::sync::RwLock::new(None));

        // ADR-012-lite: every successful route_table reload also
        // reconciles internal `<env>.<project>.temps.local` A records,
        // so the L7 routes and the internal DNS zone share one trigger
        // and one source of truth.
        {
            let publisher = Arc::new(
                temps_dns::DeploymentDnsPublisher::new(
                    db.clone(),
                    Arc::new(temps_dns::DnsRegistry::new(db.clone())),
                )
                .with_control_plane_gateway(internal_names_slot.clone()),
            );
            // Which workers are silent is not in the zone: the watch tells
            // every resolver to fetch it again when that changes.
            rt.spawn(self_update::handoff::scoped(
                &handoff_gates,
                "deployment DNS silence watch",
                publisher.clone().run_silence_watch(),
            ));
            route_table.set_on_reload_callback(Arc::new(move || {
                let publisher = publisher.clone();
                Box::pin(async move {
                    if let Err(e) = publisher.reconcile_all().await {
                        tracing::warn!(
                            error = %e,
                            "deployment DNS publisher failed; routes are live but \
                             internal *.temps.local records may be stale"
                        );
                    }
                })
            }));
        }

        // Construct the route-reload machinery now, but DON'T start it yet.
        // We must register the on-demand sleeping-domain callback on the shared
        // route table BEFORE the listener's initial load runs, so the very first
        // load populates sleeping domains and on-demand configs. That callback
        // depends on `on_demand_manager`, which depends on the Docker handle
        // resolved below — so the actual starts happen after that block.
        let route_table_listener = Arc::new(temps_routes::RouteTableListener::new(
            route_table.clone(),
            database_url.clone(),
            queue.clone(),
        ));
        // Keep the project listener alive on the stack so its Drop doesn't abort
        // the background task.
        let project_listener = temps_routes::ProjectChangeListener::new(
            database_url.clone(),
            route_table.clone(),
            queue.clone(),
        );
        // The in-process route reload subscriber: the deterministic, single-node
        // route-reload path. The deploy pipeline publishes Job::ForceRouteReload
        // on this same shared queue after writing current_deployment_id, and this
        // subscriber reloads the route table directly. Unlike the PG LISTEN/NOTIFY
        // path, it has no database connection that can silently wedge between
        // deployments, so a freshly deployed environment is guaranteed to become
        // routable without a manual reload. (NOTIFY is still used to reach remote
        // worker nodes that don't share this queue.) Keep it alive on the stack.
        let route_reload_subscriber =
            temps_routes::RouteReloadSubscriber::new(route_table.clone(), queue.clone());

        // Run non-transactional indexes and the TimescaleDB backfill on this
        // long-lived runtime, detached. Index creation retries with capped
        // backoff until the retention query has its supporting index; the
        // idempotent backfill remains best-effort and never gates proxy bind.
        {
            let index_db = db.clone();
            rt.spawn(self_update::handoff::scoped(
                &handoff_gates,
                "post-migration indexes",
                async move {
                    let mut retry_delay = POST_MIGRATION_INDEX_INITIAL_RETRY;
                    loop {
                        match temps_schema::run_post_migration_indexes(index_db.as_ref()).await {
                            Ok(()) => break,
                            // Retrying cannot fix this one on its own: the operator
                            // has to raise a PostgreSQL setting and restart it. It is
                            // still retried, so it completes once they have.
                            Err(e @ temps_schema::SchemaError::LockSlotsExhausted(_)) => {
                                tracing::error!(
                                    "Post-migration maintenance ran out of PostgreSQL lock slots; \
                                 retrying in {:?}: {}",
                                    retry_delay,
                                    e
                                );
                                tokio::time::sleep(retry_delay).await;
                                retry_delay = next_post_migration_index_retry(retry_delay);
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "Post-migration index build failed; retrying in {:?}: {}",
                                    retry_delay,
                                    e
                                );
                                tokio::time::sleep(retry_delay).await;
                                retry_delay = next_post_migration_index_retry(retry_delay);
                            }
                        }
                    }
                },
            ));

            // Pre-migration audit events are attributed to their vaults in
            // committed batches. Vault audit pages keep the slower read-time
            // enumeration until it completes, so it is retried until then.
            let attribution_db = db.clone();
            rt.spawn(self_update::handoff::scoped(
                &handoff_gates,
                "vault audit attribution backfill",
                async move {
                    let mut retry_delay = POST_MIGRATION_INDEX_INITIAL_RETRY;
                    loop {
                        match temps_schema::run_vault_audit_backfill(attribution_db.as_ref()).await
                        {
                            Ok(summary) => {
                                if summary.batches > 0 {
                                    tracing::info!(
                                    batches = summary.batches,
                                    attributed = summary.attributed,
                                    "Attributed pre-migration audit events to their access vaults"
                                );
                                }
                                break;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    retry_in = ?retry_delay,
                                    error = %e,
                                    "Vault audit attribution backfill failed; vault audit pages \
                                     use the read-time enumeration until it completes"
                                );
                                tokio::time::sleep(retry_delay).await;
                                retry_delay = next_post_migration_index_retry(retry_delay);
                            }
                        }
                    }
                },
            ));

            rt.spawn(access_foundation_backfill(&handoff_gates, db.clone()));
            rt.spawn(env_var_encryption::encrypt_plain_text_env_vars(
                &handoff_gates,
                db.clone(),
                encryption_service.clone(),
            ));
            rt.spawn(
                git_credential_encryption::encrypt_plain_text_git_credentials(
                    &handoff_gates,
                    db.clone(),
                    encryption_service.clone(),
                ),
            );

            let backfill_db = db.clone();
            rt.spawn(self_update::handoff::scoped(
                &handoff_gates,
                "post-migration backfill",
                async move {
                    if let Err(e) =
                        temps_schema::run_post_migration_backfill(backfill_db.as_ref()).await
                    {
                        tracing::warn!(
                            "Post-migration backfill failed (refresh policy will catch up): {}",
                            e
                        );
                    }
                },
            ));
        }

        // Update notifier: shortly after startup, then at the configured
        // interval (two hours by default), check GitHub
        // for a newer release on this install's channel (stable vs beta is
        // inferred from the running version tag). Hits land in this shared
        // slot, which the console registers as a service so the settings API
        // (`GET /settings/update-status`) can drive the web-console upgrade
        // banner. Detached and best-effort — network failures are
        // debug-logged and it never gates startup. Spawned before the role
        // branch so it covers both `--role=all` (this runtime outlives the
        // blocking proxy) and `--role=console` (the console block_on below
        // runs on this same runtime).
        let update_status = Arc::new(temps_core::UpdateStatusSlot::new());
        let update_check_interval = crate::commands::upgrade::configured_update_check_interval();
        rt.spawn(self_update::handoff::scoped(
            &handoff_gates,
            "release update notifier",
            crate::commands::upgrade::update_notifier_loop(
                update_status.clone(),
                update_check_interval,
                Arc::new(temps_config::ConfigService::new(
                    serve_config.clone(),
                    db.clone(),
                )),
            ),
        ));

        // Companion to the notifier above: the notifier says a release exists,
        // this applies it when an admin asks. Constructed here (not in the
        // console) so it resolves the journal of a previous update attempt
        // exactly once per process, before any request can observe it.
        //
        // In split topology (ADR-017) only the CONSOLE process restarts. The
        // sibling `temps proxy` keeps serving :80/:443 on the binary it already
        // exec'd, so the operator has to restart it separately to converge —
        // stated up front rather than discovered as version skew later.
        let self_update_caveat = (self.role == ServeRole::Console)
            .then(|| split_restart::caveat(&topology::console_listener_addresses(&serve_config)));
        // What ends this process, shared by everything in it that serves.
        let exit = exit_signal::ExitSignal::new();
        // Turns true once this process's proxy holds its public listeners;
        // the self-updater waits for it (issue #2251).
        let listeners_bound = temps_proxy::fatal_service::ListenersBound::new();
        // ADR-130: firing this makes this process's Pingora server send its
        // listening sockets to a successor and drain, instead of closing
        // them. Only the self-updater fires it.
        let hand_over_public_listeners = temps_core::ReleaseSignal::pending();
        // Both halves of a handoff bind inside it, so it exists before either
        // needs it. A failure here only costs the zero-downtime path: the
        // capability then reports the handoff as unavailable and updates
        // restart as before.
        let handoff_root = match self_update::handoff::ensure_handoff_root(&serve_config.data_dir) {
            Ok(root) => Some(root),
            Err(error) => {
                warn!(
                    data_dir = %serve_config.data_dir.display(),
                    %error,
                    "Could not create the self-update handoff directory; updates will restart \
                     rather than hand their listeners over"
                );
                None
            }
        };
        // Only a `--role=all` process holds the public sockets, so only it can
        // hand them over.
        // ADR-107 D3: only a proxy in this process can carry a tunnel the
        // control plane runs, so the origin exists for `--role=all` only.
        let tunnel_origin = (self.role == ServeRole::All)
            .then(temps_core::tunnel_origin::ControlPlaneTunnelOrigin::new);
        let handoff_support = (self.role == ServeRole::All)
            .then_some(handoff_root.as_ref())
            .flatten()
            .map(|_| self_update::handoff::HandoffSupport {
                hand_over_public_listeners: hand_over_public_listeners.clone(),
                gates: handoff_gates.clone(),
                data_dir: serve_config.data_dir.clone(),
                tunnel_origin: tunnel_origin.clone(),
            });
        let self_updater = Arc::new(self_update::BinarySelfUpdater::new(
            serve_config.data_dir.clone(),
            self.disable_self_update,
            temps_host_policy::LocalHostPolicy::control_plane(host_policy.clone()),
            self_update_caveat,
            update_status.clone(),
            database_url.clone(),
            self.pre_migration_backup,
            // Only a process that serves the public ports can say whether the
            // update left them serving (issue #2251).
            self_update::PublicListeners {
                addresses: match self.role {
                    ServeRole::All => std::iter::once(self.address.clone())
                        .chain(self.tls_address.clone())
                        .collect(),
                    ServeRole::Console => Vec::new(),
                },
                bound: listeners_bound.clone(),
            },
            handoff_support,
            exit.clone(),
        ));
        // Kept for the handoff driver below, which reads the attempt record
        // the previous process writes on its way out; `params` takes the
        // updater itself.
        let self_updater_after_handoff = self_updater.clone();
        // An update this boot finishes is decided once the public ports
        // answer. On this process's runtime rather than in console startup,
        // which can fail while the proxy keeps serving.
        {
            let self_updater = self_updater.clone();
            rt.spawn(async move { self_updater.confirm_public_listeners().await });
        }

        // Connect to Docker once and share the handle between:
        //   1. OnDemandManager (wake-on-request scale-to-zero)
        //   2. Preview gateway reconciler (workspace preview routing)
        //
        // Both are non-fatal — if Docker is unavailable we log and continue.
        // The proxy server (80/443) MUST come up regardless.
        let docker_handle: Option<Arc<bollard::Docker>> = if self.profile.local_workloads_enabled()
        {
            let docker_rt = tokio::runtime::Runtime::new()?;
            proxy::optional_docker_feature(
                docker_rt.block_on(async {
                    let docker = bollard::Docker::connect_with_defaults()
                        .map_err(|e| anyhow::anyhow!("Docker connect failed: {}", e))?;
                    docker
                        .ping()
                        .await
                        .map_err(|e| anyhow::anyhow!("Docker ping failed: {}", e))?;
                    Ok::<_, anyhow::Error>(docker)
                }),
                "on-demand scale-to-zero and workspace preview gateway",
            )
            .map(Arc::new)
        } else {
            // `--profile control-plane`: nothing downstream of this handle is
            // a control-plane concern. On-demand wake/sleep drives containers
            // on THIS host, the preview gateway is a local container, and
            // Traefik label discovery inspects local containers. Not probing
            // the daemon at all is the point — a probe in a container with no
            // socket is a guaranteed error line on every boot, and everything
            // it would enable is unavailable here regardless.
            info!(
                profile = self.profile.as_str(),
                "Local workloads are disabled: skipping the Docker connection, on-demand \
                 scale-to-zero, the workspace preview gateway and Traefik label discovery. \
                 Applications run on worker nodes joined with `temps join`"
            );
            None
        };

        // The on-demand wake manager is a PROXY-side concern: it watches request
        // activity, sleeps idle containers, and wakes them on the first request
        // through the proxy. In split (`--role=console`) mode the proxy runs in a
        // separate `temps proxy` process that owns its own OnDemandManager
        // (ADR-017 Phase 2), so the console process must NOT construct one — it
        // has no proxy request path to drive it and would start a second, useless
        // idle-sweep task competing to stop containers. Skip it here in console
        // mode; the console's wake API reaches the proxy via PG NOTIFY instead.
        let on_demand_manager: Option<Arc<temps_proxy::on_demand::OnDemandManager>> =
            if self.role == ServeRole::Console {
                None
            } else {
                docker_handle.as_ref().map(|docker| {
                    let docker_runtime = temps_deployer::docker::DockerRuntime::new(
                        docker.clone(),
                        true,
                        "temps".to_string(),
                    );
                    let adapter = proxy::ContainerLifecycleAdapter::new(
                        Arc::new(docker_runtime) as Arc<dyn temps_deployer::ContainerDeployer>,
                        runtime_context.clone(),
                    );
                    Arc::new(temps_proxy::on_demand::OnDemandManager::new(
                        db.clone(),
                        Arc::new(adapter) as Arc<dyn temps_proxy::on_demand::ContainerLifecycle>,
                        queue.clone(),
                        // Control plane has no self node row; its locally-deployed
                        // containers carry node_id=NULL, which is treated as local.
                        // Remote-worker containers (node_id != NULL) are skipped so a
                        // multi-node deployment's wake/sleep no longer reverts on a
                        // failed local start. See issue #126.
                        None,
                    ))
                })
            };

        // Register the on-demand sleeping-domain callback on the shared route
        // table BEFORE starting the listener, so the listener's (background)
        // initial load populates sleeping domains and on-demand configs on the
        // first pass. This replaces the old duplicate `load_routes()` that used
        // to run inside `setup_proxy_server` purely because the callback was
        // registered too late.
        if let Some(ref on_demand_manager) = on_demand_manager {
            let on_demand_for_callback = Arc::clone(on_demand_manager);
            route_table.set_on_sleeping_callback(Arc::new(move |entries, on_demand_configs| {
                on_demand_for_callback.replace_sleeping_domains(entries.into_iter().map(|entry| {
                    (
                        entry.domain,
                        temps_proxy::on_demand::SleepingEnvironmentInfo {
                            environment_id: entry.environment_id,
                            project_id: entry.project_id,
                            deployment_id: entry.deployment_id,
                            wake_timeout_seconds: entry.wake_timeout_seconds,
                        },
                    )
                }));
                // Register on-demand configs so the idle sweep can track awake environments
                for config in on_demand_configs {
                    on_demand_for_callback.register_on_demand_environment(
                        config.environment_id,
                        config.idle_timeout_seconds,
                        config.wake_timeout_seconds,
                    );
                }
                // Signal any requests waiting for routes after a wake
                on_demand_for_callback.notify_route_reloaded();
            }));

            // Start background idle sweep (checks every 60 seconds)
            on_demand_manager
                .start_sweep_task(std::time::Duration::from_secs(60))
                .map_err(|e| anyhow::anyhow!("Failed to spawn on-demand idle sweep thread: {e}"))?;
        }

        // ADR-055 phase 10: one activator per process wakes scale-to-zero
        // targets on their first request and its one sweep (O(targets), every
        // 30 s) puts idle ones back to sleep: on-demand environments whose
        // `workload_mode` is `enforce`. Every other
        // environment keeps the on-demand manager's own path above.
        let activator = Arc::new(temps_workload_activator::Activator::new(
            temps_workload_activator::ActivatorConfig::default(),
        ));
        if let Some(ref on_demand_manager) = on_demand_manager {
            on_demand_manager.attach_activator(activator.clone());
        }
        {
            let _runtime = rt.enter();
            // Detached: it sweeps for the life of the process.
            drop(activator.spawn_sweeper(std::time::Duration::from_secs(30)));
        }
        let local_drivers = Arc::new(temps_workload_plane::LocalDrivers::new(
            local_runtime_drivers(),
        ));

        // NOW start the route-reload machinery. `start_listening` subscribes to
        // PG NOTIFY synchronously and spawns the initial load in the background,
        // so none of these block the proxy bind. The sleeping callback above is
        // already registered, so the first load populates on-demand state.
        let route_table_listener_clone = route_table_listener.clone();
        rt.block_on(async move {
            if let Err(e) = route_table_listener_clone.start_listening().await {
                tracing::error!("Route table listener failed: {}", e);
            }
        });
        rt.block_on(async {
            if let Err(e) = project_listener.start_listening().await {
                tracing::error!("Project change listener failed: {}", e);
            }
        });
        // start() calls tokio::spawn, so it must run inside the runtime context.
        rt.block_on(async { route_reload_subscriber.start() });
        // Pass over replicas on worker nodes that stopped sending heartbeats,
        // in every role: workers' proxies take their routes from this table
        // even when the console runs alone. The proxy starts the same watch
        // for its table; a table runs one, so in `all` mode that is a no-op.
        rt.spawn(self_update::handoff::scoped(
            &handoff_gates,
            "node liveness watch",
            route_table.clone().run_node_liveness_watch(),
        ));

        // Kick off preview gateway reconciliation in the background. This pulls
        // the image (if needed), creates the shared sandbox network, and starts
        // the gateway container. It MUST NOT block proxy startup — workspace
        // previews are a non-critical subsystem.
        if let Some(docker) = docker_handle.clone() {
            let data_dir = self
                .data_dir
                .clone()
                .or_else(|| std::env::var("TEMPS_DATA_DIR").ok().map(PathBuf::from))
                .unwrap_or_else(|| {
                    dirs::home_dir()
                        .unwrap_or_else(|| PathBuf::from("."))
                        .join(".temps")
                });
            temps_ai_agents::preview_gateway::spawn_reconcile(&rt, docker, db.clone(), data_dir);
        }

        if let (Some(docker), Some(registry)) = (docker_handle.clone(), direct_dial) {
            temps_deployer::direct_dial::DirectDialWatcher::new(docker, registry)
                .start(rt.handle());
        }

        // Traefik-label discovery: adopt containers the operator already runs
        // (an existing docker-compose / Coolify / Dokploy stack) into the route
        // table by reading their `traefik.*` labels. Opt-in and OFF by default
        // — it changes routing for workloads that were never deployed through
        // Temps, so it must be an explicit operator decision.
        //
        // It writes `traefik_discovered_routes` rows rather than touching an
        // in-memory table, so the existing route_table_changes NOTIFY path
        // carries every change to the split-mode `temps proxy` process and to
        // every other control plane node. That is also why this only runs here
        // and not in `temps proxy`: one writer per Docker daemon, many readers.
        //
        // The handle built here is handed to the console so
        // `GET /traefik-discovery/status` answers with this process's real
        // state. It is built in EVERY case — including "off" and "Docker
        // unavailable" — because an unconfigured feature must onboard rather
        // than disappear (CLAUDE.md, Feature Discoverability): the endpoint
        // returns `configured: false` plus the reason and the env vars that
        // would enable it.
        let traefik_discovery_handle = {
            use temps_deployer::traefik_discovery::{
                TraefikDiscoveryHandle, TraefikDiscoveryService, ENABLED_ENV,
            };

            // Resolved once, up where the route table is created, so the reader
            // (route table) and the writer (this watcher) can never disagree
            // about which network is in play. Same network `DockerRuntime` is
            // constructed with above, so an operator who only flips the enable
            // flag watches a network the proxy can actually reach.
            let discovery_config = traefik_discovery_config.clone();
            Arc::new(if !self.profile.local_workloads_enabled() {
                TraefikDiscoveryHandle::not_running(
                    discovery_config,
                    "this process runs with `--profile control-plane`, which adopts no local \
                     containers; run Traefik label discovery on the node that owns the \
                     containers",
                )
            } else if !discovery_config.enabled {
                TraefikDiscoveryHandle::not_running(
                    discovery_config,
                    format!("{ENABLED_ENV} is not set to 'true' on this server"),
                )
            } else {
                match docker_handle.clone() {
                    Some(docker) => {
                        let discovery = Arc::new(TraefikDiscoveryService::new(
                            docker,
                            db.clone(),
                            discovery_config,
                            Some(route_table.clone()
                                as Arc<dyn temps_core::route_table::RouteTableRefresher>),
                        ));
                        discovery.clone().start(rt.handle());
                        TraefikDiscoveryHandle::running(discovery)
                    }
                    None => {
                        warn!(
                            "{} is set, but Docker is not reachable from this server — no \
                             containers can be inspected, so Traefik label discovery is not \
                             running",
                            ENABLED_ENV
                        );
                        TraefikDiscoveryHandle::not_running(
                            discovery_config,
                            "Docker is not reachable from this server, so no containers can be \
                             inspected for Traefik labels",
                        )
                    }
                }
            })
        };

        // Build the admin-gate handle up-front so both the console listener
        // and the Pingora proxy see the same source of truth. Env precedence
        // is resolved here; the DB is consulted on first read inside the
        // service (which the console code constructs separately).
        let (admin_gate_service, admin_gate_handle) = rt
            .block_on(admin_gate_service::AdminGateService::new(
                db.clone(),
                &serve_config.admin_allowed_ips,
                &serve_config.admin_allowed_hosts,
                serve_config.admin_trust_forwarded_for,
            ))
            .map_err(|e| anyhow::anyhow!("Failed to initialize admin gate: {}", e))?;
        {
            let snapshot = admin_gate_handle.current();
            info!(
                source = ?snapshot.source,
                allowed_ips = ?snapshot.allowed_nets.iter().map(|n| n.to_string()).collect::<Vec<_>>(),
                allowed_hosts = ?snapshot.allowed_hosts,
                trust_forwarded_for = snapshot.trust_forwarded_for,
                is_noop = snapshot.is_noop(),
                "Admin gate initialized"
            );
        }

        // Converge on out-of-process gate edits here too. A single-binary
        // `temps serve` swaps this handle in-process on save, so the listener
        // is redundant for the common case — but in an HA deployment with
        // several consoles against one database, replica B would otherwise keep
        // enforcing its boot-time allowlist after an operator tightened the
        // gate on replica A. `AdminGateService` is `Clone` and the handle is an
        // `Arc<ArcSwap<_>>`, so this clone writes to the same live handle.
        {
            let listener_service = Arc::new(admin_gate_service.clone());
            let database_url = database_url.clone();
            rt.block_on(async {
                listener_service.start_settings_listener(database_url);
                listener_service.start_open_reminder();
            });
        }

        // Shared retention-resolver slot: constructed ONCE here (before either
        // the console or the proxy bootstraps begin) so both see the same
        // object. The console's ProxyPlugin looks this up via the service
        // registry and swaps in a plugin-provided resolver once one registers;
        // the proxy (started separately below, own isolated plugin context)
        // gets a direct clone as a function parameter since it can never see
        // anything registered in the console's registry. See ADR 0017
        // follow-up: register_services runs in plugin-registration order and
        // the proxy is a wholly separate bootstrap, so neither side can reach
        // the other's service registry — this slot is the one thing shared
        // across both.
        //
        // **Security guardrail — shared-slot pattern:** this cross-context
        // sharing is permissible for `RetentionResolverSlot` only because its
        // sole effect is a per-row metadata value (`retention_days`) with no
        // bearing on request routing, authorization, or connection handling.
        // Do NOT add new objects to this pattern without an explicit security
        // review: any object that influences auth, TLS/cert issuance, IP
        // blocklists, or rate limiting MUST NOT be shared across plugin
        // contexts this way.
        //
        // Default: stamp proxy-log rows from `observability_retention.
        // proxy_logs_days`, refreshed in the background on this long-lived
        // runtime, so the setting governs ClickHouse as it does TimescaleDB.
        let settings_retention = rt.block_on(temps_config::settings_retention_resolver(Arc::new(
            temps_config::ConfigService::new(serve_config.clone(), db.clone()),
        )));
        let retention_resolver_slot = Arc::new(temps_core::RetentionResolverSlot::with_default(
            settings_retention,
        ));

        // See the field doc on `ConsoleApiParams::project_ip_gate_slot` —
        // same shared-slot mechanism and construction site as
        // retention_resolver_slot immediately above, flagged for security
        // review as an explicit exception rather than a second precedent.
        let project_ip_gate_slot = Arc::new(temps_core::ProjectIpGateSlot::new_default());
        let request_policy_gate_slot = Arc::new(temps_core::RequestPolicyGateSlot::new_default());
        // Node 0's network policy view: the enforcer (NetworkPolicyPlugin)
        // writes it, the proxy-owned resolver answers restricted workloads
        // from it. Both run in this process.
        let dns_policy_slot = temps_dns::open_dns_policy_slot();

        // Resolve proxy enforcement before console startup. These builders are
        // the same extension boundary used by standalone `temps proxy`; they
        // may hydrate caches and start refresh loops on this long-lived
        // runtime. Any hydration failure aborts startup instead of serving a
        // protected application with an open/default gate.
        let (independent_project_ip_gate, independent_request_policy_gate) =
            resolve_independent_proxy_gates(
                db.clone(),
                rt.handle(),
                use_independent_proxy_gates,
                ip_gate_builder,
                request_policy_gate_builder,
            )?;
        if use_independent_proxy_gates {
            // Always `Some` in independent mode: either the caller's gate or
            // the built-in project IP access gate.
            if let Some(gate) = independent_project_ip_gate.as_ref() {
                let _ = project_ip_gate_slot.set(Arc::clone(gate));
            } else {
                project_ip_gate_slot.finish_registration();
            }
            if has_request_policy_gate_builder {
                if let Some(gate) = independent_request_policy_gate.as_ref() {
                    let _ = request_policy_gate_slot.set(Arc::clone(gate));
                }
            } else {
                request_policy_gate_slot.finish_registration();
            }
        }

        // Startup outcome of the console, shared with the proxy so a failed
        // start is explained on the console URL instead of a generic 503.
        let console_startup_state =
            Arc::new(temps_core::console_startup::ConsoleStartupState::new());

        // `READY=1` for a `Type=notify` unit, once this process is actually
        // serving: its public listeners under `--role=all`, its console
        // otherwise. A unit that is not `Type=notify` has no NOTIFY_SOCKET and
        // this is a no-op, so it is safe on every existing install (ADR-130
        // phase 4). A successor deliberately sends nothing: the unit is
        // already started, and the notification would come from a process that
        // is not yet the main one.
        if !handoff_gates.is_successor() {
            let listeners_bound = listeners_bound.clone();
            let startup_state = console_startup_state.clone();
            let role = self.role;
            rt.spawn(async move {
                match role {
                    ServeRole::All => {
                        listeners_bound.wait(READY_NOTIFY_DEADLINE).await;
                    }
                    ServeRole::Console => {
                        let deadline = tokio::time::Instant::now() + READY_NOTIFY_DEADLINE;
                        while startup_state.phase()
                            == temps_core::console_startup::ConsolePhase::Starting
                            && tokio::time::Instant::now() < deadline
                        {
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    }
                }
                self_update::handoff::notify::notify_ready();
            });
        }

        // ADR-107 D2: the connectors start here, not in the console — a
        // console that fails to start must not take a tunnel-only install
        // offline. The origin itself was built up with the handoff support,
        // which hands its port to a successor.
        let control_plane_tunnels = tunnel_origin
            .clone()
            .map(temps_ingress::control_plane::ControlPlaneHandle::for_origin);
        if let Some(handle) = control_plane_tunnels.clone() {
            let _runtime = rt.enter();
            tunnel_connectors::start_control_plane_connectors(
                db.clone(),
                encryption_service.clone(),
                route_table.clone(),
                serve_config.data_dir.clone(),
                handle,
            );
        }

        // ADR-115: private addresses the control plane serves itself, on its
        // proxy's own listener, so only with the proxy in this process. The
        // loop is idle until the operator consents.
        let private_ingress = (self.role == ServeRole::All)
            .then(temps_core::private_ingress::ControlPlanePrivateIngress::new);
        if let Some(runtime) = private_ingress.clone() {
            let _runtime = rt.enter();
            private_ingress::start_control_plane_private_ingress(
                db.clone(),
                runtime,
                route_table.clone(),
                self.profile.local_workloads_enabled(),
                docker_handle.clone(),
            );
        } else {
            // ADR-115 D7: nothing in this process serves node 0's private
            // addresses, so a report an earlier single-process run left is
            // not true now. Forget it, so no plan offers its listener.
            match rt.block_on(
                temps_ingress::control_plane_private::forget_control_plane_report(db.as_ref()),
            ) {
                Ok(0) => {}
                Ok(_) => info!(
                    "the console runs without the proxy; forgot node 0's private listener report"
                ),
                Err(error) => warn!(
                    %error,
                    "could not forget node 0's private listener report; plans may still offer it"
                ),
            }
        }

        // Build the console params once; both roles consume them.
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let params = console::ConsoleApiParams {
            upgrade_probe,
            db: db.clone(),
            config: serve_config.clone(),
            cookie_crypto: cookie_crypto.clone(),
            encryption_service: encryption_service.clone(),
            data_keys: Arc::new(data_keys.clone()),
            route_table: route_table.clone(),
            runtime_context: runtime_context.clone(),
            queue: queue.clone(),
            ready_signal: Some(ready_tx),
            additional_templates: self.additional_templates.clone(),
            on_demand_waker: on_demand_manager
                .clone()
                .map(|m| m as Arc<dyn temps_core::OnDemandWaker>),
            activator: activator.clone(),
            local_drivers,
            extra_plugins,
            admin_gate_service: Some(admin_gate_service),
            admin_gate_handle: Some(admin_gate_handle.clone()),
            retention_resolver_slot: retention_resolver_slot.clone(),
            project_ip_gate_slot: project_ip_gate_slot.clone(),
            request_policy_gate_slot: request_policy_gate_slot.clone(),
            overlay_dns_slot: overlay_dns_slot.clone(),
            dns_policy_slot: dns_policy_slot.clone(),
            update_status,
            self_updater,
            host_policy: host_policy.clone(),
            traefik_discovery: traefik_discovery_handle,
            external_plugin_registry,
            profile: self.profile,
            control_plane_process: Arc::new(topology::control_plane_process(
                self.role,
                &serve_config,
            )),
            startup_state: console_startup_state.clone(),
            control_plane_tunnels,
            control_plane_private_ingress: private_ingress.clone(),
            exit: exit.clone(),
            // ADR-130: the console's own listeners, the node API on the mesh
            // and the plugins' background work are all sequenced through
            // these, rather than having the console's future dropped
            // underneath them.
            handoff_gates: handoff_gates.clone(),
        };

        if self.role == ServeRole::Console {
            // Split topology (ADR-017): run ONLY the console. The proxy lives in a
            // separate `temps proxy` process, so we never bind :80/:443 here. The
            // console future runs to completion on the main runtime and IS the
            // blocking foreground task (mirroring how the proxy blocks in `all`
            // mode). This is what makes the console independently restartable:
            // killing/upgrading this process leaves the sibling proxy — and all
            // production traffic on :80/:443 — untouched.
            //
            // The route-table listeners started above still run so this process's
            // CachedPeerTable stays warm (used by the console's own routing
            // views), but the authoritative table that serves production traffic
            // is the one in the proxy process, kept fresh over PG NOTIFY.
            info!(
                "Starting in split mode: console only (proxy runs as a separate \
                 `temps proxy` process). Health: GET {}/readyz",
                serve_config.console_address
            );
            // The host's cpu/memory/disk/network series for the Server page.
            // The proxy samples them only when it shares this process, and a
            // console-only deployment (a hosted control plane) runs no proxy
            // at all, so this process owns them in split topology.
            {
                let config_service = Arc::new(temps_config::ConfigService::new(
                    serve_config.clone(),
                    db.clone(),
                ));
                let serve_config = serve_config.clone();
                let db = db.clone();
                rt.spawn(async move {
                    let store = temps_proxy::service::metrics_sampler::build_metrics_store(
                        &config_service,
                        &serve_config,
                        db,
                    )
                    .await;
                    temps_metrics::NodeMetricsSampler::with_scope(
                        store,
                        config_service,
                        serve_config.data_dir.clone(),
                        temps_metrics::NodeMetricsScope::Host,
                    )
                    .run()
                    .await;
                });
            }
            let result = rt.block_on(async move {
                start_console_api(params).await.map_err(|e| {
                    tracing::error!("❌ Console API failed: {}", e);
                    tracing::error!("Error details: {:?}", e);
                    e
                })
            });
            return exit.leave(rt, result);
        }

        // Single-binary mode (`--role=all`, the default): start the console in
        // the background (non-blocking) and let the proxy block the main thread.
        //
        // The proxy does NOT wait for the console to be ready. This ensures that
        // deployed applications remain reachable even if console initialization
        // fails (e.g. Docker check, GeoIP validation, plugin init). Console API
        // requests will get connection-refused until the console finishes starting,
        // but that is far better than all proxied traffic being down.
        let failure_state = console_startup_state.clone();
        let console_url = serve_config.console_address.clone();
        // ADR-130: in a successor this does not start until the process being
        // taken over from has closed its own console listeners. Everything a
        // successor must not do before then — binding the console, admin and
        // public-only listeners, registering plugins' schedulers, taking a
        // leader election, writing a row — happens inside `start_console_api`,
        // so this one gate covers all of it.
        rt.spawn(self_update::handoff::gated(
            &handoff_gates,
            "console listeners and plugins",
            async move {
                match start_console_api(params).await {
                    Ok(()) => {
                        info!("Console API server exited normally");
                    }
                    Err(e) => {
                        let failure = startup_failure::summarize(&e);
                        tracing::error!("❌ Console API failed to start: {}", e);
                        tracing::error!("Error details: {:?}", e);
                        tracing::error!(
                            check = failure.check.code(),
                            summary = %failure.summary,
                            console_address = %console_url,
                            "The console management UI will not be available. \
                             Proxied traffic to deployed applications is NOT affected. Requests \
                             routed to the console get a status page with this cause (details \
                             only for loopback and admin-allowed clients)."
                        );
                        failure_state.record_failure(failure);
                    }
                }
            },
        ));

        // Legacy extra-plugin callers without explicit builders still rely on
        // console plugin discovery to fill the slots. Keep that compatibility
        // wait bounded. Both slots remain fail-closed if discovery fails or
        // hangs, so the timeout cannot turn a protected application public.
        if !use_independent_proxy_gates && !handoff_gates.is_successor() {
            match rt.block_on(async {
                tokio::time::timeout(PROJECT_IP_GATE_STARTUP_GRACE, ready_rx).await
            }) {
                Ok(Ok(())) => {
                    info!(
                        "✅ Plugin init complete — any project IP gate a policy plugin \
                     installed is in place before the proxy starts serving"
                    );
                }
                Ok(Err(_)) => {
                    tracing::error!(
                        "❌ Console plugin initialization failed — check error logs above. \
                     Starting the proxy anyway (proxied traffic to deployed applications \
                     is not held hostage by a console failure). Security policy discovery \
                     remains pending and therefore fails closed."
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        "⏳ Console plugin initialization did not complete within {:?} — this \
                     should not happen in normal operation (it means a plugin's own \
                     initialize() is hung, not merely that console startup is slow). \
                     Starting the proxy anyway rather than blocking indefinitely. Security \
                     policy discovery remains pending and therefore fails closed.",
                        PROJECT_IP_GATE_STARTUP_GRACE
                    );
                }
            }
        } else if handoff_gates.is_successor() {
            // A successor's console has not started yet by design, so waiting
            // for its plugins would deadlock the boot: the release that starts
            // them comes after this process is at the socket handoff. The
            // slots stay fail-closed meanwhile, exactly as the timeout path
            // leaves them.
            debug!("Successor start: not waiting for console plugin initialization");
        } else {
            debug!("Proxy security gates initialized independently of console plugins");
        }

        // ADR-130 steps 3 to 6: tell the process being taken over from when
        // this one is at the socket handoff, and hold everything else back
        // until it has released its listeners. Started before the proxy, which
        // blocks this thread from here on.
        let at_the_socket = std::sync::Arc::new(tokio::sync::Notify::new());
        // What the previous version holds that this process cannot work out
        // from its own arguments. Empty on an ordinary start.
        let inherited_listeners = handoff_attempt
            .as_ref()
            .map(self_update::handoff::InheritedListeners::read)
            .unwrap_or_default();
        crate::inherited_sockets::adopt_handed_over(&inherited_listeners.console_sockets);
        if let Some(paths) = handoff_attempt.clone() {
            let gates = handoff_gates.clone();
            let at_the_socket = at_the_socket.clone();
            let startup_state = console_startup_state.clone();
            let self_updater_after_handoff = self_updater_after_handoff.clone();
            rt.spawn(async move {
                let serving = async move {
                    // "Serving" means this process's own listeners are up, not
                    // merely that the gate opened: the console binds them, and
                    // a console that failed to start is as decided as one that
                    // succeeded.
                    loop {
                        match startup_state.phase() {
                            temps_core::console_startup::ConsolePhase::Starting => {
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await
                            }
                            _ => return,
                        }
                    }
                };
                let first_writes =
                    server_keys.ensure_derivation_key_after_handoff(keys_after_handoff);
                match self_update::handoff::run_successor(
                    &paths,
                    &gates,
                    at_the_socket,
                    first_writes,
                    serving,
                )
                .await
                {
                    Ok(()) => {
                        // The previous process wrote the attempt record on its
                        // way out; read it so the console reports this update
                        // instead of the one before it.
                        self_updater_after_handoff.refresh_last_attempt();
                        self_updater_after_handoff.confirm_public_listeners().await;
                    }
                    Err(reason) => {
                        tracing::error!(
                            reason = %reason,
                            "The self-update handoff did not complete; this process holds the \
                             public listeners but was never released, so it is exiting for the \
                             supervisor to start a normal one"
                        );
                        std::process::exit(self_update::RESTART_EXIT_CODE);
                    }
                }
            });
        }

        info!("Starting proxy server...");

        // Start proxy server (this will block until shutdown)
        let result = start_proxy_server(
            db,
            self.address.clone(),
            self.tls_address.clone(),
            cookie_crypto.clone(),
            encryption_service.clone(),
            database_url.clone(),
            route_table,
            serve_config.clone(),
            self.disable_https_redirect,
            on_demand_manager,
            Some(admin_gate_handle),
            retention_resolver_slot as Arc<dyn temps_core::RetentionResolver>,
            project_ip_gate_slot as Arc<dyn temps_core::ProjectIpGate>,
            request_policy_gate_slot as Arc<dyn temps_core::RequestPolicyGate>,
            overlay_dns_slot,
            internal_names_slot,
            Some(dns_policy_slot),
            docker_handle,
            self.profile.local_workloads_enabled(),
            console_startup_state,
            tunnel_origin,
            private_ingress,
            listeners_bound,
            proxy::ProxyHandoff {
                gates: handoff_gates.clone(),
                hand_over_public_listeners,
                // Both halves name the same socket. The predecessor only
                // sends to it when an update fires the signal above; a
                // successor receives on it instead of binding (ADR-130).
                graceful_upgrade: handoff_root.map(|_| temps_proxy::GracefulUpgrade {
                    receive: handoff_gates.is_successor(),
                    socket_path: self_update::handoff::upgrade_socket(&serve_config.data_dir)
                        .display()
                        .to_string(),
                    before_receive: handoff_gates.is_successor().then(|| {
                        std::sync::Arc::new(move || at_the_socket.notify_one())
                            as std::sync::Arc<dyn Fn() + Send + Sync>
                    }),
                    inherited_tunnel_origin: inherited_listeners.tunnel_origin,
                }),
                exit: exit.clone(),
            },
        );
        exit.leave(rt, result)
    }
}

/// Runtime drivers this binary adds on the control plane next to the node
/// driver (ADR-055 phase 10). None today.
fn local_runtime_drivers() -> Vec<Arc<dyn temps_workload::RuntimeDriver>> {
    Vec::new()
}

#[cfg(test)]
mod ingress_listener_tests {
    use super::ingress_listener_clash;

    #[test]
    fn a_dedicated_ingress_address_does_not_clash() {
        assert_eq!(
            ingress_listener_clash(
                Some("127.0.0.1:8082"),
                Some("127.0.0.1:8081"),
                Some("127.0.0.1:9001")
            ),
            None
        );
        assert_eq!(
            ingress_listener_clash(None, Some("127.0.0.1:8081"), None),
            None
        );
        assert_eq!(ingress_listener_clash(Some("  "), Some("  "), None), None);
    }

    // Reusing the console listener is what let gate-denied requests reach
    // authenticated MCP in dual-listener mode.
    #[test]
    fn reusing_the_console_or_admin_listener_is_refused() {
        assert_eq!(
            ingress_listener_clash(
                Some("127.0.0.1:8081"),
                Some("127.0.0.1:8081"),
                Some("127.0.0.1:9001")
            ),
            Some("--console-address")
        );
        assert_eq!(
            ingress_listener_clash(
                Some(" 127.0.0.1:9001 "),
                Some("127.0.0.1:8081"),
                Some("127.0.0.1:9001")
            ),
            Some("--console-admin-address")
        );
    }
}

#[cfg(test)]
mod serve_profile_tests {
    use super::*;
    use clap::Parser;
    use sea_orm::{DatabaseBackend, MockDatabase};

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        serve: ServeCommand,
    }

    fn parse(args: &[&str]) -> ServeCommand {
        let mut argv = vec!["temps", "--database-url", "postgres://localhost/temps"];
        argv.extend_from_slice(args);
        TestCli::try_parse_from(argv)
            .expect("serve arguments should parse")
            .serve
    }

    #[test]
    fn database_startup_wait_defaults_to_a_bounded_wait_and_is_configurable() {
        assert_eq!(parse(&[]).database_startup_wait, 120);
        assert_eq!(
            parse(&["--database-startup-wait", "600"]).database_startup_wait,
            600
        );
        assert_eq!(
            parse(&["--database-startup-wait", "0"]).database_startup_wait,
            0
        );
    }

    /// Parses `ServeCommand` with `env` standing in for the process
    /// environment. The real argument definitions (parser, action, conflicts)
    /// are used; only the env variable *name* is swapped for one unique to
    /// `case`, so tests neither touch real `TEMPS_*` variables nor race with
    /// other tests parsing the same command in parallel.
    fn parse_with_env(
        case: &str,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Result<ServeCommand, clap::Error> {
        use clap::{Args, FromArgMatches};
        let mut command = ServeCommand::augment_args(clap::Command::new("temps"));
        let mut names = Vec::new();
        for (arg, value) in env {
            let name = format!("TEMPS_TEST_{case}_{arg}").to_uppercase();
            std::env::set_var(&name, value);
            // clap wants a 'static name; leaking a test-only string is harmless.
            let leaked: &'static str = Box::leak(name.clone().into_boxed_str());
            command = command.mut_arg(*arg, move |a| a.env(leaked));
            names.push(name);
        }
        let mut argv = vec!["temps", "--database-url", "postgres://localhost/temps"];
        argv.extend_from_slice(args);
        let result = command
            .try_get_matches_from(argv)
            .and_then(|matches| ServeCommand::from_arg_matches(&matches));
        for name in names {
            std::env::remove_var(name);
        }
        result
    }

    #[test]
    fn self_update_and_backup_env_vars_are_the_documented_names() {
        use clap::CommandFactory;
        let command = TestCli::command();
        let env_of = |id: &str| {
            command
                .get_arguments()
                .find(|arg| arg.get_id() == id)
                .and_then(|arg| arg.get_env())
                .map(|name| name.to_string_lossy().into_owned())
        };
        assert_eq!(
            env_of("disable_self_update").as_deref(),
            Some("TEMPS_DISABLE_SELF_UPDATE")
        );
        assert_eq!(
            env_of("pre_migration_backup").as_deref(),
            Some("TEMPS_PRE_MIGRATION_BACKUP")
        );
        // The retired no-op flag stays CLI-only.
        assert_eq!(env_of("skip_pre_migration_backup"), None);
    }

    #[test]
    fn wg_endpoint_reads_the_flag_or_its_env_var() {
        assert_eq!(
            parse_with_env("wge_unset", &[], &[])
                .expect("parses")
                .wg_endpoint,
            None
        );
        assert_eq!(
            parse_with_env("wge_flag", &[], &["--wg-endpoint", "157.180.96.48:20517"])
                .expect("parses")
                .wg_endpoint,
            Some("157.180.96.48:20517".parse().unwrap())
        );
        assert_eq!(
            parse_with_env("wge_env", &[("wg_endpoint", "203.0.113.7:4000")], &[])
                .expect("parses")
                .wg_endpoint,
            Some("203.0.113.7:4000".parse().unwrap())
        );
    }

    #[test]
    fn wg_endpoint_rejects_hostnames_and_undialable_addresses() {
        let error = match parse_with_env(
            "wge_host",
            &[],
            &["--wg-endpoint", "plane.example.com:20517"],
        ) {
            Ok(_) => panic!("a hostname must be refused"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("a hostname is not accepted"), "{error}");
        for bad in [
            "157.180.96.48",
            "127.0.0.1:20517",
            "0.0.0.0:51820",
            "157.180.96.48:0",
        ] {
            assert!(
                parse_with_env("wge_bad", &[], &["--wg-endpoint", bad]).is_err(),
                "{bad} must be refused"
            );
        }
    }

    #[test]
    fn wg_endpoint_env_var_mirrors_the_agent() {
        use clap::CommandFactory;
        let command = TestCli::command();
        let env = command
            .get_arguments()
            .find(|arg| arg.get_id() == "wg_endpoint")
            .and_then(|arg| arg.get_env())
            .map(|name| name.to_string_lossy().into_owned());
        assert_eq!(env.as_deref(), Some("TEMPS_WG_ENDPOINT"));
    }

    #[test]
    fn disable_self_update_defaults_to_off_when_nothing_is_set() {
        let serve = parse_with_env("dsu_unset", &[], &[]).expect("parses");
        assert!(!serve.disable_self_update);
    }

    #[test]
    fn disable_self_update_reads_its_env_var() {
        for (value, expected) in [
            ("true", true),
            ("TRUE", true),
            ("1", true),
            ("yes", true),
            ("on", true),
            ("false", false),
            ("False", false),
            ("0", false),
            ("no", false),
            ("off", false),
            ("", false),
        ] {
            let serve = parse_with_env("dsu_value", &[("disable_self_update", value)], &[])
                .unwrap_or_else(|e| panic!("TEMPS_DISABLE_SELF_UPDATE={value:?} must parse: {e}"));
            assert_eq!(
                serve.disable_self_update, expected,
                "TEMPS_DISABLE_SELF_UPDATE={value:?}"
            );
        }
    }

    #[test]
    fn disable_self_update_rejects_an_unrecognised_env_value() {
        let error = match parse_with_env("dsu_invalid", &[("disable_self_update", "disabled")], &[])
        {
            Ok(_) => panic!("an unrecognised value must not silently become true"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("--disable-self-update"), "{error}");
        assert!(error.contains("'disabled' is not a boolean"), "{error}");
    }

    #[test]
    fn disable_self_update_flag_still_works_and_wins_over_a_false_env() {
        assert!(
            parse_with_env("dsu_flag", &[], &["--disable-self-update"])
                .expect("flag parses")
                .disable_self_update
        );
        assert!(
            parse_with_env(
                "dsu_flag_env_false",
                &[("disable_self_update", "false")],
                &["--disable-self-update"],
            )
            .expect("flag parses next to a false env value")
            .disable_self_update
        );
    }

    #[test]
    fn pre_migration_backup_defaults_to_off_when_nothing_is_set() {
        let serve = parse_with_env("pmb_unset", &[], &[]).expect("parses");
        assert!(!serve.pre_migration_backup);
        assert!(!serve.skip_pre_migration_backup);
    }

    #[test]
    fn pre_migration_backup_reads_its_env_var() {
        for (value, expected) in [
            ("true", true),
            ("1", true),
            ("false", false),
            ("0", false),
            ("", false),
        ] {
            let serve = parse_with_env("pmb_value", &[("pre_migration_backup", value)], &[])
                .unwrap_or_else(|e| panic!("TEMPS_PRE_MIGRATION_BACKUP={value:?} must parse: {e}"));
            assert_eq!(
                serve.pre_migration_backup, expected,
                "TEMPS_PRE_MIGRATION_BACKUP={value:?}"
            );
        }
    }

    #[test]
    fn pre_migration_backup_rejects_an_unrecognised_env_value() {
        let error =
            match parse_with_env("pmb_invalid", &[("pre_migration_backup", "sometimes")], &[]) {
                Ok(_) => panic!("an unrecognised value must not silently become true"),
                Err(error) => error.to_string(),
            };
        assert!(error.contains("--pre-migration-backup"), "{error}");
        assert!(error.contains("'sometimes' is not a boolean"), "{error}");
    }

    #[test]
    fn pre_migration_backup_flag_still_works() {
        assert!(
            parse_with_env("pmb_flag", &[], &["--pre-migration-backup"])
                .expect("flag parses")
                .pre_migration_backup
        );
    }

    #[test]
    fn retired_skip_flag_alone_still_parses_and_conflicts_with_the_backup_env_var() {
        // Existing units that pass the no-op flag keep starting by itself.
        let serve = parse_with_env("pmb_skip", &[], &["--skip-pre-migration-backup"])
            .expect("old flag parses");
        assert!(serve.skip_pre_migration_backup);
        assert!(!serve.pre_migration_backup);
        // clap counts an env-sourced value as present for `conflicts_with`,
        // so the retired flag next to the env var is refused exactly like it
        // is next to `--pre-migration-backup` -- with a message naming both.
        for value in ["true", "false"] {
            let error = match parse_with_env(
                "pmb_skip_env",
                &[("pre_migration_backup", value)],
                &["--skip-pre-migration-backup"],
            ) {
                Ok(_) => panic!("TEMPS_PRE_MIGRATION_BACKUP={value} must conflict with the flag"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("--skip-pre-migration-backup"), "{error}");
            assert!(error.contains("--pre-migration-backup"), "{error}");
        }
    }

    /// Database for tests that resolve the built-in project IP gate: at
    /// startup it reads the change-feed head, then loads
    /// `project_ip_access_rules`; an empty table means no project has a
    /// policy.
    fn db_with_no_ip_rules() -> Arc<temps_database::DbConnection> {
        let head =
            std::collections::BTreeMap::from([("revision", sea_orm::Value::BigInt(Some(0)))]);
        Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![head]])
                .append_query_results(
                    [Vec::<temps_entities::project_ip_access_rules::Model>::new()],
                )
                .into_connection(),
        )
    }

    #[test]
    fn independent_gate_builder_failure_aborts_before_console_startup() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime should start");
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let error = resolve_independent_proxy_gates(
            db,
            runtime.handle(),
            true,
            Some(Box::new(|_, _| {
                Err(anyhow::anyhow!("protected policy snapshot unavailable"))
            })),
            None,
        )
        .err()
        .expect("a failed gate hydration must abort startup");

        let rendered = error.to_string();
        assert!(rendered.contains("proxy project IP gate"), "{rendered}");
        assert!(rendered.contains("snapshot unavailable"), "{rendered}");
    }

    #[test]
    fn extra_plugins_reject_each_partial_gate_builder_combination() {
        for (has_ip_gate, has_request_gate) in [(true, false), (false, true)] {
            let error = independent_proxy_gate_mode(true, has_ip_gate, has_request_gate)
                .expect_err("partial security gate builders must be rejected");
            assert!(error.to_string().contains("requires both"), "{error}");
        }
    }

    #[test]
    fn request_policy_builder_failure_aborts_before_console_startup() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime should start");
        let db = db_with_no_ip_rules();
        let error = resolve_independent_proxy_gates(
            db,
            runtime.handle(),
            true,
            None,
            Some(Box::new(|_, _| {
                Err(anyhow::anyhow!("firewall snapshot unavailable"))
            })),
        )
        .err()
        .expect("a failed request gate hydration must abort startup");

        let rendered = error.to_string();
        assert!(rendered.contains("proxy request policy gate"), "{rendered}");
        assert!(rendered.contains("snapshot unavailable"), "{rendered}");
    }

    #[test]
    fn oss_proxy_gates_are_ready_without_console_initialization() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime should start");
        let db = db_with_no_ip_rules();
        let (ip_gate, request_gate) =
            resolve_independent_proxy_gates(db, runtime.handle(), true, None, None)
                .expect("OSS gates should resolve synchronously");

        assert!(ip_gate.expect("OSS IP gate should be present").is_allowed(
            1,
            1,
            "203.0.113.10".parse().expect("valid test IP")
        ));
        let context = temps_core::RequestPolicyContext {
            project_id: 1,
            environment_id: 1,
            method: "GET",
            path: "/",
            host: "app.example.test",
            client_ip: None,
        };
        assert!(matches!(
            request_gate
                .expect("OSS request gate should be present")
                .evaluate(&context),
            temps_core::RequestPolicyDecision::Continue
        ));
    }

    struct DenyRequests;

    impl temps_core::RequestPolicyGate for DenyRequests {
        fn evaluate(
            &self,
            _context: &temps_core::RequestPolicyContext<'_>,
        ) -> temps_core::RequestPolicyDecision {
            temps_core::RequestPolicyDecision::Deny {
                reason: "test policy",
                rule_id: Some(7),
                revision: Some(3),
            }
        }
    }

    #[test]
    fn custom_request_policy_remains_enforced_without_console_initialization() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime should start");
        let db = db_with_no_ip_rules();
        let (_, request_gate) = resolve_independent_proxy_gates(
            db,
            runtime.handle(),
            true,
            None,
            Some(Box::new(|_, _| Ok(Arc::new(DenyRequests)))),
        )
        .expect("custom gate should initialize");
        let slot = temps_core::RequestPolicyGateSlot::new_default();
        assert!(slot.set(request_gate.expect("custom request gate should be present")));
        let context = temps_core::RequestPolicyContext {
            path: "/private",
            method: "GET",
            host: "app.example.test",
            project_id: 1,
            environment_id: 1,
            client_ip: None,
        };

        assert!(matches!(
            temps_core::RequestPolicyGate::evaluate(&slot, &context),
            temps_core::RequestPolicyDecision::Deny {
                rule_id: Some(7),
                ..
            }
        ));
        assert!(!slot.supports_worker_ingress());
    }

    #[test]
    fn finalized_open_policy_supports_worker_ingress() {
        let slot = temps_core::RequestPolicyGateSlot::new_default();
        slot.finish_registration();
        assert!(slot.supports_worker_ingress());
    }

    #[test]
    fn profile_defaults_to_full() {
        // The default must stay `full`: every existing install starts
        // `temps serve` with no `--profile` and expects to run workloads.
        assert_eq!(parse(&[]).profile, ServeProfile::Full);
    }

    #[test]
    fn profile_accepts_kebab_case_control_plane() {
        assert_eq!(
            parse(&["--profile", "control-plane"]).profile,
            ServeProfile::ControlPlane
        );
    }

    #[test]
    fn profile_accepts_explicit_full() {
        assert_eq!(parse(&["--profile", "full"]).profile, ServeProfile::Full);
    }

    #[test]
    fn unknown_profile_is_rejected() {
        let parsed = TestCli::try_parse_from([
            "temps",
            "--database-url",
            "postgres://localhost/temps",
            "--profile",
            "controlplane",
        ]);

        let rendered = match parsed {
            Ok(_) => panic!("an unrecognised profile must not be accepted"),
            Err(error) => error.to_string(),
        };
        assert!(rendered.contains("control-plane"), "{rendered}");
    }

    #[test]
    fn profile_is_independent_of_role() {
        // A control-plane-profile process still binds :80/:443 by default:
        // applications on worker nodes are reached through this proxy.
        let parsed = parse(&["--profile", "control-plane"]);
        assert_eq!(parsed.role, ServeRole::All);
    }

    #[test]
    fn monolith_uses_its_bound_proxy_listeners() {
        assert_eq!(
            effective_proxy_listeners(
                ServeRole::All,
                "0.0.0.0:8080",
                Some("0.0.0.0:8443"),
                None,
                None,
            )
            .expect("monolith listeners are self-contained"),
            ("0.0.0.0:8080".to_string(), Some("0.0.0.0:8443".to_string()))
        );
    }

    #[test]
    fn split_console_uses_explicit_sibling_proxy_listeners() {
        assert_eq!(
            effective_proxy_listeners(
                ServeRole::Console,
                "127.0.0.1:8085",
                None,
                Some("127.0.0.1:8080"),
                Some("127.0.0.1:8443"),
            )
            .expect("split proxy listeners are explicit"),
            (
                "127.0.0.1:8080".to_string(),
                Some("127.0.0.1:8443".to_string())
            )
        );
    }

    #[test]
    fn split_console_rejects_missing_sibling_proxy_address() {
        let error =
            effective_proxy_listeners(ServeRole::Console, "127.0.0.1:8085", None, None, None)
                .expect_err("split console must not use its parked address for probes");
        assert!(error.to_string().contains("--proxy-address"));
    }

    #[test]
    fn only_the_full_profile_runs_local_workloads() {
        assert!(ServeProfile::Full.local_workloads_enabled());
        assert!(!ServeProfile::ControlPlane.local_workloads_enabled());
    }

    #[test]
    fn profile_identifiers_match_the_shared_constants() {
        // These strings are served by `GET /api/platform/features`, so they
        // must not drift from the values temps-core publishes.
        assert_eq!(ServeProfile::Full.as_str(), temps_core::PROFILE_FULL);
        assert_eq!(
            ServeProfile::ControlPlane.as_str(),
            temps_core::PROFILE_CONTROL_PLANE
        );
    }
}

#[cfg(test)]
mod multi_node_flag_tests {
    use super::*;
    use crate::host_audit::tests::{host_rows, test_db};

    /// The start's own view of the settings is cached; what is recorded is
    /// what its write changed in the row.
    #[tokio::test]
    async fn a_flag_is_recorded_when_it_changes_what_is_stored_by_then() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let mut config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            test_db.database_url.clone(),
            None,
            None,
        )
        .unwrap();
        config.data_dir = directory.path().to_path_buf();
        let config = Arc::new(config);
        let service = || temps_config::ConfigService::new(config.clone(), test_db.db.clone());
        let (start, admin) = (service(), service());
        let save = |service, address: &str| {
            save_multi_node_flag(
                service,
                test_db.db.as_ref(),
                "multi_node.private_address",
                |multi_node| &mut multi_node.private_address,
                Some(address.to_string()),
            )
        };

        save(&start, "10.0.0.1").await.unwrap();
        save(&start, "10.0.0.1").await.unwrap();
        start.get_settings().await.unwrap();
        admin
            .update_multi_node_settings(|multi_node| {
                multi_node.private_address = Some("10.0.0.2".to_string());
                multi_node.join_token_hash = Some("saved-meanwhile".to_string());
            })
            .await
            .unwrap();
        save(&start, "10.0.0.1").await.unwrap();

        let stored = service().get_settings().await.unwrap().multi_node;
        assert_eq!(stored.private_address.as_deref(), Some("10.0.0.1"));
        assert_eq!(stored.join_token_hash.as_deref(), Some("saved-meanwhile"));
        let rows = host_rows(test_db.db.as_ref(), "temps serve").await;
        assert_eq!(rows.len(), 2, "the first save and the overwrite: {rows:?}");
        for (operation, data) in &rows {
            assert_eq!(operation, "SETTINGS_UPDATED");
            assert_eq!(
                data["changed_settings"],
                serde_json::json!(["multi_node.private_address"])
            );
        }
    }
}

#[cfg(test)]
mod server_database_tests {
    use super::*;

    #[allow(
        clippy::disallowed_methods,
        reason = "test: an operator's pool settings change what this test expects"
    )]
    fn pool_settings_are_defaults() -> bool {
        std::env::var_os("TEMPS_DB_MAX_CONNECTIONS").is_none()
            && std::env::var_os("TEMPS_DB_MIN_CONNECTIONS").is_none()
    }

    #[tokio::test]
    async fn the_server_pool_is_sized_by_the_documented_defaults() {
        if !pool_settings_are_defaults() {
            eprintln!("Skipping: TEMPS_DB_* pool settings are set in this environment");
            return;
        }
        let database = match temps_test_utils::TestDatabase::new().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping server pool test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("server pool test database failed: {error}"),
        };

        let db = connect_server_database(&database.database_url)
            .await
            .unwrap();

        let pool = db.get_postgres_connection_pool();
        assert_eq!(
            pool.options().get_max_connections(),
            temps_database::DEFAULT_MAX_CONNECTIONS
        );
        assert_eq!(pool.options().get_max_connections(), 30);
        assert_eq!(
            pool.options().get_min_connections(),
            temps_database::DEFAULT_MIN_CONNECTIONS
        );
    }
}

#[cfg(test)]
mod post_migration_tests {
    use super::*;

    #[tokio::test]
    async fn the_access_foundation_backfill_waits_for_release_and_stops_at_handover() {
        // Every query fails, so the backfill alone would retry forever.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let gates = temps_core::HandoffGates::successor();
        let task = tokio::spawn(access_foundation_backfill(&gates, db));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            gates.stop.outstanding().is_empty(),
            "a successor's backfill has not started before it is released"
        );

        gates.start.fire();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            gates.stop.outstanding(),
            ["access data model backfill"],
            "once released it runs, and a handover waits for it"
        );
        gates.stop.fire();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the backfill stops when this process hands over")
            .unwrap();
        assert!(
            gates.stop.outstanding().is_empty(),
            "it released its hold by returning"
        );
    }

    /// A plain shutdown (Ctrl+C, no successor) drains the backfill too: its
    /// hold makes the shutdown wait, and the drain signal stops it, so the
    /// process never exits with a batch's `COMMIT` in flight.
    #[tokio::test]
    async fn a_plain_shutdown_waits_for_the_access_foundation_backfill_to_stop() {
        // Every query fails, so the backfill alone would retry forever.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let gates = temps_core::HandoffGates::standalone();
        let task = tokio::spawn(access_foundation_backfill(&gates, db));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            gates.drain.outstanding(),
            ["access data model backfill"],
            "a shutdown waits for it"
        );
        let outstanding = gates.drain.release(std::time::Duration::from_secs(5)).await;
        assert!(outstanding.is_empty(), "it stopped: {outstanding:?}");
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("the backfill returned")
            .unwrap();
        assert!(!gates.stop.is_fired(), "no handover was involved");
    }

    /// Stopped before it starts a batch, the backfill returns on its own
    /// after its bounded check for the cursor table, without starting a
    /// batch: it is never dropped mid-batch.
    #[tokio::test]
    async fn the_access_foundation_backfill_returns_between_batches_at_handover() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // The check's lock and statement timeouts.
                .append_exec_results([sea_orm::MockExecResult::default()])
                .append_query_results([vec![std::collections::BTreeMap::from([(
                    "flag".to_string(),
                    sea_orm::Value::from(true),
                )])]])
                .into_connection(),
        );
        let gates = temps_core::HandoffGates::successor();
        gates.stop.fire();
        let task = tokio::spawn(access_foundation_backfill(&gates, db.clone()));
        gates.start.fire();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the backfill returns once it sees the stop")
            .unwrap();
        assert!(gates.stop.outstanding().is_empty());
        let log = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        // A batch starts by taking the cursor row.
        assert!(
            log.contains("access_foundation_backfill"),
            "it checked for the cursor table: {log}"
        );
        assert!(!log.contains("FOR UPDATE"), "no batch was started: {log}");
    }
    use sea_orm::ConnectionTrait;

    #[test]
    fn index_retry_backoff_grows_and_caps() {
        let mut delay = POST_MIGRATION_INDEX_INITIAL_RETRY;
        for expected in [10, 20, 40, 80, 160, 300, 300] {
            delay = next_post_migration_index_retry(delay);
            assert_eq!(delay, std::time::Duration::from_secs(expected));
        }
    }

    #[tokio::test]
    async fn local_startup_rejects_bound_database_before_pending_migration() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!(
                    "Skipping startup identity integration test: Docker unavailable: {error}"
                );
                return;
            }
            Err(error) => panic!("startup identity test database failed: {error}"),
        };
        let db = database.db.as_ref();
        const STATELESS_MIGRATION: &str = "m20260922_000001_stateless_control_plane_jobs";

        db.execute_unprepared(
            "INSERT INTO stateless_control_plane \
             (id, instance_id, management_url, storage_identity, secret_verifier) \
             VALUES (1, 'bound-instance', 'https://console.example.test', \
             'bound-storage', 'bound-verifier')",
        )
        .await
        .expect("persist stateless installation binding");
        db.execute_unprepared(&format!(
            "DELETE FROM seaql_migrations WHERE version = '{STATELESS_MIGRATION}'"
        ))
        .await
        .expect("mark the stateless migration pending without removing its binding");

        let error = run_local_mode_migrations(
            db,
            &database.database_url,
            &std::env::temp_dir(),
            crate::commands::schema_upgrade::BackupPolicy::Disabled,
        )
        .await
        .expect_err("local startup must reject a stateless-bound database");
        assert!(matches!(
            error,
            LocalStartupMigrationError::InstallationMode(
                stateless::StatelessStartupError::Configuration { ref detail }
            ) if detail.contains("TEMPS_STATELESS=true")
        ));
        assert!(
            temps_schema::get_pending_migration_names(db)
                .await
                .expect("read pending migrations after rejection")
                .iter()
                .any(|name| name == STATELESS_MIGRATION),
            "the rejected startup must not apply its pending migration"
        );

        // Model a legitimate database from before the stateless identity
        // migration existed. The same guarded local startup must accept the
        // absent table and apply the pending migration normally.
        db.execute_unprepared(
            "DROP TABLE durable_job_deliveries; \
             DROP TABLE durable_jobs; \
             DROP TABLE stateless_cloud_backfill_checkpoints; \
             DROP TABLE stateless_cloud_link_state; \
             DROP TABLE stateless_control_plane;",
        )
        .await
        .expect("restore the pre-identity schema");

        run_local_mode_migrations(
            db,
            &database.database_url,
            &std::env::temp_dir(),
            crate::commands::schema_upgrade::BackupPolicy::Disabled,
        )
        .await
        .expect("fresh local startup should apply migrations");
        assert!(
            !temps_schema::get_pending_migration_names(db)
                .await
                .expect("read pending migrations after startup")
                .iter()
                .any(|name| name == STATELESS_MIGRATION),
            "legitimate local startup should apply the pending identity migration"
        );
    }
}
