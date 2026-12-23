// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Database migration command.
//!
//! Applies pending schema migrations explicitly, decoupled from `temps serve`.
//!
//! This is the RECOMMENDED upgrade flow for production / enterprise installs:
//!
//! ```text
//!   1. Download the new temps binary
//!   2. temps migrate                          # apply schema changes, server down
//!   3. Restart the server with the new binary
//! ```
//!
//! Running migrations as a separate step means a slow migration (e.g. building
//! an index on a multi-million-row table) can never put the API server into a
//! crash/restart loop — the operator runs it with no time pressure and watches
//! it complete before bringing traffic back.
//!
//! `temps serve` still applies pending migrations automatically so simple
//! single-node installs keep their zero-step upgrade; this command is for
//! operators who want explicit control.
//!
//! ## Which database
//!
//! The URL comes from `--database-url`, `TEMPS_DATABASE_URL`,
//! `TEMPS_DATABASE_URL_FILE` or the systemd credential, as for `temps serve`;
//! when none is set (a shell on the server's host) it is read from the
//! installed `temps serve` service, together with that server's data
//! directory, so the step above needs no flags. See
//! [`crate::database_url_source::resolve_database_url`].
//!
//! ## Plan, confirm, apply
//!
//! By default, when run from an interactive terminal, `temps migrate` prints the
//! pending-migration plan and asks for confirmation before applying anything.
//! Two flags change that:
//!
//! - `--dry-run` prints the plan and exits without touching the database.
//! - `--yes` / `-y` skips the confirmation prompt (for CI/automation).
//!
//! When stdin is not a TTY (piped input, systemd, CI), the prompt is skipped
//! automatically and migrations apply directly — so existing non-interactive
//! callers keep working unchanged without needing `--yes`.

use clap::Args;
use colored::Colorize;
use std::future::Future;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use tracing::{info, warn};

#[derive(Args)]
pub struct MigrateCommand {
    /// Database connection URL. Prefer TEMPS_DATABASE_URL (or TEMPS_DATABASE_URL_FILE / the systemd credential temps_database_url): the flag form puts the password in the process command line
    /// When unset, the installed `temps serve` service's URL is used.
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,

    /// Show the pending migrations and exit without applying them.
    #[arg(long)]
    pub dry_run: bool,

    /// Apply without the interactive confirmation prompt (for CI/automation).
    #[arg(long, short = 'y')]
    pub yes: bool,

    /// Data directory of the installation (same as `temps serve`). With
    /// `--pre-migration-backup` the backup is written to
    /// `<data dir>/backups/pre-migration/`. Defaults to the installed
    /// server's data directory when the database is that server's, else
    /// `~/.temps`. When it is (or may be) the server's but that directory
    /// cannot be read, a backup is refused rather than written to `~/.temps`.
    #[arg(long, env = "TEMPS_DATA_DIR")]
    pub data_dir: Option<std::path::PathBuf>,

    /// Before applying the migrations, dump the database to
    /// `<data dir>/backups/pre-migration/` so you can roll back to the
    /// previous release; nothing is applied if that dump fails. Off by
    /// default. Also settable with `TEMPS_PRE_MIGRATION_BACKUP=true`, the same
    /// variable `temps serve` reads.
    #[arg(
        long,
        env = "TEMPS_PRE_MIGRATION_BACKUP",
        value_parser = crate::commands::parse_bool_setting,
        conflicts_with = "skip_pre_migration_backup"
    )]
    pub pre_migration_backup: bool,

    /// No-op, kept so existing scripts keep working: the pre-migration
    /// backup is now off unless `--pre-migration-backup` is passed.
    #[arg(long, hide = true)]
    pub skip_pre_migration_backup: bool,

    /// Log level (trace, debug, info, warn, error)
    #[arg(long, env = "TEMPS_LOG_LEVEL", default_value = "info")]
    pub log_level: String,

    /// Log format: compact, full
    #[arg(long, env = "TEMPS_LOG_FORMAT", default_value = "compact")]
    pub log_format: String,

    /// Progress output format.
    ///
    /// When set to `json`, one NDJSON line is written to stdout per migration
    /// event instead of the human-readable text output. Designed for use by a
    /// parent process (e.g. the "Update Now" orchestration worker) that spawns
    /// `temps migrate --progress-format=json` as a child and parses its output
    /// line-by-line to track progress. The human-readable format remains the
    /// default for interactive use.
    ///
    /// JSON line shapes:
    ///
    /// ```json
    /// {"event":"started","index":1,"total":5,"name":"m20260811_..."}
    /// {"event":"finished","index":1,"total":5,"name":"...","success":true,"elapsed_ms":123}
    /// {"event":"finished","index":1,"total":5,"name":"...","success":false,"elapsed_ms":123,"error":"..."}
    /// ```
    #[arg(long, value_name = "FORMAT")]
    pub progress_format: Option<String>,
}

/// What `temps migrate` acts on.
struct MigrateTarget {
    database: crate::database_url_source::ResolvedDatabaseUrl,
    /// `--data-dir`, else the installed server's; `None` means `~/.temps`.
    data_dir: Option<std::path::PathBuf>,
    /// Why the installed server's data directory is unknown, when this is
    /// (or may be) its database: a backup in `~/.temps` would land away
    /// from the server's data, where nobody looks for it.
    server_data_dir_unknown: Option<String>,
}

enum MaintenanceRace<T> {
    Completed(T),
    Interrupted,
}

async fn race_maintenance<M, I, T>(maintenance: M, interrupt: I) -> MaintenanceRace<T>
where
    M: Future<Output = T>,
    I: Future,
{
    tokio::select! {
        result = maintenance => MaintenanceRace::Completed(result),
        _ = interrupt => MaintenanceRace::Interrupted,
    }
}

/// Runs a phase that checks `stop` between its batches. On interrupt it sets
/// `stop` and waits for the phase, so the batch under way commits or rolls
/// back and nothing is left running when the command reports the stop.
/// Returns the phase's result and whether it was interrupted.
async fn finish_batch_on_interrupt<P, I, T>(
    stop: &std::sync::atomic::AtomicBool,
    phase: P,
    interrupt: I,
) -> (T, bool)
where
    P: Future<Output = T>,
    I: Future,
{
    tokio::pin!(phase);
    tokio::select! {
        result = &mut phase => (result, false),
        _ = interrupt => {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            (phase.await, true)
        }
    }
}

/// What `temps migrate` prints when Ctrl+C stops a batched backfill. Nothing
/// in JSON mode, whose stdout carries only NDJSON events; the command's error
/// reports the stop.
fn backfill_interrupt_notice(use_json: bool, backfill: &str) -> Option<String> {
    (!use_json).then(|| format!("Interrupted — finishing the {backfill} batch under way…"))
}

/// The error for a batched backfill stopped by Ctrl+C, once its batch under
/// way has returned: what it had copied (`Ok(Some(..))`), no rows
/// (`Ok(None)`; it may still have committed a step with nothing to copy), or
/// the batch's error. A
/// batch that returned an error may still have committed (a failed `COMMIT`
/// reply), and after a lost connection the server may still be running it
/// until its statement timeout, so it says both are unknown; a rerun is safe
/// either way, since a batch skips what is already there.
fn interrupted_backfill_error<E: std::fmt::Display>(
    backfill: &str,
    result: Result<Option<String>, E>,
) -> anyhow::Error {
    match result {
        Ok(None) => anyhow::anyhow!(
            "{backfill} was interrupted before it copied any rows, and its batch under way \
             has returned, so nothing is left running. Re-run `temps migrate`, or start \
             `temps serve`, to resume it."
        ),
        Ok(Some(progress)) => anyhow::anyhow!(
            "{backfill} was interrupted after its batch under way committed, so no statement \
             is left running ({progress}). Re-run `temps migrate`, or start `temps serve`, to \
             resume it."
        ),
        Err(error) => anyhow::anyhow!(
            "{backfill} was interrupted and its batch under way returned an error: {error}. \
             Whether that batch committed is unknown, and if the connection was lost \
             PostgreSQL may still be running it until its 60-second statement timeout. \
             Re-running is safe, since a batch skips what is already there: re-run \
             `temps migrate`, or start `temps serve`, to resume it."
        ),
    }
}

/// What an interrupted access data model backfill had done, for its error:
/// `None` when it wrote nothing.
fn access_backfill_progress(
    summary: &temps_schema::AccessDataModelBackfillSummary,
) -> Option<String> {
    let mut done = Vec::new();
    if summary.foundation.batches > 0 {
        done.push(format!("{} rows copied", summary.foundation.rows));
    }
    if let Some(consumers) = summary.consumers.filter(|consumers| consumers.batches > 0) {
        done.push(format!(
            "{} sessions and {} grants linked to their consumers",
            consumers.sessions, consumers.grants
        ));
    }
    (!done.is_empty()).then(|| format!("{} so far", done.join(", ")))
}

/// Logs, and outside JSON mode prints, what the access data model backfill
/// did, if anything.
fn report_access_backfill(summary: &temps_schema::AccessDataModelBackfillSummary, use_json: bool) {
    let foundation = summary.foundation;
    if foundation.batches > 0 {
        info!(
            batches = foundation.batches,
            rows = foundation.rows,
            "Copied existing access consumers, revisions and vault members into the access data model"
        );
        if !use_json {
            println!(
                "  {} Copied {} existing access records into the access data model",
                "✓".green(),
                foundation.rows
            );
        }
    }
    if let Some(consumers) = summary
        .consumers
        .filter(|consumers| consumers.sessions > 0 || consumers.grants > 0)
    {
        info!(
            batches = consumers.batches,
            sessions = consumers.sessions,
            grants = consumers.grants,
            "Filled the consumer reference of existing access sessions and grants"
        );
        if !use_json {
            println!(
                "  {} Linked {} access sessions and {} grants to their consumers",
                "✓".green(),
                consumers.sessions,
                consumers.grants
            );
        }
    }
}

/// What `temps migrate` prints when Ctrl+C cancels a maintenance phase or
/// the migrations. Nothing in JSON mode, whose stdout carries only NDJSON
/// events; the command's error reports the stop.
fn maintenance_interrupt_notice(use_json: bool, phase: &str) -> Option<String> {
    (!use_json).then(|| format!("Interrupted — cancelling {phase}…"))
}

async fn interrupted_maintenance_error(
    database_url: &str,
    backend_pid: i32,
    phase: &str,
    use_json: bool,
) -> anyhow::Error {
    if let Some(notice) = maintenance_interrupt_notice(use_json, phase) {
        println!();
        println!("{}", notice.yellow());
    }
    match temps_database::cancel_migration_backend(database_url, backend_pid).await {
        Ok(()) => anyhow::anyhow!(
            "{phase} was interrupted and PostgreSQL confirmed the statement on backend \
             {backend_pid} is no longer active. \
             Re-run `temps migrate` to repair any invalid concurrent index and continue."
        ),
        Err(error) => anyhow::anyhow!(
            "{phase} was interrupted, but PostgreSQL did not confirm that backend {backend_pid} \
             stopped: {error}. Do not rerun migrations until that PID is no longer active; check \
             `SELECT pid, state, query FROM pg_stat_activity WHERE pid = {backend_pid}`."
        ),
    }
}

/// How post-migration maintenance ended, when it was not interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaintenanceOutcome {
    Complete,
    /// An index build failed and was left to `temps serve`, which retries it
    /// in the background from startup.
    IndexesDeferred,
    /// A batched backfill failed and was left to `temps serve`, which
    /// resumes it from startup. Its warning has been printed.
    BackfillDeferred,
}

/// `maintenance_backfill_deferred` NDJSON line for `--progress-format=json`:
/// a batched backfill failed and was left to `temps serve`.
#[derive(serde::Serialize)]
struct BackfillDeferredLine {
    event: &'static str,
    phase: &'static str,
    error: String,
}

impl BackfillDeferredLine {
    fn new(phase: &'static str, error: &impl std::fmt::Display) -> Self {
        Self {
            event: "maintenance_backfill_deferred",
            phase,
            error: error.to_string(),
        }
    }
}

/// `maintenance_indexes_deferred` NDJSON line for `--progress-format=json`.
#[derive(serde::Serialize)]
struct IndexesDeferredLine {
    event: &'static str,
    error: String,
}

async fn run_post_migration_maintenance(
    db: &Arc<temps_database::DbConnection>,
    database_url: &str,
    backend_pid: i32,
    use_json: bool,
) -> anyhow::Result<MaintenanceOutcome> {
    // Announce the phase BEFORE any work starts. Concurrent index builds and
    // continuous-aggregate refreshes routinely take minutes on a large install;
    // without a header and per-step lines the operator stares at a terminal that
    // looks hung after the last migration line and has no way to tell that
    // anything is still running.
    if !use_json {
        println!();
        println!("{}", "Post-migration maintenance…".bold());
        println!(
            "{}",
            "  Non-transactional work that runs outside the migrations above. \
             Ctrl+C cancels it safely; re-run `temps migrate` to resume."
                .dimmed()
        );
    }

    // In-place `\r` rewriting only reads correctly on a terminal. Piped into a
    // log file or journald it concatenates every step onto one unreadable line,
    // so non-TTY callers get one complete line per event instead.
    let interactive = std::io::stdout().is_terminal();

    // Track the backend each maintenance phase actually runs on. The index phase
    // uses a disposable connection, so by the time the backfill starts, the
    // connect-time `backend_pid` is a dead PID — cancelling it on Ctrl+C would
    // report "PID N is not a PostgreSQL backend process" while the refresh it was
    // meant to stop kept running. Phases announce their own PID; cancel that one.
    let phase_pid = Arc::new(std::sync::atomic::AtomicI32::new(backend_pid));

    let report_progress = {
        let phase_pid = phase_pid.clone();
        move |progress: temps_schema::MaintenanceProgress<'_>| {
            if let temps_schema::MaintenanceProgress::PhaseBackend { pid } = &progress {
                phase_pid.store(*pid, std::sync::atomic::Ordering::SeqCst);
            }
            if use_json {
                print_maintenance_json(progress);
            } else {
                print_maintenance(progress, interactive);
            }
        }
    };
    let current_pid = || phase_pid.load(std::sync::atomic::Ordering::SeqCst);

    let mut outcome = MaintenanceOutcome::Complete;
    match race_maintenance(
        temps_schema::run_post_migration_indexes_streaming(db, &report_progress),
        tokio::signal::ctrl_c(),
    )
    .await
    {
        MaintenanceRace::Completed(Ok(())) => {}
        // Every migration is committed by now, so this is deferred work, not a
        // failed upgrade: `temps serve` builds these indexes in the background
        // from startup and retries until they exist. A concurrent build has to
        // wait for every transaction older than it, and on a live install a
        // long query, export or backup can outlast the build's lock timeout.
        // Failing here made an online update stop on a fully migrated schema
        // and keep the previous release running against it.
        MaintenanceRace::Completed(Err(error)) => {
            outcome = MaintenanceOutcome::IndexesDeferred;
            warn!(
                "Post-migration index build did not finish; every migration is applied and \
                 the server builds the remaining indexes at startup: {error}"
            );
            if use_json {
                println!(
                    "{}",
                    serde_json::to_string(&IndexesDeferredLine {
                        event: "maintenance_indexes_deferred",
                        error: error.to_string(),
                    })?
                );
                let _ = std::io::stdout().flush();
            } else {
                println!(
                    "  {} {}",
                    "!".yellow(),
                    format!(
                        "Index build deferred: {error} (every migration is applied; the server \
                         builds the remaining indexes at startup, or re-run `temps migrate`)"
                    )
                    .yellow()
                );
            }
        }
        MaintenanceRace::Interrupted => {
            return Err(interrupted_maintenance_error(
                database_url,
                current_pid(),
                "post-migration index creation",
                use_json,
            )
            .await)
        }
    }

    match race_maintenance(
        temps_schema::run_post_migration_backfill_streaming(db, &report_progress),
        tokio::signal::ctrl_c(),
    )
    .await
    {
        MaintenanceRace::Completed(Ok(())) => {}
        MaintenanceRace::Completed(Err(error)) => {
            info!("Post-migration backfill skipped/failed (refresh policy will catch up): {error}");
            if !use_json {
                println!(
                    "  {} {}",
                    "!".yellow(),
                    format!("Backfill skipped: {error} (the refresh policy will catch up)")
                        .yellow()
                );
            }
        }
        MaintenanceRace::Interrupted => {
            return Err(interrupted_maintenance_error(
                database_url,
                current_pid(),
                "post-migration backfill",
                use_json,
            )
            .await)
        }
    }

    // Audit events written before vault attribution existed, in committed
    // batches. Vault audit pages use the slower read-time enumeration until it
    // completes; an interrupted or skipped run resumes at the next start.
    match race_maintenance(
        temps_schema::run_vault_audit_backfill(db),
        tokio::signal::ctrl_c(),
    )
    .await
    {
        MaintenanceRace::Completed(Ok(summary)) => {
            if summary.batches > 0 {
                info!(
                    batches = summary.batches,
                    attributed = summary.attributed,
                    "Attributed pre-migration audit events to their access vaults"
                );
                if !use_json {
                    println!(
                        "  {} Attributed {} audit events to their access vaults",
                        "✓".green(),
                        summary.attributed
                    );
                }
            }
        }
        MaintenanceRace::Completed(Err(error)) => {
            outcome = MaintenanceOutcome::BackfillDeferred;
            info!("Vault audit attribution skipped/failed (the server resumes it at startup): {error}");
            if use_json {
                println!(
                    "{}",
                    serde_json::to_string(&BackfillDeferredLine::new(
                        "vault audit attribution",
                        &error
                    ))?
                );
            } else {
                println!(
                    "  {} {}",
                    "!".yellow(),
                    format!("Vault audit attribution skipped: {error} (the server resumes it at startup)")
                        .yellow()
                );
            }
        }
        MaintenanceRace::Interrupted => {
            return Err(interrupted_maintenance_error(
                database_url,
                current_pid(),
                "vault audit attribution",
                use_json,
            )
            .await)
        }
    }

    // The access data that predates the access data model foundation, copied
    // into its tables in committed batches, then the consumer reference of
    // older sessions and grants filled, then ADR-131 phase 2's references
    // validated; each step starts only once the one before is complete, and
    // an interrupted run resumes at startup. The backfill owns its batches,
    // so Ctrl+C lets the batch under way finish rather than cancelling a
    // backend that may belong to an earlier phase.
    const ACCESS_BACKFILL: &str = "access data model backfill";
    let stop = std::sync::atomic::AtomicBool::new(false);
    let stopping = || stop.load(std::sync::atomic::Ordering::SeqCst);
    let (result, interrupted) = finish_batch_on_interrupt(
        &stop,
        temps_schema::run_access_data_model_backfill_until(db, &stopping),
        async {
            let _ = tokio::signal::ctrl_c().await;
            if let Some(notice) = backfill_interrupt_notice(use_json, ACCESS_BACKFILL) {
                println!();
                println!("{}", notice.yellow());
            }
        },
    )
    .await;
    match (result, interrupted) {
        // It finished before the interrupt reached it: nothing is left.
        (Ok(summary), _) if !interrupted || summary.references_validated => {
            report_access_backfill(&summary, use_json);
            if !summary.references_validated {
                // Only when a new copy began between its steps (a downgrade
                // and upgrade meanwhile): the server finishes it.
                outcome = MaintenanceOutcome::BackfillDeferred;
                info!("Access data model backfill left to the server: its copy started again meanwhile");
            }
        }
        (Err(error), false) => {
            outcome = MaintenanceOutcome::BackfillDeferred;
            info!("Access data model backfill skipped/failed (the server resumes it at startup): {error}");
            if use_json {
                println!(
                    "{}",
                    serde_json::to_string(&BackfillDeferredLine::new(ACCESS_BACKFILL, &error))?
                );
            } else {
                println!(
                    "  {} {}",
                    "!".yellow(),
                    format!("Access data model backfill skipped: {error} (the server resumes it at startup)")
                        .yellow()
                );
            }
        }
        (result, _) => {
            return Err(interrupted_backfill_error(
                ACCESS_BACKFILL,
                result.map(|summary| access_backfill_progress(&summary)),
            ))
        }
    }

    Ok(outcome)
}

impl MigrateCommand {
    /// The database to migrate and the data directory for its backup, from
    /// the shared resolver: this command's own sources first, then the
    /// installed service at `locations` (with that server's data directory).
    fn target(
        &self,
        locations: &crate::service_definition::ServiceLocations,
    ) -> Result<MigrateTarget, crate::database_url_source::DatabaseUrlNotFound> {
        let database = crate::database_url_source::resolve_database_url_in(
            self.database_url.as_deref(),
            crate::database_url_source::UrlDiscovery::InstalledService,
            locations,
        )?;
        let (service_dir, server_data_dir_unknown) =
            match crate::server_secrets::service_data_dir(&database) {
                Ok(dir) => (dir, None),
                Err(error) => (None, Some(error.to_string())),
            };
        Ok(MigrateTarget {
            data_dir: self.data_dir.clone().or(service_dir),
            database,
            server_data_dir_unknown,
        })
    }

    pub fn execute(self) -> anyhow::Result<()> {
        let MigrateTarget {
            database,
            data_dir: configured_data_dir,
            server_data_dir_unknown,
        } = self.target(&crate::service_definition::ServiceLocations::installed())?;
        database.announce_discovery();
        let database_url = database.into_url();

        // Local runtime — keep execute() synchronous (pingora compatibility).
        let rt = tokio::runtime::Runtime::new()?;

        let use_json = self
            .progress_format
            .as_deref()
            .map(|f| f.eq_ignore_ascii_case("json"))
            .unwrap_or(false);

        rt.block_on(async {
            // Connect WITHOUT auto-migrating; we run migrations explicitly so
            // any error surfaces here rather than during a server boot. The
            // connection is read-only until we actually apply, so it's safe to
            // use for the dry-run/plan preview as well.
            //
            // A single, stable backend (whose PID we capture) lets us cancel the
            // in-flight migration server-side on Ctrl+C — otherwise the Postgres
            // backend keeps running the DDL after the CLI exits, and a re-run
            // would race a second backend against it.
            let (db, backend_pid) = temps_database::connect_for_migrate(&database_url)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to connect to database: {}", e))?;

            // Read the plan up front (read-only) so we can show it before
            // applying anything — both for --dry-run and the confirmation gate.
            let pending = temps_schema::get_pending_migration_names(&db)
                .await
                .map_err(|e| anyhow::anyhow!("{}", e))?;

            // A database migrated by a newer release is not "up to date" for
            // this binary, even with nothing of its own to apply: say so on
            // stdout, not only in the stderr log.
            let schema_status = temps_schema::check_schema_compatibility(&db)
                .await
                .map_err(|e| anyhow::anyhow!("{}", e))?;
            if let Some(warning) = schema_status.newer_schema_warning() {
                if use_json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "schema_newer_than_binary",
                            "message": warning,
                        })
                    );
                    let _ = std::io::stdout().flush();
                } else {
                    println!("{} {}", "⚠".yellow(), warning.yellow());
                }
            }

            if pending.is_empty() {
                let schema_ahead = schema_status.newer_schema_warning().is_some();
                // The JSON event stays `up_to_date` (nothing to apply): the
                // newer schema is reported by its own event above.
                let message = if schema_ahead {
                    "No migrations of this binary to apply — the database schema is ahead \
                     of it (see the warning above)."
                } else {
                    "Database already up to date — no migrations to apply."
                };
                if use_json {
                    println!(
                        "{}",
                        serde_json::json!({ "event": "up_to_date", "message": message })
                    );
                    let _ = std::io::stdout().flush();
                } else if schema_ahead {
                    println!("{} {}", "⚠".yellow(), message.yellow());
                } else {
                    println!("{} {}", "✓".green(), message.green());
                }
                if !self.dry_run {
                    // The schema ledger can be current while a committed-batch
                    // authorization backfill is unfinished. Resume it before
                    // reporting maintenance success, preserving Ctrl+C cancellation.
                    tokio::select! {
                        result = temps_schema::run_migrations(&db) => {
                            result.map_err(|error| anyhow::anyhow!("{error}"))?;
                        }
                        _ = tokio::signal::ctrl_c() => {
                            return Err(interrupted_maintenance_error(
                                &database_url, backend_pid, "legacy vault-link backfill", use_json,
                            ).await);
                        }
                    }
                    // Non-transactional maintenance must remain retryable even
                    // after every schema migration is already recorded.
                    let outcome =
                        run_post_migration_maintenance(&db, &database_url, backend_pid, use_json)
                            .await?;
                    if !use_json && outcome == MaintenanceOutcome::Complete {
                        println!("{}", "✓ Post-migration maintenance complete.".green());
                    }
                }
                return Ok(());
            }

            if !use_json {
                print_pending_plan(&pending);
            }

            // --dry-run: stop here, never touch the schema.
            if self.dry_run {
                println!(
                    "{}",
                    format!(
                        "Dry run — {} migration(s) would be applied. Nothing was changed.",
                        pending.len()
                    )
                    .yellow()
                );
                println!("{}", "Re-run without --dry-run to apply them.".dimmed());
                return Ok(());
            }

            // Only a run that takes the backup writes into the data directory,
            // so only it is refused over where that would be, and before the
            // operator is asked to confirm.
            let data_dir = resolve_data_dir(configured_data_dir.as_deref())?;
            let policy =
                crate::commands::schema_upgrade::BackupPolicy::from_flag(self.pre_migration_backup);
            if crate::commands::schema_upgrade::takes_backup(&schema_status, policy) {
                check_backup_destination(
                    configured_data_dir.as_deref(),
                    server_data_dir_unknown.as_deref(),
                    &data_dir,
                    effective_uid(),
                )?;
            }

            // Confirmation gate. Skipped with --yes, in JSON mode (machine-driven),
            // or when stdin is not a TTY (piped/CI/systemd) so existing automation
            // never hangs on a prompt.
            if !self.yes
                && !use_json
                && std::io::stdin().is_terminal()
                && !confirm_apply(pending.len())?
            {
                println!("{}", "Migration cancelled. Nothing was changed.".dimmed());
                return Ok(());
            }

            // Schema guard + pre-migration backup, after the operator agreed
            // to the plan and before the first migration is applied.
            if !use_json {
                if self.pre_migration_backup {
                    println!(
                        "{}",
                        format!(
                            "Backing up the database to {} before migrating…",
                            temps_backup::pre_migration::pre_migration_backup_dir(&data_dir)
                                .display()
                        )
                        .dimmed()
                    );
                } else {
                    println!(
                        "{}",
                        format!(
                            "Migrating without a pre-migration backup (pass {} to take one).",
                            crate::commands::schema_upgrade::BACKUP_FLAG
                        )
                        .dimmed()
                    );
                }
            }
            let prepared = crate::commands::schema_upgrade::prepare_schema_upgrade(
                &db,
                &database_url,
                &data_dir,
                policy,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
            if let Some(backup) = &prepared.backup {
                if use_json {
                    println!(
                        "{}",
                        serde_json::to_string(&BackupCompletedLine {
                            event: "backup_completed",
                            path: backup.dump_path.display().to_string(),
                            size_bytes: backup.size_bytes,
                            elapsed_ms: backup.elapsed.as_millis() as u64,
                        })?
                    );
                    let _ = std::io::stdout().flush();
                } else {
                    println!(
                        "  {} {} ({}, {})",
                        "✓".green(),
                        backup.dump_path.display(),
                        format_size(backup.size_bytes),
                        format_elapsed(backup.elapsed)
                    );
                }
            }

            if !use_json {
                println!();
                println!("{}", "Applying…".bold());
            }

            // Stream progress so each migration is reported the moment it starts
            // and finishes — a slow index build shows as the in-flight line
            // rather than a frozen "Running database migrations…".
            //
            // Race the apply against Ctrl+C. On interrupt we cancel the migrating
            // backend SERVER-SIDE (the captured PID) — dropping the client future
            // alone would leave Postgres running the DDL, so a re-run could put a
            // second backend on the same schema. The cancelled statement's
            // transaction rolls back, leaving the DB at the last applied step.
            let report = if use_json {
                tokio::select! {
                    res = temps_schema::run_migrations_streaming(&db, print_progress_json) => {
                        res.map_err(|e| anyhow::anyhow!("{}", e))?
                    }
                    _ = tokio::signal::ctrl_c() => {
                        return Err(interrupted_maintenance_error(
                            &database_url, backend_pid, "migration execution", use_json,
                        ).await);
                    }
                }
            } else {
                tokio::select! {
                    res = temps_schema::run_migrations_streaming(&db, print_progress) => {
                        res.map_err(|e| anyhow::anyhow!("{}", e))?
                    }
                    _ = tokio::signal::ctrl_c() => {
                        return Err(interrupted_maintenance_error(
                            &database_url, backend_pid, "migration execution", use_json,
                        ).await);
                    }
                }
            };

            // Surface anything planned but not attempted (everything after a
            // failure) so the operator knows the set is incomplete.
            if !use_json {
                print_unattempted(&report);
            }

            // Stop here if a migration failed — do not run the backfill or
            // claim success. Surface which migration failed and why.
            if let Some(failed) = report.failed() {
                let reason = failed.error.as_deref().unwrap_or("unknown error");
                anyhow::bail!(
                    "Migration `{}` failed after {}: {}\n  \
                     The database is left at the last successfully-applied migration. \
                     Fix the cause and re-run `temps migrate`.",
                    failed.name,
                    format_elapsed(failed.elapsed),
                    reason
                );
            }

            // Keep Ctrl+C active through non-transactional maintenance too.
            // Tokio's process-wide signal handler remains installed after the
            // migration select above, so awaiting these phases directly would
            // swallow a later SIGINT and leave the operator unable to cancel.
            run_post_migration_maintenance(&db, &database_url, backend_pid, use_json).await?;

            let total: std::time::Duration = report.results.iter().map(|r| r.elapsed).sum();
            if use_json {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "complete",
                        "migrations_applied": report.results.len(),
                        "elapsed_ms": total.as_millis() as u64,
                    })
                );
                let _ = std::io::stdout().flush();
            } else {
                println!(
                    "{}",
                    format!(
                        "✓ {} migration(s) applied in {}. Safe to restart the server.",
                        report.results.len(),
                        format_elapsed(total)
                    )
                    .green()
                );
            }
            Ok::<(), anyhow::Error>(())
        })
    }
}

/// `backup_completed` NDJSON line for `--progress-format=json`.
#[derive(serde::Serialize)]
struct BackupCompletedLine {
    event: &'static str,
    path: String,
    size_bytes: u64,
    elapsed_ms: u64,
}

/// Refuse a pre-migration backup that is about to be written to `data_dir`
/// where it does not belong:
/// - into `~/.temps` for the installed server's database when the server's
///   own data directory is unknown, away from its data;
/// - as root, into a directory another account owns (a `User=` service's):
///   the backup directory and its lock would be root's, and `temps serve`
///   running as that account could no longer take its own backups. Root
///   writing into a directory that account controls is unsafe as well.
///
/// Only called when a backup will be taken: otherwise the data directory
/// only names leftovers to clean up.
fn check_backup_destination(
    configured: Option<&std::path::Path>,
    server_data_dir_unknown: Option<&str>,
    data_dir: &std::path::Path,
    euid: Option<u32>,
) -> anyhow::Result<()> {
    if let (None, Some(reason)) = (configured, server_data_dir_unknown) {
        return Err(anyhow::anyhow!(
            "Not taking the pre-migration backup: it would be written to this user's \
             ~/.temps, away from the server's data. {reason}. Nothing was changed"
        ));
    }
    if let Some((owner, path)) = euid.and_then(|euid| owned_by_another_account(data_dir, euid)) {
        return Err(anyhow::anyhow!(
            "Not taking the pre-migration backup as root: {} belongs to uid {owner}, so the \
             backup directory and its lock would be root's and `temps serve` running as that \
             account could no longer take its own backups. Run the command as that account \
             (`sudo -u '#{owner}' temps migrate {}`), or pass --data-dir with a directory \
             root owns. Nothing was changed",
            path.display(),
            crate::commands::schema_upgrade::BACKUP_FLAG
        ));
    }
    Ok(())
}

/// This process's effective uid, where there is one.
fn effective_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        Some(unsafe { libc::geteuid() })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// For a root `euid`, the owner of `dir` (or of its nearest existing
/// ancestor, which a missing `dir` would be created in) when that is not
/// root, with the path it was read from.
fn owned_by_another_account(dir: &std::path::Path, euid: u32) -> Option<(u32, std::path::PathBuf)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if euid != 0 {
            return None;
        }
        let (path, metadata) = dir.ancestors().find_map(|path| {
            std::fs::metadata(path)
                .ok()
                .map(|metadata| (path, metadata))
        })?;
        (metadata.uid() != 0).then(|| (metadata.uid(), path.to_path_buf()))
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, euid);
        None
    }
}

/// `--data-dir`/`TEMPS_DATA_DIR` (or the installed server's data directory,
/// when the URL came from its service definition), else `~/.temps` — the
/// same resolution as `temps serve`.
fn resolve_data_dir(configured: Option<&std::path::Path>) -> anyhow::Result<std::path::PathBuf> {
    match configured {
        Some(dir) => Ok(dir.to_path_buf()),
        None => dirs::home_dir()
            .map(|home| home.join(".temps"))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Cannot determine the data directory for the pre-migration backup: \
                     no home directory. Pass --data-dir or set TEMPS_DATA_DIR."
                )
            }),
    }
}

fn format_size(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

/// Print the pending-migration plan: a header plus one bullet per migration in
/// apply order. Shown up front before the confirmation gate, and reused by
/// `--dry-run`, so the operator sees exactly what would run before anything is
/// applied.
fn print_pending_plan(pending: &[String]) {
    println!();
    println!(
        "{}",
        format!("Pending migrations ({}):", pending.len()).bold()
    );
    for name in pending {
        println!("  {} {}", "-".dimmed(), name);
    }
    println!();
}

/// Prompt the operator to apply the pending migrations. Returns `true` to
/// proceed. Only called from an interactive terminal (TTY-gated by the caller).
fn confirm_apply(count: usize) -> anyhow::Result<bool> {
    print!("Apply {} migration(s)? [y/N] ", count);
    std::io::stdout().flush()?;

    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let input = input.trim().to_lowercase();

    Ok(input == "y" || input == "yes")
}

/// Live progress callback for [`temps_schema::run_migrations_streaming`].
///
/// On `Started`, prints the in-flight line WITHOUT a newline (and flushes) so a
/// slow migration is visibly "the one running" while it works. On `Finished`,
/// overwrites that line in place with the ✓/✗ result and timing.
fn print_progress(progress: temps_schema::MigrationProgress<'_>) {
    use temps_schema::MigrationProgress;
    match progress {
        MigrationProgress::Started { index, total, name } => {
            // `\r` + no newline: the Finished branch rewrites this same line.
            print!("  {} [{}/{}] {} …", "→".cyan(), index, total, name);
            let _ = std::io::stdout().flush();
        }
        MigrationProgress::Finished {
            index,
            total,
            result,
        } => {
            let prefix = format!("[{}/{}]", index, total).dimmed();
            if result.success {
                // \r returns to column 0; the result line is at least as long
                // as the "…" line it replaces, so no leftover characters remain.
                println!(
                    "\r  {} {} {} {}",
                    "✓".green(),
                    prefix,
                    result.name,
                    format!("({})", format_elapsed(result.elapsed)).dimmed()
                );
            } else {
                println!(
                    "\r  {} {} {} {}",
                    "✗".red(),
                    prefix,
                    result.name.red(),
                    format!("({})", format_elapsed(result.elapsed)).dimmed()
                );
                if let Some(err) = &result.error {
                    println!("      {}", err.red());
                }
            }
        }
    }
}

/// Machine-readable progress callback for `--progress-format=json`.
///
/// Emits one NDJSON line per event to stdout so a parent process can parse
/// migration progress without screen-scraping human text. Each line is a
/// self-contained JSON object terminated by `\n`.
///
/// Line shapes:
/// ```json
/// {"event":"started","index":1,"total":5,"name":"m20260811_..."}
/// {"event":"finished","index":1,"total":5,"name":"...","success":true,"elapsed_ms":123}
/// {"event":"finished","index":1,"total":5,"name":"...","success":false,"elapsed_ms":123,"error":"..."}
/// ```
fn print_progress_json(progress: temps_schema::MigrationProgress<'_>) {
    use temps_schema::MigrationProgress;
    match progress {
        MigrationProgress::Started { index, total, name } => {
            // Use serde_json::json! to avoid any escaping bugs in hand-rolled JSON.
            let line = serde_json::json!({
                "event": "started",
                "index": index,
                "total": total,
                "name": name,
            });
            println!("{line}");
        }
        MigrationProgress::Finished {
            index,
            total,
            result,
        } => {
            let elapsed_ms = result.elapsed.as_millis() as u64;
            let mut obj = serde_json::json!({
                "event": "finished",
                "index": index,
                "total": total,
                "name": result.name,
                "success": result.success,
                "elapsed_ms": elapsed_ms,
            });
            if let Some(err) = &result.error {
                obj["error"] = serde_json::Value::String(err.clone());
            }
            println!("{obj}");
        }
    }
    // Flush so the parent sees the line immediately — unbuffered stdout is
    // not guaranteed inside `tokio::spawn`, and the parent blocks on each line.
    let _ = std::io::stdout().flush();
}

/// Live progress callback for post-migration maintenance (human output).
///
/// On a terminal this uses the same in-place convention as [`print_progress`]:
/// the in-flight line is written without a newline and rewritten via `\r` as
/// work advances, so a 31-window backfill reports `[7/31]` as it goes instead
/// of printing nothing for several minutes. Each rewritten line is at least as
/// long as the one it replaces, so no characters are left behind.
///
/// When `interactive` is false (piped output, CI, systemd) every event gets its
/// own complete line — `\r` rewriting is unreadable in a log file.
fn print_maintenance(progress: temps_schema::MaintenanceProgress<'_>, interactive: bool) {
    use temps_schema::MaintenanceProgress;
    match progress {
        // Bookkeeping for the interrupt path, not something to show an operator
        // mid-run; the PID is surfaced in the interruption error if it matters.
        MaintenanceProgress::PhaseBackend { .. } => {}
        MaintenanceProgress::IndexStarted { name } => {
            if interactive {
                print!("  {} index {} …", "→".cyan(), name);
                let _ = std::io::stdout().flush();
            } else {
                println!("  {} index {} …", "→".cyan(), name);
            }
        }
        MaintenanceProgress::IndexFinished { name, elapsed } => {
            println!(
                "{}  {} index {} {}",
                if interactive { "\r" } else { "" },
                "✓".green(),
                name,
                format!("({})", format_elapsed(elapsed)).dimmed()
            );
        }
        MaintenanceProgress::ForeignKeyDetachStarted {
            table,
            constraint,
            chunks,
        } => {
            let line = format!(
                "  {} drop foreign key {} from {} ({} chunk(s)) …",
                "→".cyan(),
                constraint,
                table,
                chunks
            );
            if interactive {
                print!("{line}");
                let _ = std::io::stdout().flush();
            } else {
                println!("{line}");
            }
        }
        MaintenanceProgress::ForeignKeyDetachFinished {
            table,
            constraint,
            chunks,
            per_chunk,
            elapsed,
        } => {
            let how = if per_chunk {
                format!("{chunks} chunk(s), one per transaction")
            } else if chunks > 0 {
                format!("{chunks} chunk(s) in one transaction")
            } else {
                "plain table".to_string()
            };
            println!(
                "{}  {} dropped foreign key {} from {} {}",
                if interactive { "\r" } else { "" },
                "✓".green(),
                constraint,
                table,
                format!("({how}, {})", format_elapsed(elapsed)).dimmed()
            );
        }
        MaintenanceProgress::AggregateStarted { view, windows } => {
            if interactive {
                print!("  {} {} refresh [0/{}] …", "→".cyan(), view, windows);
                let _ = std::io::stdout().flush();
            } else {
                println!(
                    "  {} {} refresh: {} window(s) to process …",
                    "→".cyan(),
                    view,
                    windows
                );
            }
        }
        MaintenanceProgress::AggregateWindow {
            view,
            index,
            total,
            elapsed,
            error,
        } => {
            if let Some(error) = error {
                // A failed window gets its own permanent line — the operator
                // must be able to see WHICH window failed and why, even though
                // the backfill deliberately continues.
                println!(
                    "{}  {} {} window {}/{} failed: {}",
                    if interactive { "\r" } else { "" },
                    "!".yellow(),
                    view,
                    index,
                    total,
                    error.yellow()
                );
            }
            if interactive {
                print!(
                    "\r  {} {} refresh [{}/{}] … {}",
                    "→".cyan(),
                    view,
                    index,
                    total,
                    format!("(last window {})", format_elapsed(elapsed)).dimmed()
                );
                let _ = std::io::stdout().flush();
            } else {
                println!(
                    "  {} {} refresh [{}/{}] {}",
                    "·".dimmed(),
                    view,
                    index,
                    total,
                    format!("({})", format_elapsed(elapsed)).dimmed()
                );
            }
        }
        MaintenanceProgress::AggregateFinished {
            view,
            windows,
            failed,
            elapsed,
        } => {
            let suffix = if failed == 0 {
                format!("({})", format_elapsed(elapsed))
                    .dimmed()
                    .to_string()
            } else {
                format!("({}, {failed} window(s) failed)", format_elapsed(elapsed))
                    .yellow()
                    .to_string()
            };
            println!(
                "{}  {} {} refresh [{}/{}] {}          ",
                if interactive { "\r" } else { "" },
                if failed == 0 {
                    "✓".green()
                } else {
                    "!".yellow()
                },
                view,
                windows,
                windows,
                suffix
            );
        }
    }
}

/// Machine-readable maintenance progress for `--progress-format=json`.
///
/// Mirrors [`print_maintenance`] as NDJSON so the "Update Now" orchestration
/// worker can show the same phase to the user instead of a stalled progress
/// bar between the last migration and completion.
fn print_maintenance_json(progress: temps_schema::MaintenanceProgress<'_>) {
    println!("{}", maintenance_json(progress));
    let _ = std::io::stdout().flush();
}

/// The NDJSON line for one maintenance event. Split out from
/// [`print_maintenance_json`] so the wire contract is unit-testable.
fn maintenance_json(progress: temps_schema::MaintenanceProgress<'_>) -> serde_json::Value {
    use temps_schema::MaintenanceProgress;
    match progress {
        // Emitted so a parent process can report/kill the exact backend if the
        // child is terminated out from under it.
        MaintenanceProgress::PhaseBackend { pid } => serde_json::json!({
            "event": "maintenance_backend",
            "pid": pid,
        }),
        MaintenanceProgress::IndexStarted { name } => serde_json::json!({
            "event": "maintenance_index_started",
            "name": name,
        }),
        MaintenanceProgress::IndexFinished { name, elapsed } => serde_json::json!({
            "event": "maintenance_index_finished",
            "name": name,
            "elapsed_ms": elapsed.as_millis() as u64,
        }),
        MaintenanceProgress::ForeignKeyDetachStarted {
            table,
            constraint,
            chunks,
        } => serde_json::json!({
            "event": "maintenance_foreign_key_detach_started",
            "table": table,
            "constraint": constraint,
            "chunks": chunks,
        }),
        MaintenanceProgress::ForeignKeyDetachFinished {
            table,
            constraint,
            chunks,
            per_chunk,
            elapsed,
        } => serde_json::json!({
            "event": "maintenance_foreign_key_detach_finished",
            "table": table,
            "constraint": constraint,
            "chunks": chunks,
            "per_chunk": per_chunk,
            "elapsed_ms": elapsed.as_millis() as u64,
        }),
        MaintenanceProgress::AggregateStarted { view, windows } => serde_json::json!({
            "event": "maintenance_backfill_started",
            "view": view,
            "windows": windows,
        }),
        MaintenanceProgress::AggregateWindow {
            view,
            index,
            total,
            elapsed,
            error,
        } => serde_json::json!({
            "event": "maintenance_backfill_window",
            "view": view,
            "index": index,
            "total": total,
            "elapsed_ms": elapsed.as_millis() as u64,
            "success": error.is_none(),
            "error": error,
        }),
        MaintenanceProgress::AggregateFinished {
            view,
            windows,
            failed,
            elapsed,
        } => serde_json::json!({
            "event": "maintenance_backfill_finished",
            "view": view,
            "windows": windows,
            "failed": failed,
            "elapsed_ms": elapsed.as_millis() as u64,
        }),
    }
}

/// After a streaming apply, surface any planned migrations that were never
/// attempted (everything after a failure) so the operator knows the set is
/// incomplete. No-op on a fully successful run.
fn print_unattempted(report: &temps_schema::MigrationRunReport) {
    let attempted = report.results.len();
    if attempted < report.planned.len() {
        println!();
        println!(
            "{}",
            format!(
                "{} migration(s) not applied (stopped after the failure above):",
                report.planned.len() - attempted
            )
            .yellow()
        );
        for name in report.planned.iter().skip(attempted) {
            println!("  {} {}", "-".dimmed(), name.dimmed());
        }
    }
}

/// Human-friendly elapsed time: `820ms`, `1.34s`, `2m 3s`.
fn format_elapsed(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.2}s", d.as_secs_f64())
    } else {
        let secs = d.as_secs();
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::{race_maintenance, MaintenanceRace};

    /// An online update runs `temps migrate` while the previous release keeps
    /// serving. A concurrent index build waits for every older transaction,
    /// so one long reader (an export, a backup, a slow report) used to turn a
    /// fully applied schema into a failed migrate, and the update then kept
    /// the old binary running on the new schema. The build is left to the
    /// server instead, which finishes it once that reader is gone.
    #[tokio::test]
    async fn an_index_build_blocked_by_a_long_reader_is_deferred_not_failed() {
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping deferred index build: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        // A cancelled concurrent build leaves an invalid index behind, so ask
        // for a usable one rather than any relation of that name.
        let index_exists = || async {
            db.query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT COALESCE((SELECT indisvalid FROM pg_index WHERE indexrelid = \
                 to_regclass('idx_audit_logs_permission_denied_retention')), false) AS present",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<bool>("", "present")
            .unwrap()
        };
        db.execute_unprepared(
            "DROP INDEX CONCURRENTLY IF EXISTS idx_audit_logs_permission_denied_retention",
        )
        .await
        .unwrap();

        // A reader on its own connection whose snapshot predates the build.
        let reader_db = sea_orm::Database::connect(test.database_url.as_str())
            .await
            .unwrap();
        let reader = reader_db
            .begin_with_config(Some(sea_orm::IsolationLevel::RepeatableRead), None)
            .await
            .unwrap();
        reader.execute_unprepared("SELECT 1").await.unwrap();

        let outcome = super::run_post_migration_maintenance(&db, &test.database_url, 0, true)
            .await
            .expect("an index build that has to wait must not fail the migrate");
        assert_eq!(outcome, super::MaintenanceOutcome::IndexesDeferred);
        assert!(!index_exists().await, "the reader was still open");

        // Once the reader is gone a retry builds it: the server's background
        // one, or `temps migrate` run again.
        reader.commit().await.unwrap();
        reader_db.close().await.unwrap();
        let outcome = super::run_post_migration_maintenance(&db, &test.database_url, 0, true)
            .await
            .unwrap();
        assert_eq!(outcome, super::MaintenanceOutcome::Complete);
        assert!(index_exists().await);
        test.cleanup().await;
    }

    /// A batched backfill that fails is left to the server, and the command
    /// does not then report the maintenance as complete.
    #[tokio::test]
    async fn a_backfill_that_fails_is_deferred_not_reported_complete() {
        use sea_orm::{ConnectionTrait, TransactionTrait};

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping deferred backfill outcome: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        // Another session holds the copy's cursor, so its first batch gives
        // up at its lock timeout.
        let holder_db = sea_orm::Database::connect(test.database_url.as_str())
            .await
            .unwrap();
        let holder = holder_db.begin().await.unwrap();
        holder
            .execute_unprepared(
                "INSERT INTO access_foundation_backfill(phase) VALUES ('consumers') \
                 ON CONFLICT DO NOTHING; \
                 LOCK TABLE access_foundation_backfill IN ACCESS EXCLUSIVE MODE",
            )
            .await
            .unwrap();
        let outcome = super::run_post_migration_maintenance(&db, &test.database_url, 0, true)
            .await
            .expect("a backfill that cannot run must not fail the migrate");
        assert_eq!(outcome, super::MaintenanceOutcome::BackfillDeferred);

        holder.rollback().await.unwrap();
        holder_db.close().await.unwrap();
        let outcome = super::run_post_migration_maintenance(&db, &test.database_url, 0, true)
            .await
            .unwrap();
        assert_eq!(outcome, super::MaintenanceOutcome::Complete);
        test.cleanup().await;
    }

    #[tokio::test]
    async fn migrate_command_resumes_links_with_no_pending_schema_and_dry_run_does_not_write() {
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping migrate command retry: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection();
        db.execute_unprepared("INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES(9951,'Fixture','repo','owner','/','main','nodejs','cli-backfill-fixture',now(),now()); INSERT INTO access_vaults(id,project_id,name,service_ids) VALUES('vault_cli_retry',9951,'Fixture',ARRAY[]::text[])").await.unwrap();
        assert!(temps_schema::get_pending_migration_names(db)
            .await
            .unwrap()
            .is_empty());
        for dry_run in [true, false] {
            let mut command = parse(&["--yes"]).unwrap();
            command.database_url = Some(test.database_url.clone());
            command.dry_run = dry_run;
            tokio::task::spawn_blocking(move || command.execute())
                .await
                .unwrap()
                .unwrap();
            let row = db.query_one(Statement::from_string(DatabaseBackend::Postgres,
                "SELECT EXISTS(SELECT 1 FROM access_vault_links WHERE id='link_legacy_vault_cli_retry') AS linked")).await.unwrap().unwrap();
            assert_eq!(row.try_get::<bool>("", "linked").unwrap(), !dry_run);
        }
        test.cleanup().await;
    }

    #[test]
    fn data_dir_prefers_the_configured_directory() {
        let configured = std::path::Path::new("/srv/temps-data");
        assert_eq!(
            super::resolve_data_dir(Some(configured)).expect("configured dir"),
            configured
        );
        if let Some(home) = dirs::home_dir() {
            assert_eq!(
                super::resolve_data_dir(None).expect("home default"),
                home.join(".temps")
            );
        }
    }

    #[test]
    fn backup_sizes_are_human_readable() {
        assert_eq!(super::format_size(512), "0.5 KiB");
        assert_eq!(super::format_size(3 * 1024 * 1024 + 512 * 1024), "3.5 MiB");
    }

    #[test]
    fn backup_completed_line_is_ndjson_the_updater_ignores_safely() {
        let line = serde_json::to_string(&super::BackupCompletedLine {
            event: "backup_completed",
            path: "/data/backups/pre-migration/x.dump".to_string(),
            size_bytes: 10,
            elapsed_ms: 5,
        })
        .expect("serializes");
        assert_eq!(
            line,
            r#"{"event":"backup_completed","path":"/data/backups/pre-migration/x.dump","size_bytes":10,"elapsed_ms":5}"#
        );
    }

    #[tokio::test]
    async fn maintenance_race_observes_interrupts_after_migrations_finish() {
        let result = race_maintenance(std::future::pending::<()>(), std::future::ready(())).await;
        assert!(matches!(result, MaintenanceRace::Interrupted));
    }

    #[test]
    fn maintenance_backfill_window_json_reports_progress_and_failure() {
        use temps_schema::MaintenanceProgress;

        let ok = super::maintenance_json(MaintenanceProgress::AggregateWindow {
            view: "proxy_logs_stats_1m",
            index: 7,
            total: 31,
            elapsed: std::time::Duration::from_millis(1_200),
            error: None,
        });
        assert_eq!(ok["event"], "maintenance_backfill_window");
        assert_eq!(ok["view"], "proxy_logs_stats_1m");
        assert_eq!(ok["index"], 7);
        assert_eq!(ok["total"], 31);
        assert_eq!(ok["elapsed_ms"], 1_200);
        assert_eq!(ok["success"], true);
        assert!(ok["error"].is_null());

        let failed = super::maintenance_json(MaintenanceProgress::AggregateWindow {
            view: "events_hourly",
            index: 1,
            total: 1,
            elapsed: std::time::Duration::from_millis(5),
            error: Some("lock timeout".to_string()),
        });
        assert_eq!(failed["success"], false);
        assert_eq!(failed["error"], "lock timeout");
    }

    #[test]
    fn maintenance_index_json_events_are_distinguishable() {
        use temps_schema::MaintenanceProgress;

        let started = super::maintenance_json(MaintenanceProgress::IndexStarted { name: "idx_a" });
        assert_eq!(started["event"], "maintenance_index_started");
        assert_eq!(started["name"], "idx_a");

        let finished = super::maintenance_json(MaintenanceProgress::IndexFinished {
            name: "idx_a",
            elapsed: std::time::Duration::from_secs(3),
        });
        assert_eq!(finished["event"], "maintenance_index_finished");
        assert_eq!(finished["elapsed_ms"], 3_000);
    }

    #[test]
    fn maintenance_foreign_key_detach_json_events_report_how_it_went() {
        use temps_schema::MaintenanceProgress;

        let started = super::maintenance_json(MaintenanceProgress::ForeignKeyDetachStarted {
            table: "events",
            constraint: "fk_events_project_id",
            chunks: 1_460,
        });
        assert_eq!(started["event"], "maintenance_foreign_key_detach_started");
        assert_eq!(started["chunks"], 1_460);

        let finished = super::maintenance_json(MaintenanceProgress::ForeignKeyDetachFinished {
            table: "events",
            constraint: "fk_events_project_id",
            chunks: 1_460,
            per_chunk: true,
            elapsed: std::time::Duration::from_secs(2),
        });
        assert_eq!(finished["event"], "maintenance_foreign_key_detach_finished");
        assert_eq!(finished["table"], "events");
        assert_eq!(finished["per_chunk"], true);
        assert_eq!(finished["elapsed_ms"], 2_000);
    }

    /// Ctrl+C during a batched backfill lets the batch under way finish and
    /// starts no other, instead of dropping it mid-transaction.
    #[tokio::test]
    async fn an_interrupt_lets_the_batch_under_way_finish() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

        let stop = AtomicBool::new(false);
        let started = AtomicU32::new(0);
        let finished = AtomicU32::new(0);
        let (in_batch_tx, in_batch_rx) = tokio::sync::oneshot::channel::<()>();
        let phase = async {
            let mut in_batch = Some(in_batch_tx);
            while !stop.load(Ordering::SeqCst) {
                started.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = in_batch.take() {
                    let _ = tx.send(());
                }
                // The batch lasts until the interrupt has asked for the stop,
                // so the check below is the first to see it.
                while !stop.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
                finished.fetch_add(1, Ordering::SeqCst);
            }
            finished.load(Ordering::SeqCst)
        };
        let interrupt = async {
            let _ = in_batch_rx.await;
        };

        let (batches, interrupted) =
            super::finish_batch_on_interrupt(&stop, phase, interrupt).await;

        assert!(interrupted);
        assert_eq!(batches, 1, "the batch under way finished");
        assert_eq!(
            started.load(Ordering::SeqCst),
            1,
            "no batch started after the interrupt"
        );
        assert_eq!(finished.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_batched_phase_that_ends_first_is_not_interrupted() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (result, interrupted) = super::finish_batch_on_interrupt(
            &stop,
            std::future::ready(7),
            std::future::pending::<()>(),
        )
        .await;
        assert_eq!((result, interrupted), (7, false));
        assert!(!stop.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn the_maintenance_interrupt_notice_stays_out_of_json_output() {
        assert_eq!(
            super::maintenance_interrupt_notice(true, "vault audit attribution"),
            None
        );
        assert_eq!(
            super::maintenance_interrupt_notice(false, "vault audit attribution").as_deref(),
            Some("Interrupted — cancelling vault audit attribution…")
        );
    }

    #[test]
    fn the_backfill_interrupt_notice_stays_out_of_json_output() {
        assert_eq!(super::backfill_interrupt_notice(true, "a backfill"), None);
        assert!(super::backfill_interrupt_notice(false, "a backfill")
            .is_some_and(|notice| notice.contains("a backfill batch under way")));
    }

    #[test]
    fn an_interrupted_batch_that_failed_is_not_reported_as_rolled_back() {
        let failed = super::interrupted_backfill_error::<&str>(
            "access data model backfill",
            Err("connection reset during COMMIT"),
        )
        .to_string();
        assert!(!failed.contains("rolled back"), "{failed}");
        assert!(
            failed.contains("Whether that batch committed is unknown"),
            "{failed}"
        );
        assert!(!failed.contains("no statement is left running"), "{failed}");
        assert!(
            failed.contains("connection reset during COMMIT"),
            "{failed}"
        );

        let committed = super::interrupted_backfill_error::<&str>(
            "access data model backfill",
            Ok(Some("12 rows copied so far".to_string())),
        )
        .to_string();
        assert!(committed.contains("(12 rows copied so far)"), "{committed}");
        assert!(committed.starts_with("access data model backfill was interrupted"));

        let before_any =
            super::interrupted_backfill_error::<&str>("access data model backfill", Ok(None))
                .to_string();
        assert!(!before_any.contains("committed"), "{before_any}");
        assert!(!before_any.contains("started"), "{before_any}");
        assert!(
            before_any.contains("before it copied any rows"),
            "{before_any}"
        );
    }

    #[test]
    fn an_interrupted_access_backfill_reports_each_step_it_reached() {
        let mut summary = temps_schema::AccessDataModelBackfillSummary::default();
        assert_eq!(super::access_backfill_progress(&summary), None);
        summary.foundation.batches = 2;
        summary.foundation.rows = 12;
        assert_eq!(
            super::access_backfill_progress(&summary).as_deref(),
            Some("12 rows copied so far")
        );
        summary.consumers = Some(temps_schema::AccessConsumerBackfillSummary {
            batches: 1,
            sessions: 3,
            grants: 4,
            stopped: true,
            foundation_pending: false,
        });
        assert_eq!(
            super::access_backfill_progress(&summary).as_deref(),
            Some("12 rows copied, 3 sessions and 4 grants linked to their consumers so far")
        );
    }

    #[test]
    fn a_deferred_backfill_has_its_own_json_event() {
        let line = serde_json::to_value(super::BackfillDeferredLine::new(
            "access data model backfill",
            &"lock timeout",
        ))
        .unwrap();
        assert_eq!(line["event"], "maintenance_backfill_deferred");
        assert_eq!(line["phase"], "access data model backfill");
        assert_eq!(line["error"], "lock timeout");
    }

    #[tokio::test]
    async fn maintenance_race_returns_completed_work() {
        let result = race_maintenance(std::future::ready(42), std::future::pending::<()>()).await;
        assert!(matches!(result, MaintenanceRace::Completed(42)));
    }

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        migrate: super::MigrateCommand,
    }

    fn parse(extra: &[&str]) -> Result<super::MigrateCommand, clap::Error> {
        use clap::Parser;
        let mut args = vec!["temps", "--database-url", "postgres://localhost/temps"];
        args.extend_from_slice(extra);
        Cli::try_parse_from(args).map(|cli| cli.migrate)
    }

    #[test]
    fn the_pre_migration_backup_is_opt_in() {
        let default = parse(&[]).expect("no flags parse");
        assert!(!default.pre_migration_backup);
        let enabled = parse(&["--pre-migration-backup"]).expect("opt-in parses");
        assert!(enabled.pre_migration_backup);
    }

    #[test]
    fn the_update_child_arguments_parse() {
        use crate::commands::serve::self_update::migrate_child_args;
        let data_dir = std::path::Path::new("/srv/temps-data");
        for backup in [None, Some(data_dir)] {
            let args = migrate_child_args(backup);
            assert_eq!(args[0], "migrate");
            let rest: Vec<&str> = args[1..]
                .iter()
                .map(|arg| arg.to_str().expect("utf-8 argument"))
                .collect();
            let migrate = parse(&rest).expect("the update's migrate child arguments parse");
            assert!(migrate.yes);
            assert_eq!(migrate.pre_migration_backup, backup.is_some());
            assert_eq!(migrate.data_dir.as_deref(), backup);
        }
    }

    /// Parses `MigrateCommand` with the backup env variable's *name* swapped
    /// for one unique to `case`, so a test never reads or writes the real
    /// `TEMPS_PRE_MIGRATION_BACKUP` and cannot race with parallel tests.
    fn parse_with_backup_env(
        case: &str,
        value: &str,
        extra: &[&str],
    ) -> Result<super::MigrateCommand, clap::Error> {
        use clap::{Args, FromArgMatches};
        let name = format!("TEMPS_TEST_MIGRATE_{case}_BACKUP").to_uppercase();
        std::env::set_var(&name, value);
        // clap wants a 'static name; leaking a test-only string is harmless.
        let leaked: &'static str = Box::leak(name.clone().into_boxed_str());
        let command = super::MigrateCommand::augment_args(clap::Command::new("temps"))
            .mut_arg("pre_migration_backup", move |a| a.env(leaked));
        let mut argv = vec!["temps", "--database-url", "postgres://localhost/temps"];
        argv.extend_from_slice(extra);
        let result = command
            .try_get_matches_from(argv)
            .and_then(|matches| super::MigrateCommand::from_arg_matches(&matches));
        std::env::remove_var(name);
        result
    }

    #[test]
    fn the_pre_migration_backup_env_var_matches_serve() {
        use clap::CommandFactory;
        let command = Cli::command();
        let env = command
            .get_arguments()
            .find(|arg| arg.get_id() == "pre_migration_backup")
            .and_then(|arg| arg.get_env())
            .map(|name| name.to_string_lossy().into_owned());
        assert_eq!(env.as_deref(), Some("TEMPS_PRE_MIGRATION_BACKUP"));
    }

    #[test]
    fn the_pre_migration_backup_reads_its_env_var() {
        for (value, expected) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            let migrate = parse_with_backup_env("values", value, &[]).expect("env value parses");
            assert_eq!(migrate.pre_migration_backup, expected, "value {value:?}");
        }
        let error = match parse_with_backup_env("invalid", "disabled", &[]) {
            Ok(_) => panic!("an unrecognised value must not silently become true"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("'disabled' is not a boolean"), "{error}");
        assert!(
            parse_with_backup_env("flag", "false", &["--pre-migration-backup"])
                .expect("flag next to a false env value")
                .pre_migration_backup
        );
    }

    #[test]
    fn the_retired_skip_flag_is_still_accepted() {
        let skipped = parse(&["--skip-pre-migration-backup"]).expect("old scripts keep working");
        assert!(!skipped.pre_migration_backup);
        assert!(
            parse(&["--pre-migration-backup", "--skip-pre-migration-backup"]).is_err(),
            "asking for and against the backup at once must be rejected"
        );
    }

    /// `MigrateCommand` parsed from `extra` with its env-backed arguments
    /// pointed at variable names nothing sets, so the host's environment
    /// cannot leak into the test.
    fn parse_isolated(extra: &[&str]) -> super::MigrateCommand {
        use clap::{Args, FromArgMatches};
        let command = super::MigrateCommand::augment_args(clap::Command::new("temps"))
            .mut_arg("database_url", |a| {
                a.env("TEMPS_TEST_MIGRATE_UNSET_DATABASE_URL")
            })
            .mut_arg("data_dir", |a| a.env("TEMPS_TEST_MIGRATE_UNSET_DATA_DIR"))
            .mut_arg("pre_migration_backup", |a| {
                a.env("TEMPS_TEST_MIGRATE_UNSET_PRE_MIGRATION_BACKUP")
            });
        let mut argv = vec!["temps"];
        argv.extend_from_slice(extra);
        let matches = command.try_get_matches_from(argv).expect("migrate parses");
        super::MigrateCommand::from_arg_matches(&matches).expect("migrate arguments")
    }

    fn installer_unit(home: &std::path::Path) -> crate::service_definition::ServiceLocations {
        let unit = home.join("temps.service");
        crate::service_definition::test_support::write_trusted(
            &unit,
            format!(
                "[Service]\nExecStart={h}/.temps/bin/temps serve \\\n  \
                 --database-url=\"postgresql://temps:pw@127.0.0.1:5432/temps\" \\\n  \
                 --data-dir=\"{h}/.temps/data\"\n",
                h = home.display()
            ),
        )
        .unwrap();
        crate::service_definition::ServiceLocations {
            systemd_unit: Some(unit),
            launchd_agent: None,
        }
    }

    #[test]
    fn migrate_no_longer_requires_database_url() {
        assert!(parse_isolated(&[]).database_url.is_none());
    }

    #[test]
    fn migrate_uses_the_installed_services_database_and_data_dir() {
        let home = tempfile::tempdir().unwrap();
        let locations = installer_unit(home.path());
        let target = parse_isolated(&[])
            .target(&locations)
            .expect("found in the unit");
        assert_eq!(
            target.database.url(),
            "postgresql://temps:pw@127.0.0.1:5432/temps"
        );
        assert_eq!(target.data_dir, Some(home.path().join(".temps/data")));
    }

    #[test]
    fn migrate_flags_still_win_over_the_installed_service() {
        let home = tempfile::tempdir().unwrap();
        let locations = installer_unit(home.path());
        let target = parse_isolated(&[
            "--database-url",
            "postgres://elsewhere/temps",
            "--data-dir",
            "/srv/backups",
        ])
        .target(&locations)
        .expect("explicit values");
        assert_eq!(target.database.url(), "postgres://elsewhere/temps");
        assert_eq!(
            target.data_dir,
            Some(std::path::PathBuf::from("/srv/backups"))
        );
        // Another database: not the service's, so not its data dir either.
        let target = parse_isolated(&["--database-url", "postgres://elsewhere/temps"])
            .target(&locations)
            .expect("explicit url");
        assert_eq!(target.data_dir, None);
    }

    #[test]
    fn a_backup_never_goes_to_home_when_the_servers_data_dir_is_unknown() {
        let home = tempfile::tempdir().unwrap();
        let unit = home.path().join("temps.service");
        // No --data-dir and an account without a home: serve's data
        // directory cannot be told.
        crate::service_definition::test_support::write_trusted(
            &unit,
            "[Service]\nUser=temps-test-no-such-user\n\
             ExecStart=/usr/bin/temps serve --database-url=postgresql://temps:pw@127.0.0.1:5432/temps\n",
        )
        .unwrap();
        let locations = crate::service_definition::ServiceLocations {
            systemd_unit: Some(unit),
            launchd_agent: None,
        };
        let target = parse_isolated(&[])
            .target(&locations)
            .expect("found in the unit");
        assert_eq!(target.data_dir, None);
        let reason = target
            .server_data_dir_unknown
            .expect("the reason it is unknown");
        assert!(reason.contains("--data-dir"), "{reason}");

        let data = home.path().join(".temps");
        let error = super::check_backup_destination(None, Some(&reason), &data, None).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("Not taking the pre-migration backup")
                && message.contains("--data-dir"),
            "{message}"
        );
        // With --data-dir, nothing is in the way.
        let explicit = std::path::Path::new("/srv/temps-data");
        assert!(
            super::check_backup_destination(Some(explicit), Some(&reason), explicit, None).is_ok()
        );

        // With the service's data dir known, there is no reason to refuse.
        let locations = installer_unit(home.path());
        let target = parse_isolated(&[])
            .target(&locations)
            .expect("found in the unit");
        assert!(target.server_data_dir_unknown.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn root_never_writes_the_backup_into_another_accounts_data_dir() {
        use std::os::unix::fs::MetadataExt;
        let home = tempfile::tempdir().unwrap();
        let owner = std::fs::metadata(home.path()).unwrap().uid();
        if owner == 0 {
            // Running as root: no directory here belongs to another account.
            return;
        }
        // A data directory that does not exist yet would be created in its
        // parent, so the parent's owner is the one that counts.
        let data = home.path().join(".temps/data");
        assert_eq!(
            super::owned_by_another_account(&data, 0),
            Some((owner, home.path().to_path_buf()))
        );
        let error = super::check_backup_destination(None, None, &data, Some(0)).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(&format!("uid {owner}"))
                && message.contains(&format!("sudo -u '#{owner}'"))
                && message.contains("Nothing was changed"),
            "{message}"
        );
        // The account itself, or any account not root, writes as itself.
        assert!(super::check_backup_destination(None, None, &data, Some(owner)).is_ok());
        assert_eq!(super::owned_by_another_account(&data, owner), None);
    }

    #[test]
    fn only_a_run_that_takes_the_backup_checks_where_it_goes() {
        use crate::commands::schema_upgrade::{takes_backup, BackupPolicy};
        let pending = temps_schema::SchemaStatus::PendingUpgrade {
            applied: 3,
            pending: vec!["m20990101_000001_example".to_string()],
        };
        assert!(takes_backup(&pending, BackupPolicy::Enabled));
        assert!(!takes_backup(&pending, BackupPolicy::Disabled));
        // An up-to-date or fresh database takes none, flag or not.
        assert!(!takes_backup(
            &temps_schema::SchemaStatus::Fresh,
            BackupPolicy::Enabled
        ));
    }

    #[test]
    fn migrate_without_any_source_lists_what_it_checked() {
        let home = tempfile::tempdir().unwrap();
        let locations = crate::service_definition::ServiceLocations {
            systemd_unit: Some(home.path().join("temps.service")),
            launchd_agent: None,
        };
        let error = match parse_isolated(&[]).target(&locations) {
            Ok(_) => panic!("nothing configured must not resolve"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("TEMPS_DATABASE_URL_FILE"), "{error}");
        assert!(error.contains("temps.service: not found"), "{error}");
    }
}
