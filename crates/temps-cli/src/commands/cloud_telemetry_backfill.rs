// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps backfill cloud-telemetry` — re-send historical spans to Temps Cloud
//! at the project's current fidelity (ADR-040 §1).
//!
//! ```text
//! temps backfill cloud-telemetry --project <id> --from <ts> --to <ts> [--dry-run]
//! ```
//!
//! Raising `cloud_telemetry_fidelity` to `queryable` only changes spans
//! ingested *after* the change, which leaves a hole between "link established"
//! and "fidelity raised". This command fills it from whatever local storage
//! still holds.
//!
//! Structurally the sibling of `temps backfill clickhouse`: out of process,
//! cursor-based over `(start_time, id)`, batched, resumable, and safe to
//! re-run — Cloud dedupes on `submission_id` plus `(trace_id, span_id, ts)`.
//!
//! **`--dry-run` sends nothing.** It reports the exact row count, the estimated
//! metered bytes, and one fully projected example record, so "what am I about
//! to send and what will it cost" is answerable before the send rather than
//! after the invoice.
//!
//! # Run this with `temps serve` stopped
//!
//! Unlike the ClickHouse backfill, this one drives the *same* `CloudLink` state
//! file the running server uses for its live mirror. Two processes writing that
//! file will interleave submissions. Nothing is lost — Cloud's idempotency
//! covers it — but the run's own counters stop being trustworthy, so the
//! command says so up front.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::Args;
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use serde::{Deserialize, Serialize};
use temps_audit::AuditService;
use temps_core::{AuditLogger, DBDateTime};
use temps_geo::{GeoIpService, IpAddressService, MockGeoIpService};
use temps_otel::services::cloud_backfill::{
    backfill_cloud_telemetry_window, estimate_backfill, AppliedBackfillPolicies,
    BackfillDestination, BackfillPolicySource, CloudBackfillCursor, CloudBackfillReport,
    CloudBackfillSource, CloudBackfillWindowFailure, ExportSwitchUnreadable, DEFAULT_BATCH_SIZE,
};
use temps_otel::services::cloud_backfill_audit::{
    record_backfill_audit, CloudTelemetryBackfillAudit,
};
use temps_otel::services::cloud_backfill_progress::CloudBackfillProgressService;
use temps_otel::services::cloud_fidelity::{CloudPolicyCache, CloudTelemetryPolicy};
use tracing::warn;

/// Progress-bar layout, matching the sibling `temps backfill` commands.
const PROGRESS_TEMPLATE: &str =
    "  {bar:40.cyan/blue} {pos:>10}/{len:<10} {percent:>3}%  ETA {eta_precise}  {msg}";

#[derive(Args, Clone)]
pub struct CloudTelemetryBackfillArgs {
    /// Project whose spans should be backfilled. Required — this command
    /// egresses data, so it never operates on "all projects" implicitly.
    #[arg(long)]
    pub project: i32,

    /// PostgreSQL connection URL (system of record for project settings, and
    /// the span source unless ClickHouse is configured).
    // hide_env_values: a Postgres URL embeds credentials.
    /// When unset, the installed `temps serve` service's URL is used.
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,

    /// Lower bound of the backfill window (RFC3339, inclusive).
    #[arg(long)]
    pub from: String,

    /// Upper bound of the backfill window (RFC3339, inclusive).
    #[arg(long)]
    pub to: String,

    /// Instance data directory holding `encryption_key` and the Cloud link
    /// state. Defaults to `$TEMPS_DATA_DIR`, then `~/.temps`.
    #[arg(long, env = "TEMPS_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Spans per Cloud submission. Capped at the transport's own batch size.
    #[arg(long, default_value_t = DEFAULT_BATCH_SIZE)]
    pub batch_size: u64,

    /// Slice the window into chunks this many days wide, so the resume
    /// checkpoint advances at a useful granularity on long windows.
    #[arg(long, default_value_t = 1u32)]
    pub chunk_days: u32,

    /// Optional throttle: stay under this many spans per second, so a backfill
    /// on a live instance does not monopolise local read IO or the Cloud
    /// ingest allowance.
    #[arg(long)]
    pub rate_limit_spans_per_sec: Option<u64>,

    /// Report what would be sent — row count, estimated metered bytes, and one
    /// fully projected example record — and send nothing.
    #[arg(long)]
    pub dry_run: bool,

    /// Persist a checkpoint after every chunk and resume from it on the next
    /// invocation with the same window.
    #[arg(long)]
    pub resume: bool,

    /// Where to persist the resume checkpoint in local mode. Defaults to
    /// `<data-dir>/cloud-telemetry-backfill.state`. Stateless mode stores the
    /// checkpoint in PostgreSQL and ignores this option.
    #[arg(long)]
    pub state_file: Option<PathBuf>,

    /// ClickHouse HTTP endpoint. Set this (with the three below) when the OTel
    /// backend is ClickHouse — otherwise spans are read from the Postgres
    /// `otel_spans` table, which on a ClickHouse instance is empty.
    #[arg(long, env = "TEMPS_CLICKHOUSE_URL")]
    pub clickhouse_url: Option<String>,

    /// ClickHouse database holding the `spans` table.
    #[arg(long, env = "TEMPS_CLICKHOUSE_DATABASE")]
    pub clickhouse_database: Option<String>,

    /// ClickHouse username.
    #[arg(long, env = "TEMPS_CLICKHOUSE_USER")]
    pub clickhouse_user: Option<String>,

    /// ClickHouse password.
    #[arg(long, env = "TEMPS_CLICKHOUSE_PASSWORD", hide_env_values = true)]
    pub clickhouse_password: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CheckpointFile {
    last_start_time: Option<String>,
    last_row_id: Option<i64>,
    last_span_id: Option<String>,
    window_from: Option<String>,
    window_to: Option<String>,
    project_id: Option<i32>,
    /// The verified Cloud destination the spans before this point went to.
    /// A checkpoint written before this was recorded has neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination_origin: Option<String>,
    /// The Cloud organization the link was enrolled in. The instance id and
    /// origin survive a disconnect and a re-enrollment for another
    /// organization at the same backend; this does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination_organization: Option<String>,
    /// The project's pseudonym under the credential the spans before this
    /// point were sent with. A credential renewal in the same organization
    /// changes it, and Cloud files the spans under the new one: resuming
    /// would skip spans it never received under that pseudonym. The
    /// pseudonym is a keyed hash, so it records the credential without
    /// revealing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination_project_ref: Option<String>,
}

/// Where the spans of a run go, as a `--resume` checkpoint records it: the
/// verified link (instance id and origin) and the Cloud organization it is
/// enrolled in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CheckpointDestination {
    instance_id: uuid::Uuid,
    base_url: String,
    /// `None` for a link from before enrollments recorded their organization;
    /// a checkpoint for such a link cannot be resumed.
    organization: Option<uuid::Uuid>,
    /// The project's pseudonym under the current credential; see
    /// [`CheckpointFile::destination_project_ref`].
    project_ref: String,
}

impl CheckpointDestination {
    /// This run's destination for `project_id`: the verified link, its
    /// organization, and the project's pseudonym under its credential.
    fn of_link(
        link: &temps_cloud_client::CloudLink,
        linked: temps_cloud_client::LinkedDestination,
        project_id: i32,
    ) -> Result<Self, temps_cloud_client::CloudError> {
        Ok(Self::new(
            linked,
            link.tenant_id(),
            link.pseudonymize_telemetry_id("project", &project_id.to_string())?,
        ))
    }

    fn new(
        linked: temps_cloud_client::LinkedDestination,
        organization: Option<uuid::Uuid>,
        project_ref: String,
    ) -> Self {
        Self {
            instance_id: linked.instance_id,
            base_url: linked.base_url,
            organization,
            project_ref,
        }
    }
}

/// A `--resume` checkpoint that cannot be resumed against this run's
/// destination: the spans before it went somewhere else (or nobody recorded
/// where), so resuming would skip spans this destination never received.
#[derive(Debug, PartialEq, thiserror::Error)]
enum CheckpointRefused {
    #[error(
        "The --resume checkpoint for project {project_id} ({location}) was written for {checkpoint_destination}, but this run sends to {current_destination}. Resuming would skip spans this destination never received. Run without --resume to backfill the window from its start, and remove the old checkpoint ({location}) before resuming against this destination."
    )]
    DestinationChanged {
        project_id: i32,
        location: String,
        /// "Temps Cloud instance … at … in organization …", as recorded.
        checkpoint_destination: String,
        current_destination: String,
    },
}

/// Refuse a checkpoint whose recorded destination is not `destination`:
/// another instance, origin, organization or credential (the project's
/// pseudonym). One that recorded none of them, or no organization or
/// pseudonym, cannot be shown to match; nor can any checkpoint while the link
/// records no organization.
fn check_checkpoint_destination(
    file: &CheckpointFile,
    destination: &CheckpointDestination,
    project_id: i32,
    location: &str,
) -> Result<(), CheckpointRefused> {
    let current_instance = destination.instance_id.to_string();
    let current_organization = destination.organization.map(|id| id.to_string());
    if file.destination_instance_id.as_deref() == Some(current_instance.as_str())
        && file.destination_origin.as_deref() == Some(destination.base_url.as_str())
        && current_organization.is_some()
        && file.destination_organization == current_organization
        && file.destination_project_ref.as_deref() == Some(destination.project_ref.as_str())
    {
        return Ok(());
    }
    let describe = |instance: Option<&str>,
                    origin: Option<&str>,
                    organization: Option<&str>,
                    project_ref: Option<&str>| {
        const NOT_RECORDED: &str = "(not recorded)";
        format!(
            "Temps Cloud instance {} at {} in organization {} under the credential that names \
             the project {}",
            instance.unwrap_or(NOT_RECORDED),
            origin.unwrap_or(NOT_RECORDED),
            organization.unwrap_or(NOT_RECORDED),
            project_ref.unwrap_or(NOT_RECORDED),
        )
    };
    Err(CheckpointRefused::DestinationChanged {
        project_id,
        location: location.to_string(),
        checkpoint_destination: describe(
            file.destination_instance_id.as_deref(),
            file.destination_origin.as_deref(),
            file.destination_organization.as_deref(),
            file.destination_project_ref.as_deref(),
        ),
        current_destination: describe(
            Some(&current_instance),
            Some(&destination.base_url),
            current_organization.as_deref(),
            Some(&destination.project_ref),
        ),
    })
}

pub fn run(args: CloudTelemetryBackfillArgs) -> anyhow::Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run_async(args))
}

/// The server's own data directory with the server's database: its key
/// decrypts the Cloud link.
fn backfill_data_dir(
    args: &CloudTelemetryBackfillArgs,
    database: &crate::database_url_source::ResolvedDatabaseUrl,
) -> anyhow::Result<std::path::PathBuf> {
    Ok(match args.data_dir.clone() {
        Some(dir) => dir,
        None => match crate::server_secrets::service_data_dir(database)? {
            Some(dir) => dir,
            None => resolve_data_dir(None)?,
        },
    })
}

/// Whether this database belongs to a stateless control plane, refusing a run
/// whose own stateless setting disagrees with it.
async fn stateless_matches_database(
    db: &sea_orm::DatabaseConnection,
    bootstrap_stateless: bool,
) -> anyhow::Result<bool> {
    let persisted_mode = temps_config::installation_mode(db).await?;
    if persisted_mode.is_stateless() && !bootstrap_stateless {
        return Err(anyhow::anyhow!(
            "This database belongs to a stateless control plane. Re-run the Cloud telemetry backfill with TEMPS_STATELESS=true and the original injected configuration."
        ));
    }
    if bootstrap_stateless && !persisted_mode.is_stateless() {
        return Err(anyhow::anyhow!(
            "Cloud telemetry backfill requires a database already bound to a stateless control plane; complete stateless adoption with `temps serve` first."
        ));
    }
    Ok(persisted_mode.is_stateless())
}

async fn run_async(args: CloudTelemetryBackfillArgs) -> anyhow::Result<()> {
    print_header();

    let (from, to) = parse_window(&args)?;
    let database = crate::database_url_source::resolve_database_url(
        args.database_url.as_deref(),
        crate::database_url_source::UrlDiscovery::InstalledService,
    )?;
    database.announce_discovery();
    let data_dir = backfill_data_dir(&args, &database)?;
    let database_url = database.url();

    let bootstrap_stateless = temps_config::bootstrap_stateless_requested()?;
    let _control_plane_owner = if bootstrap_stateless {
        Some(
            super::serve::stateless::ControlPlaneOwner::acquire(database_url)
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Could not acquire exclusive stateless control-plane ownership for Cloud backfill: {error}"
                    )
                })?,
        )
    } else {
        None
    };
    let db = temps_database::connect_without_migrations(database_url).await?;
    let stateless = stateless_matches_database(db.as_ref(), bootstrap_stateless).await?;
    // After the mode checks, which only read, so a run they reject creates
    // no secret files; before migrations, so a missing or malformed key
    // fails with nothing changed.
    let key = crate::server_secrets::encryption_key(&data_dir, &database)?;
    key.announce();
    let encryption = Arc::new(key.into_encryption()?);
    if !stateless {
        temps_schema::ensure_no_unprotected_upgrade(db.as_ref()).await?;
        temps_schema::run_migrations(db.as_ref()).await?;
    }
    let link = load_cloud_link(&data_dir, encryption, db.clone(), database_url, stateless).await?;
    let compression = temps_config::stored_clickhouse_compression(db.as_ref()).await;
    let source = build_source(&args, db.clone(), compression)?;

    // `resolve_project` rather than `policy_for`: the latter answers `Metered`
    // for a project that does not exist, which would send the operator off to
    // raise a fidelity setting on a project id they mistyped.
    let policies = CloudPolicyCache::new(db.clone());
    let policy = policies.resolve_project(args.project).await?;

    // Proven before anything is sent, reported in the plan either way, and
    // enforced only after `--dry-run` returns: an estimate sends nothing, so
    // it stays available while the operator fixes what did not match.
    let destination = backfill_destination(&link, db.as_ref(), &data_dir).await;

    print_plan(&args, &source, &policy, from, to);
    print_destination(&destination);

    // Always estimate first: it is the `--dry-run` answer, the progress bar's
    // denominator, and — because it refuses on the same conditions a real run
    // does — the earliest point a misconfiguration surfaces.
    let estimate = estimate_backfill(&source, &link, &policy, args.project, from, to).await?;
    print_estimate(&estimate);

    if args.dry_run {
        print_example_record(&source, &link, &policy, args.project, from, to).await?;
        println!();
        println!(
            "{} {}",
            "✓".bright_green(),
            "Dry run — nothing was sent to Temps Cloud.".bright_white()
        );
        return Ok(());
    }

    // The destination printed with the plan; a live run needs it proven.
    let destination = CheckpointDestination::of_link(&link, destination?, args.project)?;

    if estimate.spans == 0 {
        println!(
            "{} No local spans in this window — nothing to backfill.",
            "✓".bright_green()
        );
        return Ok(());
    }

    println!(
        "{} {}",
        "!".bright_yellow(),
        "This drives the same Cloud link state `temps serve` uses. Stop the \
         server first, or expect this run's counters to interleave with the live mirror's."
            .bright_yellow()
    );
    println!();

    let state_path = checkpoint_path(&args, &data_dir);
    let mut cursor = if stateless {
        load_postgres_checkpoint(db.as_ref(), &args, from, to, &destination).await?
    } else {
        load_checkpoint_or_default(&args, &state_path, from, to, &destination)?
    };
    if cursor != CloudBackfillCursor::default() {
        println!(
            "{} Resuming from checkpoint at {}",
            "→".bright_blue(),
            cursor
                .last_start_time
                .map(|ts| ts.to_rfc3339())
                .unwrap_or_else(|| "the start of the window".to_string())
                .bright_cyan()
        );
    }

    let rate_limit = args.rate_limit_spans_per_sec.map(|per_second| {
        let seconds = args.batch_size as f64 / per_second.max(1) as f64;
        Duration::from_millis((seconds * 1000.0) as u64)
    });

    let progress = ProgressBar::new(estimate.spans);
    progress.set_style(progress_style());

    // The Console's half of the progress story. The local checkpoint above is
    // private to this terminal; this row is what `temps serve` and the UI can
    // see, so an operator who did not type this command can still tell whether
    // a backfill is running, stalled or done (CLAUDE.md: a feature the user
    // cannot find does not exist).
    let shared = CloudBackfillProgressService::new(db.clone());
    report_progress(
        &shared.start(args.project, estimate.spans, from, to).await,
        "start",
    );

    // The permanent half. The progress row above is `UNIQUE (project_id)` and
    // is overwritten by the next run; these entries accumulate, so "did we ship
    // this project's real span data, which window, and when" stays answerable
    // after a re-run. Written before the first span is offered.
    let audit = audit_logger(db.clone());
    let audit_event = CloudTelemetryBackfillAudit::started(
        args.project,
        from,
        to,
        policy.fidelity,
        policy.attribute_allowlist.len(),
        source.describe(),
        estimate.spans,
    );
    record_backfill_audit(audit.as_ref(), &audit_event).await;

    let chunks = split_window(from, to, args.chunk_days);
    let mut totals = RunTotals::default();
    let checkpoint = args.resume.then_some(Checkpoint {
        db: db.as_ref(),
        stateless,
        state_path: &state_path,
        args: &args,
        window: (from, to),
        destination: &destination,
    });

    for (index, (chunk_from, chunk_to)) in chunks.iter().copied().enumerate() {
        progress.set_message(format!(
            "chunk {}/{} ({}…{})",
            index + 1,
            chunks.len(),
            chunk_from.format("%Y-%m-%d"),
            chunk_to.format("%Y-%m-%d"),
        ));

        // Chunks entirely behind the cursor were completed by a previous run.
        if let Some(last) = cursor.last_start_time {
            if chunk_to < last {
                continue;
            }
        }

        let already_shipped = totals.spans;
        let report = match backfill_cloud_telemetry_window(
            &source,
            &link,
            BackfillDestination::CurrentLink,
            // Re-read before every batch, so a consent change made while the
            // backfill runs applies from the next batch, and so does the
            // operator switching export off: this process's link does not
            // see the switch change.
            &StoredExportSwitch {
                policies: &policies,
                db: db.as_ref(),
            },
            args.project,
            chunk_from,
            chunk_to,
            args.batch_size,
            cursor.clone(),
            rate_limit,
            |running| progress.set_position(already_shipped + running.spans_shipped),
        )
        .await
        {
            Ok(report) => report,
            Err(failure) => {
                let CloudBackfillWindowFailure {
                    progress: partial,
                    error,
                } = *failure;
                // Batches Cloud acknowledged before the stop are gone and
                // billed: count them, and move the checkpoint past them so a
                // `--resume` does not ship them again.
                totals
                    .add_stopped(&partial, &mut cursor, checkpoint.as_ref())
                    .await;
                // Leave the shared record in a state that explains itself. A
                // `running` row frozen forever is exactly the "spinner that
                // never resolves" this feature exists to avoid.
                progress.abandon_with_message("failed");
                report_progress(
                    &shared
                        .fail(
                            args.project,
                            totals.spans,
                            estimate.spans,
                            error.to_string(),
                        )
                        .await,
                    "failure",
                );
                // Whatever already shipped is gone and billed, so the audit
                // trail records the partial figure rather than nothing.
                record_backfill_audit(
                    audit.as_ref(),
                    &audit_event.failed(
                        totals.spans,
                        totals.bytes,
                        &totals.policies,
                        error.to_string(),
                    ),
                )
                .await;
                return Err(error.into());
            }
        };

        cursor = report.final_cursor.clone();
        totals.add(&report);
        progress.set_position(totals.spans);

        // Same cadence as the local checkpoint: one cheap metadata UPDATE per
        // chunk, not per batch.
        report_progress(
            &shared
                .record_progress(args.project, totals.spans, estimate.spans)
                .await,
            "progress",
        );

        if let Some(checkpoint) = &checkpoint {
            checkpoint.save(&cursor).await?;
        }
    }

    progress.finish_with_message("done");
    report_progress(
        &shared
            .complete(args.project, totals.spans, estimate.spans)
            .await,
        "completion",
    );
    record_backfill_audit(
        audit.as_ref(),
        &audit_event.succeeded(totals.spans, totals.bytes, &totals.policies),
    )
    .await;

    println!();
    println!(
        "{} Backfill complete (this run): {} span(s) accepted by Temps Cloud",
        "✓".bright_green(),
        totals.spans.to_string().bright_white().bold(),
    );
    println!(
        "    Estimated metered bytes: {}",
        format_bytes(totals.bytes).bright_cyan()
    );
    println!(
        "    {}",
        "Temps Cloud's own acknowledgement is the authoritative billing figure.".bright_black()
    );

    if args.resume {
        // A clean end-to-end run: clear the checkpoint so the next invocation
        // against a different window does not resume into it.
        if stateless {
            clear_postgres_checkpoint(db.as_ref(), args.project).await?;
        } else {
            let _ = fs::remove_file(&state_path);
        }
    }

    Ok(())
}

/// Log — never propagate — a failed write to the shared progress record.
///
/// The record is bookkeeping *about* a data transfer, not part of it. Aborting
/// a paid, half-finished egress because a status field would not persist is
/// strictly worse than losing the status field, and the terminal's own progress
/// bar is unaffected either way. The warning is loud enough that an operator
/// who then finds the Console stale knows why.
fn report_progress<T>(
    outcome: &Result<T, temps_otel::services::CloudBackfillProgressError>,
    stage: &str,
) {
    if let Err(error) = outcome {
        warn!(
            stage,
            error = %error,
            "Could not update the shared backfill progress record; the transfer is \
             unaffected but the Console will show stale progress for this run"
        );
    }
}

// ---------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------

/// The styled bar, degrading to indicatif's default if the template ever fails
/// to compile.
///
/// [`PROGRESS_TEMPLATE`] is a constant and a test pins that it parses, so the
/// fallback is unreachable in practice — but an `expect` here would abort a
/// paid, in-flight egress over a cosmetic detail, and this repo does not permit
/// `expect` in a production path regardless of how unreachable it looks.
fn progress_style() -> ProgressStyle {
    match ProgressStyle::with_template(PROGRESS_TEMPLATE) {
        Ok(style) => style.progress_chars("█▓░"),
        Err(error) => {
            warn!(
                %error,
                "Could not build the progress bar style; falling back to the default bar"
            );
            ProgressStyle::default_bar()
        }
    }
}

/// The audit sink for this run.
///
/// `AuditService` takes an `IpAddressService` because request-borne events
/// resolve a client IP. A backfill has no request and no client IP — its audit
/// entries report `ip_address: None` — so the geolocation dependency is never
/// consulted, and wiring the real MaxMind reader here would read a database
/// into a one-shot process to serve exactly zero lookups.
fn audit_logger(db: Arc<sea_orm::DatabaseConnection>) -> Arc<dyn AuditLogger> {
    let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
    let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
    Arc::new(AuditService::new(db, ip_service))
}

fn parse_window(args: &CloudTelemetryBackfillArgs) -> anyhow::Result<(DBDateTime, DBDateTime)> {
    let from = chrono::DateTime::parse_from_rfc3339(&args.from)
        .map_err(|e| anyhow::anyhow!("--from is not a valid RFC3339 timestamp: {e}"))?
        .with_timezone(&chrono::Utc);
    let to = chrono::DateTime::parse_from_rfc3339(&args.to)
        .map_err(|e| anyhow::anyhow!("--to is not a valid RFC3339 timestamp: {e}"))?
        .with_timezone(&chrono::Utc);
    if from > to {
        anyhow::bail!(
            "--from ({}) is after --to ({}); refusing to backfill an empty window",
            from.to_rfc3339(),
            to.to_rfc3339()
        );
    }
    Ok((from, to))
}

fn resolve_data_dir(explicit: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir);
    }
    dirs::home_dir()
        .map(|home| home.join(".temps"))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Could not determine the instance data directory. Pass --data-dir \
                 or set TEMPS_DATA_DIR."
            )
        })
}

/// Load the same link state the server uses, decrypted with the same key.
async fn load_cloud_link(
    data_dir: &Path,
    encryption: Arc<temps_core::EncryptionService>,
    db: Arc<sea_orm::DatabaseConnection>,
    database_url: &str,
    stateless: bool,
) -> anyhow::Result<Arc<temps_cloud_client::CloudLink>> {
    let link = if stateless {
        Arc::new(
            temps_cloud_client::CloudLink::load_encrypted_postgres(
                data_dir.to_path_buf(),
                env!("CARGO_PKG_VERSION"),
                encryption,
                Arc::clone(&db),
                database_url.to_string(),
                false,
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!("Could not load stateless Cloud link state: {error}")
            })?,
        )
    } else {
        Arc::new(temps_cloud_client::CloudLink::load_encrypted(
            data_dir.to_path_buf(),
            env!("CARGO_PKG_VERSION"),
            encryption,
        ))
    };
    apply_stored_telemetry_switch(&link, db.as_ref()).await?;
    Ok(link)
}

/// The project's stored policy, plus the operator's stored export switch.
///
/// The link this command loads applies the switch once, at startup; the
/// server's link follows it after that, this one does not. Read again before
/// every batch, an operator switching export off in the Console stops the
/// run at its next batch, and a switch that cannot be read stops it too.
struct StoredExportSwitch<'a> {
    policies: &'a CloudPolicyCache,
    db: &'a sea_orm::DatabaseConnection,
}

#[async_trait::async_trait]
impl BackfillPolicySource for StoredExportSwitch<'_> {
    async fn current_policy(
        &self,
        project_id: i32,
    ) -> Result<CloudTelemetryPolicy, temps_otel::services::cloud_fidelity::CloudPolicyError> {
        self.policies.resolve_project(project_id).await
    }

    async fn telemetry_export_switch(&self) -> Result<Option<bool>, ExportSwitchUnreadable> {
        temps_config::stored_cloud_telemetry_enabled(self.db)
            .await
            .map(Some)
            .map_err(|error| ExportSwitchUnreadable {
                reason: error.to_string(),
            })
    }
}

/// Apply the operator's stored telemetry-export switch to a freshly loaded
/// link, as `temps serve` does at startup. A loaded link starts with export
/// off, so without this every run was refused as if the operator had
/// switched it off. Only switched on here: when the setting is off the link
/// already refuses, and switching off would rewrite the link state the
/// server shares.
async fn apply_stored_telemetry_switch(
    link: &temps_cloud_client::CloudLink,
    db: &sea_orm::DatabaseConnection,
) -> anyhow::Result<()> {
    let enabled = temps_config::stored_cloud_telemetry_enabled(db)
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Could not read whether Temps Cloud telemetry export is switched on: {error}"
            )
        })?;
    if enabled {
        link.set_feature_switches(temps_cloud_client::CloudFeatureSwitches {
            telemetry: true,
            ..Default::default()
        })
        .map_err(|error| {
            anyhow::anyhow!("Could not apply the Temps Cloud telemetry export switch: {error}")
        })?;
    }
    Ok(())
}

/// Why a live send was refused: the loaded Cloud link cannot be shown to be
/// the one this database's server uses, or it would send somewhere other than
/// the backend this database names.
#[derive(Debug, PartialEq, thiserror::Error)]
enum DestinationRefused {
    #[error(
        "Could not read {what} from the database, so the destination cannot be checked: {reason}"
    )]
    Unreadable { what: &'static str, reason: String },
    #[error(
        "This database names {configured:?} as its Temps Cloud backend, which is not a valid backend: {reason}"
    )]
    InvalidBackend { configured: String, reason: String },
    #[error(
        "The Cloud link in {data_dir} holds no credential, so there is nowhere to send spans. Link this instance first, or pass the --data-dir of the server that uses this database."
    )]
    NotLinked { data_dir: String },
    #[error("The Cloud link in {data_dir} could not be read: {reason}")]
    LinkUnreadable { data_dir: String, reason: String },
    #[error(
        "This database names {configured} as its Temps Cloud backend, but the Cloud link in {data_dir} was issued by {link_origin}. `temps serve` refuses this pairing at startup; this run sends nothing either. Pass the --data-dir of the server that uses this database, or fix the backend in Cloud settings."
    )]
    BackendMismatch {
        configured: String,
        link_origin: String,
        data_dir: String,
    },
    #[error(
        "This database has no record of which Cloud link its server uses, so the link in {data_dir} (instance {link_instance_id}) cannot be shown to be its own. Start `temps serve` with this database once, so it records its link, then re-run."
    )]
    NoRecordedLink {
        data_dir: String,
        link_instance_id: uuid::Uuid,
    },
    #[error(
        "The Cloud link in {data_dir} is instance {link_instance_id} at {link_origin}, but this database's server uses instance {recorded_instance_id} at {recorded_origin}. Sending would ship this database's spans under another installation's credential. Pass the --data-dir of the server that uses this database."
    )]
    LinkBelongsElsewhere {
        data_dir: String,
        link_instance_id: uuid::Uuid,
        link_origin: String,
        recorded_instance_id: uuid::Uuid,
        recorded_origin: String,
    },
}

/// Where a live run would send this database's spans, proven before anything
/// is sent: the loaded link holds a credential, the backend this database's
/// settings name is the one that credential was issued by (the comparison
/// `temps serve` makes at startup), and the link is the one this database's
/// server recorded as its own. A key that decrypts the link proves only that
/// the data directory and the key belong together, not that either belongs
/// to this database.
async fn backfill_destination(
    link: &temps_cloud_client::CloudLink,
    db: &sea_orm::DatabaseConnection,
    data_dir: &Path,
) -> Result<temps_cloud_client::LinkedDestination, DestinationRefused> {
    let data_dir_text = data_dir.display().to_string();
    let configured = temps_config::stored_cloud_backend_url(db)
        .await
        .map_err(|error| DestinationRefused::Unreadable {
            what: "the configured Temps Cloud backend",
            reason: error.to_string(),
        })?;
    let backend = temps_cloud::parse_backend(&configured, link.allows_loopback_development())
        .map_err(|error| DestinationRefused::InvalidBackend {
            configured: configured.clone(),
            reason: error.to_string(),
        })?;
    let linked = match link.linked_destination(&backend) {
        Ok(Some(linked)) => linked,
        Ok(None) => {
            return Err(DestinationRefused::NotLinked {
                data_dir: data_dir_text,
            })
        }
        Err(temps_cloud_client::state::StateError::BackendChangeRequiresDisconnect {
            current,
            requested,
        }) => {
            return Err(DestinationRefused::BackendMismatch {
                configured: requested,
                link_origin: current,
                data_dir: data_dir_text,
            })
        }
        Err(error) => {
            return Err(DestinationRefused::LinkUnreadable {
                data_dir: data_dir_text,
                reason: error.to_string(),
            })
        }
    };
    let recorded = temps_cloud::recorded_link_binding(db)
        .await
        .map_err(|error| DestinationRefused::Unreadable {
            what: "which Cloud link this database's server uses",
            reason: error.to_string(),
        })?;
    link_is_this_databases(linked, recorded, data_dir_text)
}

fn link_is_this_databases(
    linked: temps_cloud_client::LinkedDestination,
    recorded: Option<temps_cloud_client::LinkedDestination>,
    data_dir: String,
) -> Result<temps_cloud_client::LinkedDestination, DestinationRefused> {
    let Some(recorded) = recorded else {
        return Err(DestinationRefused::NoRecordedLink {
            data_dir,
            link_instance_id: linked.instance_id,
        });
    };
    if recorded != linked {
        return Err(DestinationRefused::LinkBelongsElsewhere {
            data_dir,
            link_instance_id: linked.instance_id,
            link_origin: linked.base_url,
            recorded_instance_id: recorded.instance_id,
            recorded_origin: recorded.base_url,
        });
    }
    Ok(linked)
}

fn checkpoint_path(args: &CloudTelemetryBackfillArgs, data_dir: &Path) -> PathBuf {
    args.state_file
        .clone()
        .unwrap_or_else(|| data_dir.join("cloud-telemetry-backfill.state"))
}

/// Pick the span source. ClickHouse when it is fully configured, Postgres
/// otherwise — and the choice is printed, so a zero-row run is explainable
/// rather than mysterious.
///
/// `compression` is the stored `clickhouse.compression` setting, so this
/// client decodes the server the same way `temps serve` does.
fn build_source(
    args: &CloudTelemetryBackfillArgs,
    db: Arc<sea_orm::DatabaseConnection>,
    compression: temps_clickhouse::ClickHouseCompression,
) -> anyhow::Result<CloudBackfillSource> {
    match (
        &args.clickhouse_url,
        &args.clickhouse_database,
        &args.clickhouse_user,
        &args.clickhouse_password,
    ) {
        (Some(url), Some(database), Some(user), Some(password)) => {
            let client = temps_otel::storage::clickhouse::ClickHouseOtelClient::new(
                temps_otel::storage::clickhouse::ClickHouseOtelConfig::new(
                    url.clone(),
                    database.clone(),
                    user.clone(),
                    password.clone(),
                )
                .with_compression(compression),
            );
            Ok(CloudBackfillSource::ClickHouse(Arc::new(
                client.client().clone(),
            )))
        }
        (None, None, None, None) => Ok(CloudBackfillSource::Timescale(db)),
        _ => anyhow::bail!(
            "ClickHouse is only partially configured. Provide all four of \
             --clickhouse-url, --clickhouse-database, --clickhouse-user and \
             --clickhouse-password (or none of them, to read spans from the \
             PostgreSQL `otel_spans` table)."
        ),
    }
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

fn print_header() {
    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_blue()
    );
    println!(
        "{}",
        "   Temps Cloud telemetry backfill".bright_white().bold()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_blue()
    );
    println!();
}

fn print_plan(
    args: &CloudTelemetryBackfillArgs,
    source: &CloudBackfillSource,
    policy: &CloudTelemetryPolicy,
    from: DBDateTime,
    to: DBDateTime,
) {
    println!("{} Project: {}", "→".bright_blue(), args.project);
    println!(
        "{} Window: {} → {}",
        "→".bright_blue(),
        from.to_rfc3339().bright_cyan(),
        to.to_rfc3339().bright_cyan()
    );
    println!(
        "{} Reading from: {}",
        "→".bright_blue(),
        source.describe().bright_cyan()
    );
    println!(
        "{} Fidelity: {}",
        "→".bright_blue(),
        policy.fidelity.to_string().bright_cyan()
    );
    if policy.attribute_allowlist.is_empty() {
        println!(
            "{} Attribute allowlist: {} — no attribute values will leave this instance",
            "→".bright_blue(),
            "empty".bright_cyan()
        );
    } else {
        println!(
            "{} Attribute allowlist ({}): {}",
            "→".bright_blue(),
            policy.attribute_allowlist.len(),
            policy
                .attribute_allowlist
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
                .bright_cyan()
        );
    }
    println!();
}

fn print_destination(
    destination: &Result<temps_cloud_client::LinkedDestination, DestinationRefused>,
) {
    match destination {
        Ok(destination) => println!(
            "{} Sending to: {} (Cloud instance {})",
            "→".bright_blue(),
            destination.base_url.bright_cyan(),
            destination.instance_id.to_string().bright_cyan()
        ),
        Err(refused) => println!(
            "{} Sending to: {} — {}",
            "!".bright_yellow(),
            "nowhere; a live run is refused".bright_yellow(),
            refused
        ),
    }
    println!();
}

fn print_estimate(estimate: &temps_otel::services::cloud_backfill::CloudBackfillEstimate) {
    println!(
        "{} Spans in window (full estimate): {}",
        "→".bright_blue(),
        estimate.spans.to_string().bright_white().bold()
    );
    println!(
        "{} Estimated metered bytes: {}",
        "→".bright_blue(),
        format_bytes(estimate.estimated_metered_bytes)
            .bright_white()
            .bold()
    );
    println!(
        "    (mean {:.0} B/span over a {}-span sample; Temps Cloud's own \
         acknowledgement is authoritative)",
        estimate.average_span_bytes, estimate.sampled_spans
    );
}

/// Show the operator one real, fully projected record.
///
/// "What exactly am I sending" is not answerable from a byte count, and a
/// self-hosted operator has nobody to ask. This prints the actual bytes that
/// would leave, for a real span from the window.
async fn print_example_record(
    source: &CloudBackfillSource,
    link: &temps_cloud_client::CloudLink,
    policy: &CloudTelemetryPolicy,
    project_id: i32,
    from: DBDateTime,
    to: DBDateTime,
) -> anyhow::Result<()> {
    let example = temps_otel::services::cloud_backfill::project_example_span(
        source, link, policy, project_id, from, to,
    )
    .await?;
    let Some(record) = example else {
        return Ok(());
    };
    println!();
    println!(
        "{} One record exactly as it would be sent:",
        "→".bright_blue()
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&record)
            .unwrap_or_else(|e| format!("<could not render: {e}>"))
            .bright_black()
    );
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {} ({bytes} B)", UNITS[unit])
    }
}

// ---------------------------------------------------------------------------
// Windowing and resume
// ---------------------------------------------------------------------------

fn split_window(
    from: DBDateTime,
    to: DBDateTime,
    chunk_days: u32,
) -> Vec<(DBDateTime, DBDateTime)> {
    let chunk = chrono::Duration::days(chunk_days.max(1) as i64);
    let mut out = Vec::new();
    let mut cursor = from;
    while cursor < to {
        let end = std::cmp::min(cursor + chunk, to);
        out.push((cursor, end));
        // The next chunk starts exactly where this one ended. Both bounds are
        // inclusive, so the boundary instant is in both; the keyset cursor
        // carried from one chunk into the next (`(start_time, id) > cursor`)
        // skips whatever the first already read, so nothing is read twice and,
        // unlike stepping past the boundary, nothing between the two chunks
        // (a span 500 µs after it, at storage precision) is skipped.
        cursor = end;
    }
    if out.is_empty() {
        out.push((from, to));
    }
    out
}

fn load_checkpoint_or_default(
    args: &CloudTelemetryBackfillArgs,
    path: &Path,
    window_from: DBDateTime,
    window_to: DBDateTime,
    destination: &CheckpointDestination,
) -> Result<CloudBackfillCursor, CheckpointRefused> {
    if !args.resume || !path.exists() {
        return Ok(CloudBackfillCursor::default());
    }

    let file: CheckpointFile = match fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
    {
        Some(file) => file,
        None => {
            warn!(
                path = %path.display(),
                "checkpoint file unreadable; starting this backfill from the window start"
            );
            return Ok(CloudBackfillCursor::default());
        }
    };

    // A different window almost always means the operator changed
    // --from/--to/--project between runs; resuming into it would skip data.
    let same_window = file.window_from.as_deref() == Some(window_from.to_rfc3339().as_str())
        && file.window_to.as_deref() == Some(window_to.to_rfc3339().as_str())
        && file.project_id == Some(args.project);
    if !same_window {
        warn!(
            path = %path.display(),
            "checkpoint is for a different project/window; ignoring it and starting fresh"
        );
        return Ok(CloudBackfillCursor::default());
    }
    check_checkpoint_destination(
        &file,
        destination,
        args.project,
        &path.display().to_string(),
    )?;

    Ok(CloudBackfillCursor {
        last_start_time: file
            .last_start_time
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc)),
        last_row_id: file.last_row_id,
        last_span_id: file.last_span_id,
    })
}

/// What a run has shipped so far, across its chunks.
#[derive(Default)]
struct RunTotals {
    spans: u64,
    bytes: u64,
    /// The policy is read again before every batch, so a run can ship under
    /// several; the terminal audit entry lists them.
    policies: AppliedBackfillPolicies,
}

impl RunTotals {
    /// Count what one window had Cloud acknowledge, finished or not.
    fn add(&mut self, window: &CloudBackfillReport) {
        self.spans += window.spans_shipped;
        self.bytes = self.bytes.saturating_add(window.estimated_metered_bytes);
        self.policies.extend(&window.policies_applied);
    }

    /// Count a window that stopped partway, move `cursor` past the batches
    /// it shipped, and save it for `--resume`.
    async fn add_stopped(
        &mut self,
        window: &CloudBackfillReport,
        cursor: &mut CloudBackfillCursor,
        checkpoint: Option<&Checkpoint<'_>>,
    ) {
        if window.batches == 0 {
            return;
        }
        *cursor = window.final_cursor.clone();
        self.add(window);
        if let Some(checkpoint) = checkpoint {
            checkpoint
                .save_after_stop(cursor, window.spans_shipped)
                .await;
        }
    }
}

/// Where a `--resume` run keeps its resume point: the database in stateless
/// mode, a local file otherwise.
struct Checkpoint<'a> {
    db: &'a sea_orm::DatabaseConnection,
    stateless: bool,
    state_path: &'a Path,
    args: &'a CloudTelemetryBackfillArgs,
    window: (DBDateTime, DBDateTime),
    /// Recorded with every save, so a resume against another destination is
    /// refused.
    destination: &'a CheckpointDestination,
}

impl Checkpoint<'_> {
    async fn save(&self, cursor: &CloudBackfillCursor) -> anyhow::Result<()> {
        let (from, to) = self.window;
        if self.stateless {
            persist_postgres_checkpoint(self.db, self.args, from, to, cursor, self.destination)
                .await
        } else {
            persist_checkpoint(
                self.state_path,
                self.args,
                from,
                to,
                cursor,
                self.destination,
            )
        }
    }

    /// Save the resume point of a chunk that stopped partway. The run is
    /// already failing with its own error, so a failure here is reported
    /// rather than replacing that error.
    async fn save_after_stop(&self, cursor: &CloudBackfillCursor, acknowledged_spans: u64) {
        if let Err(error) = self.save(cursor).await {
            warn!(
                project_id = self.args.project,
                acknowledged_spans,
                %error,
                "Could not save the resume checkpoint of a chunk that stopped partway; \
                 --resume will ship its acknowledged spans again"
            );
        }
    }
}

fn persist_checkpoint(
    path: &Path,
    args: &CloudTelemetryBackfillArgs,
    window_from: DBDateTime,
    window_to: DBDateTime,
    cursor: &CloudBackfillCursor,
    destination: &CheckpointDestination,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = CheckpointFile {
        last_start_time: cursor.last_start_time.map(|ts| ts.to_rfc3339()),
        last_row_id: cursor.last_row_id,
        last_span_id: cursor.last_span_id.clone(),
        window_from: Some(window_from.to_rfc3339()),
        window_to: Some(window_to.to_rfc3339()),
        project_id: Some(args.project),
        destination_instance_id: Some(destination.instance_id.to_string()),
        destination_origin: Some(destination.base_url.clone()),
        destination_organization: destination.organization.map(|id| id.to_string()),
        destination_project_ref: Some(destination.project_ref.clone()),
    };
    fs::write(path, serde_json::to_string_pretty(&file)?)?;
    Ok(())
}

async fn load_postgres_checkpoint(
    db: &sea_orm::DatabaseConnection,
    args: &CloudTelemetryBackfillArgs,
    window_from: DBDateTime,
    window_to: DBDateTime,
    destination: &CheckpointDestination,
) -> anyhow::Result<CloudBackfillCursor> {
    if !args.resume {
        return Ok(CloudBackfillCursor::default());
    }
    let row = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT window_from, window_to, cursor::TEXT AS cursor_json FROM stateless_cloud_backfill_checkpoints WHERE project_id = $1",
            [args.project.into()],
        ))
        .await
        .map_err(|error| anyhow::anyhow!(
            "Could not load durable Cloud backfill checkpoint for project {}: {error}",
            args.project
        ))?;
    let Some(row) = row else {
        return Ok(CloudBackfillCursor::default());
    };
    let stored_from: DBDateTime = row.try_get("", "window_from")?;
    let stored_to: DBDateTime = row.try_get("", "window_to")?;
    if stored_from != window_from || stored_to != window_to {
        warn!(
            project_id = args.project,
            "durable checkpoint is for a different window; starting fresh"
        );
        return Ok(CloudBackfillCursor::default());
    }
    let cursor: String = row.try_get("", "cursor_json")?;
    let file: CheckpointFile = serde_json::from_str(&cursor).map_err(|error| {
        anyhow::anyhow!(
            "Durable Cloud backfill checkpoint for project {} is corrupt: {error}",
            args.project
        )
    })?;
    check_checkpoint_destination(
        &file,
        destination,
        args.project,
        &format!(
            "the durable checkpoint row for project {} in stateless_cloud_backfill_checkpoints",
            args.project
        ),
    )?;
    Ok(CloudBackfillCursor {
        last_start_time: file
            .last_start_time
            .as_deref()
            .map(chrono::DateTime::parse_from_rfc3339)
            .transpose()
            .map_err(|error| {
                anyhow::anyhow!(
                "Durable Cloud backfill checkpoint timestamp for project {} is corrupt: {error}",
                args.project
            )
            })?
            .map(|timestamp| timestamp.with_timezone(&chrono::Utc)),
        last_row_id: file.last_row_id,
        last_span_id: file.last_span_id,
    })
}

async fn persist_postgres_checkpoint(
    db: &sea_orm::DatabaseConnection,
    args: &CloudTelemetryBackfillArgs,
    window_from: DBDateTime,
    window_to: DBDateTime,
    cursor: &CloudBackfillCursor,
    destination: &CheckpointDestination,
) -> anyhow::Result<()> {
    let cursor = serde_json::to_string(&CheckpointFile {
        last_start_time: cursor
            .last_start_time
            .map(|timestamp| timestamp.to_rfc3339()),
        last_row_id: cursor.last_row_id,
        last_span_id: cursor.last_span_id.clone(),
        window_from: None,
        window_to: None,
        project_id: None,
        destination_instance_id: Some(destination.instance_id.to_string()),
        destination_origin: Some(destination.base_url.clone()),
        destination_organization: destination.organization.map(|id| id.to_string()),
        destination_project_ref: Some(destination.project_ref.clone()),
    })?;
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO stateless_cloud_backfill_checkpoints (project_id, window_from, window_to, cursor, updated_at) VALUES ($1, $2, $3, $4::jsonb, now()) ON CONFLICT (project_id) DO UPDATE SET window_from = EXCLUDED.window_from, window_to = EXCLUDED.window_to, cursor = EXCLUDED.cursor, updated_at = EXCLUDED.updated_at",
        [
            args.project.into(),
            window_from.into(),
            window_to.into(),
            cursor.into(),
        ],
    ))
    .await
    .map_err(|error| anyhow::anyhow!(
        "Could not persist durable Cloud backfill checkpoint for project {}: {error}",
        args.project
    ))?;
    Ok(())
}

async fn clear_postgres_checkpoint(
    db: &sea_orm::DatabaseConnection,
    project_id: i32,
) -> anyhow::Result<()> {
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "DELETE FROM stateless_cloud_backfill_checkpoints WHERE project_id = $1",
        [project_id.into()],
    ))
    .await
    .map_err(|error| {
        anyhow::anyhow!(
            "Could not clear durable Cloud backfill checkpoint for project {project_id}: {error}"
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_loaded_link_takes_the_operators_stored_telemetry_switch() {
        // A loaded link starts with telemetry export off. The CLI never
        // applied the stored switch, so every run was refused as if the
        // operator had turned export off. It still is when they have.
        for enabled in [true, false] {
            let db = Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results(vec![vec![temps_entities::settings::Model {
                        id: 1,
                        data: serde_json::json!({"cloud": {"telemetry_enabled": enabled}}),
                        created_at: chrono::Utc::now(),
                        updated_at: chrono::Utc::now(),
                    }]])
                    .into_connection(),
            );
            let directory = tempfile::tempdir().expect("temporary data directory");
            let encryption = Arc::new(
                temps_core::EncryptionService::new(&"7a".repeat(32))
                    .expect("fixed test key must be valid"),
            );

            let link = load_cloud_link(
                directory.path(),
                encryption,
                db,
                "postgres://localhost/temps",
                false,
            )
            .await
            .expect("the link loads");

            assert_eq!(link.telemetry_enabled(), enabled);
        }
    }

    /// A link holding a credential for `base_url`, as the data directory of
    /// an installation linked to that backend would.
    fn linked_link(
        base_url: &str,
        instance_id: uuid::Uuid,
    ) -> (tempfile::TempDir, temps_cloud_client::CloudLink) {
        let directory = tempfile::tempdir().expect("temporary data directory");
        let state_dir = directory.path().join("cloud-link");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        std::fs::write(
            state_dir.join("state.json"),
            serde_json::json!({
                "instance_id": instance_id,
                "base_url": base_url,
                "allow_loopback_development": true,
                "token": "test-link-token",
                "tenant_id": serde_json::Value::Null,
                "account_email": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("state file");
        let link = temps_cloud_client::CloudLink::load_for_loopback_development(
            directory.path().to_path_buf(),
            "test-agent",
        );
        (directory, link)
    }

    fn backend(value: &str) -> String {
        temps_cloud::parse_backend(value, true)
            .expect("a loopback test backend")
            .as_str()
            .to_string()
    }

    /// The database's settings row naming `backend_url`, then the link its
    /// server recorded (none when `recorded` is `None`).
    fn database_naming(
        backend_url: &str,
        recorded: Option<temps_cloud_client::LinkedDestination>,
    ) -> sea_orm::DatabaseConnection {
        let settings = temps_entities::settings::Model {
            id: 1,
            data: serde_json::json!({"cloud": {"backend_url": backend_url}}),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let binding: Vec<temps_entities::cloud_link_binding::Model> = recorded
            .into_iter()
            .map(|recorded| temps_entities::cloud_link_binding::Model {
                id: 1,
                link_instance_id: recorded.instance_id,
                backend_url: recorded.base_url,
                recorded_at: chrono::Utc::now(),
            })
            .collect();
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings]])
            .append_query_results(vec![binding])
            .into_connection()
    }

    /// Installation B's database with installation A's data directory: A's
    /// key decrypts A's link, so the run used to send B's spans with A's
    /// token. B's server recorded its own link, which is not A's.
    #[tokio::test]
    async fn a_link_from_another_installations_data_directory_is_refused() {
        let origin = backend("http://127.0.0.1:9");
        let installation_a = uuid::Uuid::new_v4();
        let installation_b = uuid::Uuid::new_v4();
        let (directory, link) = linked_link(&origin, installation_a);
        let database_b = database_naming(
            &origin,
            Some(temps_cloud_client::LinkedDestination {
                instance_id: installation_b,
                base_url: origin.clone(),
            }),
        );

        let refused = backfill_destination(&link, &database_b, directory.path())
            .await
            .expect_err("another installation's link is refused");

        assert!(
            matches!(
                &refused,
                DestinationRefused::LinkBelongsElsewhere {
                    link_instance_id,
                    recorded_instance_id,
                    ..
                } if *link_instance_id == installation_a && *recorded_instance_id == installation_b
            ),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn a_database_with_no_recorded_link_is_refused_rather_than_trusted() {
        let origin = backend("http://127.0.0.1:9");
        let (directory, link) = linked_link(&origin, uuid::Uuid::new_v4());
        let database = database_naming(&origin, None);

        let refused = backfill_destination(&link, &database, directory.path())
            .await
            .expect_err("an unrecorded pairing cannot be proven");

        assert!(
            matches!(refused, DestinationRefused::NoRecordedLink { .. }),
            "{refused}"
        );
    }

    /// The settings row names one backend and the link was issued by
    /// another: `temps serve` refuses this pairing at startup, and so does a
    /// live run, before it reads anything else.
    #[tokio::test]
    async fn a_link_issued_by_another_backend_than_the_configured_one_is_refused() {
        let link_origin = backend("http://127.0.0.1:9");
        let configured = backend("http://127.0.0.1:10");
        let instance = uuid::Uuid::new_v4();
        let (directory, link) = linked_link(&link_origin, instance);
        let database = database_naming(
            &configured,
            Some(temps_cloud_client::LinkedDestination {
                instance_id: instance,
                base_url: link_origin.clone(),
            }),
        );

        let refused = backfill_destination(&link, &database, directory.path())
            .await
            .expect_err("a backend mismatch is refused");

        assert_eq!(
            refused,
            DestinationRefused::BackendMismatch {
                configured,
                link_origin,
                data_dir: directory.path().display().to_string(),
            }
        );
    }

    #[tokio::test]
    async fn the_destination_is_the_link_this_databases_server_recorded() {
        let origin = backend("http://127.0.0.1:9");
        let instance = uuid::Uuid::new_v4();
        let recorded = temps_cloud_client::LinkedDestination {
            instance_id: instance,
            base_url: origin.clone(),
        };
        let (directory, link) = linked_link(&origin, instance);
        let database = database_naming(&origin, Some(recorded.clone()));

        assert_eq!(
            backfill_destination(&link, &database, directory.path()).await,
            Ok(recorded)
        );
    }

    #[tokio::test]
    async fn an_unlinked_data_directory_has_nowhere_to_send() {
        let directory = tempfile::tempdir().expect("temporary data directory");
        let link = temps_cloud_client::CloudLink::load_for_loopback_development(
            directory.path().to_path_buf(),
            "test-agent",
        );
        let database = database_naming(&backend("http://127.0.0.1:9"), None);

        let refused = backfill_destination(&link, &database, directory.path())
            .await
            .expect_err("no credential, no destination");

        assert!(
            matches!(refused, DestinationRefused::NotLinked { .. }),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn each_batch_reads_the_stored_export_switch_again() {
        let row = |enabled: bool| temps_entities::settings::Model {
            id: 1,
            data: serde_json::json!({"cloud": {"telemetry_enabled": enabled}}),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results(vec![vec![row(true)], vec![row(false)]])
            .append_query_errors(vec![sea_orm::DbErr::Custom("connection reset".to_string())])
            .into_connection();
        let policies = CloudPolicyCache::new(Arc::new(sea_orm::DatabaseConnection::Disconnected));
        let source = StoredExportSwitch {
            policies: &policies,
            db: &db,
        };

        assert_eq!(
            source.telemetry_export_switch().await.ok(),
            Some(Some(true))
        );
        assert_eq!(
            source.telemetry_export_switch().await.ok(),
            Some(Some(false))
        );
        assert!(source.telemetry_export_switch().await.is_err());
    }

    /// Source selection never issues a query, so a disconnected handle is
    /// enough to exercise it.
    fn disconnected_db() -> Arc<sea_orm::DatabaseConnection> {
        Arc::new(sea_orm::DatabaseConnection::Disconnected)
    }

    fn args() -> CloudTelemetryBackfillArgs {
        CloudTelemetryBackfillArgs {
            project: 7,
            database_url: Some("postgres://localhost/temps".into()),
            from: "2026-08-01T00:00:00Z".into(),
            to: "2026-08-03T00:00:00Z".into(),
            data_dir: None,
            batch_size: DEFAULT_BATCH_SIZE,
            chunk_days: 1,
            rate_limit_spans_per_sec: None,
            dry_run: false,
            resume: false,
            state_file: None,
            clickhouse_url: None,
            clickhouse_database: None,
            clickhouse_user: None,
            clickhouse_password: None,
        }
    }

    #[test]
    fn an_inverted_window_is_refused_before_anything_connects() {
        let mut args = args();
        std::mem::swap(&mut args.from, &mut args.to);

        let error = parse_window(&args).expect_err("an inverted window must be refused");

        assert!(error.to_string().contains("is after"), "{error}");
    }

    #[test]
    fn a_malformed_timestamp_names_the_flag_that_is_wrong() {
        let mut args = args();
        args.from = "yesterday".into();

        let error = parse_window(&args).expect_err("a malformed timestamp must be refused");

        assert!(error.to_string().contains("--from"), "{error}");
    }

    #[test]
    fn a_valid_window_parses_to_utc() {
        let (from, to) = parse_window(&args()).expect("window must parse");
        assert_eq!(from.to_rfc3339(), "2026-08-01T00:00:00+00:00");
        assert_eq!(to.to_rfc3339(), "2026-08-03T00:00:00+00:00");
    }

    #[test]
    fn partially_configured_clickhouse_is_refused_rather_than_silently_reading_postgres() {
        // Reading an empty `otel_spans` table on a ClickHouse instance and
        // reporting "0 spans" would look like success. Refuse instead.
        let mut args = args();
        args.clickhouse_url = Some("http://clickhouse:8123".into());

        let error = build_source(&args, disconnected_db(), Default::default())
            .expect_err("partial ClickHouse config must be refused");

        assert!(
            error.to_string().contains("--clickhouse-database"),
            "{error}"
        );
    }

    #[test]
    fn no_clickhouse_configuration_reads_the_postgres_span_table() {
        let source = build_source(&args(), disconnected_db(), Default::default())
            .expect("default source must build");
        assert_eq!(source.describe(), "PostgreSQL `otel_spans`");
    }

    #[test]
    fn fully_configured_clickhouse_reads_the_clickhouse_span_table() {
        let mut args = args();
        args.clickhouse_url = Some("http://clickhouse:8123".into());
        args.clickhouse_database = Some("temps".into());
        args.clickhouse_user = Some("default".into());
        args.clickhouse_password = Some("secret".into());

        let source = build_source(&args, disconnected_db(), Default::default())
            .expect("ClickHouse source must build");
        assert_eq!(source.describe(), "ClickHouse `spans`");
    }

    #[test]
    fn the_window_splits_into_contiguous_chunks_with_no_gap_between_them() {
        let (from, to) = parse_window(&args()).expect("window must parse");
        let chunks = split_window(from, to, 1);

        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].0, from);
        assert_eq!(chunks.last().expect("non-empty").1, to);
        for pair in chunks.windows(2) {
            assert_eq!(
                pair[0].1, pair[1].0,
                "chunks must be contiguous, leaving no instant between them: {:?} then {:?}",
                pair[0], pair[1]
            );
        }
    }

    #[test]
    fn a_zero_length_window_still_yields_one_chunk() {
        let mut args = args();
        args.to = args.from.clone();
        let (from, to) = parse_window(&args).expect("window must parse");

        assert_eq!(split_window(from, to, 1), vec![(from, to)]);
    }

    #[test]
    fn a_checkpoint_for_a_different_project_is_ignored_rather_than_skipping_data() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("cloud-telemetry-backfill.state");
        let mut args = args();
        args.resume = true;
        let (from, to) = parse_window(&args).expect("window must parse");

        let cursor = CloudBackfillCursor {
            last_start_time: Some(from + chrono::Duration::hours(1)),
            last_row_id: Some(42),
            last_span_id: Some("00f067aa0ba902b7".into()),
        };
        let destination = checkpoint_destination("https://cloud-a.example.test/");
        persist_checkpoint(&path, &args, from, to, &cursor, &destination)
            .expect("checkpoint must persist");

        // Same file, different project: must not resume.
        let mut other = args.clone();
        other.project = 8;
        assert_eq!(
            load_checkpoint_or_default(&other, &path, from, to, &destination),
            Ok(CloudBackfillCursor::default())
        );

        // Same project and window: resumes exactly where it stopped.
        assert_eq!(
            load_checkpoint_or_default(&args, &path, from, to, &destination),
            Ok(cursor)
        );
    }

    /// A verified destination: a fixed instance at `origin`, in a fixed
    /// organization.
    fn checkpoint_destination(origin: &str) -> CheckpointDestination {
        CheckpointDestination {
            instance_id: uuid::Uuid::from_u128(0x5eed),
            base_url: origin.to_string(),
            organization: Some(uuid::Uuid::from_u128(0x0a)),
            project_ref: "project-pseudonym-under-credential-1".to_string(),
        }
    }

    /// A credential renewal in the same organization changes the project's
    /// pseudonym, and Cloud files spans under the new one. A checkpoint from
    /// before the renewal would skip spans Cloud never received under it, so
    /// it is refused like another destination.
    #[test]
    fn a_checkpoint_from_before_a_credential_renewal_is_refused_on_resume() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("cloud-telemetry-backfill.state");
        let mut args = args();
        args.resume = true;
        let (from, to) = parse_window(&args).expect("window must parse");
        let cursor = CloudBackfillCursor {
            last_start_time: Some(from + chrono::Duration::hours(1)),
            last_row_id: Some(42),
            last_span_id: None,
        };
        let before = checkpoint_destination("https://cloud-a.example.test/");
        persist_checkpoint(&path, &args, from, to, &cursor, &before)
            .expect("checkpoint must persist");

        let renewed = CheckpointDestination {
            project_ref: "project-pseudonym-under-credential-2".to_string(),
            ..before.clone()
        };
        let refused = load_checkpoint_or_default(&args, &path, from, to, &renewed)
            .expect_err("a renewed credential is another destination");
        assert!(
            refused
                .to_string()
                .contains("project-pseudonym-under-credential-2"),
            "{refused}"
        );
        assert_eq!(
            load_checkpoint_or_default(&args, &path, from, to, &before),
            Ok(cursor)
        );
    }

    /// A checkpoint is where the spans before it went. Resumed against
    /// another destination (another origin, or another instance at the same
    /// one), it would skip spans that destination never received, so the
    /// resume is refused and names both.
    #[test]
    fn a_checkpoint_from_another_destination_is_refused_on_resume() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("cloud-telemetry-backfill.state");
        let mut args = args();
        args.resume = true;
        let (from, to) = parse_window(&args).expect("window must parse");
        let cursor = CloudBackfillCursor {
            last_start_time: Some(from + chrono::Duration::hours(1)),
            last_row_id: Some(42),
            last_span_id: None,
        };
        let destination_a = checkpoint_destination("https://cloud-a.example.test/");
        persist_checkpoint(&path, &args, from, to, &cursor, &destination_a)
            .expect("checkpoint must persist");

        let destination_b = checkpoint_destination("https://cloud-b.example.test/");
        let refused = load_checkpoint_or_default(&args, &path, from, to, &destination_b)
            .expect_err("a resume against another origin is refused");
        let message = refused.to_string();
        assert!(
            message.contains("cloud-a.example.test")
                && message.contains("cloud-b.example.test")
                && message.contains("without --resume"),
            "{message}"
        );

        let other_instance = CheckpointDestination {
            instance_id: uuid::Uuid::from_u128(0xbeef),
            ..destination_a.clone()
        };
        assert!(
            matches!(
                load_checkpoint_or_default(&args, &path, from, to, &other_instance),
                Err(CheckpointRefused::DestinationChanged { .. })
            ),
            "another instance at the same origin is another destination"
        );
        assert_eq!(
            load_checkpoint_or_default(&args, &path, from, to, &destination_a),
            Ok(cursor)
        );
    }

    /// Disconnecting keeps the instance id, and a re-enrollment for another
    /// organization at the same backend keeps the origin: only the
    /// organization tells the two destinations apart. A checkpoint from the
    /// first is refused against the second, and so is any checkpoint while
    /// the link records no organization.
    #[test]
    fn a_checkpoint_from_another_organization_at_the_same_instance_is_refused_on_resume() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("cloud-telemetry-backfill.state");
        let mut args = args();
        args.resume = true;
        let (from, to) = parse_window(&args).expect("window must parse");
        let cursor = CloudBackfillCursor {
            last_start_time: Some(from + chrono::Duration::hours(1)),
            last_row_id: Some(42),
            last_span_id: None,
        };
        let first = checkpoint_destination("https://cloud-a.example.test/");
        persist_checkpoint(&path, &args, from, to, &cursor, &first)
            .expect("checkpoint must persist");

        let relinked = CheckpointDestination {
            organization: Some(uuid::Uuid::from_u128(0x0b)),
            ..first.clone()
        };
        let refused = load_checkpoint_or_default(&args, &path, from, to, &relinked)
            .expect_err("another organization is another destination");
        assert!(
            refused
                .to_string()
                .contains(&uuid::Uuid::from_u128(0x0b).to_string()),
            "{refused}"
        );

        let unrecorded = CheckpointDestination {
            organization: None,
            ..first.clone()
        };
        assert!(
            matches!(
                load_checkpoint_or_default(&args, &path, from, to, &unrecorded),
                Err(CheckpointRefused::DestinationChanged { .. })
            ),
            "a link that records no organization cannot be shown to match"
        );
        assert_eq!(
            load_checkpoint_or_default(&args, &path, from, to, &first),
            Ok(cursor)
        );
    }

    /// A checkpoint written before destinations were recorded cannot be
    /// shown to match, so it is refused like a mismatch.
    #[test]
    fn a_checkpoint_that_recorded_no_destination_is_refused_on_resume() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("cloud-telemetry-backfill.state");
        let mut args = args();
        args.resume = true;
        let (from, to) = parse_window(&args).expect("window must parse");
        fs::write(
            &path,
            serde_json::json!({
                "last_start_time": (from + chrono::Duration::hours(1)).to_rfc3339(),
                "last_row_id": 42,
                "last_span_id": null,
                "window_from": from.to_rfc3339(),
                "window_to": to.to_rfc3339(),
                "project_id": args.project,
            })
            .to_string(),
        )
        .expect("legacy checkpoint must write");

        let refused = load_checkpoint_or_default(
            &args,
            &path,
            from,
            to,
            &checkpoint_destination("https://cloud-a.example.test/"),
        )
        .expect_err("an unbound checkpoint is refused");
        assert!(refused.to_string().contains("(not recorded)"), "{refused}");
    }

    #[test]
    fn resume_is_opt_in_so_a_plain_re_run_starts_from_the_window_start() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("cloud-telemetry-backfill.state");
        let mut with_resume = args();
        with_resume.resume = true;
        let (from, to) = parse_window(&with_resume).expect("window must parse");
        let destination = checkpoint_destination("https://cloud-a.example.test/");
        persist_checkpoint(
            &path,
            &with_resume,
            from,
            to,
            &CloudBackfillCursor {
                last_start_time: Some(from + chrono::Duration::hours(1)),
                last_row_id: Some(42),
                last_span_id: None,
            },
            &destination,
        )
        .expect("checkpoint must persist");

        assert_eq!(
            load_checkpoint_or_default(&args(), &path, from, to, &destination),
            Ok(CloudBackfillCursor::default())
        );
    }

    #[test]
    fn local_checkpoint_path_preserves_explicit_override() {
        let directory = tempfile::tempdir().expect("temp dir");
        let mut arguments = args();
        assert_eq!(
            checkpoint_path(&arguments, directory.path()),
            directory.path().join("cloud-telemetry-backfill.state")
        );

        arguments.state_file = Some(PathBuf::from("/durable/backfill.state"));
        assert_eq!(
            checkpoint_path(&arguments, directory.path()),
            PathBuf::from("/durable/backfill.state")
        );
    }

    #[tokio::test]
    async fn stateless_checkpoint_survives_control_plane_replacement() {
        let database = match temps_test_utils::TestDatabase::new().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping durable checkpoint test: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("checkpoint test database failed: {error}"),
        };
        database
            .db
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                "CREATE TABLE stateless_cloud_backfill_checkpoints (project_id INTEGER PRIMARY KEY, window_from TIMESTAMPTZ NOT NULL, window_to TIMESTAMPTZ NOT NULL, cursor JSONB NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT now())".to_string(),
            ))
            .await
            .expect("create checkpoint table");
        let mut arguments = args();
        arguments.resume = true;
        let (from, to) = parse_window(&arguments).expect("window");
        let expected = CloudBackfillCursor {
            last_start_time: Some(from + chrono::Duration::hours(2)),
            last_row_id: Some(91),
            last_span_id: Some("span-91".to_string()),
        };
        let destination = checkpoint_destination("https://cloud-a.example.test/");
        persist_postgres_checkpoint(&database.db, &arguments, from, to, &expected, &destination)
            .await
            .expect("persist checkpoint");
        assert_eq!(
            load_postgres_checkpoint(&database.db, &arguments, from, to, &destination)
                .await
                .expect("reload checkpoint"),
            expected
        );
        // The same checkpoint, resumed against another destination.
        let elsewhere = checkpoint_destination("https://cloud-b.example.test/");
        let refused = load_postgres_checkpoint(&database.db, &arguments, from, to, &elsewhere)
            .await
            .expect_err("a resume against another destination is refused");
        assert!(
            matches!(
                refused.downcast_ref::<CheckpointRefused>(),
                Some(CheckpointRefused::DestinationChanged { .. })
            ),
            "{refused}"
        );
        clear_postgres_checkpoint(&database.db, arguments.project)
            .await
            .expect("clear checkpoint");
        assert_eq!(
            load_postgres_checkpoint(&database.db, &arguments, from, to, &destination)
                .await
                .expect("checkpoint cleared"),
            CloudBackfillCursor::default()
        );

        database
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO stateless_cloud_backfill_checkpoints (project_id, window_from, window_to, cursor) VALUES ($1, $2, $3, '[]'::jsonb)",
                [arguments.project.into(), from.into(), to.into()],
            ))
            .await
            .expect("insert malformed typed checkpoint");
        let error = load_postgres_checkpoint(&database.db, &arguments, from, to, &destination)
            .await
            .expect_err("a checkpoint with the wrong JSON shape must fail closed");
        assert!(
            error
                .to_string()
                .contains("checkpoint for project 7 is corrupt"),
            "unexpected malformed checkpoint error: {error}"
        );
    }

    #[test]
    fn the_progress_template_parses_so_the_fallback_bar_is_never_used() {
        // `progress_style` degrades instead of panicking, which means a broken
        // template would silently ship a different-looking bar. This is what
        // catches the typo at build time instead.
        assert!(
            ProgressStyle::with_template(PROGRESS_TEMPLATE).is_ok(),
            "the progress template must parse; progress_style() would otherwise \
             fall back to the default bar"
        );
    }

    #[test]
    fn byte_counts_are_rendered_with_the_exact_figure_alongside_the_unit() {
        // An operator reconciling against an invoice needs the exact number,
        // not just "1.00 MB".
        assert_eq!(format_bytes(512), "512 B");
        assert!(format_bytes(1024).starts_with("1.00 KB"));
        assert!(format_bytes(1024).contains("(1024 B)"));
        assert!(format_bytes(5 * 1024 * 1024).contains("(5242880 B)"));
    }

    #[test]
    fn the_batch_size_default_matches_the_transport_submission_size() {
        // A larger batch than the link's own submission size would leave spans
        // sitting in the bounded producer channel, where they can be dropped.
        assert_eq!(args().batch_size, DEFAULT_BATCH_SIZE);
        assert_eq!(
            DEFAULT_BATCH_SIZE,
            temps_otel::services::cloud_backfill::MAX_BATCH_SIZE,
            "the default must equal the transport's own per-submission size; a \
             larger batch would leave spans sitting in the bounded producer \
             channel, where they are dropped rather than sent"
        );
    }
}
