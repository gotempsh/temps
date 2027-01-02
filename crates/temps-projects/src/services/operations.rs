// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Read-only feed of long-running operations for the console's operations tray.
//!
//! Every entry is *derived* from a table that already records the operation —
//! there is no operations table and no new write path:
//!
//! | Kind | Source table | Notes |
//! |---|---|---|
//! | `deployment` / `rollback` / `promotion` | `deployments` | A redeploy is indistinguishable from a deployment: no column records it, so it is reported as `deployment`. |
//! | `restore` | `restore_runs` | Scoped through the restored service's `project_services` links, every producer of the source backup, and any distinct clone target. Restores of ownerless (control-plane) backups are visible to instance administrators only. |
//! | `backup` | `backups` (+ `external_service_backups`) | Scoped through every producer service. Control-plane backups have no service link and are visible to instance administrators only. |
//! | `autofix` | `agent_runs` where `trigger_type = 'autofixer'` | |
//!
//! The sources are merged with a single `UNION ALL` statement so the result
//! can be ordered and paginated in the database (`created_at DESC`, then the
//! stable entry id). Rows are restricted to a recency window
//! ([`OPERATIONS_RECENCY_WINDOW_DAYS`]) plus active work and pending reviews,
//! which bounds terminal history regardless of how long the instance has run.
//!
//! The console polls this feed from every open tab, so a request must not
//! cost more as an account's history grows. Each source is therefore split
//! into [`Slice`]s that filter on the *raw* state and time columns, which an
//! index can answer, instead of on the normalised status computed for every
//! row; and each slice is ordered and cut to the requested page before the
//! union. The indexes are built after boot
//! (`maintenance/operations_feed_indexes.rs` in `temps-schema`); without them
//! the result is the same, only slower.
//!
//! Every user-controlled value (window start, project ids, hidden project ids,
//! kind, limit, offset) is a bound parameter. The only text interpolated into
//! the SQL is fixed vocabulary owned by this module (state names, kind names).

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{DatabaseBackend, DatabaseConnection, DbErr, FromQueryResult, Statement, Value};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::error;
use utoipa::ToSchema;

/// Finished operations older than this are left out of the feed. Anything
/// still active or awaiting review is always included, however old, so work
/// cannot silently drop out of view.
pub const OPERATIONS_RECENCY_WINDOW_DAYS: i64 = 7;

/// Default page size for `GET /operations`.
pub const OPERATIONS_DEFAULT_PAGE_SIZE: u64 = 20;

/// Maximum page size for `GET /operations`.
pub const OPERATIONS_MAX_PAGE_SIZE: u64 = 100;

/// What kind of operation an entry describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    /// A deployment (including redeploys, which are not distinguishable).
    Deployment,
    /// A rollback to an earlier deployment.
    Rollback,
    /// A promotion of a deployment into another environment.
    Promotion,
    /// A restore of a storage service from a backup.
    Restore,
    /// A backup run.
    Backup,
    /// An autofix (autofixer agent) run.
    Autofix,
}

impl OperationKind {
    /// The literal stored in the `kind` column of the derived union.
    pub const fn as_str(self) -> &'static str {
        match self {
            OperationKind::Deployment => "deployment",
            OperationKind::Rollback => "rollback",
            OperationKind::Promotion => "promotion",
            OperationKind::Restore => "restore",
            OperationKind::Backup => "backup",
            OperationKind::Autofix => "autofix",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "deployment" => Some(OperationKind::Deployment),
            "rollback" => Some(OperationKind::Rollback),
            "promotion" => Some(OperationKind::Promotion),
            "restore" => Some(OperationKind::Restore),
            "backup" => Some(OperationKind::Backup),
            "autofix" => Some(OperationKind::Autofix),
            _ => None,
        }
    }

    fn source(self) -> OperationSource {
        match self {
            OperationKind::Deployment | OperationKind::Rollback | OperationKind::Promotion => {
                OperationSource::Deployments
            }
            OperationKind::Restore => OperationSource::RestoreRuns,
            OperationKind::Backup => OperationSource::Backups,
            OperationKind::Autofix => OperationSource::AutofixRuns,
        }
    }
}

/// Normalised lifecycle state of an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    /// Accepted but not started yet.
    Queued,
    /// In progress.
    Running,
    /// Paused, waiting for a person to act (e.g. review an autofix analysis).
    Waiting,
    /// Finished successfully.
    Succeeded,
    /// Finished unsuccessfully.
    Failed,
    /// Stopped before finishing.
    Cancelled,
}

impl OperationStatus {
    /// The literal stored in the `status` column of the derived union.
    pub const fn as_str(self) -> &'static str {
        match self {
            OperationStatus::Queued => "queued",
            OperationStatus::Running => "running",
            OperationStatus::Waiting => "waiting",
            OperationStatus::Succeeded => "succeeded",
            OperationStatus::Failed => "failed",
            OperationStatus::Cancelled => "cancelled",
        }
    }

    /// Whether the operation is still in flight (counts toward `running_count`).
    pub const fn is_active(self) -> bool {
        matches!(self, OperationStatus::Queued | OperationStatus::Running)
    }

    /// Whether the operation has reached a terminal outcome. Waiting for review
    /// is neither active computation nor finished work.
    pub const fn is_finished(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }

    /// Whether the operation is paused until a person acts on it.
    const fn is_waiting(self) -> bool {
        matches!(self, Self::Waiting)
    }

    fn parse(value: &str) -> Option<Self> {
        ALL_STATUSES
            .iter()
            .copied()
            .find(|status| status.as_str() == value)
    }
}

const ALL_STATUSES: [OperationStatus; 6] = [
    OperationStatus::Queued,
    OperationStatus::Running,
    OperationStatus::Waiting,
    OperationStatus::Succeeded,
    OperationStatus::Failed,
    OperationStatus::Cancelled,
];

/// Which slice of the feed to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatusFilter {
    /// Queued and running operations.
    Running,
    /// Operations paused for human review.
    Waiting,
    /// Succeeded, failed and cancelled operations.
    Finished,
    /// Everything in the window.
    #[default]
    All,
}

/// A disjoint part of a source. Together the three hold every row of the
/// feed: unfinished work of any age, and finished work inside the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slice {
    Active,
    Waiting,
    Finished,
}

impl OperationStatusFilter {
    const fn slices(self) -> &'static [Slice] {
        match self {
            OperationStatusFilter::Running => &[Slice::Active],
            OperationStatusFilter::Waiting => &[Slice::Waiting],
            OperationStatusFilter::Finished => &[Slice::Finished],
            OperationStatusFilter::All => &[Slice::Active, Slice::Waiting, Slice::Finished],
        }
    }
}

/// One state table: every raw state a source table is known to write, and the
/// normalised status it maps to. Anything not listed maps to the source's
/// fallback, which is always terminal so an unknown state can never inflate
/// `running_count` or escape the recency window.
struct StateMap {
    entries: &'static [(&'static str, OperationStatus)],
    fallback: OperationStatus,
}

/// `deployments.state` is free text. Active states mirror the sets the job
/// processor uses for duplicate detection; `paused` is an operator-paused
/// *healthy* generation and `superseded` a replaced one, so both are successes.
const DEPLOYMENT_STATES: StateMap = StateMap {
    entries: &[
        ("pending", OperationStatus::Queued),
        ("creating", OperationStatus::Running),
        ("running", OperationStatus::Running),
        ("in_progress", OperationStatus::Running),
        ("built", OperationStatus::Running),
        ("ready", OperationStatus::Running),
        ("deploying", OperationStatus::Running),
        ("deployed", OperationStatus::Succeeded),
        ("completed", OperationStatus::Succeeded),
        ("success", OperationStatus::Succeeded),
        ("superseded", OperationStatus::Succeeded),
        ("paused", OperationStatus::Succeeded),
        ("failed", OperationStatus::Failed),
        ("cancelled", OperationStatus::Cancelled),
        ("stopped", OperationStatus::Cancelled),
    ],
    fallback: OperationStatus::Failed,
};

/// `restore_runs.status`. `interrupted` is written by startup reconciliation
/// when the worker died with the previous process — the restore did not finish.
const RESTORE_STATES: StateMap = StateMap {
    entries: &[
        ("pending", OperationStatus::Queued),
        ("running", OperationStatus::Running),
        ("completed", OperationStatus::Succeeded),
        ("failed", OperationStatus::Failed),
        ("interrupted", OperationStatus::Failed),
        ("cancelled", OperationStatus::Cancelled),
    ],
    fallback: OperationStatus::Failed,
};

/// `backups.state`.
const BACKUP_STATES: StateMap = StateMap {
    entries: &[
        ("pending", OperationStatus::Queued),
        ("running", OperationStatus::Running),
        ("completed", OperationStatus::Succeeded),
        ("failed", OperationStatus::Failed),
        ("cancelled", OperationStatus::Cancelled),
    ],
    fallback: OperationStatus::Failed,
};

/// `agent_runs.status` for autofixer runs. `analyzed` and `fix_ready` park the
/// run until someone reviews the analysis or the fix, hence `waiting`.
/// `no_fix` means the run ended without producing a fix: reported as `failed`
/// with a "no fix found" reason, because from the operator's point of view
/// the problem was not fixed.
const AUTOFIX_STATES: StateMap = StateMap {
    entries: &[
        ("pending", OperationStatus::Queued),
        ("cloning", OperationStatus::Running),
        ("analyzing", OperationStatus::Running),
        ("fixing", OperationStatus::Running),
        ("pushing", OperationStatus::Running),
        ("creating_pr", OperationStatus::Running),
        ("deploying", OperationStatus::Running),
        ("analyzed", OperationStatus::Waiting),
        ("fix_ready", OperationStatus::Waiting),
        ("completed", OperationStatus::Succeeded),
        ("no_fix", OperationStatus::Failed),
        ("failed", OperationStatus::Failed),
        ("cancelled", OperationStatus::Cancelled),
    ],
    fallback: OperationStatus::Failed,
};

impl StateMap {
    fn map(&self, raw: &str) -> OperationStatus {
        self.entries
            .iter()
            .find(|(state, _)| *state == raw)
            .map(|(_, status)| *status)
            .unwrap_or(self.fallback)
    }

    fn is_known(&self, raw: &str) -> bool {
        self.entries.iter().any(|(state, _)| *state == raw)
    }

    /// `CASE <column> WHEN 'pending' THEN 'queued' ... ELSE '<fallback>' END`.
    /// Only module-owned constants are interpolated.
    fn case_sql(&self, column: &str) -> String {
        let mut sql = format!("CASE {column}");
        for (state, status) in self.entries {
            sql.push_str(&format!(" WHEN '{state}' THEN '{}'", status.as_str()));
        }
        sql.push_str(&format!(" ELSE '{}' END", self.fallback.as_str()));
        sql
    }

    /// The raw states whose normalised status satisfies `predicate`, as a
    /// list of SQL literals. Empty when the source has no such state.
    fn states_sql(&self, predicate: fn(OperationStatus) -> bool) -> String {
        self.entries
            .iter()
            .filter(|(_, status)| predicate(*status))
            .map(|(state, _)| format!("'{state}'"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Map a raw `deployments.state` to its normalised status.
pub fn map_deployment_state(state: &str) -> OperationStatus {
    DEPLOYMENT_STATES.map(state)
}

/// Map a raw `restore_runs.status` to its normalised status.
pub fn map_restore_status(status: &str) -> OperationStatus {
    RESTORE_STATES.map(status)
}

/// Map a raw `backups.state` to its normalised status.
pub fn map_backup_state(state: &str) -> OperationStatus {
    BACKUP_STATES.map(state)
}

/// Map a raw autofixer `agent_runs.status` to its normalised status.
pub fn map_autofix_status(status: &str) -> OperationStatus {
    AUTOFIX_STATES.map(status)
}

/// Classify a deployment row. A rollback is recorded either in the typed
/// metadata (`isRollback`) or in the workflow context (`trigger = rollback`);
/// a promotion always sets `promoted_from_deployment_id`. Everything else —
/// including redeploys, which leave no distinguishing trace — is a deployment.
pub fn classify_deployment(
    metadata_is_rollback: bool,
    context_trigger: Option<&str>,
    promoted_from_deployment_id: Option<i32>,
) -> OperationKind {
    if metadata_is_rollback || context_trigger == Some("rollback") {
        OperationKind::Rollback
    } else if promoted_from_deployment_id.is_some() {
        OperationKind::Promotion
    } else {
        OperationKind::Deployment
    }
}

/// SQL mirror of [`classify_deployment`] over a `deployments` row aliased `d`.
const DEPLOYMENT_KIND_SQL: &str = "CASE \
     WHEN COALESCE(d.metadata->>'isRollback', 'false') = 'true' \
       OR d.context_vars->>'trigger' = 'rollback' THEN 'rollback' \
     WHEN d.promoted_from_deployment_id IS NOT NULL THEN 'promotion' \
     ELSE 'deployment' END";

/// Errors raised while listing operations.
#[derive(Error, Debug)]
pub enum OperationsError {
    #[error("Failed to {operation} for the operations feed: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },

    #[error("Invalid operations query: {message}")]
    Validation { message: String },
}

impl From<DbErr> for OperationsError {
    fn from(source: DbErr) -> Self {
        OperationsError::Database {
            operation: "query operations",
            source,
        }
    }
}

/// Which rows the caller may see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationsScope {
    /// Instance administrators: every row, including rows with no project
    /// (control-plane backups, restores of unlinked services).
    Instance,
    /// Regular principals: every project except the hidden ones. Rows that
    /// belong to no project are excluded. A service-scoped row (restore,
    /// backup) is excluded if *any* project the service is linked to is
    /// hidden — fail closed.
    Projects { hidden_project_ids: Vec<i32> },
    /// A principal confined to one project (deployment tokens). A
    /// service-scoped row is included only when that project is the
    /// service's sole link.
    SingleProject { project_id: i32 },
}

/// Which sources the caller holds the read permission for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationSourceAccess {
    /// `deployments:read` — deployments, rollbacks, promotions.
    pub deployments: bool,
    /// `backups:read` — backups and restores.
    pub backups: bool,
    /// `projects:read` — autofix runs.
    pub autofix: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OperationSource {
    Deployments,
    RestoreRuns,
    Backups,
    AutofixRuns,
}

/// A normalised `GET /operations` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationsQuery {
    pub page: u64,
    pub page_size: u64,
    pub status: OperationStatusFilter,
    pub kind: Option<OperationKind>,
    pub project_id: Option<i32>,
}

impl OperationsQuery {
    /// Apply defaults and bounds: page defaults to 1 and is clamped to
    /// `1..=temps_core::config::MAX_PAGE`, page size
    /// defaults to [`OPERATIONS_DEFAULT_PAGE_SIZE`] and is clamped to
    /// `1..=OPERATIONS_MAX_PAGE_SIZE`.
    pub fn normalize(
        page: Option<u64>,
        page_size: Option<u64>,
        status: Option<OperationStatusFilter>,
        kind: Option<OperationKind>,
        project_id: Option<i32>,
    ) -> Self {
        Self {
            page: temps_core::pagination::clamp_page(page),
            page_size: page_size
                .unwrap_or(OPERATIONS_DEFAULT_PAGE_SIZE)
                .clamp(1, OPERATIONS_MAX_PAGE_SIZE),
            status: status.unwrap_or_default(),
            kind,
            project_id,
        }
    }

    fn offset(&self) -> Result<i64, OperationsError> {
        self.page
            .checked_sub(1)
            .and_then(|pages| pages.checked_mul(self.page_size))
            .and_then(|offset| i64::try_from(offset).ok())
            .ok_or_else(|| OperationsError::Validation {
                message: format!(
                    "page {} with page_size {} is out of range",
                    self.page, self.page_size
                ),
            })
    }
}

/// One operation in the feed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OperationEntry {
    /// Stable unique id, `<source>:<row id>` (e.g. `deployment:123`).
    pub id: String,
    pub kind: OperationKind,
    pub status: OperationStatus,
    /// Human-readable label, e.g. "Rollback to deployment #41".
    pub title: String,
    /// Owning project. For restores and backups this is set only when the
    /// service is linked to exactly one project.
    pub project_id: Option<i32>,
    pub project_slug: Option<String>,
    pub environment_id: Option<i32>,
    pub environment_name: Option<String>,
    pub deployment_id: Option<i32>,
    /// Storage service the operation acts on (the restore's source service,
    /// or the backed-up service).
    pub service_id: Option<i32>,
    pub service_name: Option<String>,
    pub backup_id: Option<i32>,
    pub restore_run_id: Option<i32>,
    pub agent_run_id: Option<i32>,
    /// Source-specific phase, when the source records one (restores, autofix).
    pub phase: Option<String>,
    /// Why the operation failed or was cancelled, when known.
    pub failure_reason: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: DateTime<Utc>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub started_at: Option<DateTime<Utc>>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub finished_at: Option<DateTime<Utc>>,
    /// User who started it, when the source records one. Deployments do not.
    pub triggered_by_user_id: Option<i32>,
    /// Console path of the resource's detail page.
    pub link: String,
}

/// A page of operations plus the counts the tray needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationsPage {
    pub operations: Vec<OperationEntry>,
    pub total: u64,
    pub running_count: u64,
}

/// The statements that answer one request.
#[derive(Debug, Clone)]
pub(crate) struct BuiltOperationsQuery {
    pub count_sql: String,
    pub count_values: Vec<Value>,
    /// `None` when no source the caller can read has a state in the requested
    /// slice (only autofix runs wait for review), so the page is empty.
    pub page: Option<(String, Vec<Value>)>,
}

/// Collects bound values and hands out `$n` placeholders.
struct Params {
    values: Vec<Value>,
}

impl Params {
    fn push(&mut self, value: impl Into<Value>) -> String {
        self.values.push(value.into());
        format!("${}", self.values.len())
    }
}

/// One source of the feed, split so that it can be counted without computing
/// the columns or joins only a listed row needs.
struct SourceSql {
    states: &'static StateMap,
    state_column: &'static str,
    time_column: &'static str,
    /// The select list. Every source emits the same columns, in the same
    /// order, with compatible types.
    columns: String,
    /// What the columns are read from.
    from: String,
    /// The tables that decide which rows are in the feed. Leaves out joins
    /// that match at most one row and only add columns.
    count_from: String,
    /// Visibility and filters, without the slice.
    conditions: Vec<String>,
}

impl SourceSql {
    /// The `WHERE` clause selecting `slice`, or `None` when the source has no
    /// state in it. Every state column is `NOT NULL`, and an unlisted state
    /// is finished ([`StateMap::fallback`]), so `NOT IN` keeps it.
    fn where_slice(&self, slice: Slice, window: &str) -> Option<String> {
        let (state, time) = (self.state_column, self.time_column);
        let states_in = |predicate| {
            let states = self.states.states_sql(predicate);
            (!states.is_empty()).then(|| format!("{state} IN ({states})"))
        };
        let slice = match slice {
            Slice::Active => states_in(OperationStatus::is_active)?,
            Slice::Waiting => states_in(OperationStatus::is_waiting)?,
            Slice::Finished => format!(
                "{time} >= {window} AND {state} NOT IN ({})",
                self.states.states_sql(|status| !status.is_finished())
            ),
        };
        let conditions: Vec<&str> = std::iter::once(slice.as_str())
            .chain(self.conditions.iter().map(String::as_str))
            .collect();
        Some(format!("WHERE {}", conditions.join(" AND ")))
    }

    fn count_sql(&self, slice: Slice, window: &str) -> Option<String> {
        let filter = self.where_slice(slice, window)?;
        Some(format!(
            "(SELECT COUNT(*) FROM {} {filter})",
            self.count_from
        ))
    }

    /// The newest `limit` rows of `slice`, in feed order.
    fn page_sql(&self, slice: Slice, window: &str, limit: &str) -> Option<String> {
        let filter = self.where_slice(slice, window)?;
        Some(format!(
            "(SELECT {} FROM {} {filter} ORDER BY created_at DESC, op_id DESC LIMIT {limit})",
            self.columns, self.from
        ))
    }
}

/// How many operations `sources` hold in `slice`, as one SQL expression.
fn count_slice_sql(sources: &[SourceSql], slice: Slice, window: &str) -> String {
    let counts: Vec<String> = sources
        .iter()
        .filter_map(|source| source.count_sql(slice, window))
        .collect();
    if counts.is_empty() {
        "0::bigint".to_string()
    } else {
        counts.join(" + ")
    }
}

/// Build the count and page statements.
pub(crate) fn build_operations_query(
    query: &OperationsQuery,
    scope: &OperationsScope,
    access: OperationSourceAccess,
    window_start: DateTime<Utc>,
) -> Result<Option<BuiltOperationsQuery>, OperationsError> {
    let offset = query.offset()?;
    let included = included_sources(query.kind, access);
    if included.is_empty() {
        return Ok(None);
    }

    let mut params = Params { values: Vec::new() };
    // Unused, and harmless, when the request lists no finished work.
    let window = params.push(window_start);

    let hidden_list = match scope {
        OperationsScope::Projects { hidden_project_ids } if !hidden_project_ids.is_empty() => Some(
            hidden_project_ids
                .iter()
                .map(|id| params.push(*id))
                .collect::<Vec<_>>()
                .join(", "),
        ),
        _ => None,
    };
    let scope_project = match scope {
        OperationsScope::SingleProject { project_id } => Some(params.push(*project_id)),
        _ => None,
    };
    let filter_project = query.project_id.map(|id| params.push(id));
    // Only `deployments` holds more than one kind; for every other source
    // `included_sources` has already applied the filter.
    let deployment_kind = query
        .kind
        .filter(|kind| kind.source() == OperationSource::Deployments)
        .map(|kind| params.push(kind.as_str()));

    let filters = ProjectFilters {
        scope,
        hidden_list: hidden_list.as_deref(),
        scope_project: scope_project.as_deref(),
        filter_project: filter_project.as_deref(),
    };

    let sources: Vec<SourceSql> = included
        .iter()
        .map(|source| match source {
            OperationSource::Deployments => {
                deployments_source(&filters, deployment_kind.as_deref())
            }
            OperationSource::RestoreRuns => restore_source(&filters),
            OperationSource::Backups => backups_source(&filters),
            OperationSource::AutofixRuns => autofix_source(&filters),
        })
        .collect();

    // `running_count` is reported whatever the status filter is. The badge
    // asks for exactly that slice, so there it is counted once; without
    // `MATERIALIZED` the planner would inline it and count again.
    let total = query
        .status
        .slices()
        .iter()
        .map(|slice| match slice {
            Slice::Active => "active.n".to_string(),
            Slice::Waiting | Slice::Finished => count_slice_sql(&sources, *slice, &window),
        })
        .collect::<Vec<_>>()
        .join(" + ");
    let count_sql = format!(
        "WITH active AS MATERIALIZED (SELECT {} AS n) \
         SELECT {total} AS total, active.n AS running_count FROM active",
        count_slice_sql(&sources, Slice::Active, &window)
    );
    let count_values = params.values.clone();

    // A row on the requested page is among the newest `offset + page_size` of
    // its own slice, so no slice has to hand over more than that.
    let page_size = i64::try_from(query.page_size).unwrap_or(OPERATIONS_MAX_PAGE_SIZE as i64);
    let slice_limit = params.push(offset.saturating_add(page_size));
    let limit = params.push(page_size);
    let offset = params.push(offset);
    let slices: Vec<String> = sources
        .iter()
        .flat_map(|source| {
            query
                .status
                .slices()
                .iter()
                .filter_map(|slice| source.page_sql(*slice, &window, &slice_limit))
        })
        .collect();
    let page = (!slices.is_empty()).then(|| {
        (
            format!(
                "SELECT * FROM ({}) ops ORDER BY created_at DESC, op_id DESC \
                 LIMIT {limit} OFFSET {offset}",
                slices.join(" UNION ALL ")
            ),
            params.values,
        )
    });

    Ok(Some(BuiltOperationsQuery {
        count_sql,
        count_values,
        page,
    }))
}

fn included_sources(
    kind: Option<OperationKind>,
    access: OperationSourceAccess,
) -> Vec<OperationSource> {
    [
        (OperationSource::Deployments, access.deployments),
        (OperationSource::RestoreRuns, access.backups),
        (OperationSource::Backups, access.backups),
        (OperationSource::AutofixRuns, access.autofix),
    ]
    .into_iter()
    .filter(|(source, allowed)| *allowed && kind.is_none_or(|kind| kind.source() == *source))
    .map(|(source, _)| source)
    .collect()
}

/// Placeholders for the project restrictions, shared by every branch.
struct ProjectFilters<'a> {
    scope: &'a OperationsScope,
    hidden_list: Option<&'a str>,
    scope_project: Option<&'a str>,
    filter_project: Option<&'a str>,
}

impl ProjectFilters<'_> {
    /// Conditions for a row that carries its project id directly.
    fn direct(&self, column: &str) -> Vec<String> {
        let mut conditions = Vec::new();
        if let Some(hidden) = self.hidden_list {
            conditions.push(format!("{column} NOT IN ({hidden})"));
        }
        if let Some(project) = self.scope_project {
            conditions.push(format!("{column} = {project}"));
        }
        if let Some(project) = self.filter_project {
            conditions.push(format!("{column} = {project}"));
        }
        conditions
    }

    /// Conditions for a row scoped through a storage service's project links:
    /// the caller's visibility scope plus the optional `project_id` filter.
    fn via_service(&self, service_column: &str) -> Vec<String> {
        let mut conditions = self.service_visible(service_column);
        if let Some(project) = self.filter_project {
            conditions.push(linked_service_sql(
                service_column,
                &format!(" AND ps.project_id = {project}"),
            ));
        }
        conditions
    }

    /// Conditions under which the caller's scope may see a storage service.
    /// Empty for instance administrators (every service, linked or not).
    fn service_visible(&self, service_column: &str) -> Vec<String> {
        let linked = |extra: &str| linked_service_sql(service_column, extra);
        let mut conditions = Vec::new();
        match self.scope {
            OperationsScope::Instance => {}
            OperationsScope::Projects { .. } => {
                conditions.push(linked(""));
                if let Some(hidden) = self.hidden_list {
                    conditions.push(format!(
                        "NOT EXISTS (SELECT 1 FROM project_services ps \
                         WHERE ps.service_id = {service_column} AND ps.project_id IN ({hidden}))"
                    ));
                }
            }
            OperationsScope::SingleProject { .. } => {
                if let Some(project) = self.scope_project {
                    conditions.push(linked(&format!(" AND ps.project_id = {project}")));
                    conditions.push(format!(
                        "NOT EXISTS (SELECT 1 FROM project_services ps \
                         WHERE ps.service_id = {service_column} AND ps.project_id <> {project})"
                    ));
                }
            }
        }
        conditions
    }

    /// Conditions requiring that the caller may see *every* service that
    /// produced the backup in `backup_column`, mirroring the authorization of
    /// `GET /restore-runs/{id}`. A backup with no producer service (a
    /// control-plane backup, or a raw-location restore whose backup id has no
    /// producer link) is administrator-only, so for any non-instance scope it
    /// must have at least one producer, and none of its producers may fall
    /// outside the scope. Empty for instance administrators.
    fn all_producers_visible(&self, backup_column: &str) -> Vec<String> {
        if matches!(self.scope, OperationsScope::Instance) {
            return Vec::new();
        }
        let mut conditions = vec![format!(
            "EXISTS (SELECT 1 FROM external_service_backups pb WHERE pb.backup_id = {backup_column})"
        )];
        let producer_visible = self.service_visible("pb.service_id");
        if !producer_visible.is_empty() {
            conditions.push(format!(
                "NOT EXISTS (SELECT 1 FROM external_service_backups pb \
                 WHERE pb.backup_id = {backup_column} AND NOT ({}))",
                producer_visible.join(" AND ")
            ));
        }
        conditions
    }

    /// Conditions requiring that the caller may see a restore's clone target
    /// (`target_service_id`) when it is a different service from the one the
    /// row is scoped by. Empty for instance administrators.
    fn optional_target_visible(&self, target_column: &str, source_column: &str) -> Vec<String> {
        let target_visible = self.service_visible(target_column);
        if target_visible.is_empty() {
            return Vec::new();
        }
        vec![format!(
            "({target_column} IS NULL OR {target_column} = {source_column} OR ({}))",
            target_visible.join(" AND ")
        )]
    }
}

/// `EXISTS` a live project link for the service in `service_column`, with an
/// optional extra predicate on `ps`.
fn linked_service_sql(service_column: &str, extra: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM project_services ps \
         JOIN projects lp ON lp.id = ps.project_id AND lp.is_deleted = false \
         WHERE ps.service_id = {service_column}{extra})"
    )
}

/// `int` from a JSON text value only when it is all digits, so a malformed
/// value can never fail the whole query on a cast.
fn json_int(expr: &str) -> String {
    format!("CASE WHEN ({expr}) ~ '^[0-9]{{1,9}}$' THEN ({expr})::int END")
}

fn deployments_source(filters: &ProjectFilters<'_>, kind: Option<&str>) -> SourceSql {
    let status = DEPLOYMENT_STATES.case_sql("d.state");
    let related = format!(
        "COALESCE({}, {})",
        json_int("d.metadata->>'rolledBackFromId'"),
        json_int("d.context_vars->>'source_deployment_id'")
    );
    let failure =
        format!("CASE WHEN ({status}) IN ('failed', 'cancelled') THEN d.cancelled_reason END");
    let mut conditions = filters.direct("d.project_id");
    if let Some(kind) = kind {
        conditions.push(format!("({DEPLOYMENT_KIND_SQL}) = {kind}"));
    }
    SourceSql {
        states: &DEPLOYMENT_STATES,
        state_column: "d.state",
        time_column: "d.created_at",
        columns: format!(
            "'deployment:' || d.id::text AS op_id, {DEPLOYMENT_KIND_SQL} AS kind, \
         {status} AS status, d.state AS raw_state, d.project_id AS project_id, \
         p.slug AS project_slug, d.environment_id AS environment_id, \
         e.name AS environment_name, d.id AS deployment_id, NULL::int AS service_id, \
         NULL::text AS service_name, NULL::int AS backup_id, NULL::text AS backup_uuid, \
         NULL::int AS s3_source_id, NULL::int AS restore_run_id, NULL::int AS agent_run_id, \
         NULL::text AS phase, NULL::text AS mode, NULL::text AS target_service_name, \
         {failure} AS failure_reason, d.created_at AS created_at, d.started_at AS started_at, \
         d.finished_at AS finished_at, NULL::int AS triggered_by_user_id, \
         CASE WHEN d.promoted_from_deployment_id IS NOT NULL \
           THEN d.promoted_from_deployment_id ELSE {related} END AS related_deployment_id, \
         d.branch_ref AS branch_ref, d.commit_sha AS commit_sha"
        ),
        from: "deployments d \
         JOIN projects p ON p.id = d.project_id AND p.is_deleted = false \
         LEFT JOIN environments e ON e.id = d.environment_id"
            .to_string(),
        count_from: "deployments d \
             JOIN projects p ON p.id = d.project_id AND p.is_deleted = false"
            .to_string(),
        conditions,
    }
}

/// Project id/slug for a service-scoped row: only when the service is linked
/// to exactly one live project.
fn sole_project_join(service_column: &str) -> String {
    format!(
        "LEFT JOIN LATERAL (SELECT MIN(ps.project_id) AS project_id, COUNT(*) AS links \
         FROM project_services ps JOIN projects lp ON lp.id = ps.project_id AND lp.is_deleted = false \
         WHERE ps.service_id = {service_column}) sp ON true \
         LEFT JOIN projects p ON p.id = sp.project_id AND sp.links = 1"
    )
}

fn restore_source(filters: &ProjectFilters<'_>) -> SourceSql {
    let status = RESTORE_STATES.case_sql("r.status");
    SourceSql {
        states: &RESTORE_STATES,
        state_column: "r.status",
        time_column: "r.created_at",
        columns: format!(
            "'restore:' || r.id::text AS op_id, 'restore' AS kind, {status} AS status, \
         r.status AS raw_state, p.id AS project_id, p.slug AS project_slug, \
         NULL::int AS environment_id, NULL::text AS environment_name, NULL::int AS deployment_id, \
         r.source_service_id AS service_id, es.name AS service_name, \
         r.source_backup_id AS backup_id, NULL::text AS backup_uuid, NULL::int AS s3_source_id, \
         r.id AS restore_run_id, NULL::int AS agent_run_id, r.phase AS phase, r.mode AS mode, \
         r.target_service_name AS target_service_name, \
         CASE WHEN ({status}) IN ('failed', 'cancelled') THEN r.error_message END AS failure_reason, \
         r.created_at AS created_at, r.started_at AS started_at, r.finished_at AS finished_at, \
         NULLIF(r.created_by, 0) AS triggered_by_user_id, NULL::int AS related_deployment_id, \
         NULL::text AS branch_ref, NULL::text AS commit_sha"
        ),
        from: format!(
            "restore_runs r \
         LEFT JOIN external_services es ON es.id = r.source_service_id {}",
            sole_project_join("r.source_service_id")
        ),
        count_from: "restore_runs r".to_string(),
        conditions: restore_visibility(filters),
    }
}

/// Visibility of a restore row. `r.source_service_id` is the service being
/// restored (for `in_place` it is also the target), so scoping by it alone
/// would let a caller who can see that service read the history of a backup
/// produced by a hidden service. Mirror `GET /restore-runs/{id}`: the caller
/// must also see every producer of the source backup (ownerless backups are
/// administrator-only) and a distinct clone target.
fn restore_visibility(filters: &ProjectFilters<'_>) -> Vec<String> {
    let mut conditions = filters.via_service("r.source_service_id");
    conditions
        .extend(filters.optional_target_visible("r.target_service_id", "r.source_service_id"));
    conditions.extend(filters.all_producers_visible("r.source_backup_id"));
    conditions
}

fn backups_source(filters: &ProjectFilters<'_>) -> SourceSql {
    let status = BACKUP_STATES.case_sql("b.state");
    // The row shows, and is scoped by, the backup's first producer.
    let producer = "LEFT JOIN LATERAL (SELECT x.service_id, x.service_name_snapshot \
         FROM external_service_backups x WHERE x.backup_id = b.id ORDER BY x.id LIMIT 1) esb ON true";
    let conditions = backup_visibility(filters);
    // An unrestricted count never looks at the producer.
    let count_from = if conditions.is_empty() {
        "backups b".to_string()
    } else {
        format!("backups b {producer}")
    };
    SourceSql {
        states: &BACKUP_STATES,
        state_column: "b.state",
        time_column: "b.started_at",
        columns: format!(
            "'backup:' || b.id::text AS op_id, 'backup' AS kind, {status} AS status, \
         b.state AS raw_state, p.id AS project_id, p.slug AS project_slug, \
         NULL::int AS environment_id, NULL::text AS environment_name, NULL::int AS deployment_id, \
         esb.service_id AS service_id, COALESCE(es.name, esb.service_name_snapshot) AS service_name, \
         b.id AS backup_id, b.backup_id AS backup_uuid, b.s3_source_id AS s3_source_id, \
         NULL::int AS restore_run_id, NULL::int AS agent_run_id, NULL::text AS phase, \
         NULL::text AS mode, NULL::text AS target_service_name, \
         CASE WHEN ({status}) IN ('failed', 'cancelled') THEN b.error_message END AS failure_reason, \
         b.started_at AS created_at, b.started_at AS started_at, b.finished_at AS finished_at, \
         NULLIF(b.created_by, 0) AS triggered_by_user_id, NULL::int AS related_deployment_id, \
         NULL::text AS branch_ref, NULL::text AS commit_sha"
        ),
        from: format!(
            "backups b {producer} \
         LEFT JOIN external_services es ON es.id = esb.service_id {}",
            sole_project_join("esb.service_id")
        ),
        count_from,
        conditions,
    }
}

/// Visibility of a backup row. The row displays its first producer only, but
/// a backup of several services must stay hidden unless the caller can see
/// every one of them.
fn backup_visibility(filters: &ProjectFilters<'_>) -> Vec<String> {
    let mut conditions = filters.via_service("esb.service_id");
    conditions.extend(filters.all_producers_visible("b.id"));
    conditions
}

fn autofix_source(filters: &ProjectFilters<'_>) -> SourceSql {
    let status = AUTOFIX_STATES.case_sql("ar.status");
    let mut conditions = vec!["ar.trigger_type = 'autofixer'".to_string()];
    conditions.extend(filters.direct("ar.project_id"));
    SourceSql {
        states: &AUTOFIX_STATES,
        state_column: "ar.status",
        time_column: "ar.created_at",
        columns: format!(
            "'autofix:' || ar.id::text AS op_id, 'autofix' AS kind, {status} AS status, \
         ar.status AS raw_state, ar.project_id AS project_id, p.slug AS project_slug, \
         NULL::int AS environment_id, NULL::text AS environment_name, \
         ar.preview_deployment_id AS deployment_id, NULL::int AS service_id, \
         NULL::text AS service_name, NULL::int AS backup_id, NULL::text AS backup_uuid, \
         NULL::int AS s3_source_id, NULL::int AS restore_run_id, ar.id AS agent_run_id, \
         ar.phase AS phase, NULL::text AS mode, NULL::text AS target_service_name, \
         CASE WHEN ({status}) IN ('failed', 'cancelled') THEN ar.error_message END AS failure_reason, \
         ar.created_at AS created_at, ar.started_at AS started_at, ar.completed_at AS finished_at, \
         ar.triggered_by_user_id AS triggered_by_user_id, NULL::int AS related_deployment_id, \
         NULL::text AS branch_ref, NULL::text AS commit_sha"
        ),
        from: "agent_runs ar \
         JOIN projects p ON p.id = ar.project_id AND p.is_deleted = false"
            .to_string(),
        count_from: "agent_runs ar \
             JOIN projects p ON p.id = ar.project_id AND p.is_deleted = false"
            .to_string(),
        conditions,
    }
}

/// Raw row of the derived union.
#[derive(Debug, Clone, FromQueryResult)]
pub(crate) struct OperationRow {
    pub op_id: String,
    pub kind: String,
    pub status: String,
    pub raw_state: String,
    pub project_id: Option<i32>,
    pub project_slug: Option<String>,
    pub environment_id: Option<i32>,
    pub environment_name: Option<String>,
    pub deployment_id: Option<i32>,
    pub service_id: Option<i32>,
    pub service_name: Option<String>,
    pub backup_id: Option<i32>,
    pub backup_uuid: Option<String>,
    pub s3_source_id: Option<i32>,
    pub restore_run_id: Option<i32>,
    pub agent_run_id: Option<i32>,
    pub phase: Option<String>,
    pub mode: Option<String>,
    pub target_service_name: Option<String>,
    pub failure_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub triggered_by_user_id: Option<i32>,
    pub related_deployment_id: Option<i32>,
    pub branch_ref: Option<String>,
    pub commit_sha: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct CountRow {
    total: i64,
    running_count: i64,
}

impl OperationRow {
    /// Convert a union row into an API entry. Returns a validation error for a
    /// row whose kind/status literal this module never emits — that can only
    /// mean the SQL and the enums drifted apart.
    pub(crate) fn into_entry(self) -> Result<OperationEntry, OperationsError> {
        let kind = OperationKind::parse(&self.kind).ok_or_else(|| OperationsError::Validation {
            message: format!("operation {} has unknown kind '{}'", self.op_id, self.kind),
        })?;
        let status =
            OperationStatus::parse(&self.status).ok_or_else(|| OperationsError::Validation {
                message: format!(
                    "operation {} has unknown status '{}'",
                    self.op_id, self.status
                ),
            })?;
        let title = operation_title(kind, &self);
        let link = operation_link(kind, &self);
        let failure_reason = failure_reason(kind, status, &self);
        Ok(OperationEntry {
            id: self.op_id,
            kind,
            status,
            title,
            project_id: self.project_id,
            project_slug: self.project_slug,
            environment_id: self.environment_id,
            environment_name: self.environment_name,
            deployment_id: self.deployment_id,
            service_id: self.service_id,
            service_name: self.service_name,
            backup_id: self.backup_id,
            restore_run_id: self.restore_run_id,
            agent_run_id: self.agent_run_id,
            phase: self.phase,
            failure_reason,
            created_at: self.created_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            triggered_by_user_id: self.triggered_by_user_id,
            link,
        })
    }
}

fn state_map_for(kind: OperationKind) -> &'static StateMap {
    match kind.source() {
        OperationSource::Deployments => &DEPLOYMENT_STATES,
        OperationSource::RestoreRuns => &RESTORE_STATES,
        OperationSource::Backups => &BACKUP_STATES,
        OperationSource::AutofixRuns => &AUTOFIX_STATES,
    }
}

fn failure_reason(
    kind: OperationKind,
    status: OperationStatus,
    row: &OperationRow,
) -> Option<String> {
    if let Some(reason) = row
        .failure_reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
    {
        return Some(reason.to_string());
    }
    if !matches!(status, OperationStatus::Failed | OperationStatus::Cancelled) {
        return None;
    }
    if kind == OperationKind::Autofix && row.raw_state == "no_fix" {
        return Some("No fix found".to_string());
    }
    if kind == OperationKind::Restore && row.raw_state == "interrupted" {
        return Some("Interrupted by a server restart".to_string());
    }
    if !state_map_for(kind).is_known(&row.raw_state) {
        return Some(format!("Unrecognized state '{}'", row.raw_state));
    }
    None
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn operation_title(kind: OperationKind, row: &OperationRow) -> String {
    let service = row.service_name.as_deref().unwrap_or("service");
    match kind {
        OperationKind::Rollback => match row.related_deployment_id {
            Some(id) => format!("Rollback to deployment #{id}"),
            None => "Rollback".to_string(),
        },
        OperationKind::Promotion => match row.related_deployment_id {
            Some(id) => format!("Promote deployment #{id}"),
            None => "Promotion".to_string(),
        },
        OperationKind::Deployment => {
            let sha = row.commit_sha.as_deref().map(short_sha);
            match (row.branch_ref.as_deref(), sha) {
                (Some(branch), Some(sha)) => format!("Deploy {branch} @ {sha}"),
                (Some(branch), None) => format!("Deploy {branch}"),
                (None, Some(sha)) => format!("Deploy {sha}"),
                (None, None) => match row.deployment_id {
                    Some(id) => format!("Deployment #{id}"),
                    None => "Deployment".to_string(),
                },
            }
        }
        OperationKind::Restore => match row.mode.as_deref() {
            Some("in_place") => format!("Restore {service} in place"),
            Some("pitr") => match row.target_service_name.as_deref() {
                Some(target) => format!("Point-in-time restore of {service} to {target}"),
                None => format!("Point-in-time restore of {service}"),
            },
            _ => match row.target_service_name.as_deref() {
                Some(target) => format!("Restore {service} to {target}"),
                None => format!("Restore {service}"),
            },
        },
        OperationKind::Backup => match row.service_name.as_deref() {
            Some(name) => format!("Backup of {name}"),
            None => "Control-plane backup".to_string(),
        },
        OperationKind::Autofix => match row.agent_run_id {
            Some(id) => format!("Autofix run #{id}"),
            None => "Autofix run".to_string(),
        },
    }
}

fn operation_link(kind: OperationKind, row: &OperationRow) -> String {
    match kind {
        OperationKind::Deployment | OperationKind::Rollback | OperationKind::Promotion => {
            match (row.project_slug.as_deref(), row.deployment_id) {
                (Some(slug), Some(id)) => format!("/projects/{slug}/deployments/{id}"),
                (Some(slug), None) => format!("/projects/{slug}/deployments"),
                _ => "/projects".to_string(),
            }
        }
        OperationKind::Restore => match (row.service_id, row.restore_run_id) {
            (Some(service), Some(run)) => format!("/storage/{service}/restore?run={run}"),
            (Some(service), None) => format!("/storage/{service}"),
            _ => "/storage".to_string(),
        },
        OperationKind::Backup => match (row.s3_source_id, row.backup_uuid.as_deref()) {
            (Some(source), Some(uuid)) => format!("/backups/s3-sources/{source}/backups/{uuid}"),
            (Some(source), None) => format!("/backups/s3-sources/{source}"),
            _ => "/backups".to_string(),
        },
        OperationKind::Autofix => match (row.project_slug.as_deref(), row.agent_run_id) {
            (Some(slug), Some(run)) => format!("/projects/{slug}/agents/{run}"),
            (Some(slug), None) => format!("/projects/{slug}/autofixer"),
            _ => "/projects".to_string(),
        },
    }
}

/// Lists operations derived from existing tables. See the module docs.
pub struct OperationsService {
    db: Arc<DatabaseConnection>,
}

impl OperationsService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// One page of operations visible in `scope`, newest first.
    pub async fn list_operations(
        &self,
        query: &OperationsQuery,
        scope: &OperationsScope,
        access: OperationSourceAccess,
    ) -> Result<OperationsPage, OperationsError> {
        let window_start = Utc::now() - Duration::days(OPERATIONS_RECENCY_WINDOW_DAYS);
        self.list_operations_since(query, scope, access, window_start)
            .await
    }

    /// [`Self::list_operations`] with an explicit start of the recency window.
    async fn list_operations_since(
        &self,
        query: &OperationsQuery,
        scope: &OperationsScope,
        access: OperationSourceAccess,
        window_start: DateTime<Utc>,
    ) -> Result<OperationsPage, OperationsError> {
        let Some(built) = build_operations_query(query, scope, access, window_start)? else {
            return Ok(OperationsPage {
                operations: Vec::new(),
                total: 0,
                running_count: 0,
            });
        };

        let counts = CountRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            built.count_sql,
            built.count_values,
        ))
        .one(self.db.as_ref())
        .await
        .map_err(|source| {
            error!(error = %source, "Failed to count operations for the operations feed");
            OperationsError::Database {
                operation: "count operations",
                source,
            }
        })?;
        let (total, running_count) = counts
            .map(|row| (row.total.max(0) as u64, row.running_count.max(0) as u64))
            .unwrap_or((0, 0));

        // Nothing running is the badge's usual answer, and a page past the
        // end has no rows either: both are settled by the count.
        let page = built
            .page
            .filter(|_| query.offset().is_ok_and(|offset| (offset as u64) < total));
        let Some((page_sql, page_values)) = page else {
            return Ok(OperationsPage {
                operations: Vec::new(),
                total,
                running_count,
            });
        };

        let rows = OperationRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            page_sql,
            page_values,
        ))
        .all(self.db.as_ref())
        .await
        .map_err(|source| {
            error!(
                page = query.page,
                page_size = query.page_size,
                error = %source,
                "Failed to load a page of the operations feed"
            );
            OperationsError::Database {
                operation: "load a page of operations",
                source,
            }
        })?;

        let operations = rows
            .into_iter()
            .map(OperationRow::into_entry)
            .collect::<Result<Vec<_>, _>>()?;

        Ok(OperationsPage {
            operations,
            total,
            running_count,
        })
    }
}

#[cfg(test)]
mod equivalence_tests;
#[cfg(test)]
mod plan_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn all_access() -> OperationSourceAccess {
        OperationSourceAccess {
            deployments: true,
            backups: true,
            autofix: true,
        }
    }

    fn default_query() -> OperationsQuery {
        OperationsQuery::normalize(None, None, None, None, None)
    }

    fn window() -> DateTime<Utc> {
        Utc::now() - Duration::days(OPERATIONS_RECENCY_WINDOW_DAYS)
    }

    /// Both statements of a request that lists rows.
    struct Built {
        count_sql: String,
        count_values: Vec<Value>,
        page_sql: String,
        page_values: Vec<Value>,
    }

    fn built(
        query: &OperationsQuery,
        scope: &OperationsScope,
        access: OperationSourceAccess,
    ) -> Built {
        let built = build_operations_query(query, scope, access, window())
            .expect("query builds")
            .expect("at least one source is included");
        let (page_sql, page_values) = built.page.expect("a source has the requested states");
        Built {
            count_sql: built.count_sql,
            count_values: built.count_values,
            page_sql,
            page_values,
        }
    }

    fn row(kind: &str, status: &str, raw_state: &str) -> OperationRow {
        OperationRow {
            op_id: format!("{kind}:1"),
            kind: kind.to_string(),
            status: status.to_string(),
            raw_state: raw_state.to_string(),
            project_id: Some(3),
            project_slug: Some("shop".to_string()),
            environment_id: Some(5),
            environment_name: Some("production".to_string()),
            deployment_id: None,
            service_id: None,
            service_name: None,
            backup_id: None,
            backup_uuid: None,
            s3_source_id: None,
            restore_run_id: None,
            agent_run_id: None,
            phase: None,
            mode: None,
            target_service_name: None,
            failure_reason: None,
            created_at: Utc::now(),
            started_at: None,
            finished_at: None,
            triggered_by_user_id: None,
            related_deployment_id: None,
            branch_ref: None,
            commit_sha: None,
        }
    }

    // ---- status / kind mapping ------------------------------------------

    #[test]
    fn deployment_states_map_to_normalised_statuses() {
        assert_eq!(map_deployment_state("pending"), OperationStatus::Queued);
        for state in [
            "creating",
            "running",
            "in_progress",
            "built",
            "ready",
            "deploying",
        ] {
            assert_eq!(
                map_deployment_state(state),
                OperationStatus::Running,
                "{state}"
            );
        }
        for state in ["deployed", "completed", "success", "superseded", "paused"] {
            assert_eq!(
                map_deployment_state(state),
                OperationStatus::Succeeded,
                "{state}"
            );
        }
        assert_eq!(map_deployment_state("failed"), OperationStatus::Failed);
        assert_eq!(
            map_deployment_state("cancelled"),
            OperationStatus::Cancelled
        );
        assert_eq!(map_deployment_state("stopped"), OperationStatus::Cancelled);
    }

    #[test]
    fn restore_states_map_to_normalised_statuses() {
        assert_eq!(map_restore_status("pending"), OperationStatus::Queued);
        assert_eq!(map_restore_status("running"), OperationStatus::Running);
        assert_eq!(map_restore_status("completed"), OperationStatus::Succeeded);
        assert_eq!(map_restore_status("failed"), OperationStatus::Failed);
        assert_eq!(map_restore_status("interrupted"), OperationStatus::Failed);
        assert_eq!(map_restore_status("cancelled"), OperationStatus::Cancelled);
    }

    #[test]
    fn backup_states_map_to_normalised_statuses() {
        assert_eq!(map_backup_state("pending"), OperationStatus::Queued);
        assert_eq!(map_backup_state("running"), OperationStatus::Running);
        assert_eq!(map_backup_state("completed"), OperationStatus::Succeeded);
        assert_eq!(map_backup_state("failed"), OperationStatus::Failed);
    }

    #[test]
    fn autofix_states_map_to_normalised_statuses() {
        assert_eq!(map_autofix_status("pending"), OperationStatus::Queued);
        for state in [
            "cloning",
            "analyzing",
            "fixing",
            "pushing",
            "creating_pr",
            "deploying",
        ] {
            assert_eq!(
                map_autofix_status(state),
                OperationStatus::Running,
                "{state}"
            );
        }
        assert_eq!(map_autofix_status("analyzed"), OperationStatus::Waiting);
        assert_eq!(map_autofix_status("fix_ready"), OperationStatus::Waiting);
        assert_eq!(map_autofix_status("completed"), OperationStatus::Succeeded);
        assert_eq!(map_autofix_status("no_fix"), OperationStatus::Failed);
        assert_eq!(map_autofix_status("failed"), OperationStatus::Failed);
        assert_eq!(map_autofix_status("cancelled"), OperationStatus::Cancelled);
    }

    #[test]
    fn review_is_neither_active_nor_finished() {
        for raw in ["analyzed", "fix_ready"] {
            let status = map_autofix_status(raw);
            assert_eq!(status, OperationStatus::Waiting);
            assert!(!status.is_active(), "{raw} must not count as running");
            assert!(!status.is_finished(), "{raw} still needs human action");
        }
        assert!(OperationStatus::Queued.is_active());
        assert!(OperationStatus::Running.is_active());
        for status in [
            OperationStatus::Succeeded,
            OperationStatus::Failed,
            OperationStatus::Cancelled,
        ] {
            assert!(status.is_finished());
            assert!(!status.is_active());
        }
    }

    #[test]
    fn unknown_states_fall_back_to_a_terminal_status() {
        // A terminal fallback keeps an unrecognised state from inflating the
        // running count or escaping the recency window.
        for map in [
            &DEPLOYMENT_STATES,
            &RESTORE_STATES,
            &BACKUP_STATES,
            &AUTOFIX_STATES,
        ] {
            assert!(!map.map("something-new").is_active());
        }
    }

    #[test]
    fn deployment_kind_classification() {
        assert_eq!(
            classify_deployment(true, None, None),
            OperationKind::Rollback
        );
        assert_eq!(
            classify_deployment(false, Some("rollback"), None),
            OperationKind::Rollback
        );
        assert_eq!(
            classify_deployment(false, Some("promotion"), Some(12)),
            OperationKind::Promotion
        );
        // Rollback wins over promotion: a rolled-back promotion is a rollback.
        assert_eq!(
            classify_deployment(true, None, Some(12)),
            OperationKind::Rollback
        );
        assert_eq!(
            classify_deployment(false, Some("user"), None),
            OperationKind::Deployment
        );
        assert_eq!(
            classify_deployment(false, None, None),
            OperationKind::Deployment
        );
    }

    #[test]
    fn enums_serialize_snake_case() {
        assert_eq!(
            serde_json::to_string(&OperationKind::Autofix)
                .ok()
                .as_deref(),
            Some("\"autofix\"")
        );
        assert_eq!(
            serde_json::to_string(&OperationStatus::Succeeded)
                .ok()
                .as_deref(),
            Some("\"succeeded\"")
        );
        for status in ALL_STATUSES {
            assert_eq!(OperationStatus::parse(status.as_str()), Some(status));
        }
    }

    // ---- query normalisation --------------------------------------------

    #[test]
    fn normalize_applies_defaults_and_bounds() {
        let query = default_query();
        assert_eq!(query.page, 1);
        assert_eq!(query.page_size, 20);
        assert_eq!(query.status, OperationStatusFilter::All);

        let clamped = OperationsQuery::normalize(Some(0), Some(500), None, None, None);
        assert_eq!(clamped.page, 1);
        assert_eq!(clamped.page_size, 100);

        let minimum = OperationsQuery::normalize(Some(3), Some(0), None, None, None);
        assert_eq!(minimum.page, 3);
        assert_eq!(minimum.page_size, 1);
    }

    #[test]
    fn huge_page_is_clamped_and_builds_a_bounded_offset() {
        let query = OperationsQuery::normalize(Some(u64::MAX), Some(100), None, None, None);
        assert_eq!(query.page, temps_core::config::MAX_PAGE);

        let built = built(&query, &OperationsScope::Instance, all_access());
        let expected_offset = i64::try_from((temps_core::config::MAX_PAGE - 1) * 100)
            .expect("the largest clamped offset fits in i64");
        assert_eq!(built.page_values[3], Value::from(expected_offset));
    }

    #[test]
    fn offset_overflow_is_a_validation_error() {
        // `normalize` caps the page, so only a query built field by field can
        // overflow the offset; it must still fail as a validation error.
        let query = OperationsQuery {
            page: u64::MAX,
            page_size: 100,
            status: OperationStatusFilter::All,
            kind: None,
            project_id: None,
        };
        let result =
            build_operations_query(&query, &OperationsScope::Instance, all_access(), window());
        match result {
            Err(OperationsError::Validation { message }) => {
                assert!(message.contains(&u64::MAX.to_string()), "{message}");
            }
            other => panic!("expected a validation error, got {other:?}"),
        }
    }

    // ---- SQL builder ------------------------------------------------------

    #[test]
    fn page_query_binds_window_limit_and_offset() {
        let query = OperationsQuery::normalize(Some(3), Some(25), None, None, None);
        let built = built(&query, &OperationsScope::Instance, all_access());

        // $1 window, $2 rows each slice hands over, $3 limit, $4 offset:
        // nothing else to bind for an admin.
        assert_eq!(built.page_values.len(), 4);
        assert_eq!(built.count_values.len(), 1);
        // Any row of page 3 is among the newest 75 of its own slice.
        assert_eq!(built.page_values[1], Value::from(75_i64));
        assert_eq!(built.page_values[2], Value::from(25_i64));
        assert_eq!(built.page_values[3], Value::from(50_i64));
        assert!(built.page_sql.contains("LIMIT $3 OFFSET $4"));
        assert!(built
            .page_sql
            .contains("ORDER BY created_at DESC, op_id DESC"));
        for table in [
            "FROM deployments d",
            "FROM restore_runs r",
            "FROM backups b",
            "FROM agent_runs ar",
        ] {
            assert!(built.page_sql.contains(table), "{table}");
        }
        // Every source has active and finished work; only autofix runs wait.
        assert_eq!(built.page_sql.matches("UNION ALL").count(), 8);
        assert_eq!(
            built
                .page_sql
                .matches("ORDER BY created_at DESC, op_id DESC LIMIT $2)")
                .count(),
            9,
            "every slice is cut to the page before the union"
        );
        assert!(built.count_sql.contains("running_count"));
        assert!(!built.count_sql.contains("OFFSET"));
    }

    #[test]
    fn hidden_projects_and_filters_are_bound_not_interpolated() {
        let query = OperationsQuery::normalize(
            None,
            None,
            None,
            Some(OperationKind::Rollback),
            Some(424_242),
        );
        let scope = OperationsScope::Projects {
            hidden_project_ids: vec![918_273, 645_546],
        };
        let built = built(&query, &scope, all_access());

        for literal in ["918273", "645546", "424242"] {
            assert!(!built.page_sql.contains(literal), "{literal} must be bound");
            assert!(
                !built.count_sql.contains(literal),
                "{literal} must be bound"
            );
        }
        // window, two hidden ids, project filter, kind filter
        // (+ slice limit, limit, offset)
        assert_eq!(built.count_values.len(), 5);
        assert_eq!(built.page_values.len(), 8);
        assert_eq!(built.count_values[1], Value::from(918_273_i32));
        assert_eq!(built.count_values[2], Value::from(645_546_i32));
        assert_eq!(built.count_values[3], Value::from(424_242_i32));
        assert_eq!(built.count_values[4], Value::from("rollback"));
        assert!(built.page_sql.contains("d.project_id NOT IN ($2, $3)"));
        assert!(built.page_sql.contains("d.project_id = $4"));
        assert!(built.page_sql.contains("ELSE 'deployment' END) = $5"));
        // A rollback lives in the deployments table only.
        assert!(!built.page_sql.contains("FROM restore_runs"));
        assert!(!built.page_sql.contains("FROM agent_runs"));
    }

    #[test]
    fn service_scoped_rows_fail_closed_for_regular_principals() {
        let scope = OperationsScope::Projects {
            hidden_project_ids: vec![8],
        };
        let built = built(&default_query(), &scope, all_access());
        // Must be linked to a live project, and to no hidden one.
        assert!(built.page_sql.contains(
            "EXISTS (SELECT 1 FROM project_services ps JOIN projects lp ON lp.id = ps.project_id AND lp.is_deleted = false WHERE ps.service_id = r.source_service_id)"
        ));
        assert!(built.page_sql.contains(
            "NOT EXISTS (SELECT 1 FROM project_services ps WHERE ps.service_id = esb.service_id AND ps.project_id IN ($2))"
        ));

        // Instance admins see projectless rows: no link requirement at all.
        let admin = built_sql_for(&OperationsScope::Instance);
        assert!(!admin.contains("EXISTS (SELECT 1 FROM project_services"));
    }

    fn built_sql_for(scope: &OperationsScope) -> String {
        built(&default_query(), scope, all_access()).page_sql
    }

    #[test]
    fn restore_rows_require_every_backup_producer_to_be_visible() {
        let scope = OperationsScope::Projects {
            hidden_project_ids: vec![8],
        };
        let restore_only =
            OperationsQuery::normalize(None, None, None, Some(OperationKind::Restore), None);
        let sql = built(&restore_only, &scope, all_access()).page_sql;

        // Ownerless (control-plane / raw) backups have no producer row, so
        // requiring one makes their restores administrator-only.
        assert!(sql.contains(
            "EXISTS (SELECT 1 FROM external_service_backups pb WHERE pb.backup_id = r.source_backup_id)"
        ));
        // No producer may be unlinked or linked to a hidden project.
        assert!(sql.contains(
            "NOT EXISTS (SELECT 1 FROM external_service_backups pb WHERE pb.backup_id = r.source_backup_id AND NOT (EXISTS (SELECT 1 FROM project_services ps JOIN projects lp ON lp.id = ps.project_id AND lp.is_deleted = false WHERE ps.service_id = pb.service_id) AND NOT EXISTS (SELECT 1 FROM project_services ps WHERE ps.service_id = pb.service_id AND ps.project_id IN ($2))))"
        ));
        // A distinct clone target must be visible too.
        assert!(sql.contains(
            "(r.target_service_id IS NULL OR r.target_service_id = r.source_service_id OR (EXISTS (SELECT 1 FROM project_services ps JOIN projects lp ON lp.id = ps.project_id AND lp.is_deleted = false WHERE ps.service_id = r.target_service_id)"
        ));
    }

    #[test]
    fn restore_producer_check_is_confined_for_single_project_tokens() {
        let restore_only =
            OperationsQuery::normalize(None, None, None, Some(OperationKind::Restore), None);
        let sql = built(
            &restore_only,
            &OperationsScope::SingleProject { project_id: 77 },
            all_access(),
        )
        .page_sql;
        assert!(sql.contains(
            "NOT EXISTS (SELECT 1 FROM project_services ps WHERE ps.service_id = pb.service_id AND ps.project_id <> $2)"
        ));
        assert!(sql.contains(
            "EXISTS (SELECT 1 FROM external_service_backups pb WHERE pb.backup_id = r.source_backup_id)"
        ));
    }

    #[test]
    fn backup_rows_require_every_producer_to_be_visible() {
        let scope = OperationsScope::Projects {
            hidden_project_ids: vec![8],
        };
        let backup_only =
            OperationsQuery::normalize(None, None, None, Some(OperationKind::Backup), None);
        let sql = built(&backup_only, &scope, all_access()).page_sql;
        assert!(sql.contains(
            "NOT EXISTS (SELECT 1 FROM external_service_backups pb WHERE pb.backup_id = b.id AND NOT ("
        ));
        assert!(sql.contains("ps.service_id = pb.service_id AND ps.project_id IN ($2)"));
    }

    #[test]
    fn instance_admins_skip_producer_and_target_checks() {
        let sql = built_sql_for(&OperationsScope::Instance);
        assert!(!sql.contains("external_service_backups pb"));
        assert!(!sql.contains("r.target_service_id IS NULL"));
    }

    #[test]
    fn single_project_scope_binds_the_project() {
        let built = built(
            &default_query(),
            &OperationsScope::SingleProject { project_id: 77 },
            all_access(),
        );
        assert_eq!(built.count_values[1], Value::from(77_i32));
        assert!(built.page_sql.contains("d.project_id = $2"));
        assert!(built.page_sql.contains("ps.project_id <> $2"));
    }

    #[test]
    fn status_filter_selects_active_or_terminal_statuses() {
        let running = OperationsQuery::normalize(
            None,
            None,
            Some(OperationStatusFilter::Running),
            None,
            None,
        );
        let sql = built(&running, &OperationsScope::Instance, all_access());
        // The raw states are filtered, not the computed status, and work in
        // flight has no age limit.
        for statement in [&sql.page_sql, &sql.count_sql] {
            assert!(statement.contains(
                "WHERE d.state IN ('pending', 'creating', 'running', 'in_progress', 'built', 'ready', 'deploying')"
            ));
            assert!(statement.contains("WHERE b.state IN ('pending', 'running')"));
            assert!(!statement.contains(">="), "{statement}");
        }
        // The badge's total is its running count, so it is counted once.
        assert!(sql
            .count_sql
            .ends_with("SELECT active.n AS total, active.n AS running_count FROM active"));
        assert_eq!(sql.count_sql.matches("COUNT(*)").count(), 4);

        let waiting = OperationsQuery::normalize(
            None,
            None,
            Some(OperationStatusFilter::Waiting),
            None,
            None,
        );
        let query = built(&waiting, &OperationsScope::Instance, all_access());
        assert!(query
            .page_sql
            .contains("WHERE ar.status IN ('analyzed', 'fix_ready')"));
        assert!(!query.page_sql.contains("FROM deployments"));
        assert!(query.count_sql.contains("active.n AS running_count"));

        let finished = OperationsQuery::normalize(
            None,
            None,
            Some(OperationStatusFilter::Finished),
            None,
            None,
        );
        let sql = built(&finished, &OperationsScope::Instance, all_access()).page_sql;
        assert!(sql.contains("WHERE b.started_at >= $1 AND b.state NOT IN ('pending', 'running')"));
    }

    #[test]
    fn a_source_without_waiting_states_is_counted_but_lists_nothing() {
        let query = OperationsQuery::normalize(
            None,
            None,
            Some(OperationStatusFilter::Waiting),
            Some(OperationKind::Backup),
            None,
        );
        let built =
            build_operations_query(&query, &OperationsScope::Instance, all_access(), window())
                .expect("builds")
                .expect("backups are included");
        assert!(built.page.is_none());
        assert!(built
            .count_sql
            .ends_with("SELECT 0::bigint AS total, active.n AS running_count FROM active"));
        assert!(built.count_sql.contains("FROM backups b WHERE b.state IN"));
    }

    /// A source whose unlisted states were unfinished would lose them: the
    /// finished slice keeps them with `NOT IN`, and no other slice asks.
    #[test]
    fn unknown_states_are_finished_for_every_source() {
        for map in [
            &DEPLOYMENT_STATES,
            &RESTORE_STATES,
            &BACKUP_STATES,
            &AUTOFIX_STATES,
        ] {
            assert!(map.fallback.is_finished());
            assert!(!map.states_sql(|status| !status.is_finished()).is_empty());
        }
    }

    #[test]
    fn sources_without_permission_are_left_out() {
        let access = OperationSourceAccess {
            deployments: true,
            backups: false,
            autofix: false,
        };
        let sql = built(&default_query(), &OperationsScope::Instance, access).page_sql;
        assert!(sql.contains("FROM deployments d"));
        assert!(!sql.contains("FROM backups b"));
        assert!(!sql.contains("FROM restore_runs r"));
        assert!(!sql.contains("FROM agent_runs ar"));

        // Asking for a kind the caller can't read yields no query at all.
        let restore_only =
            OperationsQuery::normalize(None, None, None, Some(OperationKind::Restore), None);
        assert!(build_operations_query(
            &restore_only,
            &OperationsScope::Instance,
            access,
            window()
        )
        .expect("builds")
        .is_none());
    }

    #[test]
    fn recency_window_keeps_active_rows() {
        let sql = built_sql_for(&OperationsScope::Instance);
        assert!(sql.contains(
            "WHERE d.state IN ('pending', 'creating', 'running', 'in_progress', 'built', 'ready', 'deploying') ORDER BY"
        ));
        assert!(sql.contains(
            "WHERE d.created_at >= $1 AND d.state NOT IN ('pending', 'creating', 'running', 'in_progress', 'built', 'ready', 'deploying')"
        ));
        assert!(sql.contains("WHERE b.state IN ('pending', 'running') ORDER BY"));
        assert!(sql.contains("ar.trigger_type = 'autofixer'"));
    }

    // ---- row conversion ---------------------------------------------------

    #[test]
    fn rollback_row_gets_title_and_deployment_link() {
        let mut rollback = row("rollback", "running", "running");
        rollback.op_id = "deployment:42".to_string();
        rollback.deployment_id = Some(42);
        rollback.related_deployment_id = Some(41);
        let entry = rollback.into_entry().expect("valid row");
        assert_eq!(entry.id, "deployment:42");
        assert_eq!(entry.kind, OperationKind::Rollback);
        assert_eq!(entry.title, "Rollback to deployment #41");
        assert_eq!(entry.link, "/projects/shop/deployments/42");
        assert_eq!(entry.failure_reason, None);
    }

    #[test]
    fn deployment_title_uses_branch_and_short_sha() {
        let mut deployment = row("deployment", "succeeded", "deployed");
        deployment.deployment_id = Some(9);
        deployment.branch_ref = Some("main".to_string());
        deployment.commit_sha = Some("0123456789abcdef".to_string());
        let entry = deployment.into_entry().expect("valid row");
        assert_eq!(entry.title, "Deploy main @ 0123456");
    }

    #[test]
    fn restore_row_links_to_the_service_restore_page() {
        let mut restore = row("restore", "failed", "interrupted");
        restore.service_id = Some(11);
        restore.service_name = Some("orders-db".to_string());
        restore.restore_run_id = Some(5);
        restore.mode = Some("in_place".to_string());
        let entry = restore.into_entry().expect("valid row");
        assert_eq!(entry.title, "Restore orders-db in place");
        assert_eq!(entry.link, "/storage/11/restore?run=5");
        assert_eq!(
            entry.failure_reason.as_deref(),
            Some("Interrupted by a server restart")
        );
    }

    #[test]
    fn backup_row_links_to_the_backup_detail_page() {
        let mut backup = row("backup", "failed", "failed");
        backup.backup_id = Some(3);
        backup.backup_uuid = Some("b-uuid".to_string());
        backup.s3_source_id = Some(2);
        backup.failure_reason = Some("  bucket unreachable ".to_string());
        let entry = backup.into_entry().expect("valid row");
        assert_eq!(entry.title, "Control-plane backup");
        assert_eq!(entry.link, "/backups/s3-sources/2/backups/b-uuid");
        assert_eq!(entry.failure_reason.as_deref(), Some("bucket unreachable"));
    }

    #[test]
    fn autofix_no_fix_reports_a_reason() {
        let mut autofix = row("autofix", "failed", "no_fix");
        autofix.agent_run_id = Some(17);
        let entry = autofix.into_entry().expect("valid row");
        assert_eq!(entry.title, "Autofix run #17");
        assert_eq!(entry.link, "/projects/shop/agents/17");
        assert_eq!(entry.failure_reason.as_deref(), Some("No fix found"));
    }

    #[test]
    fn unrecognized_state_is_explained() {
        let entry = row("deployment", "failed", "mystery")
            .into_entry()
            .expect("valid row");
        assert_eq!(
            entry.failure_reason.as_deref(),
            Some("Unrecognized state 'mystery'")
        );
    }

    #[test]
    fn unknown_kind_literal_is_rejected() {
        let result = row("teleport", "running", "running").into_entry();
        assert!(matches!(result, Err(OperationsError::Validation { .. })));
    }

    // ---- integration (Docker) --------------------------------------------

    async fn test_database() -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string())
                    || error
                        .to_string()
                        .contains("failed to initialize a docker client") =>
            {
                println!("Docker not available, skipping");
                None
            }
            Err(error) => panic!("failed to create migrated test database: {error}"),
        }
    }

    async fn exec(db: &DatabaseConnection, sql: &str, values: Vec<Value>) -> i32 {
        #[derive(FromQueryResult)]
        struct Id {
            id: i32,
        }
        Id::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            values,
        ))
        .one(db)
        .await
        .unwrap_or_else(|e| panic!("seed statement failed: {e}\n{sql}"))
        .map(|row| row.id)
        .unwrap_or_else(|| panic!("seed statement returned no id: {sql}"))
    }

    #[tokio::test]
    async fn lists_seeded_operations_with_scoping_and_counts() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{environments, projects, upstream_config::UpstreamList};

        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.db.clone();

        let mut project_ids = Vec::new();
        let mut env_ids = Vec::new();
        for slug in ["visible-app", "hidden-app"] {
            let project = projects::ActiveModel {
                name: Set(slug.to_string()),
                slug: Set(slug.to_string()),
                repo_name: Set("repo".to_string()),
                repo_owner: Set("owner".to_string()),
                directory: Set("/".to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(temps_presets::PresetType::Nixpacks),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert project");
            let environment = environments::ActiveModel {
                project_id: Set(project.id),
                name: Set("production".to_string()),
                slug: Set("production".to_string()),
                subdomain: Set(slug.to_string()),
                host: Set(format!("{slug}.example.test")),
                upstreams: Set(UpstreamList::default()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert environment");
            project_ids.push(project.id);
            env_ids.push(environment.id);
        }
        let (visible, hidden) = (project_ids[0], project_ids[1]);
        let now = Utc::now();
        let minutes_ago = |m: i64| now - Duration::minutes(m);

        // Deployments: a finished deployment, a running rollback, one in the
        // hidden project, and one finished long ago (outside the window).
        let deploy_sql = "INSERT INTO deployments (project_id, environment_id, slug, state, \
             metadata, context_vars, cancelled_reason, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8) RETURNING id";
        let deployed = exec(
            &db,
            deploy_sql,
            vec![
                visible.into(),
                env_ids[0].into(),
                "visible-app-1".into(),
                "deployed".into(),
                Value::from(serde_json::json!({})),
                Value::from(serde_json::json!({"trigger": "user"})),
                Option::<String>::None.into(),
                minutes_ago(50).into(),
            ],
        )
        .await;
        let rollback = exec(
            &db,
            deploy_sql,
            vec![
                visible.into(),
                env_ids[0].into(),
                "visible-app-2".into(),
                "running".into(),
                Value::from(serde_json::json!({"isRollback": true, "rolledBackFromId": deployed})),
                Value::from(serde_json::json!({"trigger": "rollback"})),
                Option::<String>::None.into(),
                minutes_ago(10).into(),
            ],
        )
        .await;
        exec(
            &db,
            deploy_sql,
            vec![
                hidden.into(),
                env_ids[1].into(),
                "hidden-app-1".into(),
                "running".into(),
                Value::from(serde_json::json!({})),
                Value::from(serde_json::json!({})),
                Option::<String>::None.into(),
                minutes_ago(5).into(),
            ],
        )
        .await;
        exec(
            &db,
            deploy_sql,
            vec![
                visible.into(),
                env_ids[0].into(),
                "visible-app-0".into(),
                "failed".into(),
                Value::from(serde_json::json!({})),
                Value::from(serde_json::json!({})),
                Some("build failed".to_string()).into(),
                (now - Duration::days(OPERATIONS_RECENCY_WINDOW_DAYS + 3)).into(),
            ],
        )
        .await;

        let operator = exec(
            &db,
            "INSERT INTO users (name, email, email_verified, must_change_password, mfa_enabled, \
             created_at, updated_at) VALUES ('Operator', 'operator@example.test', true, false, \
             false, NOW(), NOW()) RETURNING id",
            vec![],
        )
        .await;

        // Storage service linked to the visible project, with a failed backup
        // and a running restore.
        let service = exec(
            &db,
            "INSERT INTO external_services (name, service_type, status, created_at, updated_at) \
             VALUES ('orders-db', 'postgres', 'running', NOW(), NOW()) RETURNING id",
            vec![],
        )
        .await;
        exec(
            &db,
            "INSERT INTO project_services (project_id, service_id, created_at, updated_at) \
             VALUES ($1, $2, NOW(), NOW()) RETURNING id",
            vec![visible.into(), service.into()],
        )
        .await;
        let s3_source = exec(
            &db,
            "INSERT INTO s3_sources (name, bucket_name, bucket_path, region, access_key_id, secret_key, \
             created_at, updated_at) VALUES ('primary', 'bucket', '/', 'us-east-1', 'k', 's', NOW(), NOW()) \
             RETURNING id",
            vec![],
        )
        .await;
        let backup_sql = "INSERT INTO backups (name, backup_id, backup_type, state, started_at, \
             s3_source_id, s3_location, error_message, metadata, compression_type, created_by, tags) \
             VALUES ($1, $2, 'full', $3, $4, $5, 's3://bucket/x', $6, '{}', 'gzip', $7, '[]') RETURNING id";
        let service_backup = exec(
            &db,
            backup_sql,
            vec![
                "orders".into(),
                "uuid-service".into(),
                "failed".into(),
                minutes_ago(40).into(),
                s3_source.into(),
                Some("bucket unreachable".to_string()).into(),
                operator.into(),
            ],
        )
        .await;
        exec(
            &db,
            "INSERT INTO external_service_backups (service_id, backup_id, backup_type, state, \
             started_at, s3_location, metadata, compression_type, created_by) \
             VALUES ($1, $2, 'full', 'failed', NOW(), 's3://bucket/x', '{}', 'gzip', $3) RETURNING id",
            vec![service.into(), service_backup.into(), operator.into()],
        )
        .await;
        // Control-plane backup: no service link, admin-only.
        exec(
            &db,
            backup_sql,
            vec![
                "control-plane".into(),
                "uuid-control".into(),
                "running".into(),
                minutes_ago(30).into(),
                s3_source.into(),
                Option::<String>::None.into(),
                operator.into(),
            ],
        )
        .await;
        let restore = exec(
            &db,
            "INSERT INTO restore_runs (source_backup_id, source_service_id, mode, status, phase, \
             parameter_overrides, log_id, attempt, created_by, created_at, updated_at) \
             VALUES ($1, $2, 'in_place', 'running', 'restore', '{}', 'restore-log', 1, $4, $3, $3) \
             RETURNING id",
            vec![
                service_backup.into(),
                service.into(),
                minutes_ago(20).into(),
                operator.into(),
            ],
        )
        .await;
        let autofix = exec(
            &db,
            "INSERT INTO agent_runs (project_id, trigger_type, status, created_at) \
             VALUES ($1, 'autofixer', 'fix_ready', $2) RETURNING id",
            vec![visible.into(), minutes_ago(1).into()],
        )
        .await;

        let service_under_test = OperationsService::new(db.clone());

        // A regular principal with the hidden project excluded.
        let scope = OperationsScope::Projects {
            hidden_project_ids: vec![hidden],
        };
        let page = service_under_test
            .list_operations(&default_query(), &scope, all_access())
            .await
            .expect("list operations");
        let ids: Vec<&str> = page.operations.iter().map(|op| op.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                format!("autofix:{autofix}"),
                format!("deployment:{rollback}"),
                format!("restore:{restore}"),
                format!("backup:{service_backup}"),
                format!("deployment:{deployed}"),
            ],
            "newest first; hidden project, control-plane backup and stale rows excluded"
        );
        assert_eq!(page.total, 5);
        // Review is visible but only rollback and restore are running.
        assert_eq!(page.running_count, 2);

        let rollback_entry = &page.operations[1];
        assert_eq!(rollback_entry.kind, OperationKind::Rollback);
        assert_eq!(
            rollback_entry.title,
            format!("Rollback to deployment #{deployed}")
        );
        assert_eq!(
            rollback_entry.environment_name.as_deref(),
            Some("production")
        );
        let restore_entry = &page.operations[2];
        assert_eq!(restore_entry.project_id, Some(visible));
        assert_eq!(restore_entry.service_name.as_deref(), Some("orders-db"));
        assert_eq!(
            restore_entry.link,
            format!("/storage/{service}/restore?run={restore}")
        );
        let backup_entry = &page.operations[3];
        assert_eq!(
            backup_entry.failure_reason.as_deref(),
            Some("bucket unreachable")
        );
        assert_eq!(
            backup_entry.link,
            format!("/backups/s3-sources/{s3_source}/backups/uuid-service")
        );
        assert_eq!(page.operations[0].status, OperationStatus::Waiting);

        // Pagination and the running filter.
        let second_page = service_under_test
            .list_operations(
                &OperationsQuery::normalize(Some(2), Some(2), None, None, None),
                &scope,
                all_access(),
            )
            .await
            .expect("second page");
        assert_eq!(second_page.operations.len(), 2);
        assert_eq!(second_page.operations[0].id, format!("restore:{restore}"));
        let running = service_under_test
            .list_operations(
                &OperationsQuery::normalize(
                    None,
                    None,
                    Some(OperationStatusFilter::Running),
                    None,
                    None,
                ),
                &scope,
                all_access(),
            )
            .await
            .expect("running filter");
        assert_eq!(running.total, 2);
        assert_eq!(running.running_count, 2);

        // An instance administrator also sees the hidden project and the
        // control-plane backup.
        let admin = service_under_test
            .list_operations(&default_query(), &OperationsScope::Instance, all_access())
            .await
            .expect("admin list");
        assert_eq!(admin.total, 7);
        assert_eq!(admin.running_count, 4);

        // Hiding the project the service is linked to hides its rows too.
        let hide_visible = OperationsScope::Projects {
            hidden_project_ids: vec![visible],
        };
        let other = service_under_test
            .list_operations(&default_query(), &hide_visible, all_access())
            .await
            .expect("other list");
        assert_eq!(other.total, 1);
        assert_eq!(other.operations[0].project_id, Some(hidden));
    }

    #[tokio::test]
    async fn old_autofix_reviews_stay_visible_without_counting_as_running() {
        use sea_orm::{ActiveModelTrait, ConnectionTrait, Set};
        use temps_entities::projects;

        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.db.clone();
        let project = projects::ActiveModel {
            name: Set("review-app".to_string()),
            slug: Set("review-app".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_presets::PresetType::Nixpacks),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let old = Utc::now() - Duration::days(84);
        let insert = "INSERT INTO agent_runs (project_id, trigger_type, status, created_at) \
                      VALUES ($1, 'autofixer', $2, $3) RETURNING id";
        let mut review_ids = Vec::new();
        for status in ["analyzed", "fix_ready"] {
            let id = exec(
                &db,
                insert,
                vec![project.id.into(), status.into(), old.into()],
            )
            .await;
            review_ids.push(format!("autofix:{id}"));
        }
        // Terminal history ages out; queued and computing work still counts.
        exec(
            &db,
            insert,
            vec![project.id.into(), "completed".into(), old.into()],
        )
        .await;
        let service = OperationsService::new(db.clone());
        let scope = OperationsScope::SingleProject {
            project_id: project.id,
        };
        let query = |status| OperationsQuery::normalize(None, None, Some(status), None, None);
        let waiting = service
            .list_operations(&query(OperationStatusFilter::Waiting), &scope, all_access())
            .await
            .expect("list old reviews");
        assert_eq!(waiting.total, 2);
        assert_eq!(waiting.running_count, 0);
        for op in &waiting.operations {
            assert!(review_ids.contains(&op.id));
            assert_eq!(op.status, OperationStatus::Waiting);
            assert!(
                op.link.starts_with("/projects/review-app/agents/"),
                "review must be actionable: {}",
                op.link
            );
        }
        for status in [
            OperationStatusFilter::Running,
            OperationStatusFilter::Finished,
        ] {
            let page = service
                .list_operations(&query(status), &scope, all_access())
                .await
                .expect("list filtered feed");
            assert_eq!(page.total, 0);
            assert_eq!(page.running_count, 0);
        }
        for status in ["pending", "analyzing"] {
            exec(
                &db,
                insert,
                vec![project.id.into(), status.into(), old.into()],
            )
            .await;
        }
        let running = service
            .list_operations(&query(OperationStatusFilter::Running), &scope, all_access())
            .await
            .expect("list active work");
        assert_eq!(running.total, 2);
        assert_eq!(running.running_count, 2);
        // Resuming a reviewed run moves it back into the running feed.
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE agent_runs SET status = 'fixing' WHERE project_id = $1 AND status = 'analyzed'",
            vec![project.id.into()],
        ))
        .await
        .expect("resume review");
        let waiting = service
            .list_operations(&query(OperationStatusFilter::Waiting), &scope, all_access())
            .await
            .expect("list remaining review");
        assert_eq!(waiting.total, 1);
        assert_eq!(waiting.running_count, 3);
    }

    /// A restore is scoped by the service it restores *and* by the backup it
    /// reads: a caller who can see the restored service must not learn about
    /// a restore whose backup came from a service they cannot see, nor about
    /// a restore of an ownerless (control-plane) backup.
    #[tokio::test]
    async fn restores_of_hidden_or_ownerless_backups_are_not_listed_for_regular_principals() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::projects;

        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.db.clone();

        let mut project_ids = Vec::new();
        for slug in ["visible-app", "hidden-app"] {
            let project = projects::ActiveModel {
                name: Set(slug.to_string()),
                slug: Set(slug.to_string()),
                repo_name: Set("repo".to_string()),
                repo_owner: Set("owner".to_string()),
                directory: Set("/".to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(temps_presets::PresetType::Nixpacks),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert project");
            project_ids.push(project.id);
        }
        let (visible, hidden) = (project_ids[0], project_ids[1]);
        let now = Utc::now();
        let minutes_ago = |m: i64| now - Duration::minutes(m);

        let operator = exec(
            &db,
            "INSERT INTO users (name, email, email_verified, must_change_password, mfa_enabled, \
             created_at, updated_at) VALUES ('Operator', 'operator@example.test', true, false, \
             false, NOW(), NOW()) RETURNING id",
            vec![],
        )
        .await;

        let service_sql = "INSERT INTO external_services (name, service_type, status, created_at, \
             updated_at) VALUES ($1, 'postgres', 'running', NOW(), NOW()) RETURNING id";
        let link_sql = "INSERT INTO project_services (project_id, service_id, created_at, \
             updated_at) VALUES ($1, $2, NOW(), NOW()) RETURNING id";
        let visible_service = exec(&db, service_sql, vec!["visible-db".into()]).await;
        exec(&db, link_sql, vec![visible.into(), visible_service.into()]).await;
        let hidden_service = exec(&db, service_sql, vec!["hidden-db".into()]).await;
        exec(&db, link_sql, vec![hidden.into(), hidden_service.into()]).await;

        let s3_source = exec(
            &db,
            "INSERT INTO s3_sources (name, bucket_name, bucket_path, region, access_key_id, secret_key, \
             created_at, updated_at) VALUES ('primary', 'bucket', '/', 'us-east-1', 'k', 's', NOW(), NOW()) \
             RETURNING id",
            vec![],
        )
        .await;
        let backup_sql = "INSERT INTO backups (name, backup_id, backup_type, state, started_at, \
             s3_source_id, s3_location, metadata, compression_type, created_by, tags) \
             VALUES ($1, $2, 'full', 'completed', $3, $4, 's3://bucket/x', '{}', 'gzip', $5, '[]') \
             RETURNING id";
        let producer_sql = "INSERT INTO external_service_backups (service_id, backup_id, \
             backup_type, state, started_at, s3_location, metadata, compression_type, created_by) \
             VALUES ($1, $2, 'full', 'completed', NOW(), 's3://bucket/x', '{}', 'gzip', $3) \
             RETURNING id";
        let backup = |name: &'static str, minutes: i64| {
            let db = db.clone();
            let started_at = minutes_ago(minutes);
            async move {
                exec(
                    &db,
                    backup_sql,
                    vec![
                        name.into(),
                        format!("uuid-{name}").into(),
                        started_at.into(),
                        s3_source.into(),
                        operator.into(),
                    ],
                )
                .await
            }
        };
        let own_backup = backup("own", 90).await;
        exec(
            &db,
            producer_sql,
            vec![visible_service.into(), own_backup.into(), operator.into()],
        )
        .await;
        let hidden_backup = backup("hidden", 80).await;
        exec(
            &db,
            producer_sql,
            vec![hidden_service.into(), hidden_backup.into(), operator.into()],
        )
        .await;
        // Produced by both services: the visible one is its first producer, so
        // the row would previously have been scoped by it alone.
        let shared_backup = backup("shared", 70).await;
        exec(
            &db,
            producer_sql,
            vec![
                visible_service.into(),
                shared_backup.into(),
                operator.into(),
            ],
        )
        .await;
        exec(
            &db,
            producer_sql,
            vec![hidden_service.into(), shared_backup.into(), operator.into()],
        )
        .await;
        // Control-plane backup: no producer row at all.
        let ownerless_backup = backup("ownerless", 60).await;

        let restore_sql = "INSERT INTO restore_runs (source_backup_id, source_service_id, \
             target_service_id, mode, status, phase, parameter_overrides, log_id, attempt, \
             error_message, created_by, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, 'failed', 'failed', '{}', 'restore-log', 1, \
             'restore failed', $5, $6, $6) RETURNING id";
        let restore = |backup_id: i32, target: Option<i32>, mode: &'static str, minutes: i64| {
            let db = db.clone();
            let created_at = minutes_ago(minutes);
            async move {
                exec(
                    &db,
                    restore_sql,
                    vec![
                        backup_id.into(),
                        visible_service.into(),
                        target.into(),
                        mode.into(),
                        operator.into(),
                        created_at.into(),
                    ],
                )
                .await
            }
        };
        // Every restore runs onto the visible service.
        let own_restore = restore(own_backup, None, "in_place", 50).await;
        let hidden_restore = restore(hidden_backup, None, "in_place", 40).await;
        let shared_restore = restore(shared_backup, None, "in_place", 30).await;
        let ownerless_restore = restore(ownerless_backup, None, "in_place", 20).await;
        // A clone of the visible backup whose new service lives in the
        // hidden project.
        let hidden_clone = restore(own_backup, Some(hidden_service), "new_service", 10).await;

        let service_under_test = OperationsService::new(db.clone());
        let kind_query = |kind| OperationsQuery::normalize(None, None, None, Some(kind), None);
        let listed_ids = |page: OperationsPage| -> Vec<String> {
            page.operations.into_iter().map(|op| op.id).collect()
        };

        let regular = OperationsScope::Projects {
            hidden_project_ids: vec![hidden],
        };
        let regular_restores = service_under_test
            .list_operations(&kind_query(OperationKind::Restore), &regular, all_access())
            .await
            .expect("list restores for a regular principal");
        assert_eq!(
            listed_ids(regular_restores.clone()),
            vec![format!("restore:{own_restore}")],
            "restores of hidden-producer, shared, ownerless backups and hidden clones must be excluded"
        );
        assert_eq!(regular_restores.total, 1);
        assert_eq!(
            regular_restores.operations[0].failure_reason.as_deref(),
            Some("restore failed")
        );

        // A deployment token for the visible project gets the same answer.
        let token = OperationsScope::SingleProject {
            project_id: visible,
        };
        let token_restores = service_under_test
            .list_operations(&kind_query(OperationKind::Restore), &token, all_access())
            .await
            .expect("list restores for a project token");
        assert_eq!(
            listed_ids(token_restores),
            vec![format!("restore:{own_restore}")]
        );

        // Backups of several services stay hidden unless every producer is
        // visible; the control-plane backup is administrator-only.
        let regular_backups = service_under_test
            .list_operations(&kind_query(OperationKind::Backup), &regular, all_access())
            .await
            .expect("list backups for a regular principal");
        assert_eq!(
            listed_ids(regular_backups),
            vec![format!("backup:{own_backup}")]
        );

        // An instance administrator sees every restore and backup.
        let admin_restores = service_under_test
            .list_operations(
                &kind_query(OperationKind::Restore),
                &OperationsScope::Instance,
                all_access(),
            )
            .await
            .expect("list restores for an administrator");
        assert_eq!(
            listed_ids(admin_restores),
            vec![
                format!("restore:{hidden_clone}"),
                format!("restore:{ownerless_restore}"),
                format!("restore:{shared_restore}"),
                format!("restore:{hidden_restore}"),
                format!("restore:{own_restore}"),
            ]
        );
        let admin_backups = service_under_test
            .list_operations(
                &kind_query(OperationKind::Backup),
                &OperationsScope::Instance,
                all_access(),
            )
            .await
            .expect("list backups for an administrator");
        assert_eq!(admin_backups.total, 4);
    }
}
