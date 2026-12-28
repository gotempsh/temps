// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Temps CLI — library entrypoint.
//!
//! Exposes the same dispatch as the OSS `temps` binary so an out-of-tree
//! binary (notably `temps-ee/apps/temps-cli`) can call into it while
//! injecting additional plugins for `temps serve`. This is the seam
//! described in ADR 0001 §"Extension points exposed by OSS".

#![allow(
    clippy::disallowed_methods,
    reason = "temps-cli is the bootstrap binary: it parses process arguments and bootstrap environment (database URL, data dir, listen addresses) before any database exists, and may use anyhow::Context (CLAUDE.md)"
)]
pub mod commands;
pub(crate) mod database_url_source;
mod docker_context;
mod file_limit;
mod key_providers;
pub mod otel_export;
pub(crate) mod server_secrets;
pub(crate) mod service_definition;

use clap::{Parser, Subcommand};
use commands::{
    AdminGateCommand, AgentCommand, ApiKeyCommand, BackfillCommand, BackupCommand, BuildCommand,
    DeployCommand, DoctorCommand, DomainCommand, EdgeCommand, FirecrackerCommand,
    HostPolicyCommand, ImagesCommand, JoinCommand, MicrosandboxCommand, MigrateCommand,
    NetworkCommand, NodeCommand, ProxyCommand, ResetPasswordCommand, SandboxCommand, ServeCommand,
    ServicesCommand, SetupCommand, UpgradeCommand,
};
use tracing_subscriber::{layer::SubscriberExt, Layer};

#[derive(Parser)]
#[command(
    author,
    version = env!("TEMPS_VERSION"),
    about = "Temps: a self-hosted platform for deploying and operating web applications",
    long_about = "Temps: a self-hosted platform for deploying and operating web applications.\n\n\
                  This binary runs the Temps server (`temps serve`), sets up a new installation \
                  (`temps setup`), and administers it: migrations, backups, domains, API keys, \
                  worker nodes and upgrades.\n\n\
                  To manage projects and deployments from your workstation, use the `temps` CLI \
                  published on npm (`npx @temps-sdk/cli`)."
)]
pub struct Cli {
    /// Log level (trace, debug, info, warn, error)
    #[arg(long, default_value = "info", env = "TEMPS_LOG_LEVEL", global = true)]
    pub log_level: String,

    /// Log format: compact, full
    #[arg(
        long,
        default_value = "compact",
        env = "TEMPS_LOG_FORMAT",
        global = true
    )]
    pub log_format: String,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Start the HTTP API server
    Serve(ServeCommand),
    /// Start only the proxy server
    Proxy(ProxyCommand),
    /// Initial setup: create admin user, configure DNS/Git providers, and domain
    #[command(alias = "init")]
    Setup(Box<SetupCommand>),
    /// Apply pending database migrations (recommended before upgrading the server)
    Migrate(MigrateCommand),
    /// Reset admin user password
    ResetAdminPassword(ResetPasswordCommand),
    /// Bring an administrator back: undelete the account and give it the admin role
    RestoreAdmin(commands::recovery::RestoreAdminCommand),
    /// Second-person approvals, from the host
    Approvals(commands::recovery::ApprovalsCommand),
    /// This server's encryption key, from the host
    EncryptionKey(commands::encryption_key::EncryptionKeyCommand),
    /// Recover console access from the host (clear the console access allowlist)
    AdminGate(AdminGateCommand),
    /// Create an API key with a specified role
    #[command(alias = "create-api-key")]
    ApiKey(ApiKeyCommand),
    /// Backup management commands
    Backup(BackupCommand),
    /// One-shot data migration utilities (TimescaleDB → ClickHouse, spans → Temps Cloud)
    Backfill(BackfillCommand),
    /// Manage platform services (KV, Blob)
    Services(ServicesCommand),
    /// Domain and certificate management
    Domain(DomainCommand),
    /// Build a Docker image locally
    Build(BuildCommand),
    /// Deploy pre-built images or static files to environments
    Deploy(DeployCommand),
    /// Self-upgrade temps to the latest version
    #[command(alias = "self-update")]
    Upgrade(UpgradeCommand),
    /// List the database and helper images this release runs, by digest
    Images(ImagesCommand),
    /// Diagnose the temps installation and check system health
    Doctor(DoctorCommand),
    /// Join this machine to a Temps cluster as a worker node
    Join(JoinCommand),
    /// Run the worker node agent server
    Agent(AgentCommand),
    /// Execute one authenticated CI build and return its verified registry result.
    Runner(commands::runner::RunnerCommand),
    /// Manage cluster worker nodes (list, show, drain, remove)
    Node(NodeCommand),
    /// Inspect the multi-host overlay (status, peers, diag)
    Network(NetworkCommand),
    /// Start an edge CDN proxy node (caches static assets, proxies dynamic requests to origin)
    Edge(EdgeCommand),
    /// Manage standalone sandboxes via the Vercel-compatible `/v1/sandbox/*` API
    Sandbox(SandboxCommand),
    /// Provision and manage the Firecracker microVM sandbox backend
    Firecracker(FirecrackerCommand),
    /// Install and verify the experimental microsandbox microVM sandbox backend
    Microsandbox(MicrosandboxCommand),
    /// Check the host policy file: what this machine refuses whatever the API is asked
    HostPolicy(HostPolicyCommand),
}

/// The filter used when `RUST_LOG` is unset: `extra` directives first, then
/// `level` for everything Temps ships, then fixed levels for noisy
/// dependencies.
///
/// `temps` is a target prefix, not a crate: `EnvFilter` matches a directive
/// against the start of an event's target, so this one directive covers every
/// `temps_*` crate in the workspace, its SDKs, and plugin crates built outside
/// this repository, without a list that drifts when a crate is added or
/// renamed. A more specific directive (`temps_proxy=debug` in `extra`) still
/// wins for its own target.
///
/// `sqlx::postgres::notice` re-emits server NOTICE/WARNING messages:
/// TimescaleDB's schema advisories on every migration run (e.g. `column "id"
/// should be used for segmenting`). They're not actionable at runtime, so
/// they're hidden unless `RUST_LOG` asks for them.
fn default_log_filter(extra: &str, level: &str) -> String {
    let extra = if extra.is_empty() {
        String::new()
    } else {
        format!("{extra},")
    };
    format!(
        "{extra}\
         temps={level},\
         pingora=warn,\
         sqlx=warn,\
         sqlx::postgres::notice=error,\
         sea_orm=warn,\
         sea_orm_migration=warn,\
         h2=warn,\
         tower=warn,\
         hyper=warn,\
         reqwest=warn,\
         rustls=warn,\
         tungstenite=warn"
    )
}

/// Install the global tracing subscriber. Safe to call once per process.
pub fn install_tracing(log_level: &str, log_format: &str) {
    install_tracing_extra(log_level, log_format, "");
}

/// Like [`install_tracing`], with extra filter directives appended — for
/// embedding binaries whose own crate targets don't start with `temps`
/// (e.g. `example_app={level}`). `extra` is comma-separated directives,
/// empty for none.
pub fn install_tracing_extra(log_level: &str, log_format: &str, extra: &str) {
    install_tracing_with_otel(log_level, log_format, extra, None);
}

/// [`install_tracing_extra`] plus an optional OpenTelemetry layer from
/// [`otel_export::prepare`]. With `None` the subscriber stack is exactly the
/// one installed before trace export existed.
pub fn install_tracing_with_otel(
    log_level: &str,
    log_format: &str,
    extra: &str,
    otel_layer: Option<otel_export::OtelLayer>,
) {
    let rust_log_filter = if std::env::var("RUST_LOG").is_ok() {
        match tracing_subscriber::EnvFilter::try_from_default_env() {
            Ok(filter) => Some(filter),
            Err(e) => {
                // No subscriber exists yet, so stderr is the only channel.
                eprintln!(
                    "Ignoring invalid RUST_LOG environment variable ({e}); \
                     using --log-level {log_level} instead"
                );
                None
            }
        }
    } else {
        None
    };
    let filter = if let Some(filter) = rust_log_filter {
        filter
    } else {
        tracing_subscriber::EnvFilter::new(default_log_filter(extra, log_level))
    };

    let fmt_layer = match log_format {
        "full" => tracing_subscriber::fmt::layer()
            .with_target(true)
            .with_thread_ids(false)
            .with_thread_names(false)
            .boxed(),
        _ => tracing_subscriber::fmt::layer()
            .compact()
            .with_target(false)
            .with_thread_ids(false)
            .with_thread_names(false)
            .boxed(),
    };

    // The OpenTelemetry layer goes directly on the registry so its type does
    // not depend on what is stacked above it. The global `filter` below still
    // gates which spans exist at all, so exported spans follow --log-level /
    // RUST_LOG.
    let subscriber = tracing_subscriber::registry()
        .with(otel_layer)
        .with(filter)
        .with(fmt_layer)
        .with(ErrorMetricsLayer);
    if let Err(e) = tracing::subscriber::set_global_default(subscriber) {
        // Only fails when a global subscriber is already installed; that one
        // keeps receiving events, so logging still works.
        eprintln!("Tracing subscriber already installed, keeping the existing one: {e}");
    }
}

/// Tracing layer that counts ERROR-level events for the anonymous
/// `error_summary` telemetry event (see `temps_core::error_metrics`).
///
/// Records ONLY the event's target — the module path, a compile-time
/// identifier of our own code. The message and all fields are ignored, so no
/// user data (IDs, paths, resource names embedded in error messages) can
/// reach telemetry. Counting is in-memory and bounded; nothing leaves the
/// process unless the serve command's telemetry flusher is running and the
/// operator hasn't opted out.
struct ErrorMetricsLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ErrorMetricsLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if *event.metadata().level() == tracing::Level::ERROR {
            temps_core::error_metrics::record_log_error(event.metadata().target());
        }
    }
}

// Re-exported so embedding binaries build their UI bundle with the exact
// `include_dir` version this crate compares `Dir` types against.
pub use include_dir;

/// Replace the embedded console SPA with the embedding binary's own UI
/// bundle. Call once, before [`dispatch`]. The bundle is served at the
/// document root with the same SPA-fallback semantics as the OSS console;
/// the `/api` surface is unaffected. Returns `Err` if already set.
pub fn set_embedded_ui(dir: &'static include_dir::Dir<'static>) -> Result<(), &'static str> {
    commands::serve::console::set_embedded_ui(dir)
}

/// Serve the ORIGINAL temps console on its own dedicated listener (extra
/// port) when the root bundle has been replaced via [`set_embedded_ui`].
/// The console SPA assumes it owns its origin, so a path prefix cannot work;
/// a separate listener gives it a clean origin. Same `/api`, same auth and
/// admin gate. Bind to loopback (e.g. `127.0.0.1:8082`) unless you
/// deliberately want it exposed. Call once, before [`dispatch`].
pub fn set_platform_console_addr(addr: impl Into<String>) -> Result<(), &'static str> {
    commands::serve::console::set_platform_console_addr(addr.into())
}

/// Hold the keys `temps api-key` makes on the host to the limits an
/// embedding binary's provider returns. The command opens the database
/// itself and runs no plugins, so a provider registered through the plugin
/// lifecycle never reaches it; this is the equivalent seam for that command.
/// Call once, before [`dispatch`]. Without it the command applies the
/// defaults: no longest lifetime, no required expiry.
pub fn set_host_credential_limits(
    builder: commands::api_key::HostCredentialLimitsBuilder,
) -> Result<(), &'static str> {
    commands::api_key::set_host_credential_limits(builder)
}

/// Add a key provider: something outside this machine's files that protects the
/// keys Temps encrypts stored secrets with. An installation uses it when the
/// key provider file in its data directory (`key-provider.toml`) names it.
///
/// Every command that opens the server's secrets needs it, not only `serve`,
/// and it is needed before the database opens, so plugins come too late to add
/// one. Call this before [`dispatch`] or [`run`].
pub fn register_key_provider(
    factory: std::sync::Arc<dyn temps_core::key_provider::KeyProviderFactory>,
) -> Result<(), temps_core::key_provider::KeyProviderRegistrationError> {
    key_providers::register(factory)
}

/// Add the encrypted columns of tables this program has and core does not. Temps
/// then seals their values with data keys, opens them in its check of the stored
/// secrets, and does not call its work finished before they are done.
///
/// Every command that opens the server's secrets needs them, not only `serve`,
/// and the values are visited before plugins exist. Call this before
/// [`dispatch`] or [`run`]. Seal the values with
/// [`EncryptionService::encrypt_in`](temps_core::EncryptionService::encrypt_in),
/// and test with [`temps_config::stored_values_check::misfits`] that the columns
/// are in the migrated schema.
pub fn register_encrypted_columns(
    columns: &'static [temps_core::stored_encryption::EncryptedColumn],
) -> Result<(), temps_core::stored_encryption::RegisterColumnError> {
    temps_core::stored_encryption::register(columns)
}

/// Dispatch the parsed CLI. `extra_plugins` is forwarded to `temps serve`
/// only; every other subcommand ignores it (they have no plugin lifecycle).
pub fn dispatch(
    cli: Cli,
    extra_plugins: Vec<Box<dyn temps_core::plugin::TempsPlugin>>,
) -> anyhow::Result<()> {
    dispatch_with_ip_gate(cli, extra_plugins, None)
}

/// `dispatch`, plus an optional project IP gate for the `proxy` subcommand.
///
/// A standalone `temps proxy` has no plugin lifecycle, so the extension point
/// the console uses to install a gate does not exist there. This is the
/// equivalent seam for that process: an embedding binary that knows how to
/// build a gate passes one, and split-topology proxy nodes then enforce
/// project IP rules exactly as the single-binary mode does. `dispatch`
/// passes `None`, leaving the open gate in place.
pub fn dispatch_with_ip_gate(
    cli: Cli,
    extra_plugins: Vec<Box<dyn temps_core::plugin::TempsPlugin>>,
    ip_gate_builder: Option<commands::proxy::ProjectIpGateBuilder>,
) -> anyhow::Result<()> {
    // Keep the original infallible callback contract source-compatible.
    let ip_gate_builder = ip_gate_builder.map(|build| {
        Box::new(move |db, handle: &tokio::runtime::Handle| Ok(build(db, handle)))
            as commands::proxy::FallibleProjectIpGateBuilder
    });
    dispatch_with_request_policy_gate(cli, extra_plugins, ip_gate_builder, None)
}

/// Dispatch with both legacy IP and resolved-request policy builders for a standalone proxy.
pub fn dispatch_with_request_policy_gate(
    cli: Cli,
    extra_plugins: Vec<Box<dyn temps_core::plugin::TempsPlugin>>,
    ip_gate_builder: Option<commands::proxy::FallibleProjectIpGateBuilder>,
    request_policy_gate_builder: Option<commands::proxy::RequestPolicyGateBuilder>,
) -> anyhow::Result<()> {
    // Commands are now synchronous to be compatible with pingora
    match cli.command {
        Commands::Serve(serve_cmd) => serve_cmd.execute_with_gates(
            extra_plugins,
            ip_gate_builder,
            request_policy_gate_builder,
        ),
        Commands::Proxy(proxy_cmd) => {
            proxy_cmd.execute_with_gates(ip_gate_builder, request_policy_gate_builder)
        }
        Commands::Setup(setup_cmd) => setup_cmd.execute(),
        Commands::Migrate(migrate_cmd) => migrate_cmd.execute(),
        Commands::ResetAdminPassword(reset_cmd) => reset_cmd.execute(),
        Commands::RestoreAdmin(restore_cmd) => restore_cmd.execute(),
        Commands::Approvals(approvals_cmd) => approvals_cmd.execute(),
        Commands::EncryptionKey(encryption_key_cmd) => encryption_key_cmd.execute(),
        Commands::AdminGate(admin_gate_cmd) => admin_gate_cmd.execute(),
        Commands::ApiKey(api_key_cmd) => api_key_cmd.execute(),
        Commands::Backup(backup_cmd) => backup_cmd.execute(),
        Commands::Backfill(backfill_cmd) => backfill_cmd.execute(),
        Commands::Services(services_cmd) => services_cmd.execute(),
        Commands::Domain(domain_cmd) => domain_cmd.execute(),
        Commands::Build(build_cmd) => build_cmd.execute(),
        Commands::Deploy(deploy_cmd) => deploy_cmd.execute(),
        Commands::Upgrade(upgrade_cmd) => upgrade_cmd.execute(),
        Commands::Images(images_cmd) => images_cmd.execute(),
        Commands::Doctor(doctor_cmd) => doctor_cmd.execute(),
        Commands::Join(join_cmd) => join_cmd.execute(),
        Commands::Agent(agent_cmd) => agent_cmd.execute(),
        Commands::Runner(command) => command.execute(),
        Commands::Node(node_cmd) => node_cmd.execute(),
        Commands::Network(network_cmd) => network_cmd.execute(),
        Commands::Edge(edge_cmd) => edge_cmd.execute(),
        Commands::Sandbox(sandbox_cmd) => sandbox_cmd.execute(),
        Commands::Firecracker(firecracker_cmd) => firecracker_cmd.execute(),
        Commands::Microsandbox(microsandbox_cmd) => microsandbox_cmd.execute(),
        Commands::HostPolicy(host_policy_cmd) => host_policy_cmd.execute(),
    }
}

/// Install the process-wide rustls crypto provider exactly once.
///
/// Several dependencies (e.g. `temps-domains`, lettre, tonic, and reqwest
/// clients built with `use_rustls_tls()`) construct rustls clients and expect
/// a default `CryptoProvider` to be present. The provider is the workspace's
/// (`temps_core::tls_provider`, ADR-129), which prefers the X25519MLKEM768
/// hybrid key exchange and still accepts classical-only peers. Installing it
/// again changes nothing, so every entry point may call this.
pub fn install_crypto_provider() {
    temps_core::tls_provider::install_default();
}

/// Scrub sensitive flag values from the process argv so they don't appear in
/// `pgrep`, `ps`, or `/proc/self/cmdline`.
///
/// Clap has already parsed the arguments by the time this runs, so we can
/// safely overwrite the raw argv strings with `x` characters in-place.
/// The length of each argument is preserved — we never reallocate.
///
/// Best-effort: if the platform doesn't support argv scrubbing, the process
/// continues normally. The flag is still accepted; it may remain visible in
/// the process table, which is no worse than before this change.
///
/// `sensitive_values` are secrets clap parsed from a positional argument
/// (no flag precedes them, e.g. the join token in `temps join <url>
/// <token>`): any argv entry equal to one of them is overwritten too.
fn scrub_sensitive_argv(sensitive_values: &[String]) {
    /// `--pair` carries a one-time pairing secret (`--pair -` reads it
    /// from stdin instead; overwriting the `-` is harmless).
    ///
    /// `--otel-endpoint` is scrubbed because an OTLP endpoint legitimately
    /// carries credentials (`https://user:pass@host`, `?token=...`). Clap has
    /// already parsed the value by now, so the exporter still receives it; only
    /// the process table's copy is blanked.
    const SENSITIVE_FLAGS: &[&str] = &["--database-url", "--pair", "--otel-endpoint"];
    let sensitive_values: Vec<&str> = sensitive_values.iter().map(String::as_str).collect();
    // Without a supported platform below there is nothing to scrub with.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = sensitive_values;

    // macOS: use the stable _NSGetArgc/_NSGetArgv APIs from libSystem.
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn _NSGetArgc() -> *mut libc::c_int;
            fn _NSGetArgv() -> *mut *mut *mut libc::c_char;
        }
        unsafe {
            let argc_ptr = _NSGetArgc();
            let argv_ptr = _NSGetArgv();
            if !argc_ptr.is_null() && !argv_ptr.is_null() {
                scrub_argv_raw(
                    *argc_ptr as usize,
                    *argv_ptr,
                    SENSITIVE_FLAGS,
                    &sensitive_values,
                );
            }
        }
    }

    // Linux: recover argv base from environ. The kernel stack layout is:
    //   argc | argv[0..argc] | NULL | envp[0..] | NULL
    // environ points to envp[0], so argv[0] is at environ[-(argc+1)].
    // We determine argc by counting NUL-terminated args in /proc/self/cmdline,
    // then validate by checking that argv[0] matches the cmdline prefix.
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CStr;

        let cmdline = match std::fs::read("/proc/self/cmdline") {
            Ok(b) if !b.is_empty() => b,
            _ => return,
        };
        let argc = cmdline.iter().filter(|&&b| b == 0).count();
        if argc == 0 {
            return;
        }

        unsafe {
            extern "C" {
                static environ: *const *const libc::c_char;
            }
            if environ.is_null() {
                return;
            }
            // environ[-1] should be the NULL terminator of argv.
            let argv_null = (environ as *mut *mut libc::c_char).sub(1);
            if !(*argv_null).is_null() {
                return;
            }
            // argv[0] is argc slots before the NULL.
            let argv = argv_null.sub(argc);
            // Sanity-check: argv[0] must match the first cmdline token.
            let first = *argv;
            if first.is_null() {
                return;
            }
            let first_bytes = CStr::from_ptr(first).to_bytes();
            let cmdline_first = cmdline.split(|&b| b == 0).next().unwrap_or(&[]);
            if first_bytes != cmdline_first {
                return;
            }
            scrub_argv_raw(argc, argv, SENSITIVE_FLAGS, &sensitive_values);
        }
    }
}

/// Shortest positional value scrubbed by exact match: a secret is never
/// this short, and a short value could be an unrelated argument.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MIN_SCRUBBED_VALUE_LEN: usize = 8;

/// Secrets the parsed command line received as positional arguments, so
/// [`scrub_sensitive_argv`] can find them without a flag to key on.
fn positional_secrets(cli: &Cli) -> Vec<String> {
    match &cli.command {
        // The join token may also come from TEMPS_JOIN_TOKEN, in which case
        // it matches no argv entry and nothing is overwritten.
        Commands::Join(join_cmd) => join_cmd.token.iter().cloned().collect(),
        _ => Vec::new(),
    }
}

/// Overwrite sensitive flag values, and arguments equal to one of
/// `sensitive_values`, in a raw C argv array in-place.
///
/// # Safety
/// `argv` must point to a valid array of `argc` writable C strings
/// (i.e. the actual process argv, not a copy).
#[cfg(any(target_os = "linux", target_os = "macos"))]
unsafe fn scrub_argv_raw(
    argc: usize,
    argv: *mut *mut libc::c_char,
    sensitive_flags: &[&str],
    sensitive_values: &[&str],
) {
    use std::ffi::CStr;

    let mut i = 0usize;
    while i < argc {
        let ptr = *argv.add(i);
        if ptr.is_null() {
            i += 1;
            continue;
        }
        let arg = CStr::from_ptr(ptr).to_string_lossy().into_owned();

        // A positional secret: the whole argument is the value.
        if i > 0
            && sensitive_values
                .iter()
                .any(|value| value.len() >= MIN_SCRUBBED_VALUE_LEN && arg == *value)
        {
            std::ptr::write_bytes(ptr, b'x', libc::strlen(ptr));
        }

        // `--flag=value` form: overwrite only the value part after `=`.
        for flag in sensitive_flags {
            let prefix = format!("{}=", flag);
            if arg.starts_with(prefix.as_str()) {
                let value_offset = prefix.len();
                let total_len = libc::strlen(ptr);
                if value_offset < total_len {
                    std::ptr::write_bytes(ptr.add(value_offset), b'x', total_len - value_offset);
                }
            }
        }

        // `--flag value` form: the next argv slot holds the value.
        for flag in sensitive_flags {
            if arg == *flag && i + 1 < argc {
                let next = *argv.add(i + 1);
                if !next.is_null() {
                    let len = libc::strlen(next);
                    if len > 0 {
                        std::ptr::write_bytes(next, b'x', len);
                    }
                }
            }
        }

        i += 1;
    }
}

/// Convenience entrypoint that parses, installs tracing, and dispatches.
/// Used by both the OSS `temps` binary (`extra_plugins = vec![]`) and any
/// EE-bundled binary that wraps the same CLI surface.
/// Whether `command` logs where its database URL came from and warns when it
/// was passed with `--database-url`. Only the commands that run as a service
/// (and so carry the flag in a unit's `ExecStart=`): the warning's advice is
/// about that definition, and on a one-shot command the log line would land
/// in stdout ahead of output that scripts parse.
fn reports_database_url_source(command: &Commands) -> bool {
    matches!(command, Commands::Serve(_) | Commands::Proxy(_))
}

/// The long-running servers that hold a descriptor per connection, named for
/// the log line; `None` for every other command.
fn server_needing_file_descriptors(command: &Commands) -> Option<&'static str> {
    match command {
        Commands::Serve(_) => Some("serve"),
        Commands::Proxy(_) => Some("proxy"),
        Commands::Agent(_) => Some("agent"),
        _ => None,
    }
}

/// Where the database URL comes from. A file that cannot be read stops every
/// command except the one that needs no database: `temps images` is for a
/// host that is still being set up.
fn database_url_source_or<E>(
    adopted: Result<database_url_source::DatabaseUrlSource, E>,
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<database_url_source::DatabaseUrlSource, E> {
    adopted.or_else(|error| match Cli::try_parse_from(arguments) {
        Ok(Cli {
            command: Commands::Images(_),
            ..
        }) => Ok(database_url_source::DatabaseUrlSource::Unchanged),
        _ => Err(error),
    })
}

pub fn run(extra_plugins: Vec<Box<dyn temps_core::plugin::TempsPlugin>>) -> anyhow::Result<()> {
    // Mutates the environment, so it runs before anything can spawn a thread.
    let docker_context = docker_context::adopt_active_docker_context();
    // Also mutates the environment: exports TEMPS_DATABASE_URL from
    // TEMPS_DATABASE_URL_FILE or a systemd credential before clap reads it.
    let database_url_source = database_url_source_or(
        database_url_source::adopt_database_url_file(),
        std::env::args_os(),
    )?;
    install_crypto_provider();
    let cli = Cli::parse();
    // Checked before the scrub below overwrites the value.
    let database_url_flag_used =
        database_url_source::database_url_on_command_line(std::env::args_os());
    // Scrub sensitive flag values from argv *after* clap has parsed them so
    // they no longer appear in `pgrep -af` or /proc/self/cmdline.
    scrub_sensitive_argv(&positional_secrets(&cli));
    // Only `temps serve` exports its own traces; every other command passes
    // `None` and pays nothing.
    let mut otel = match &cli.command {
        Commands::Serve(serve) => {
            otel_export::prepare(Some(&serve.otel), serve.data_dir.as_deref())
        }
        _ => otel_export::prepare(None, None),
    };
    install_tracing_with_otel(&cli.log_level, &cli.log_format, "", otel.layer.take());
    otel.report();
    if let Some(server) = server_needing_file_descriptors(&cli.command) {
        file_limit::raise_and_report(server);
    }
    // Logs go to stdout, so these notices are kept to the long-running
    // services they are about: a one-shot command such as
    // `temps api-key --output-format json` must print only its result.
    if reports_database_url_source(&cli.command) {
        match &database_url_source {
            database_url_source::DatabaseUrlSource::Unchanged => {}
            database_url_source::DatabaseUrlSource::File(path) => tracing::info!(
                "Read the database URL from {} (TEMPS_DATABASE_URL_FILE)",
                path.display()
            ),
            database_url_source::DatabaseUrlSource::SystemdCredential(path) => tracing::info!(
                "Read the database URL from the systemd credential {}",
                path.display()
            ),
        }
        if database_url_flag_used {
            tracing::warn!("{}", database_url_source::command_line_warning());
        }
    }
    match docker_context {
        // Its output is a list for a script to read, and it uses no Docker.
        _ if matches!(cli.command, Commands::Images(_)) => {}
        Ok(adopted) => tracing::info!(
            "Using Docker context '{}' ({}) because DOCKER_HOST is not set",
            adopted.name,
            adopted.host
        ),
        Err(skip) => tracing::debug!("Not adopting a Docker context: {:?}", skip),
    }
    let result = dispatch(cli, extra_plugins);
    // Flush queued spans on the paths that return (e.g. `--role=console`).
    // The proxy path exits from its own shutdown handler, which flushes too.
    otel_export::shutdown_blocking();
    if let Some((error, code)) = result
        .as_ref()
        .err()
        .and_then(|error| Some((error, key_providers::exit_code(error)?)))
    {
        // As a returned error is printed.
        eprintln!("Error: {error:?}");
        std::process::exit(code);
    }
    result
}

// Split into two attributes so clippy recognises `cfg(test)` and applies
// `allow-unwrap-in-tests`; it does not look inside `cfg(all(test, ..))`.
#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod argv_scrub_tests {
    use std::ffi::CString;

    use clap::Parser;

    use super::{
        database_url_source_or, positional_secrets, reports_database_url_source, scrub_argv_raw,
        server_needing_file_descriptors, Cli,
    };

    /// Run [`scrub_argv_raw`] over an owned copy of `args`, as the process
    /// argv would be, and return what is left.
    fn scrubbed(args: &[&str], flags: &[&str], values: &[&str]) -> Vec<String> {
        let mut argv: Vec<*mut libc::c_char> = args
            .iter()
            .map(|arg| CString::new(*arg).map(CString::into_raw))
            .collect::<Result<_, _>>()
            .unwrap();
        unsafe { scrub_argv_raw(argv.len(), argv.as_mut_ptr(), flags, values) };
        argv.into_iter()
            .map(|ptr| unsafe { CString::from_raw(ptr) }.into_string().unwrap())
            .collect()
    }

    #[test]
    fn a_pairing_code_after_pair_is_overwritten_in_both_forms() {
        let flags = &["--database-url", "--pair"];
        assert_eq!(
            scrubbed(&["temps", "join", "--pair", "tpair1.secret"], flags, &[]),
            ["temps", "join", "--pair", "xxxxxxxxxxxxx"]
        );
        assert_eq!(
            scrubbed(&["temps", "join", "--pair=tpair1.secret"], flags, &[]),
            ["temps", "join", "--pair=xxxxxxxxxxxxx"]
        );
    }

    #[test]
    fn an_otel_endpoint_with_credentials_is_overwritten_in_both_forms() {
        let flags = &["--database-url", "--pair", "--otel-endpoint"];
        assert_eq!(
            scrubbed(
                &[
                    "temps",
                    "serve",
                    "--otel-endpoint",
                    "https://u:p@c.example.test/?k=1",
                    "--otel-export",
                ],
                flags,
                &[],
            ),
            [
                "temps",
                "serve",
                "--otel-endpoint",
                "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
                "--otel-export",
            ]
        );
        assert_eq!(
            scrubbed(
                &[
                    "temps",
                    "serve",
                    "--otel-endpoint=https://u:p@c.example.test/"
                ],
                flags,
                &[],
            ),
            [
                "temps",
                "serve",
                "--otel-endpoint=xxxxxxxxxxxxxxxxxxxxxxxxxxx"
            ]
        );
    }

    #[test]
    fn a_positional_join_token_is_overwritten_by_value() {
        let token = "tjoin_0123456789abcdef";
        assert_eq!(
            scrubbed(
                &[
                    "temps",
                    "join",
                    "https://cp.example.test",
                    token,
                    "--name",
                    "w1"
                ],
                &["--pair"],
                &[token],
            ),
            [
                "temps",
                "join",
                "https://cp.example.test",
                "xxxxxxxxxxxxxxxxxxxxxx",
                "--name",
                "w1"
            ]
        );
        assert_eq!(token.len(), 22);
    }

    #[test]
    fn short_values_and_the_program_name_are_never_matched_by_value() {
        assert_eq!(
            scrubbed(&["temps", "join", "abc"], &[], &["abc", "temps"]),
            ["temps", "join", "abc"]
        );
    }

    #[test]
    fn the_join_token_is_the_only_positional_secret() {
        let cli =
            Cli::try_parse_from(["temps", "join", "https://cp.example.test", "tjoin_tok"]).unwrap();
        assert_eq!(positional_secrets(&cli), ["tjoin_tok"]);
        let cli = Cli::try_parse_from(["temps", "join", "--pair", "-"]).unwrap();
        assert!(positional_secrets(&cli).is_empty());
    }

    /// `temps api-key --output-format json` is parsed by scripts (the
    /// scenario CI pipes it into `jq`), so a database URL notice must not be
    /// logged ahead of its JSON; `temps serve` is where the notice belongs.
    /// `temps images` is for a host that is still being set up.
    #[test]
    fn only_the_image_list_works_with_an_unreadable_database_url_file() {
        let after_failure = |args: &[&str]| {
            database_url_source_or(Err("unreadable"), args.iter().map(std::ffi::OsString::from))
        };
        assert!(after_failure(&["temps", "images", "--json"]).is_ok());
        for args in [
            &["temps", "serve"][..],
            &["temps", "images", "--nonsense"],
            &["temps", "api-key", "--name", "images"],
        ] {
            assert_eq!(after_failure(args).unwrap_err(), "unreadable", "{args:?}");
        }
    }

    #[test]
    fn only_service_commands_report_the_database_url_source() {
        let api_key = Cli::try_parse_from([
            "temps",
            "api-key",
            "--database-url",
            "postgres://localhost/temps",
            "--name",
            "scripted",
            "--output-format",
            "json",
        ])
        .unwrap();
        assert!(!reports_database_url_source(&api_key.command));

        let serve = Cli::try_parse_from([
            "temps",
            "serve",
            "--database-url",
            "postgres://localhost/temps",
        ])
        .unwrap();
        assert!(reports_database_url_source(&serve.command));

        let proxy = Cli::try_parse_from([
            "temps",
            "proxy",
            "--database-url",
            "postgres://localhost/temps",
        ])
        .unwrap();
        assert!(reports_database_url_source(&proxy.command));
    }

    /// The servers that hold a descriptor per connection raise their
    /// open-file limit; one-shot commands leave the shell's limit alone.
    #[test]
    fn only_long_running_servers_raise_the_open_file_limit() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap().command;
        let url = "postgres://localhost/temps";
        assert_eq!(
            server_needing_file_descriptors(&parse(&["temps", "serve", "--database-url", url])),
            Some("serve")
        );
        assert_eq!(
            server_needing_file_descriptors(&parse(&["temps", "proxy", "--database-url", url])),
            Some("proxy")
        );
        assert_eq!(
            server_needing_file_descriptors(&parse(&["temps", "agent"])),
            Some("agent")
        );
        assert_eq!(
            server_needing_file_descriptors(&parse(&[
                "temps",
                "api-key",
                "--database-url",
                url,
                "--name",
                "scripted",
            ])),
            None
        );
    }
}

#[cfg(test)]
mod error_metrics_layer_tests {
    use super::*;
    use temps_core::error_metrics::{self, CATEGORY_LOG_ERROR};

    /// The layer must count ERROR events by target and ignore every other
    /// level. Targets are unique to this test so parallel tests can't
    /// interfere via the global counter store.
    #[test]
    fn counts_only_error_level_events_by_target() {
        let subscriber = tracing_subscriber::registry().with(ErrorMetricsLayer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(
                target: "layer_test_error_target",
                "message with user data {} that must never be recorded",
                "/home/alice/secret"
            );
            tracing::error!(target: "layer_test_error_target", "second error");
            tracing::warn!(target: "layer_test_warn_target", "not counted");
            tracing::info!(target: "layer_test_info_target", "not counted");
        });

        let counters = error_metrics::global();
        assert_eq!(
            counters.count_for(CATEGORY_LOG_ERROR, "layer_test_error_target"),
            2
        );
        assert_eq!(
            counters.count_for(CATEGORY_LOG_ERROR, "layer_test_warn_target"),
            0
        );
        assert_eq!(
            counters.count_for(CATEGORY_LOG_ERROR, "layer_test_info_target"),
            0
        );
    }
}

#[cfg(test)]
mod command_tree_tests {
    use std::collections::BTreeSet;

    use clap::{error::ErrorKind, Command, CommandFactory};

    use super::Cli;

    fn leaf_paths(command: &Command, prefix: &[String], paths: &mut BTreeSet<String>) {
        let visible_subcommands: Vec<&Command> = command
            .get_subcommands()
            .filter(|subcommand| !subcommand.is_hide_set())
            .collect();

        if visible_subcommands.is_empty() {
            if !prefix.is_empty() {
                paths.insert(prefix.join(" "));
            }
            return;
        }

        for subcommand in visible_subcommands {
            let mut next = prefix.to_vec();
            next.push(subcommand.get_name().to_string());
            leaf_paths(subcommand, &next, paths);
        }
    }

    fn expected_leaf_paths() -> BTreeSet<String> {
        [
            "admin-gate clear",
            "agent ingress delegated",
            "agent ingress fixed",
            "agent ingress off",
            "agent ingress private",
            "agent ingress status",
            "agent labels list",
            "agent labels set",
            "agent labels unset",
            "agent leave",
            "agent service install",
            "agent service status",
            "agent service uninstall",
            "api-key",
            "approvals disable",
            "backfill clickhouse",
            "backfill cloud-telemetry",
            "backup list",
            "backup restore",
            "backup restore-service",
            "build",
            "runner",
            "deploy git",
            "deploy image",
            "deploy static",
            "doctor docker-pools",
            "doctor mesh",
            "domain add",
            "domain cert-status",
            "domain delete",
            "domain import",
            "domain list",
            "domain order cancel",
            "domain order create",
            "domain order finalize",
            "domain order list",
            "domain order show",
            "domain provision",
            "domain show",
            "edge",
            "encryption-key keep",
            "firecracker install-launcher",
            "firecracker setup",
            "host-policy check",
            "images",
            "join",
            "microsandbox setup",
            "migrate",
            "network diag",
            "network peers",
            "network setup-multi-node",
            "network status",
            "node drain",
            "node list",
            "node remove",
            "node show",
            "node undrain",
            "proxy",
            "reset-admin-password",
            "restore-admin",
            "sandbox create",
            "sandbox exec",
            "sandbox list",
            "sandbox show",
            "sandbox stop",
            "serve",
            "services blob disable",
            "services blob enable",
            "services blob status",
            "services kv disable",
            "services kv enable",
            "services kv status",
            "setup",
            "upgrade",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    }

    #[test]
    fn every_rust_cli_leaf_is_in_the_audited_inventory() {
        Cli::command().debug_assert();
        let command = Cli::command();

        let mut actual = BTreeSet::new();
        leaf_paths(&command, &[], &mut actual);

        let expected = expected_leaf_paths();
        let missing: Vec<_> = expected.difference(&actual).collect();
        let unexpected: Vec<_> = actual.difference(&expected).collect();
        assert!(
            missing.is_empty() && unexpected.is_empty(),
            "CLI command inventory drifted; missing={missing:?}, unexpected={unexpected:?}"
        );
    }

    #[test]
    fn every_rust_cli_leaf_renders_help_without_running_side_effects() {
        let command = Cli::command();
        let mut paths = BTreeSet::new();
        leaf_paths(&command, &[], &mut paths);

        for path in paths {
            let mut argv = vec!["temps".to_string()];
            argv.extend(path.split_whitespace().map(str::to_string));
            argv.push("--help".to_string());

            let error = Cli::command()
                .try_get_matches_from(argv)
                .expect_err("--help must short-circuit command execution");
            assert_eq!(
                error.kind(),
                ErrorKind::DisplayHelp,
                "`temps {path} --help` did not render help: {error}"
            );
        }
    }
}

#[cfg(test)]
mod ip_gate_dispatch_contract_tests {
    use super::{commands, dispatch_with_ip_gate, Cli};

    type LegacyDispatch = fn(
        Cli,
        Vec<Box<dyn temps_core::plugin::TempsPlugin>>,
        Option<commands::proxy::ProjectIpGateBuilder>,
    ) -> anyhow::Result<()>;

    #[test]
    fn legacy_dispatch_entrypoint_keeps_infallible_builder() {
        let _: LegacyDispatch = dispatch_with_ip_gate;
    }
}

#[cfg(test)]
mod default_log_filter_tests {
    use super::default_log_filter;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::Layer;

    /// Records the target of every event the filter lets through.
    #[derive(Clone, Default)]
    struct Targets(Arc<Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> Layer<S> for Targets {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            self.0
                .lock()
                .unwrap()
                .push(event.metadata().target().to_string());
        }
    }

    /// Runs `emit` under the default filter and returns the targets logged.
    fn logged(extra: &str, level: &str, emit: impl FnOnce()) -> Vec<String> {
        let targets = Targets::default();
        let filter = tracing_subscriber::EnvFilter::new(default_log_filter(extra, level));
        let subscriber = tracing_subscriber::registry()
            .with(filter)
            .with(targets.clone());
        tracing::subscriber::with_default(subscriber, emit);
        let logged = targets.0.lock().unwrap().clone();
        logged
    }

    /// Crates the old hand-kept list missed, a crate built outside this
    /// repository, and a module path inside a crate all log at the default
    /// level: a new or renamed crate cannot fall out of the filter.
    #[test]
    fn every_temps_target_logs_at_the_default_level() {
        let logged = logged("", "info", || {
            tracing::info!(target: "temps_cli", "listed before");
            tracing::info!(target: "temps_flags", "missing from the old list");
            tracing::info!(target: "temps_sentry_ingester", "a plugin crate built elsewhere");
            tracing::info!(target: "temps_proxy::proxy::acme", "a module path");
            tracing::debug!(target: "temps_cli", "below the level");
        });
        assert_eq!(
            logged,
            [
                "temps_cli",
                "temps_flags",
                "temps_sentry_ingester",
                "temps_proxy::proxy::acme",
            ]
        );
    }

    /// Dependencies stay at their fixed levels whatever `--log-level` is.
    #[test]
    fn noisy_dependencies_keep_their_fixed_levels() {
        let logged = logged("", "debug", || {
            tracing::info!(target: "hyper::proto", "dependency info");
            tracing::warn!(target: "hyper::proto", "dependency warning");
            tracing::warn!(target: "sqlx::postgres::notice", "timescale advisory");
            tracing::error!(target: "sqlx::postgres::notice", "server error");
            tracing::info!(target: "unrelated_crate", "no directive");
            tracing::debug!(target: "temps_core", "temps at debug");
        });
        assert_eq!(
            logged,
            ["hyper::proto", "sqlx::postgres::notice", "temps_core"]
        );
    }

    /// A more specific `extra` directive wins for its own target, and an
    /// embedding binary's own crate is logged only through `extra`.
    #[test]
    fn extra_directives_override_the_default_for_their_target() {
        let logged = logged(
            "temps_proxy=debug,example_app=info,temps_edge=warn",
            "info",
            || {
                tracing::debug!(target: "temps_proxy", "raised to debug");
                tracing::debug!(target: "temps_core", "still info");
                tracing::info!(target: "example_app", "embedding binary");
                tracing::info!(target: "temps_edge", "lowered to warn");
            },
        );
        assert_eq!(logged, ["temps_proxy", "example_app"]);
    }
}

#[cfg(test)]
mod crypto_provider_tests {
    use super::install_crypto_provider;
    use rustls::NamedGroup;

    /// The key exchange groups a client offers, in its order of preference,
    /// read from the first message it sends to a listener on 127.0.0.1. The
    /// client is given that address, not `localhost`, which a host may
    /// resolve to an address the listener is not on.
    async fn groups_offered_by<F, Fut>(connect: F) -> Vec<NamedGroup>
    where
        F: FnOnce(u16) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let offered = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let hello =
                tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream)
                    .await
                    .expect("the client sends a hello");
            let groups = hello.client_hello().named_groups().map(<[_]>::to_vec);
            groups.expect("the hello lists its groups")
        });
        // The listener stops at the hello, so the client's request fails.
        connect(port).await;
        // A request that never reached the listener must fail the test, not
        // leave it waiting in `accept` for ever.
        let capture = offered.abort_handle();
        match tokio::time::timeout(std::time::Duration::from_secs(10), offered).await {
            Ok(groups) => groups.unwrap(),
            Err(_) => {
                capture.abort();
                panic!("no client hello reached the listener on 127.0.0.1:{port}");
            }
        }
    }

    /// The groups the provider `temps` installs at startup offers, in its
    /// order of preference.
    fn temps_groups() -> Vec<NamedGroup> {
        temps_core::tls_provider::KX_GROUPS
            .iter()
            .map(|group| group.name())
            .collect()
    }

    /// Send one request from `client` to a listener on 127.0.0.1 and return
    /// the groups its client hello offers.
    async fn groups_offered_by_client(client: reqwest::Client) -> Vec<NamedGroup> {
        groups_offered_by(|port| async move {
            let _ = client
                .get(format!("https://127.0.0.1:{port}/"))
                .send()
                .await;
        })
        .await
    }

    /// A reqwest client told to use rustls (`use_rustls_tls()`, as the node
    /// and remote-service clients are) builds its configuration from the
    /// process default, like lettre, bollard, tonic, tungstenite and
    /// instant-acme. With the provider `temps` installs at startup, such a
    /// request offers the post-quantum hybrid first and then X25519, so a
    /// classical-only server keeps the group it has always agreed on
    /// (ADR-129).
    #[tokio::test]
    async fn outbound_https_over_rustls_offers_the_hybrid_first_and_the_classical_groups_after_it()
    {
        install_crypto_provider();
        let client = reqwest::Client::builder()
            .use_rustls_tls()
            // Straight to the listener, whatever proxy the environment
            // names.
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let groups = groups_offered_by_client(client).await;
        assert_eq!(
            groups.first(),
            Some(&NamedGroup::X25519MLKEM768),
            "{groups:?}"
        );
        assert_eq!(groups, temps_groups());
    }

    /// A reqwest client built without `use_rustls_tls()`, which is most of
    /// them (webhooks, provider APIs, integrations), is on rustls too: the
    /// workspace turns reqwest's default features off, so it has no OpenSSL
    /// backend to fall back to, and reqwest builds its configuration from the
    /// process default. It therefore offers exactly what the rustls client
    /// above does, on every platform (ADR-129, D8).
    #[tokio::test]
    async fn outbound_https_through_a_default_reqwest_client_offers_the_same_groups() {
        install_crypto_provider();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let groups = groups_offered_by_client(client).await;
        assert_eq!(
            groups.first(),
            Some(&NamedGroup::X25519MLKEM768),
            "{groups:?}"
        );
        assert_eq!(groups, temps_groups());
    }
}
