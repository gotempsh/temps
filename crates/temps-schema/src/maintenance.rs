// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Post-migration maintenance: concurrent index builds, trace-summary
//! reconciliation and continuous-aggregate backfills.

use crate::error::{SchemaError, SchemaResult};
use crate::lock_capacity::{is_lock_exhaustion_sqlx, LockSlotsExhausted, SchemaStep};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use sqlx::Acquire;
use std::time::Duration;
use temps_core::{ServiceError, ServiceResult};
use tracing::debug;

mod access_consumer_backfill;
mod access_foundation_backfill;
mod access_vault_indexes;
mod audit_scope_indexes;
mod operations_feed_indexes;
mod vault_audit_backfill;

pub use access_consumer_backfill::{
    run_access_consumer_backfill, run_access_consumer_backfill_until,
    run_access_data_model_backfill_until, AccessConsumerBackfillSummary,
    AccessDataModelBackfillSummary,
};
pub use access_foundation_backfill::{
    run_access_foundation_backfill_until, AccessFoundationBackfillSummary,
};
pub(crate) use access_vault_indexes::prepare_consumer_constraints;
pub use vault_audit_backfill::{run_vault_audit_backfill, VaultAuditBackfillSummary};

const PERMISSION_DENIED_RETENTION_INDEX: &str = "idx_audit_logs_permission_denied_retention";

/// An index on a column that references `ip_geolocations` (or on
/// `visitor.last_seen`), built after boot rather than inside a migration.
///
/// Deleting stored IP addresses makes PostgreSQL look for referencing rows,
/// and the retention job asks the same question per candidate, so each
/// referencing column needs an index. On a large install a plain
/// `CREATE INDEX` holds a `SHARE` lock that stops ingestion for the whole
/// build, which is why these are not in a migration (SeaORM wraps migrations
/// in a transaction, where `CONCURRENTLY` is illegal).
struct ReferenceIndex {
    name: &'static str,
    table: &'static str,
    column: &'static str,
    /// The index key, when it is more than `column` alone (a composite
    /// key that also orders the rows). `None` indexes `column`.
    key: Option<&'static str>,
    /// Index only rows where the column is set. Most rows of the high-volume
    /// tables carry no address, so a partial index costs them nothing.
    partial: bool,
    /// The partial index's condition, when it is not `column IS NOT NULL`
    /// (an expression index over one key of a JSON column). Only read when
    /// `partial` is set.
    predicate: Option<&'static str>,
    /// TimescaleDB does not support `CREATE INDEX CONCURRENTLY` on a
    /// hypertable; it builds one chunk per transaction instead, so a write is
    /// only ever blocked behind a single chunk's build. Must match the
    /// migrations: `error_events` and `proxy_logs` are hypertables
    /// (`m20250101_000001_initial_schema`), the other tables are not.
    hypertable: bool,
    /// A unique index. Only a plain table's index can be unique here: a
    /// hypertable's unique index must include its time column.
    unique: bool,
}

const REFERENCE_INDEXES: &[ReferenceIndex] = &[
    ReferenceIndex {
        name: "idx_visitor_last_seen",
        table: "visitor",
        column: "last_seen",
        key: None,
        partial: false,
        predicate: None,
        hypertable: false,
        unique: false,
    },
    ReferenceIndex {
        name: "idx_error_events_ip_geolocation",
        table: "error_events",
        column: "ip_geolocation_id",
        key: None,
        partial: true,
        predicate: None,
        hypertable: true,
        unique: false,
    },
    ReferenceIndex {
        name: "idx_proxy_logs_ip_geolocation",
        table: "proxy_logs",
        column: "ip_geolocation_id",
        key: None,
        partial: true,
        predicate: None,
        hypertable: true,
        unique: false,
    },
    ReferenceIndex {
        name: "idx_visitor_ip_address",
        table: "visitor",
        column: "ip_address_id",
        key: None,
        partial: true,
        predicate: None,
        hypertable: false,
        unique: false,
    },
    ReferenceIndex {
        name: "idx_performance_metrics_ip_address",
        table: "performance_metrics",
        column: "ip_address_id",
        key: None,
        partial: true,
        predicate: None,
        hypertable: false,
        unique: false,
    },
    ReferenceIndex {
        name: "idx_audit_logs_ip_address",
        table: "audit_logs",
        column: "ip_address_id",
        key: None,
        partial: true,
        predicate: None,
        hypertable: false,
        unique: false,
    },
    // Not an IP reference: the deleted-project image cleanup and the nightly
    // sweep of orphaned images ask which deployments still name a given
    // image (`image_references::referenced_images`). Without it each check
    // scans every deployment.
    ReferenceIndex {
        name: "idx_deployments_image_name",
        table: "deployments",
        column: "image_name",
        key: None,
        partial: true,
        predicate: None,
        hypertable: false,
        unique: false,
    },
    // Not an IP reference either: the visitors list filters by the user id
    // `identify` sets (ADR 109 D4), and finding a person's other devices asks
    // for every visitor with that id. Only identified visitors carry one, so
    // the partial index stays small.
    ReferenceIndex {
        name: "idx_visitor_user_id",
        table: "visitor",
        column: "user_id",
        key: None,
        partial: true,
        predicate: None,
        hypertable: false,
        unique: false,
    },
    // Not an IP reference either: records the platform observes about a
    // workload (its recorded outbound connections) are read by the workload,
    // newest first, from a table that is mostly ordinary log lines with no
    // workload at all. The migration only adds the columns
    // (`m20261125_000006_otel_log_events_workload_owner`); building this on
    // an install with months of logs inside it would stop log ingestion.
    ReferenceIndex {
        name: "idx_otel_logs_workload_timestamp",
        table: "otel_log_events",
        column: "workload_id",
        key: Some("workload_kind, workload_id, timestamp DESC"),
        partial: true,
        predicate: None,
        unique: false,
        hypertable: true,
    },
    // Not an IP reference either: person search finds visitors by the email
    // trait `identify` sets (ADR-126 D3), case-insensitively, within one
    // project. Only visitors that carry an email are indexed.
    ReferenceIndex {
        name: "idx_visitor_project_email",
        table: "visitor",
        column: "custom_data",
        key: Some("project_id, lower(custom_data ->> 'email')"),
        partial: true,
        predicate: Some("(custom_data ->> 'email') IS NOT NULL"),
        unique: false,
        hypertable: false,
    },
    // Revenue joins a person through the `customer_ref` trait, the payment
    // provider's customer id (ADR-126 D3).
    ReferenceIndex {
        name: "idx_visitor_project_customer_ref",
        table: "visitor",
        column: "custom_data",
        key: Some("project_id, (custom_data ->> 'customer_ref')"),
        partial: true,
        predicate: Some("(custom_data ->> 'customer_ref') IS NOT NULL"),
        unique: false,
        hypertable: false,
    },
    // Deleting a person (ADR-126 D3) deletes their request sessions and
    // web-vitals samples by visitor, and deleting a visitor makes
    // PostgreSQL look for both through their foreign keys.
    ReferenceIndex {
        name: "idx_request_sessions_visitor",
        table: "request_sessions",
        column: "visitor_id",
        key: None,
        partial: true,
        predicate: None,
        unique: false,
        hypertable: false,
    },
    ReferenceIndex {
        name: "idx_performance_metrics_visitor",
        table: "performance_metrics",
        column: "visitor_id",
        key: None,
        partial: true,
        predicate: None,
        unique: false,
        hypertable: false,
    },
    // Deleting a person deletes their error events by project and visitor,
    // and a person's timeline reads them newest first; without this each
    // is a scan of the project's errors. `error_events` is a compressed
    // hypertable: the index is built one chunk per transaction, and a
    // compressed chunk keeps its rows in the compressed form, which
    // TimescaleDB reads by its `project_id` segment rather than this index.
    ReferenceIndex {
        name: "idx_error_events_project_visitor_timestamp",
        table: "error_events",
        column: "visitor_id",
        key: Some("project_id, visitor_id, timestamp DESC"),
        partial: true,
        predicate: None,
        hypertable: true,
        unique: false,
    },
    // Error groups are looked up by their short ID (`SHOP-12`), and the
    // number is unique per project. The insert trigger hands numbers out
    // from a per-project counter, so the index only backs what the counter
    // already guarantees; building it inside the migration would block
    // writes to error_groups for the whole scan
    // (`m20261209_000001_error_group_short_ids`).
    ReferenceIndex {
        name: "idx_error_groups_project_short_id",
        table: "error_groups",
        column: "short_id_number",
        key: Some("project_id, short_id_number"),
        partial: false,
        predicate: None,
        hypertable: false,
        unique: true,
    },
    // The auto-resolve pass reads a project's unresolved groups that have
    // been quiet for a while, oldest first
    // (`m20261209_000002_error_project_settings`). Every group has a
    // `last_seen`, so the index covers all rows.
    ReferenceIndex {
        name: "idx_error_groups_project_status_last_seen",
        table: "error_groups",
        column: "last_seen",
        key: Some("project_id, status, last_seen"),
        partial: false,
        predicate: None,
        hypertable: false,
        unique: false,
    },
    // Not a reference either: each log compaction run looks up the
    // containers that have an unfinished merge (`log_chunks.merged_from`,
    // normally none, and live only if an earlier release left it). Building it
    // reads every stored chunk, so it is not in a migration; until it exists
    // the lookup scans `log_chunks` and returns the same rows.
    ReferenceIndex {
        name: "idx_log_chunks_merging",
        table: "log_chunks",
        column: "merged_from",
        key: Some("container_id"),
        partial: true,
        predicate: None,
        hypertable: false,
        unique: false,
    },
    // Not a reference either: the audit log page shows the newest events
    // first (`ORDER BY audit_date DESC, id DESC LIMIT 20`), and without an
    // index in that order every page reads and sorts the whole history.
    // Two indexes serve it, both with ascending keys on purpose. Audit rows
    // arrive in time order, so an ascending index only ever grows at its
    // right edge, where PostgreSQL leaves full pages behind. A descending
    // one takes every new row at its left edge, splits those pages in half,
    // and ends up close to twice the size for the same rows. The page reads
    // them backward.
    //
    // First the page for one user: the audit log's user filter, and the
    // user page's recent activity, last login and failed logins. Read
    // backward from the end of that user's events, it costs the rows it
    // returns. Events no user caused are left out.
    //
    // It is listed, and so built, before the index below, and the index
    // below is not built until this one is valid ([`built_after`]). With
    // only the index below, a read for a user who has fewer events than a
    // page, or none recently, walks that whole index looking for a page that
    // is not there, which on a server with parallel workers is several times
    // slower than the scan it replaced.
    ReferenceIndex {
        name: "idx_audit_logs_user_audit_date_id",
        table: "audit_logs",
        column: "user_id",
        key: Some("user_id, audit_date, id"),
        partial: true,
        predicate: None,
        hypertable: false,
        unique: false,
    },
    // Then the page for everyone: it walks this index backward and stops
    // after the rows it shows, and a time window (the console's default is
    // the last 24 hours) becomes a range of it. Every event has a date, so
    // the index covers all rows.
    ReferenceIndex {
        name: "idx_audit_logs_audit_date_id",
        table: "audit_logs",
        column: "audit_date",
        key: Some("audit_date, id"),
        partial: false,
        predicate: None,
        hypertable: false,
        unique: false,
    },
];

impl ReferenceIndex {
    fn create_sql(&self) -> String {
        let predicate = if self.partial {
            match self.predicate {
                Some(predicate) => format!(" WHERE {predicate}"),
                None => format!(" WHERE {} IS NOT NULL", self.column),
            }
        } else {
            String::new()
        };
        if self.hypertable {
            // `WITH (...)` precedes `WHERE` in the CREATE INDEX grammar.
            format!(
                "CREATE INDEX IF NOT EXISTS {name} ON {table} ({key}) \
                 WITH (timescaledb.transaction_per_chunk){predicate}",
                name = self.name,
                table = self.table,
                key = self.key.unwrap_or(self.column),
            )
        } else {
            format!(
                "CREATE {unique}INDEX CONCURRENTLY IF NOT EXISTS {name} ON {table} ({key}){predicate}",
                unique = if self.unique { "UNIQUE " } else { "" },
                name = self.name,
                table = self.table,
                key = self.key.unwrap_or(self.column),
            )
        }
    }

    /// Removes the invalid leftover of a cancelled or failed build, which
    /// `IF NOT EXISTS` would otherwise accept forever.
    fn drop_invalid_sql(&self) -> String {
        if self.hypertable {
            format!("DROP INDEX IF EXISTS {}", self.name)
        } else {
            format!("DROP INDEX CONCURRENTLY IF EXISTS {}", self.name)
        }
    }
}

/// Attempts at building one index before its failure is reported.
const INDEX_BUILD_ATTEMPTS: u32 = 4;

/// Pause before the first retry of an index build; each later retry waits
/// twice as long as the one before.
const INDEX_BUILD_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Whether PostgreSQL reported a failure that a rebuild can get past.
///
/// A concurrent build waits for every transaction that could still see the
/// table without the new index, and PostgreSQL ends that wait with
/// `deadlock_detected` (40P01) when two sessions would otherwise wait on each
/// other forever, or `lock_not_available` (55P03) when the maintenance
/// connection's lock timeout runs out. Neither says anything about the index
/// or the data: the other session simply finished a moment later, so the same
/// statement succeeds on the next attempt. Anything else (a missing column, a
/// full disk, a cancelled statement) will fail again and is reported at once.
fn is_transient_index_build_sqlstate(code: &str) -> bool {
    matches!(code, "40P01" | "55P03")
}

fn is_transient_index_build_error(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|database_error| database_error.code())
        .is_some_and(|code| is_transient_index_build_sqlstate(&code))
}

/// How long to wait before the next attempt after `failed_attempts` failures
/// (1-based), or `None` when the failure must be reported: it is not
/// transient, or the attempts are used up.
fn index_build_retry_delay(failed_attempts: u32, transient: bool) -> Option<Duration> {
    if !transient || failed_attempts >= INDEX_BUILD_ATTEMPTS {
        return None;
    }
    Some(INDEX_BUILD_RETRY_DELAY * 2u32.pow(failed_attempts.saturating_sub(1)))
}

/// Why one attempt at building an index failed.
struct IndexAttemptError {
    /// What failed, naming the index, ready to appear in a report.
    message: String,
    transient: bool,
}

/// One attempt at building `name`: clear the invalid leftover of an earlier
/// failed build, then create it.
///
/// The cleanup is part of the attempt, not a one-off beforehand. A concurrent
/// build that fails midway leaves an invalid index behind, and `IF NOT
/// EXISTS` would treat that leftover as the finished index and succeed
/// without building anything.
async fn build_index_once(
    connection: &mut sqlx::PgConnection,
    name: &str,
    target: &str,
    create_sql: &str,
    drop_invalid_sql: &str,
) -> Result<(), IndexAttemptError> {
    let failed = |step: String, error: sqlx::Error| IndexAttemptError {
        message: format!("{name} {step}: {error}"),
        transient: is_transient_index_build_error(&error),
    };

    let is_valid = sqlx::query_scalar::<_, bool>(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)",
    )
    .bind(name)
    .fetch_optional(&mut *connection)
    .await
    .map_err(|error| failed("(inspecting it)".to_string(), error))?;
    if is_valid == Some(false) {
        sqlx::query(drop_invalid_sql)
            .execute(&mut *connection)
            .await
            .map_err(|error| failed("(removing an invalid earlier build)".to_string(), error))?;
    }

    sqlx::query(create_sql)
        .execute(&mut *connection)
        .await
        .map_err(|error| failed(format!("on {target}"), error))?;
    Ok(())
}

/// Build `name`, retrying the failures [`is_transient_index_build_sqlstate`]
/// recognises up to [`INDEX_BUILD_ATTEMPTS`] times in total.
///
/// The error is the text to report: the last attempt's failure, with the
/// attempt count when more than one was made.
async fn build_index_with_retry(
    connection: &mut sqlx::PgConnection,
    name: &str,
    target: &str,
    create_sql: &str,
    drop_invalid_sql: &str,
) -> Result<(), String> {
    let mut failed_attempts: u32 = 0;
    loop {
        let failure =
            match build_index_once(&mut *connection, name, target, create_sql, drop_invalid_sql)
                .await
            {
                Ok(()) => return Ok(()),
                Err(failure) => failure,
            };
        failed_attempts += 1;
        let Some(delay) = index_build_retry_delay(failed_attempts, failure.transient) else {
            return Err(if failed_attempts > 1 {
                format!("{} (after {failed_attempts} attempts)", failure.message)
            } else {
                failure.message
            });
        };
        tracing::warn!(
            index = name,
            attempt = failed_attempts,
            max_attempts = INDEX_BUILD_ATTEMPTS,
            retry_in_ms = delay.as_millis() as u64,
            "Concurrent build of index {name} hit a transient failure and will be retried: {}",
            failure.message
        );
        tokio::time::sleep(delay).await;
    }
}

/// The index that has to be valid before `name` is built, if there is one.
///
/// The audit log page index is only safe next to the per-user one (see
/// their entries in [`REFERENCE_INDEXES`]), so a failed or cancelled build of
/// the per-user index must not leave the page index valid on its own.
fn built_after(name: &str) -> Option<&'static str> {
    match name {
        "idx_audit_logs_audit_date_id" => Some("idx_audit_logs_user_audit_date_id"),
        _ => None,
    }
}

/// Build every [`REFERENCE_INDEXES`] entry whose column exists, on the
/// maintenance connection. Each index is attempted even if an earlier one
/// failed, except one that waits for another ([`built_after`]); the failures
/// are reported together so the caller retries the set (every statement is
/// idempotent).
async fn build_reference_indexes<F>(
    connection: &mut sqlx::PgConnection,
    on_progress: &F,
) -> ServiceResult<()>
where
    F: Fn(MaintenanceProgress<'_>),
{
    let mut failures: Vec<String> = Vec::new();
    for index in REFERENCE_INDEXES {
        let column_exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
             WHERE table_schema = current_schema() \
               AND table_name = $1 AND column_name = $2)",
        )
        .bind(index.table)
        .bind(index.column)
        .fetch_one(&mut *connection)
        .await;
        match column_exists {
            Ok(true) => {}
            // A table or column that this installation does not have.
            Ok(false) => continue,
            Err(error) => {
                failures.push(format!(
                    "{} (checking {}.{}): {error}",
                    index.name, index.table, index.column
                ));
                continue;
            }
        }

        if let Some(required) = built_after(index.name) {
            let required_is_valid = sqlx::query_scalar::<_, bool>(
                "SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)",
            )
            .bind(required)
            .fetch_optional(&mut *connection)
            .await;
            match required_is_valid {
                Ok(Some(true)) => {}
                Ok(_) => {
                    failures.push(format!(
                        "{} (not built: {required} has to be valid first)",
                        index.name
                    ));
                    continue;
                }
                Err(error) => {
                    failures.push(format!(
                        "{} (checking that {required} is valid): {error}",
                        index.name
                    ));
                    continue;
                }
            }
        }

        on_progress(MaintenanceProgress::IndexStarted { name: index.name });
        let started = std::time::Instant::now();
        let target = format!("{}({})", index.table, index.column);
        match build_index_with_retry(
            &mut *connection,
            index.name,
            &target,
            &index.create_sql(),
            &index.drop_invalid_sql(),
        )
        .await
        {
            Ok(()) => on_progress(MaintenanceProgress::IndexFinished {
                name: index.name,
                elapsed: started.elapsed(),
            }),
            Err(message) => failures.push(message),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(ServiceError::Database(format!(
            "Failed to build {} post-migration reference index(es): {}",
            failures.len(),
            failures.join("; ")
        )))
    }
}

/// Whether `table.column` exists and lacks a valid, non-partial index that
/// leads with it.
///
/// An invalid index (a failed concurrent build) does not count, so the
/// leftover of an earlier failed attempt is rebuilt rather than trusted. A
/// partial index does not count either: the cascade and the purger look rows
/// up by the column alone, which a predicate-restricted index can't serve.
const NEEDS_FOREIGN_KEY_INDEX_SQL: &str = "\
    SELECT a.attnum IS NOT NULL AND NOT EXISTS ( \
        SELECT 1 FROM pg_index i \
        WHERE i.indrelid = to_regclass($1) AND i.indkey[0] = a.attnum \
          AND i.indisvalid AND i.indpred IS NULL \
    ) \
    FROM (SELECT 1) AS one \
    LEFT JOIN pg_attribute a \
      ON a.attrelid = to_regclass($1) AND a.attname = $2 AND NOT a.attisdropped";

/// Session-level advisory lock serializing [`build_project_foreign_key_indexes`]
/// across processes.
const PROJECT_FK_INDEX_LOCK_SQL: &str =
    "SELECT pg_advisory_lock(hashtext('temps:project_fk_indexes')::BIGINT)";

/// Index every foreign key column under `projects` that lacks one
/// ([`temps_migrations::PROJECT_FK_INDEXES`]), so a project delete cascades
/// with an index lookup per parent row instead of a table scan.
///
/// All targets are plain tables, so each builds with `CONCURRENTLY` and
/// writes continue during the scan. A column that already has an index
/// leading with it is skipped, whatever that index is called. Like
/// [`build_reference_indexes`], every index is attempted and the failures are
/// reported together.
async fn build_project_foreign_key_indexes<F>(
    connection: &mut sqlx::PgConnection,
    on_progress: &F,
) -> ServiceResult<()>
where
    F: Fn(MaintenanceProgress<'_>),
{
    // Serialize this set across every process on the database (several
    // control planes, or `temps migrate` next to `temps serve`). Otherwise one
    // process can find a column uncovered while another is still building
    // its index, and the drop below would remove that index once it is
    // done. The coverage check runs after the lock is held, so whoever waits
    // finds the other's indexes and skips them. The wait is unbounded, like
    // the trace-summary rebuild's: the holder is finite work, and the lock is
    // released when its disposable connection closes. The session's 5 s lock
    // timeout is restored for the builds.
    let locked = async {
        sqlx::query("SET lock_timeout = 0")
            .execute(&mut *connection)
            .await?;
        sqlx::query(PROJECT_FK_INDEX_LOCK_SQL)
            .execute(&mut *connection)
            .await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    let restored = sqlx::query("SET lock_timeout = '5s'")
        .execute(&mut *connection)
        .await;
    locked.map_err(|error| {
        ServiceError::Database(format!(
            "Failed to take the project foreign key index lock: {error}"
        ))
    })?;
    restored.map_err(|error| {
        ServiceError::Database(format!(
            "Failed to restore the lock timeout for project foreign key index builds: {error}"
        ))
    })?;

    let mut failures: Vec<String> = Vec::new();
    for (table, column) in temps_migrations::PROJECT_FK_INDEXES {
        let name = temps_migrations::project_fk_index_name(table, column);
        let needed = sqlx::query_scalar::<_, bool>(NEEDS_FOREIGN_KEY_INDEX_SQL)
            .bind(table)
            .bind(column)
            .fetch_one(&mut *connection)
            .await;
        match needed {
            Ok(true) => {}
            // Already indexed, or a table or column this installation lacks.
            Ok(false) => continue,
            Err(error) => {
                failures.push(format!("{name} (checking {table}.{column}): {error}"));
                continue;
            }
        }

        // The column is not covered, so an index already holding this name
        // (partial, or on another expression) is not a usable one, and
        // `IF NOT EXISTS` below would accept it and build nothing. The `_fk`
        // name belongs to this build, so replace whatever holds it.
        if let Err(error) = sqlx::query(&format!("DROP INDEX CONCURRENTLY IF EXISTS {name}"))
            .execute(&mut *connection)
            .await
        {
            failures.push(format!(
                "{name} (removing an unusable index of that name on {table}.{column}): {error}"
            ));
            continue;
        }

        on_progress(MaintenanceProgress::IndexStarted { name: &name });
        let started = std::time::Instant::now();
        match build_index_with_retry(
            &mut *connection,
            &name,
            &format!("{table}({column})"),
            &format!("CREATE INDEX CONCURRENTLY IF NOT EXISTS {name} ON {table} ({column})"),
            &format!("DROP INDEX CONCURRENTLY IF EXISTS {name}"),
        )
        .await
        {
            Ok(()) => on_progress(MaintenanceProgress::IndexFinished {
                name: &name,
                elapsed: started.elapsed(),
            }),
            Err(message) => failures.push(message),
        }
    }
    // Closing the disposable connection would release it too; release it now
    // so a waiting process doesn't also wait for the rest of maintenance.
    if let Err(error) =
        sqlx::query("SELECT pg_advisory_unlock(hashtext('temps:project_fk_indexes')::BIGINT)")
            .execute(&mut *connection)
            .await
    {
        tracing::warn!(
            "Failed to release the project foreign key index lock early; \
             it is released when the maintenance connection closes: {error}"
        );
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(ServiceError::Database(format!(
            "Failed to build {} post-migration foreign key index(es): {}",
            failures.len(),
            failures.join("; ")
        )))
    }
}

/// Name of the post-migration step that drops the telemetry foreign keys.
pub const DETACH_TELEMETRY_FOREIGN_KEYS_STEP: &str = "detach_telemetry_foreign_keys";

/// Session-level advisory lock serializing [`detach_telemetry_foreign_keys`]
/// across processes.
const TELEMETRY_FK_DETACH_LOCK_KEY: &str = "temps:telemetry_fk_detach";

/// `lock_timeout` for each foreign key drop. A drop locks the referenced table
/// (`projects`, `environments`, ...) exclusively, and while that request
/// waits every reader of the table queues behind it, so the wait is kept
/// short and the drop retried instead.
const DETACH_LOCK_TIMEOUT_SQL: &str = "SET lock_timeout = '1s'";

/// SQLSTATE `feature_not_supported`: how TimescaleDB refuses to drop a
/// foreign key from a single chunk ("operation not supported on chunk
/// tables" up to 2.15, "cannot drop inherited constraint" from 2.18 until a
/// later release lifted it again).
const FEATURE_NOT_SUPPORTED: &str = "0A000";

/// Foreign keys from the telemetry tables to the parents they are detached
/// from, on the tables themselves: a hypertable's copies on its chunks go with
/// it.
///
/// Both names are resolved in `current_schema()`, where the migrations created
/// them, rather than through the whole `search_path`: a schema missing one of
/// these tables must not pick up, and drop the foreign key of, a same-named
/// table in a later schema such as `public`.
const TELEMETRY_FOREIGN_KEYS_SQL: &str = "\
    SELECT c.oid::bigint AS constraint_oid, \
           c.conrelid::regclass::text AS child, \
           quote_ident(c.conname) AS constraint_name, \
           c.confrelid::regclass::text AS parent \
    FROM pg_constraint c \
    WHERE c.contype = 'f' \
      AND c.conrelid = ANY (SELECT to_regclass(quote_ident(current_schema()) || '.' || quote_ident(t)) \
                            FROM unnest($1::text[]) AS t) \
      AND c.confrelid = ANY (SELECT to_regclass(quote_ident(current_schema()) || '.' || quote_ident(t)) \
                             FROM unnest($2::text[]) AS t) \
    ORDER BY 2, 3";

/// The copies of a hypertable's foreign key on its chunks: a foreign key of
/// each child table to the same parent over the same columns. Matched by
/// columns rather than name because TimescaleDB names the copies after the
/// chunk in some releases (`1_1_events_project_id_fkey`) and not in others.
/// A plain table has no children and returns nothing.
pub(crate) const CHUNK_FOREIGN_KEYS_SQL: &str = "\
    SELECT i.inhrelid::regclass::text AS chunk, quote_ident(cc.conname) AS constraint_name \
    FROM pg_constraint hc \
    JOIN pg_inherits i ON i.inhparent = hc.conrelid \
    JOIN pg_constraint cc ON cc.conrelid = i.inhrelid AND cc.contype = 'f' \
                         AND cc.confrelid = hc.confrelid \
    WHERE hc.oid = $1::bigint::oid \
      AND ARRAY(SELECT a.attname FROM unnest(cc.conkey) WITH ORDINALITY AS k(attnum, ord) \
                JOIN pg_attribute a ON a.attrelid = cc.conrelid AND a.attnum = k.attnum \
                ORDER BY k.ord) \
        = ARRAY(SELECT a.attname FROM unnest(hc.conkey) WITH ORDINALITY AS k(attnum, ord) \
                JOIN pg_attribute a ON a.attrelid = hc.conrelid AND a.attnum = k.attnum \
                ORDER BY k.ord) \
    ORDER BY i.inhrelid";

/// A telemetry foreign key that still ties its table into the project delete
/// cascade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryForeignKey {
    pub table: String,
    pub constraint: String,
    pub parent: String,
}

/// The telemetry tables and the parents they are detached from, as the
/// `text[]` parameters of [`TELEMETRY_FOREIGN_KEYS_SQL`].
fn telemetry_table_names() -> (Vec<String>, Vec<String>) {
    (
        temps_migrations::PROJECT_DATA_PURGED_TABLES
            .iter()
            .map(|table| table.to_string())
            .collect(),
        temps_migrations::PROJECT_DATA_DETACHED_PARENTS
            .iter()
            .map(|table| table.to_string())
            .collect(),
    )
}

/// The telemetry foreign keys still in place, with each constraint's oid for
/// [`CHUNK_FOREIGN_KEYS_SQL`].
pub(crate) async fn list_telemetry_foreign_keys(
    connection: &mut sqlx::PgConnection,
) -> Result<Vec<(i64, TelemetryForeignKey)>, sqlx::Error> {
    let (children, parents) = telemetry_table_names();
    let rows: Vec<(i64, String, String, String)> = sqlx::query_as(TELEMETRY_FOREIGN_KEYS_SQL)
        .bind(children)
        .bind(parents)
        .fetch_all(&mut *connection)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(oid, table, constraint, parent)| {
            (
                oid,
                TelemetryForeignKey {
                    table,
                    constraint,
                    parent,
                },
            )
        })
        .collect())
}

/// The telemetry foreign keys [`detach_telemetry_foreign_keys`] has not
/// dropped yet. Empty once it has run, and on an instance that applied the
/// earlier version of `m20261105_000001_project_data_purges`.
pub async fn remaining_telemetry_foreign_keys(
    pool: &sqlx::PgPool,
) -> Result<Vec<TelemetryForeignKey>, sqlx::Error> {
    let mut connection = pool.acquire().await?;
    Ok(list_telemetry_foreign_keys(&mut connection)
        .await?
        .into_iter()
        .map(|(_, foreign_key)| foreign_key)
        .collect())
}

/// Run one DDL statement in its own transaction, retrying the lock failures
/// an index build also retries ([`is_transient_index_build_sqlstate`]).
async fn execute_ddl_with_retry(
    connection: &mut sqlx::PgConnection,
    sql: &str,
) -> Result<(), sqlx::Error> {
    let mut failed_attempts: u32 = 0;
    loop {
        // Not kept in the statement cache: each chunk's drop is run once.
        let error = match sqlx::query(sql)
            .persistent(false)
            .execute(&mut *connection)
            .await
        {
            Ok(_) => return Ok(()),
            Err(error) => error,
        };
        failed_attempts += 1;
        let Some(delay) =
            index_build_retry_delay(failed_attempts, is_transient_index_build_error(&error))
        else {
            return Err(error);
        };
        tracing::warn!(
            attempt = failed_attempts,
            max_attempts = INDEX_BUILD_ATTEMPTS,
            retry_in_ms = delay.as_millis() as u64,
            "'{sql}' hit a transient lock failure and will be retried: {error}"
        );
        tokio::time::sleep(delay).await;
    }
}

/// The SQLSTATE of a database error, if `error` is one.
fn sqlstate(error: &sqlx::Error) -> Option<String> {
    error
        .as_database_error()
        .and_then(|database_error| database_error.code())
        .map(|code| code.into_owned())
}

/// Why one foreign key was not dropped.
pub(crate) enum DetachFailure {
    LockSlotsExhausted(Box<LockSlotsExhausted>),
    Other(String),
}

/// Describe a lock exhaustion while dropping a foreign key from `table`.
async fn detach_lock_exhaustion(
    connection: &mut sqlx::PgConnection,
    table: &str,
    error: sqlx::Error,
) -> LockSlotsExhausted {
    LockSlotsExhausted::read(
        &mut *connection,
        SchemaStep::PostMigration(DETACH_TELEMETRY_FOREIGN_KEYS_STEP),
        Some(table),
        error.to_string(),
    )
    .await
}

/// Drop the copies of `foreign_key` on `chunks` (`(chunk, constraint)` pairs
/// listed by [`CHUNK_FOREIGN_KEYS_SQL`]), each in its own transaction.
///
/// Returns whether every copy was dropped chunk by chunk, and `false` once
/// TimescaleDB refuses the per-chunk drop: the caller's table-level drop then
/// takes the remaining copies with it. A chunk that no longer exists, removed
/// by retention (`drop_chunks`) after it was listed, has no copy left to drop
/// and is skipped.
pub(crate) async fn drop_chunk_copies(
    connection: &mut sqlx::PgConnection,
    foreign_key: &TelemetryForeignKey,
    chunks: &[(String, String)],
) -> Result<bool, DetachFailure> {
    let TelemetryForeignKey {
        table, constraint, ..
    } = foreign_key;
    for (chunk, chunk_constraint) in chunks {
        let drop =
            format!("ALTER TABLE IF EXISTS {chunk} DROP CONSTRAINT IF EXISTS {chunk_constraint}");
        match execute_ddl_with_retry(&mut *connection, &drop).await {
            Ok(()) => {}
            Err(error) if sqlstate(&error).as_deref() == Some(FEATURE_NOT_SUPPORTED) => {
                tracing::info!(
                    table = %table,
                    constraint = %constraint,
                    chunk = %chunk,
                    chunks = chunks.len(),
                    "TimescaleDB does not allow dropping a foreign key from a single chunk \
                     ({error}); dropping {constraint} from {table} and all its chunks in one \
                     transaction"
                );
                return Ok(false);
            }
            Err(error) if is_lock_exhaustion_sqlx(&error) => {
                return Err(DetachFailure::LockSlotsExhausted(Box::new(
                    detach_lock_exhaustion(&mut *connection, table, error).await,
                )));
            }
            Err(error) => {
                return Err(DetachFailure::Other(format!(
                    "{constraint} on {table} (dropping its copy {chunk_constraint} on chunk \
                     {chunk}): {error}"
                )));
            }
        }
    }
    Ok(!chunks.is_empty())
}

/// Drop `foreign_key` (constraint `oid`): from each chunk in its own
/// transaction first, then from the table, whose transaction then only locks
/// the table, its parent and any chunk created in the meantime.
///
/// TimescaleDB refuses the per-chunk drop in some releases; the constraint is
/// then dropped from the whole table in one transaction, which locks every
/// chunk at once and can still run out of lock slots on a large table.
/// [`MaintenanceProgress::ForeignKeyDetachFinished`] reports which way it went.
async fn detach_foreign_key<F>(
    connection: &mut sqlx::PgConnection,
    oid: i64,
    foreign_key: &TelemetryForeignKey,
    on_progress: &F,
) -> Result<(), DetachFailure>
where
    F: Fn(MaintenanceProgress<'_>),
{
    let TelemetryForeignKey {
        table, constraint, ..
    } = foreign_key;
    let chunks: Vec<(String, String)> = sqlx::query_as(CHUNK_FOREIGN_KEYS_SQL)
        .bind(oid)
        .fetch_all(&mut *connection)
        .await
        .map_err(|error| {
            DetachFailure::Other(format!(
                "{constraint} on {table} (listing its copies on the chunks): {error}"
            ))
        })?;
    on_progress(MaintenanceProgress::ForeignKeyDetachStarted {
        table,
        constraint,
        chunks: chunks.len(),
    });
    let started = std::time::Instant::now();

    let per_chunk = drop_chunk_copies(&mut *connection, foreign_key, &chunks).await?;

    let drop = format!("ALTER TABLE {table} DROP CONSTRAINT IF EXISTS {constraint}");
    match execute_ddl_with_retry(&mut *connection, &drop).await {
        Ok(()) => {}
        Err(error) if is_lock_exhaustion_sqlx(&error) => {
            return Err(DetachFailure::LockSlotsExhausted(Box::new(
                detach_lock_exhaustion(&mut *connection, table, error).await,
            )));
        }
        Err(error) => {
            return Err(DetachFailure::Other(format!(
                "{constraint} on {table}: {error}"
            )));
        }
    }
    on_progress(MaintenanceProgress::ForeignKeyDetachFinished {
        table,
        constraint,
        chunks: chunks.len(),
        per_chunk,
        elapsed: started.elapsed(),
    });
    Ok(())
}

/// Drop every foreign key from the telemetry tables to the project delete
/// cascade's parents, one constraint per transaction (see
/// `m20261105_000001_project_data_purges` for why this is not in the
/// migration).
///
/// Idempotent: it drops only what is still there, so an instance that already
/// dropped them, or a run interrupted half-way, just finishes the rest. Each
/// constraint is attempted even if an earlier one failed. A lock exhaustion is
/// returned as [`SchemaError::LockSlotsExhausted`] once the others have been
/// attempted.
async fn detach_telemetry_foreign_keys_on<F>(
    connection: &mut sqlx::PgConnection,
    on_progress: &F,
) -> SchemaResult<()>
where
    F: Fn(MaintenanceProgress<'_>),
{
    // Serialize across processes (several control planes, or `temps migrate`
    // next to `temps serve`), as for the foreign key indexes. The wait is
    // unbounded: the holder is finite work and the lock goes with its
    // connection. The caller's lock timeout is restored afterwards.
    let locked = async {
        sqlx::query("SET lock_timeout = 0")
            .execute(&mut *connection)
            .await?;
        sqlx::query("SELECT pg_advisory_lock(hashtext($1)::BIGINT)")
            .bind(TELEMETRY_FK_DETACH_LOCK_KEY)
            .execute(&mut *connection)
            .await?;
        sqlx::query(DETACH_LOCK_TIMEOUT_SQL)
            .execute(&mut *connection)
            .await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    if let Err(error) = locked {
        let _ = sqlx::query("SET lock_timeout = '5s'")
            .execute(&mut *connection)
            .await;
        return Err(ServiceError::Database(format!(
            "Failed to take the telemetry foreign key lock for {DETACH_TELEMETRY_FOREIGN_KEYS_STEP}: {error}"
        ))
        .into());
    }

    let mut exhausted: Option<Box<LockSlotsExhausted>> = None;
    let mut failures: Vec<String> = Vec::new();
    match list_telemetry_foreign_keys(&mut *connection).await {
        Ok(foreign_keys) => {
            for (oid, foreign_key) in &foreign_keys {
                match detach_foreign_key(&mut *connection, *oid, foreign_key, on_progress).await {
                    Ok(()) => {}
                    Err(DetachFailure::LockSlotsExhausted(error)) => {
                        tracing::error!("{error}");
                        if exhausted.is_none() {
                            exhausted = Some(error);
                        } else {
                            failures.push(error.to_string());
                        }
                    }
                    Err(DetachFailure::Other(message)) => failures.push(message),
                }
            }
        }
        Err(error) => failures.push(format!("listing the telemetry foreign keys: {error}")),
    }

    if let Err(error) = sqlx::query("SELECT pg_advisory_unlock(hashtext($1)::BIGINT)")
        .bind(TELEMETRY_FK_DETACH_LOCK_KEY)
        .execute(&mut *connection)
        .await
    {
        tracing::warn!(
            "Failed to release the telemetry foreign key lock early; \
             it is released when the maintenance connection closes: {error}"
        );
    }
    let restored = sqlx::query("SET lock_timeout = '5s'")
        .execute(&mut *connection)
        .await;

    if let Some(error) = exhausted {
        return Err(SchemaError::LockSlotsExhausted(error));
    }
    if !failures.is_empty() {
        return Err(ServiceError::Database(format!(
            "{DETACH_TELEMETRY_FOREIGN_KEYS_STEP} failed to drop {} telemetry foreign key(s): {}",
            failures.len(),
            failures.join("; ")
        ))
        .into());
    }
    restored.map_err(|error| {
        ServiceError::Database(format!(
            "Dropped the telemetry foreign keys but failed to restore the lock timeout: {error}"
        ))
    })?;
    Ok(())
}

/// [`detach_telemetry_foreign_keys_on`] on a connection of its own, for
/// callers that run it outside [`run_post_migration_indexes`] (test
/// databases, which migrate without the rest of maintenance).
pub async fn detach_telemetry_foreign_keys(db: &DatabaseConnection) -> SchemaResult<()> {
    let mut connection = db
        .get_postgres_connection_pool()
        .acquire()
        .await
        .map_err(|error| {
            ServiceError::Database(format!(
                "Failed to acquire database connection for {DETACH_TELEMETRY_FOREIGN_KEYS_STEP}: {error}"
            ))
        })?;
    // Session settings and the advisory lock must not outlive this call.
    connection.close_on_drop();
    detach_telemetry_foreign_keys_on(&mut connection, &|_| {}).await
}

/// Live progress events from post-migration maintenance (concurrent index
/// builds and continuous-aggregate backfill).
///
/// Both phases are non-transactional and can legitimately run for minutes on a
/// large install — a concurrent index build scans the whole audit history, and
/// the backfill issues one `refresh_continuous_aggregate()` transaction per
/// window. Without these events an operator watching `temps migrate` sees a
/// frozen terminal after the last migration line and cannot tell "still
/// working" from "wedged on a lock". Callers turn them into per-step output.
#[derive(Debug, Clone)]
pub enum MaintenanceProgress<'a> {
    /// The PostgreSQL backend PID that will execute the phase about to start.
    ///
    /// Emitted first by each phase. It is NOT necessarily the PID captured by
    /// [`connect_for_migrate`]: the index phase deliberately disposes of its
    /// connection (`close_on_drop`), so the backfill that follows runs on a
    /// freshly-opened backend with a different PID. A caller that cancels
    /// server-side on interrupt must target this PID, not the connect-time one,
    /// or it will signal a backend that no longer exists while the real work
    /// keeps running.
    PhaseBackend { pid: i32 },
    /// A concurrent index build is about to start.
    IndexStarted { name: &'a str },
    /// The concurrent index build finished successfully.
    IndexFinished { name: &'a str, elapsed: Duration },
    /// A telemetry foreign key is about to be dropped from `table` and its
    /// `chunks` chunks (zero for a plain table).
    ForeignKeyDetachStarted {
        table: &'a str,
        constraint: &'a str,
        chunks: usize,
    },
    /// The foreign key was dropped. `per_chunk` is false when TimescaleDB
    /// refused to drop it chunk by chunk and it went in one transaction.
    ForeignKeyDetachFinished {
        table: &'a str,
        constraint: &'a str,
        chunks: usize,
        per_chunk: bool,
        elapsed: Duration,
    },
    /// A continuous aggregate is about to be refreshed over `windows` windows.
    AggregateStarted { view: &'a str, windows: usize },
    /// One refresh window finished. `error` is set when that window failed —
    /// windows are independent, so the backfill continues either way.
    AggregateWindow {
        view: &'a str,
        index: usize,
        total: usize,
        elapsed: Duration,
        error: Option<String>,
    },
    /// Every window for this aggregate has been attempted.
    AggregateFinished {
        view: &'a str,
        windows: usize,
        failed: usize,
        elapsed: Duration,
    },
}

/// Build large, non-correctness-critical indexes outside SeaORM's migration
/// transaction. The caller runs this after the server has bound (or explicitly
/// from `temps migrate`), so a busy audit table cannot block application boot.
///
/// A single acquired pool connection is retained for the timeout settings and
/// the concurrent index build. `CREATE INDEX CONCURRENTLY` allows audit writes
/// to continue while PostgreSQL scans the existing history.
///
/// The telemetry foreign keys are dropped first
/// ([`DETACH_TELEMETRY_FOREIGN_KEYS_STEP`]): project deletes are refused until
/// they are gone. A failure there does not stop the index builds, and is
/// returned after them.
pub async fn run_post_migration_indexes(db: &DatabaseConnection) -> SchemaResult<()> {
    run_post_migration_indexes_streaming(db, |_| {}).await
}

/// [`run_post_migration_indexes`] with live progress events.
///
/// `on_progress` is called immediately before the concurrent build starts and
/// again when it completes, so an interactive caller can show which index is
/// being built rather than an unexplained pause.
pub async fn run_post_migration_indexes_streaming<F>(
    db: &DatabaseConnection,
    on_progress: F,
) -> SchemaResult<()>
where
    F: Fn(MaintenanceProgress<'_>),
{
    let pool = db.get_postgres_connection_pool();
    let mut connection = pool.acquire().await.map_err(|error| {
        ServiceError::Database(format!(
            "Failed to acquire database connection for post-migration indexes: {error}"
        ))
    })?;
    // Session timeouts cannot be reset asynchronously from Drop if this future
    // is cancelled. Treat this as a disposable maintenance connection so no
    // cancellation or RESET failure can leak its settings back into the pool.
    connection.close_on_drop();

    // Report the backend actually doing the work. Because this connection is
    // disposable, it is the LAST phase to run on the connect-time PID — anything
    // after it gets a new backend, and an interrupt aimed at the old PID would
    // signal a process that no longer exists.
    if let Ok(pid) = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
        .fetch_one(&mut *connection)
        .await
    {
        on_progress(MaintenanceProgress::PhaseBackend { pid });
    }

    sqlx::query("SET lock_timeout = '5s'")
        .execute(&mut *connection)
        .await
        .map_err(|error| {
            ServiceError::Database(format!(
                "Failed to set lock timeout for permission-denied retention index: {error}"
            ))
        })?;
    if let Err(error) = sqlx::query("SET statement_timeout = '10min'")
        .execute(&mut *connection)
        .await
    {
        let _ = sqlx::query("RESET lock_timeout")
            .execute(&mut *connection)
            .await;
        return Err(ServiceError::Database(format!(
            "Failed to set statement timeout for permission-denied retention index: {error}"
        ))
        .into());
    }

    let detached = detach_telemetry_foreign_keys_on(&mut connection, &on_progress).await;
    // The index builds run whatever the detach returned, and the detach error
    // comes first: a lock exhaustion carries the setting to raise, which an
    // index failure reported in its place would hide.
    let indexes = build_post_migration_indexes(&mut connection, &on_progress).await;
    let maintenance_result = detached.and(indexes);

    // Do not leak maintenance-specific session settings back into the pool.
    let reset_lock_result = sqlx::query("RESET lock_timeout")
        .execute(&mut *connection)
        .await;
    let reset_statement_result = sqlx::query("RESET statement_timeout")
        .execute(&mut *connection)
        .await;

    maintenance_result?;
    reset_lock_result.map_err(|error| {
        ServiceError::Database(format!(
            "Built permission-denied retention index but failed to reset lock timeout: {error}"
        ))
    })?;
    reset_statement_result.map_err(|error| {
        ServiceError::Database(format!(
            "Built permission-denied retention index but failed to reset statement timeout: {error}"
        ))
    })?;

    Ok(())
}

/// The index builds of [`run_post_migration_indexes_streaming`], on its
/// maintenance connection: the permission-denied retention index, then the
/// reference and project foreign key indexes.
async fn build_post_migration_indexes<F>(
    connection: &mut sqlx::PgConnection,
    on_progress: &F,
) -> SchemaResult<()>
where
    F: Fn(MaintenanceProgress<'_>),
{
    on_progress(MaintenanceProgress::IndexStarted {
        name: PERMISSION_DENIED_RETENTION_INDEX,
    });
    let started = std::time::Instant::now();

    build_index_with_retry(
        &mut *connection,
        PERMISSION_DENIED_RETENTION_INDEX,
        "audit_logs (audit_date, id)",
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS \
             idx_audit_logs_permission_denied_retention \
         ON audit_logs (audit_date ASC, id ASC) \
         WHERE operation_type = 'PERMISSION_DENIED'",
        "DROP INDEX CONCURRENTLY IF EXISTS idx_audit_logs_permission_denied_retention",
    )
    .await
    .map_err(|reason| {
        ServiceError::Database(format!(
            "Failed to build concurrent permission-denied retention index \
             '{PERMISSION_DENIED_RETENTION_INDEX}': {reason}"
        ))
    })?;

    on_progress(MaintenanceProgress::IndexFinished {
        name: PERMISSION_DENIED_RETENTION_INDEX,
        elapsed: started.elapsed(),
    });

    // The reference indexes scan whole tables and run without a statement
    // timeout: a build that is cut off at a fixed limit would be restarted
    // from nothing on every retry and never finish on a large history. They do
    // not block writes (see `ReferenceIndex`), and the lock timeout set by the
    // caller still bounds waiting for a lock.
    sqlx::query("SET statement_timeout = 0")
        .execute(&mut *connection)
        .await
        .map_err(|error| {
            ServiceError::Database(format!(
                "Failed to lift the statement timeout for reference index builds: {error}"
            ))
        })?;
    // Both sets are attempted before either failure is returned, so one stuck
    // index does not hold back the other set until the next retry.
    let reference = build_reference_indexes(&mut *connection, on_progress).await;
    let foreign_keys = build_project_foreign_key_indexes(&mut *connection, on_progress).await;
    let vaults = access_vault_indexes::build(connection, on_progress).await;
    let audit_scopes = audit_scope_indexes::build(connection, on_progress).await;
    let operations_feed = operations_feed_indexes::build(connection, on_progress).await;
    reference?;
    foreign_keys?;
    vaults?;
    audit_scopes?;
    operations_feed?;

    Ok(())
}

/// Run post-migration reconciliation and continuous-aggregate backfills.
///
/// Long trace-summary reconciliation and `CALL refresh_continuous_aggregate()`
/// cannot safely run inside SeaORM's migration transaction. This function runs
/// that work after the migration transaction has committed.
///
/// This is idempotent and safe to call on every startup. Trace reconciliation
/// uses durable pending state and an atomic shadow-table cutover; refreshing an
/// already-populated aggregate is a no-op for unchanged data.
///
/// Run this on a long-lived runtime (e.g. via `tokio::spawn`) so it never blocks
/// startup; it is decoupled from `establish_connection` for exactly that reason.
/// One continuous-aggregate refresh window: optional start (`None` = NULL,
/// i.e. unbounded) and end, both as SQL expressions.
type RefreshWindow = (Option<String>, String);

pub async fn run_post_migration_backfill(db: &DatabaseConnection) -> ServiceResult<()> {
    run_post_migration_backfill_streaming(db, |_| {}).await
}

/// [`run_post_migration_backfill`] with live progress events.
///
/// One [`MaintenanceProgress::AggregateWindow`] is emitted per refresh window,
/// so an interactive caller can show "window 7/31" instead of nothing at all
/// while a multi-minute backfill runs.
pub async fn run_post_migration_backfill_streaming<F>(
    db: &DatabaseConnection,
    on_progress: F,
) -> ServiceResult<()>
where
    F: Fn(MaintenanceProgress<'_>),
{
    reconcile_otel_trace_summaries(db).await?;

    // Report the backend that will run the refresh calls, so an interrupt can
    // cancel THIS one. The migrate pool is capped at a single connection, so the
    // PID read here is the PID every `refresh_continuous_aggregate()` below runs
    // on — and it differs from the connect-time PID whenever a disposable
    // maintenance connection (see `run_post_migration_indexes_streaming`) has
    // already been retired.
    if let Ok(Some(row)) = db
        .query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT pg_backend_pid() AS pid".to_owned(),
        ))
        .await
    {
        if let Ok(pid) = row.try_get::<i32>("", "pid") {
            on_progress(MaintenanceProgress::PhaseBackend { pid });
        }
    }

    // Refresh windows per aggregate, executed in order. `None` as a bound
    // means unbounded (NULL). Window ends mirror each aggregate's
    // refresh-policy end_offset so the backfill never overlaps the region
    // the policy is responsible for.
    //
    // `proxy_logs_stats_1m` is chunked into 1-day windows, NEWEST FIRST,
    // instead of one unbounded call, for two reasons on large installs
    // (100M+ retained rows):
    //   * Each `CALL refresh_continuous_aggregate()` is one transaction; a
    //     single 30-day refresh over that volume is a multi-minute
    //     transaction with heavy WAL churn. Day-sized chunks keep each
    //     transaction small.
    //   * Once the every-minute refresh policy runs, the aggregate's
    //     watermark advances and real-time aggregation stops covering
    //     older, still-unmaterialized regions — queries would under-report
    //     history until the backfill reaches it. Newest-first chunking
    //     makes the dashboard's common windows (1h/6h/24h) correct after
    //     the first chunk, then works backwards.
    // The final unbounded window sweeps anything older than the loop
    // covers (e.g. rows the 30-day retention hasn't dropped yet); it is a
    // no-op when empty.
    let proxy_stats_windows: Vec<RefreshWindow> = (1..=30)
        .map(|d| {
            let start = Some(format!("NOW() - INTERVAL '{d} days'"));
            let end = if d == 1 {
                "NOW() - INTERVAL '1 minute'".to_string()
            } else {
                format!("NOW() - INTERVAL '{} days'", d - 1)
            };
            (start, end)
        })
        .chain(std::iter::once((
            None,
            "NOW() - INTERVAL '30 days'".to_string(),
        )))
        .collect();

    let aggregates: [(&str, Vec<RefreshWindow>); 2] = [
        (
            "events_hourly",
            vec![(None, "NOW() - INTERVAL '1 hour'".to_string())],
        ),
        ("proxy_logs_stats_1m", proxy_stats_windows),
    ];

    for (view_name, windows) in aggregates {
        // Check the aggregate exists before attempting backfill (it may not
        // if the creating migration hasn't run on this install yet).
        let check_sql = format!(
            r#"
            SELECT EXISTS (
                SELECT 1 FROM timescaledb_information.continuous_aggregates
                WHERE view_name = '{view_name}'
            ) as exists
            "#
        );

        let row = db
            .query_one(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                check_sql,
            ))
            .await
            .map_err(|e| {
                ServiceError::Database(format!("Failed to check for {view_name} aggregate: {e}"))
            })?;

        let exists = row
            .map(|r| r.try_get("", "exists").unwrap_or(false))
            .unwrap_or(false);
        if !exists {
            continue;
        }

        debug!("Backfilling {view_name} continuous aggregate");
        let total_windows = windows.len();
        on_progress(MaintenanceProgress::AggregateStarted {
            view: view_name,
            windows: total_windows,
        });
        let aggregate_started = std::time::Instant::now();
        let mut failed = 0usize;
        for (position, (window_start, window_end)) in windows.iter().enumerate() {
            let start_sql = window_start.as_deref().unwrap_or("NULL");
            let backfill_sql = format!(
                "CALL refresh_continuous_aggregate('{view_name}', {start_sql}, {window_end})"
            );
            let window_started = std::time::Instant::now();
            let window_error = if let Err(e) = db
                .execute(Statement::from_string(
                    sea_orm::DatabaseBackend::Postgres,
                    backfill_sql,
                ))
                .await
            {
                // Log but keep going — later windows are independent, and
                // the refresh policy will eventually catch up regardless.
                failed += 1;
                tracing::warn!(
                    "Failed to backfill {view_name} window [{start_sql}, {window_end}] \
                     (refresh policy will catch up): {e}"
                );
                Some(e.to_string())
            } else {
                None
            };
            on_progress(MaintenanceProgress::AggregateWindow {
                view: view_name,
                index: position + 1,
                total: total_windows,
                elapsed: window_started.elapsed(),
                error: window_error,
            });
        }
        on_progress(MaintenanceProgress::AggregateFinished {
            view: view_name,
            windows: total_windows,
            failed,
            elapsed: aggregate_started.elapsed(),
        });
        if failed == 0 {
            debug!("{view_name} continuous aggregate backfill complete");
        } else {
            tracing::warn!(
                "{view_name} continuous aggregate backfill finished with {failed} of {} windows failed",
                windows.len()
            );
        }
    }

    Ok(())
}

pub async fn reconcile_otel_trace_summaries(db: &DatabaseConnection) -> ServiceResult<()> {
    let pending = db
        .query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT CASE WHEN to_regclass('otel_trace_summary_rebuild_state') IS NULL \
                 THEN FALSE ELSE EXISTS (SELECT 1 FROM otel_trace_summary_rebuild_state \
                 WHERE NOT completed) END AS pending"
                .to_string(),
        ))
        .await
        .map_err(|error| {
            ServiceError::Database(format!(
                "Failed to inspect trace-summary rebuild state: {error}"
            ))
        })?
        .and_then(|row| row.try_get::<bool>("", "pending").ok())
        .unwrap_or(false);
    if !pending {
        return Ok(());
    }

    // A named shadow table is shared by every process using this database.
    // Serialize the complete rebuild on one disposable session, then re-check
    // state after acquiring the lock in case another replica just finished it.
    let pool = db.get_postgres_connection_pool();
    let mut connection = pool.acquire().await.map_err(|error| {
        ServiceError::Database(format!(
            "Failed to acquire trace-summary reconciliation connection: {error}"
        ))
    })?;
    connection.close_on_drop();
    sqlx::query("SELECT pg_advisory_lock(hashtext('temps:otel_trace_summary_rebuild')::BIGINT)")
        .execute(&mut *connection)
        .await
        .map_err(|error| {
            ServiceError::Database(format!(
                "Failed to lock trace-summary reconciliation: {error}"
            ))
        })?;
    let pending = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM otel_trace_summary_rebuild_state WHERE NOT completed)",
    )
    .fetch_one(&mut *connection)
    .await
    .map_err(|error| {
        ServiceError::Database(format!(
            "Failed to re-check trace-summary rebuild state: {error}"
        ))
    })?;
    if !pending {
        return Ok(());
    }

    // Take the watermark while inserts are briefly stopped. This makes the ID
    // boundary commit-safe: every transaction that allocated/inserts an older
    // ID has finished before MAX(id) is observed.
    let mut watermark_tx = connection.begin().await.map_err(|error| {
        ServiceError::Database(format!("Failed to begin trace-summary watermark: {error}"))
    })?;
    sqlx::query("LOCK TABLE otel_spans IN SHARE MODE")
        .execute(&mut *watermark_tx)
        .await
        .map_err(|error| {
            ServiceError::Database(format!(
                "Failed to lock spans for summary watermark: {error}"
            ))
        })?;
    sqlx::query(
        "UPDATE otel_trace_summary_rebuild_state \
             SET watermark = (SELECT COALESCE(MAX(id), 0) FROM otel_spans), updated_at = now() \
             WHERE NOT completed",
    )
    .execute(&mut *watermark_tx)
    .await
    .map_err(|error| {
        ServiceError::Database(format!("Failed to record trace-summary watermark: {error}"))
    })?;
    watermark_tx.commit().await.map_err(|error| {
        ServiceError::Database(format!("Failed to commit trace-summary watermark: {error}"))
    })?;

    sqlx::query("DROP TABLE IF EXISTS otel_trace_summaries_rebuild CASCADE")
        .execute(&mut *connection)
        .await
        .map_err(|error| {
            ServiceError::Database(format!(
                "Failed to remove stale trace-summary shadow table: {error}"
            ))
        })?;
    sqlx::query(
        "CREATE TABLE otel_trace_summaries_rebuild \
             (LIKE otel_trace_summaries INCLUDING ALL)",
    )
    .execute(&mut *connection)
    .await
    .map_err(|error| {
        ServiceError::Database(format!(
            "Failed to create trace-summary shadow table: {error}"
        ))
    })?;
    // Build indexes on the offline shadow table. Creating them on the live
    // summary table inside the schema migration would retain a write-blocking
    // table lock for the full index scan and, because span + summary writes
    // are atomic, would stall ingestion on large upgrades.
    for statement in [
        "CREATE INDEX otel_trace_summaries_rebuild_project_last_span_start \
         ON otel_trace_summaries_rebuild (project_id, last_span_start_time DESC)",
        "CREATE INDEX otel_trace_summaries_rebuild_last_span_start \
         ON otel_trace_summaries_rebuild (last_span_start_time)",
    ] {
        sqlx::query(statement)
            .execute(&mut *connection)
            .await
            .map_err(|error| {
                ServiceError::Database(format!(
                    "Failed to index trace-summary shadow table while executing '{statement}': {error}"
                ))
            })?;
    }
    let initial_rebuild_sql = temps_migrations::trace_summary_rebuild_initial_sql();
    sqlx::query(&initial_rebuild_sql)
        .execute(&mut *connection)
        .await
        .map_err(|error| {
            ServiceError::Database(format!(
                "Failed to populate trace-summary shadow table: {error}"
            ))
        })?;

    let mut cutover = connection.begin().await.map_err(|error| {
        ServiceError::Database(format!("Failed to begin trace-summary cutover: {error}"))
    })?;
    sqlx::query("LOCK TABLE otel_spans IN SHARE MODE")
        .execute(&mut *cutover)
        .await
        .map_err(|error| {
            ServiceError::Database(format!("Failed to lock spans for summary cutover: {error}"))
        })?;
    let delta_rebuild_sql = temps_migrations::trace_summary_rebuild_delta_sql();
    sqlx::query(&delta_rebuild_sql)
        .execute(&mut *cutover)
        .await
        .map_err(|error| {
            ServiceError::Database(format!(
                "Failed to apply trace-summary rebuild delta: {error}"
            ))
        })?;
    for statement in [
        "LOCK TABLE otel_trace_summaries IN ACCESS EXCLUSIVE MODE",
        "ALTER TABLE otel_trace_summaries RENAME TO otel_trace_summaries_old",
        "ALTER TABLE otel_trace_summaries_rebuild RENAME TO otel_trace_summaries",
        "DROP TABLE otel_trace_summaries_old CASCADE",
        "UPDATE otel_trace_summary_rebuild_state \
         SET completed = TRUE, updated_at = now() WHERE NOT completed",
    ] {
        sqlx::query(statement)
            .execute(&mut *cutover)
            .await
            .map_err(|error| {
                ServiceError::Database(format!(
                    "Failed to swap rebuilt trace summaries while executing '{statement}': {error}"
                ))
            })?;
    }
    cutover.commit().await.map_err(|error| {
        ServiceError::Database(format!("Failed to commit rebuilt trace summaries: {error}"))
    })?;

    debug!("OTel trace-summary reconciliation complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_table_reference_indexes_build_concurrently() {
        for index in REFERENCE_INDEXES.iter().filter(|i| !i.hypertable) {
            let sql = index.create_sql();
            let create = if index.unique {
                "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS "
            } else {
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS "
            };
            assert!(sql.starts_with(create), "{sql}");
            assert!(!sql.contains("transaction_per_chunk"), "{sql}");
            assert!(
                index
                    .drop_invalid_sql()
                    .starts_with("DROP INDEX CONCURRENTLY IF EXISTS "),
                "dropping a leftover must not take a write-blocking lock"
            );
        }
    }

    /// A workload's records are found by kind and id and read newest first,
    /// so the index is on all three, only over rows that have a workload,
    /// and it is built here, one chunk per transaction, not in the
    /// migration that added the columns.
    #[test]
    fn the_workload_log_index_is_composite_partial_and_built_per_chunk() {
        let index = REFERENCE_INDEXES
            .iter()
            .find(|index| index.name == "idx_otel_logs_workload_timestamp")
            .expect("the workload log index is built after boot");
        assert_eq!(
            index.create_sql(),
            "CREATE INDEX IF NOT EXISTS idx_otel_logs_workload_timestamp ON otel_log_events \
             (workload_kind, workload_id, timestamp DESC) \
             WITH (timescaledb.transaction_per_chunk) WHERE workload_id IS NOT NULL"
        );
        // The column whose presence decides whether to build it at all.
        assert_eq!(
            (index.table, index.column),
            ("otel_log_events", "workload_id")
        );
    }

    /// TimescaleDB rejects `CREATE INDEX CONCURRENTLY` on a hypertable.
    #[test]
    fn hypertable_reference_indexes_build_one_chunk_per_transaction() {
        // TimescaleDB rejects CREATE INDEX CONCURRENTLY on these; this list is
        // the hypertables among the indexed tables (see the migrations).
        let mut hypertables: Vec<_> = REFERENCE_INDEXES
            .iter()
            .filter(|i| i.hypertable)
            .map(|i| i.table)
            .collect();
        hypertables.sort_unstable();
        hypertables.dedup();
        assert_eq!(
            hypertables,
            ["error_events", "otel_log_events", "proxy_logs"]
        );

        for index in REFERENCE_INDEXES.iter().filter(|i| i.hypertable) {
            let sql = index.create_sql();
            assert!(!sql.contains("CONCURRENTLY"), "{sql}");
            assert!(
                sql.contains("WITH (timescaledb.transaction_per_chunk)"),
                "{sql}"
            );
            // `WITH` must come before `WHERE` in the CREATE INDEX grammar.
            assert!(
                sql.find("WITH (").expect("with") < sql.find("WHERE").expect("where"),
                "{sql}"
            );
            assert_eq!(
                index.drop_invalid_sql(),
                format!("DROP INDEX IF EXISTS {}", index.name)
            );
        }
    }

    #[test]
    fn deployments_are_indexed_by_image_name_for_image_reference_checks() {
        let index = REFERENCE_INDEXES
            .iter()
            .find(|index| index.name == "idx_deployments_image_name")
            .expect("the image reference index is built");
        assert_eq!(
            index.create_sql(),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_deployments_image_name ON deployments \
             (image_name) WHERE image_name IS NOT NULL"
        );
    }

    #[test]
    fn error_group_short_ids_are_unique_per_project_once_numbered() {
        let index = REFERENCE_INDEXES
            .iter()
            .find(|index| index.name == "idx_error_groups_project_short_id")
            .expect("the short ID index is built after boot");
        assert_eq!(
            index.create_sql(),
            "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_error_groups_project_short_id \
             ON error_groups (project_id, short_id_number)"
        );
    }

    #[test]
    fn quiet_unresolved_error_groups_are_found_without_blocking_writes() {
        let index = REFERENCE_INDEXES
            .iter()
            .find(|index| index.name == "idx_error_groups_project_status_last_seen")
            .expect("the auto-resolve index is built after boot");
        assert_eq!(
            index.create_sql(),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_error_groups_project_status_last_seen \
             ON error_groups (project_id, status, last_seen)"
        );
    }

    #[test]
    fn the_audit_log_page_is_indexed_newest_first_without_blocking_writes() {
        let index = REFERENCE_INDEXES
            .iter()
            .find(|index| index.name == "idx_audit_logs_audit_date_id")
            .expect("the audit log page index is built after boot");
        // Ascending: the page reads it backward, and time-ordered inserts
        // only ever touch its right edge.
        assert_eq!(
            index.create_sql(),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_audit_logs_audit_date_id ON \
             audit_logs (audit_date, id)"
        );
        assert_eq!(
            index.drop_invalid_sql(),
            "DROP INDEX CONCURRENTLY IF EXISTS idx_audit_logs_audit_date_id"
        );
    }

    #[test]
    fn the_per_user_audit_index_is_built_before_the_page_index() {
        // Indexes are built in the order they are listed. With the page
        // index alone, a read for a user with nothing recent walks all of
        // it; the per-user index has to be valid first.
        let position = |name: &str| {
            REFERENCE_INDEXES
                .iter()
                .position(|index| index.name == name)
                .expect("both audit indexes are built after boot")
        };
        assert!(
            position("idx_audit_logs_user_audit_date_id")
                < position("idx_audit_logs_audit_date_id")
        );
        // And the page index is not built while the per-user one is not
        // valid, so a failed build of the first cannot leave it alone.
        assert_eq!(
            built_after("idx_audit_logs_audit_date_id"),
            Some("idx_audit_logs_user_audit_date_id")
        );
        // Whatever an index waits for is listed, and so attempted, before it.
        for index in REFERENCE_INDEXES {
            if let Some(required) = built_after(index.name) {
                assert!(position(required) < position(index.name), "{}", index.name);
            }
        }
    }

    #[test]
    fn one_users_audit_events_are_indexed_newest_first_without_blocking_writes() {
        let index = REFERENCE_INDEXES
            .iter()
            .find(|index| index.name == "idx_audit_logs_user_audit_date_id")
            .expect("the per-user audit index is built after boot");
        assert_eq!(
            index.create_sql(),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_audit_logs_user_audit_date_id ON \
             audit_logs (user_id, audit_date, id) WHERE user_id IS NOT NULL"
        );
        assert_eq!(
            index.drop_invalid_sql(),
            "DROP INDEX CONCURRENTLY IF EXISTS idx_audit_logs_user_audit_date_id"
        );
    }

    #[test]
    fn unfinished_log_merges_are_indexed_after_boot() {
        let index = REFERENCE_INDEXES
            .iter()
            .find(|index| index.name == "idx_log_chunks_merging")
            .expect("the unfinished log merges index is built");
        assert_eq!(
            index.create_sql(),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_log_chunks_merging ON \
             log_chunks (container_id) WHERE merged_from IS NOT NULL"
        );
    }

    #[test]
    fn visitors_are_indexed_by_user_id_for_identity_lookups() {
        let index = REFERENCE_INDEXES
            .iter()
            .find(|index| index.name == "idx_visitor_user_id")
            .expect("the visitor user id index is built");
        assert_eq!(
            index.create_sql(),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_visitor_user_id ON visitor \
             (user_id) WHERE user_id IS NOT NULL"
        );
    }

    #[test]
    fn person_deletion_finds_sessions_and_web_vitals_by_visitor() {
        let sql = |name: &str| {
            REFERENCE_INDEXES
                .iter()
                .find(|index| index.name == name)
                .map(ReferenceIndex::create_sql)
                .unwrap_or_default()
        };
        assert_eq!(
            sql("idx_request_sessions_visitor"),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_request_sessions_visitor ON request_sessions \
             (visitor_id) WHERE visitor_id IS NOT NULL"
        );
        assert_eq!(
            sql("idx_performance_metrics_visitor"),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_performance_metrics_visitor ON performance_metrics \
             (visitor_id) WHERE visitor_id IS NOT NULL"
        );
    }

    #[test]
    fn error_events_are_indexed_by_project_visitor_and_time() {
        let index = REFERENCE_INDEXES
            .iter()
            .find(|index| index.name == "idx_error_events_project_visitor_timestamp")
            .expect("the person index on error events is built");
        assert_eq!(
            index.create_sql(),
            "CREATE INDEX IF NOT EXISTS idx_error_events_project_visitor_timestamp ON error_events \
             (project_id, visitor_id, timestamp DESC) WITH (timescaledb.transaction_per_chunk) \
             WHERE visitor_id IS NOT NULL"
        );
    }

    /// The index builds on an install whose error events are already
    /// compressed, one chunk per transaction, without decompressing them.
    #[tokio::test]
    async fn the_error_events_visitor_index_builds_over_compressed_chunks() -> anyhow::Result<()> {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping compressed hypertable index test: {error}");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        // Foreign keys are not what this test is about: rows referencing no
        // project or group are enough to fill and compress a chunk.
        test_db
            .db
            .execute_unprepared(
                "SET session_replication_role = replica; \
                 INSERT INTO error_events (error_group_id, project_id, visitor_id, fingerprint_hash, \
                                           timestamp, exception_type, source, created_at) \
                 SELECT 1, 1, v, 'fp', now() - interval '30 days' + v * interval '1 minute', \
                        'TypeError', 'custom', now() \
                 FROM generate_series(1, 50) v; \
                 SET session_replication_role = DEFAULT; \
                 SELECT compress_chunk(c) FROM show_chunks('error_events') c;",
            )
            .await?;
        let compressed = test_db
            .query_sql(
                "SELECT 1 FROM timescaledb_information.chunks \
                 WHERE hypertable_name = 'error_events' AND is_compressed",
            )
            .await?;
        assert!(!compressed.is_empty(), "the chunk is compressed");

        let index = REFERENCE_INDEXES
            .iter()
            .find(|index| index.name == "idx_error_events_project_visitor_timestamp")
            .ok_or_else(|| anyhow::anyhow!("index missing"))?;
        test_db.db.execute_unprepared(&index.create_sql()).await?;

        let built = test_db
            .query_sql(
                "SELECT 1 FROM pg_indexes \
                 WHERE tablename = 'error_events' \
                   AND indexname = 'idx_error_events_project_visitor_timestamp'",
            )
            .await?;
        assert_eq!(built.len(), 1, "the index exists on the hypertable");
        let rows = test_db
            .query_sql("SELECT count(*) FROM error_events WHERE project_id = 1 AND visitor_id = 7")
            .await?;
        assert_eq!(rows.len(), 1);
        Ok(())
    }

    #[test]
    fn visitors_are_indexed_by_email_and_customer_ref_for_person_search() {
        let sql = |name: &str| {
            REFERENCE_INDEXES
                .iter()
                .find(|index| index.name == name)
                .map(ReferenceIndex::create_sql)
                .unwrap_or_default()
        };
        assert_eq!(
            sql("idx_visitor_project_email"),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_visitor_project_email ON visitor \
             (project_id, lower(custom_data ->> 'email')) \
             WHERE (custom_data ->> 'email') IS NOT NULL"
        );
        assert_eq!(
            sql("idx_visitor_project_customer_ref"),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_visitor_project_customer_ref ON visitor \
             (project_id, (custom_data ->> 'customer_ref')) \
             WHERE (custom_data ->> 'customer_ref') IS NOT NULL"
        );
    }

    #[test]
    fn reference_indexes_are_partial_unless_every_row_has_the_column_and_names_are_unique() {
        // Columns set on every row: a condition on them would leave nothing out.
        const ALWAYS_SET: &[&str] = &["last_seen", "audit_date"];
        for index in REFERENCE_INDEXES {
            let sql = index.create_sql();
            let condition = match index.predicate {
                Some(predicate) => format!("WHERE {predicate}"),
                None => format!("WHERE {} IS NOT NULL", index.column),
            };
            let partial = sql.contains(&condition);
            // A unique index covers every row: a partial one would let a
            // number repeat among the rows it leaves out.
            assert_eq!(
                partial,
                !ALWAYS_SET.contains(&index.column) && !index.unique,
                "{sql}"
            );
            assert!(sql.contains("IF NOT EXISTS"), "{sql}");
        }
        let mut names: Vec<_> = REFERENCE_INDEXES.iter().map(|i| i.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), REFERENCE_INDEXES.len());
    }

    #[test]
    fn only_deadlocks_and_lock_timeouts_are_transient_index_build_failures() {
        assert!(
            is_transient_index_build_sqlstate("40P01"),
            "deadlock_detected"
        );
        assert!(
            is_transient_index_build_sqlstate("55P03"),
            "lock_not_available"
        );

        for permanent in [
            "57014", // query_canceled: an operator or statement timeout stopped it
            "42703", // undefined_column
            "42P07", // duplicate_table
            "53100", // disk_full
            "23505", // unique_violation
            "",
        ] {
            assert!(
                !is_transient_index_build_sqlstate(permanent),
                "SQLSTATE '{permanent}' will fail again and must not be retried"
            );
        }
    }

    #[test]
    fn errors_without_a_database_code_are_not_transient() {
        assert!(!is_transient_index_build_error(&sqlx::Error::PoolTimedOut));
        assert!(!is_transient_index_build_error(&sqlx::Error::RowNotFound));
    }

    #[test]
    fn index_build_retries_back_off_and_stop_after_the_attempt_budget() {
        assert_eq!(
            index_build_retry_delay(1, true),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            index_build_retry_delay(2, true),
            Some(Duration::from_millis(1000))
        );
        assert_eq!(
            index_build_retry_delay(3, true),
            Some(Duration::from_millis(2000))
        );
        assert_eq!(
            index_build_retry_delay(INDEX_BUILD_ATTEMPTS, true),
            None,
            "the last attempt's failure is reported, not retried"
        );
        assert_eq!(index_build_retry_delay(u32::MAX, true), None);
    }

    #[test]
    fn a_permanent_index_build_failure_is_never_retried() {
        for failed_attempts in 1..=INDEX_BUILD_ATTEMPTS {
            assert_eq!(index_build_retry_delay(failed_attempts, false), None);
        }
    }
}
