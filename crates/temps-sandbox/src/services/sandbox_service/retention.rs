// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Destroying ephemeral sandboxes that stayed stopped past the retention
//! period (`agent_sandbox.stopped_sandbox_retention_days`).
//!
//! The expiration sweeper only *stops* an idle sandbox (ADR-036): its files
//! survive so its owner can resume it. A stopped ephemeral sandbox cannot be
//! used, only resumed, so one nobody resumes keeps its container, home
//! volume, work directory and placement slot forever. This pass destroys
//! those once they have been stopped for the retention period.
//!
//! Never touched, whatever the setting says: workspace sandboxes (their state
//! is permanent by contract, ADR-036), AI application workspaces (managed by
//! the application API) and agent-run sandboxes (owned by their run).

use super::*;
use chrono::{DateTime, Utc};
use sea_orm::{Condition, QueryOrder, QuerySelect, Select};

/// Most sandboxes one pass destroys. The rest wait for the next pass, so a
/// first pass after an upgrade over months of stopped sandboxes does not
/// hold the loop (or a slow worker) for long.
pub(crate) const RETENTION_BATCH: u64 = 25;

/// How long destroying one sandbox on a worker may take in a retention pass.
const RETENTION_WORKER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// How often the retention pass runs. Retention is counted in days, so a
/// quarter of an hour of lateness is irrelevant, and the query stays off the
/// database the rest of the time.
pub(crate) const RETENTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Where a retention pass starts: after the `(last_activity_at, id)` of the
/// last sandbox the previous pass listed, or from the oldest when `None`.
pub type RetentionCursor = Option<(DateTime<Utc>, i32)>;

/// What one retention pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionPass {
    /// Sandboxes destroyed.
    pub destroyed: usize,
    /// Sandboxes left for a later pass: their node did not answer, they were
    /// resumed meanwhile, or the destroy failed.
    pub skipped: usize,
    /// Where the next pass starts. Set after a full batch, so sandboxes that
    /// keep failing (a worker that is down) cannot fill every batch and keep
    /// the newer ones from ever being reached; `None` once the end was
    /// reached, so the next pass starts again from the oldest and retries
    /// what was skipped.
    pub resume_after: RetentionCursor,
}

/// Ephemeral sandboxes stopped since before `cutoff`, oldest first, starting
/// after `after`.
///
/// `last_activity_at` is set when a sandbox stops (idle expiry, a pause, or
/// its VM found down) and a stopped ephemeral sandbox cannot be
/// used, so it is when the sandbox stopped. `expires_at` is checked too: a
/// sandbox stopped early has an idle deadline still ahead of it, and is kept
/// until both are past.
pub(crate) fn stopped_ephemeral_sandboxes(
    cutoff: DateTime<Utc>,
    after: RetentionCursor,
) -> Select<sandboxes::Entity> {
    let query = sandboxes::Entity::find()
        .filter(sandboxes::Column::Status.eq("stopped"))
        .filter(sandboxes::Column::Lifecycle.eq(SandboxLifecycle::Ephemeral.as_str()))
        .filter(sandboxes::Column::AgentRunId.is_null())
        .filter(
            sandboxes::Column::Name
                .not_like(format!("{APPLICATION_WORKSPACE_NAME_PREFIX}%").as_str()),
        )
        .filter(sandboxes::Column::LastActivityAt.lt(cutoff))
        .filter(sandboxes::Column::ExpiresAt.lt(cutoff));
    let query = match after {
        Some((stopped_at, id)) => query.filter(
            Condition::any()
                .add(sandboxes::Column::LastActivityAt.gt(stopped_at))
                .add(
                    Condition::all()
                        .add(sandboxes::Column::LastActivityAt.eq(stopped_at))
                        .add(sandboxes::Column::Id.gt(id)),
                ),
        ),
        None => query,
    };
    query
        .order_by_asc(sandboxes::Column::LastActivityAt)
        .order_by_asc(sandboxes::Column::Id)
        .limit(RETENTION_BATCH)
}

/// Where the pass after one that listed `rows` starts: after the last of a
/// full batch, or from the oldest again when fewer were left.
pub(crate) fn next_cursor(rows: &[sandboxes::Model]) -> RetentionCursor {
    if u64::try_from(rows.len()).unwrap_or(u64::MAX) < RETENTION_BATCH {
        return None;
    }
    rows.last().map(|row| (row.last_activity_at, row.id))
}

/// When `row` started counting toward the retention, or `None` for a sandbox
/// the retention never destroys: not stopped, a workspace, an agent run's or
/// an AI application workspace. It is the later of when the sandbox stopped
/// and its idle deadline, the same rule as [`stopped_ephemeral_sandboxes`].
pub(crate) fn retention_counted_from(row: &sandboxes::Model) -> Option<DateTime<Utc>> {
    let destroyable = row.status == "stopped"
        && row.lifecycle == SandboxLifecycle::Ephemeral.as_str()
        && row.agent_run_id.is_none()
        && !row.name.starts_with(APPLICATION_WORKSPACE_NAME_PREFIX);
    destroyable.then(|| row.last_activity_at.max(row.expires_at))
}

/// Whether `row` may be destroyed by a retention pass with `cutoff`: the same
/// rule as [`stopped_ephemeral_sandboxes`], checked again on the current row
/// before destroying it.
pub(crate) fn past_retention(row: &sandboxes::Model, cutoff: DateTime<Utc>) -> bool {
    retention_counted_from(row).is_some_and(|since| since < cutoff)
}

/// When the retention will destroy a sandbox that started counting at
/// `counted_from`: a full `retention` after that, and never before a full
/// `retention` after the retention's clock started on this instance
/// (`clock_started_at`). Passes run every [`RETENTION_INTERVAL`], so the
/// destroy happens at most that long after this time.
pub fn retention_destroys_at(
    counted_from: DateTime<Utc>,
    clock_started_at: DateTime<Utc>,
    retention: chrono::Duration,
) -> DateTime<Utc> {
    counted_from.max(clock_started_at) + retention
}

/// The event a retention destroy records instead of `destroyed`, so the
/// timeline says why the sandbox is gone.
pub(crate) const RETENTION_DESTROY_EVENT: &str = "destroyed_by_retention";

/// When the retention started counting on this instance: written by the
/// migration that introduced it, so sandboxes that existed then get a full
/// period from the upgrade. Should the row be missing, it is written now,
/// which only ever delays a destroy.
pub(crate) async fn retention_clock_started_at(
    db: &DatabaseConnection,
) -> Result<DateTime<Utc>, SandboxError> {
    use temps_entities::sandbox_retention_clock::{self as clock, CLOCK_ID};
    if let Some(row) = clock::Entity::find_by_id(CLOCK_ID).one(db).await? {
        return Ok(row.started_at);
    }
    let now = Utc::now();
    clock::Entity::insert(clock::ActiveModel {
        id: Set(CLOCK_ID),
        started_at: Set(now),
    })
    .on_conflict(
        sea_orm::sea_query::OnConflict::column(clock::Column::Id)
            .do_nothing()
            .to_owned(),
    )
    .do_nothing()
    .exec(db)
    .await?;
    // Another writer may have won the insert; its time is as good as ours.
    Ok(clock::Entity::find_by_id(CLOCK_ID)
        .one(db)
        .await?
        .map_or(now, |row| row.started_at))
}

impl SandboxService {
    /// Run [`Self::destroy_expired_stopped_sandboxes`] every
    /// [`RETENTION_INTERVAL`], forever, each pass starting where the previous
    /// one stopped. Spawned by the plugin; a failed pass is logged and the
    /// next one runs on schedule, from the oldest again.
    ///
    /// Each tick first finishes removals an earlier destroy left
    /// `removal_pending` ([`Self::finish_pending_removals`]), whatever the
    /// retention setting: user deletes and evictions leave them too.
    pub async fn run_stopped_sandbox_retention(&self) {
        tracing::info!(
            interval_secs = RETENTION_INTERVAL.as_secs(),
            "Stopped-sandbox retention started"
        );
        let mut cursor: RetentionCursor = None;
        let mut pending_cursor: super::pending_removal::PendingRemovalCursor = None;
        loop {
            tokio::time::sleep(RETENTION_INTERVAL).await;
            pending_cursor = match self.finish_pending_removals(pending_cursor).await {
                Ok(pass) => pass.resume_after,
                Err(error) => {
                    tracing::error!(error = %error, "Pending sandbox removal pass failed");
                    None
                }
            };
            cursor = match self.destroy_expired_stopped_sandboxes(cursor).await {
                Ok(pass) => pass.resume_after,
                Err(error) => {
                    tracing::error!(error = %error, "Stopped-sandbox retention pass failed");
                    None
                }
            };
        }
    }

    /// Destroy ephemeral sandboxes stopped for longer than the retention
    /// period, at most [`RETENTION_BATCH`] per call, starting after `after`.
    ///
    /// The policy is read from the stored settings on every pass and never
    /// assumed: when it cannot be read the pass destroys nothing.
    pub async fn destroy_expired_stopped_sandboxes(
        &self,
        after: RetentionCursor,
    ) -> Result<RetentionPass, SandboxError> {
        let settings = self
            .platform_config
            .get_agent_sandbox_settings()
            .await
            .map_err(|source| SandboxError::RetentionSettings { source })?;
        let Some(retention) = settings.stopped_sandbox_retention() else {
            return Ok(RetentionPass::default());
        };
        let cutoff = Utc::now() - retention;
        // Nothing is destroyed until a full period has passed since the
        // retention started counting on this instance: a sandbox stopped
        // long before the upgrade gets the whole period from it.
        let clock_started_at = retention_clock_started_at(self.db.as_ref()).await?;
        if clock_started_at >= cutoff {
            tracing::debug!(
                %clock_started_at,
                %cutoff,
                "Stopped-sandbox retention: still within the first period since it started counting"
            );
            return Ok(RetentionPass::default());
        }
        self.destroy_stopped_before(cutoff, after).await
    }

    /// Fill `retention_destroys_at` on the summaries the retention can
    /// destroy, from the stored setting and the retention clock (one read of
    /// each, and none when no summary qualifies). Left `None` when either
    /// cannot be read: the date is informative, and a list must still load.
    pub async fn fill_retention_deadlines(&self, summaries: &mut [SandboxSummary]) {
        if summaries.iter().all(|s| s.retention_counted_from.is_none()) {
            return;
        }
        let retention = match self.platform_config.get_agent_sandbox_settings().await {
            Ok(settings) => settings.stopped_sandbox_retention(),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "Could not read the stopped-sandbox retention; sandboxes are listed without their destroy date"
                );
                return;
            }
        };
        let Some(retention) = retention else {
            return;
        };
        let clock_started_at = match retention_clock_started_at(self.db.as_ref()).await {
            Ok(started_at) => started_at,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "Could not read when the stopped-sandbox retention started; sandboxes are listed without their destroy date"
                );
                return;
            }
        };
        for summary in summaries.iter_mut() {
            summary.retention_destroys_at = summary
                .retention_counted_from
                .map(|from| retention_destroys_at(from, clock_started_at, retention));
        }
    }

    /// [`Self::destroy_expired_stopped_sandboxes`] for a given cutoff.
    pub(crate) async fn destroy_stopped_before(
        &self,
        cutoff: DateTime<Utc>,
        after: RetentionCursor,
    ) -> Result<RetentionPass, SandboxError> {
        let rows = stopped_ephemeral_sandboxes(cutoff, after)
            .all(self.db.as_ref())
            .await?;
        let mut pass = RetentionPass {
            resume_after: next_cursor(&rows),
            ..RetentionPass::default()
        };
        for row in rows {
            if self.destroy_if_still_past_retention(row, cutoff).await {
                pass.destroyed += 1;
            } else {
                pass.skipped += 1;
            }
        }
        if pass.destroyed > 0 || pass.skipped > 0 {
            tracing::info!(
                destroyed = pass.destroyed,
                skipped = pass.skipped,
                %cutoff,
                "Destroyed ephemeral sandboxes stopped past the retention period"
            );
        }
        Ok(pass)
    }

    /// Destroy one listed sandbox, unless it changed since it was listed.
    /// Holds the sandbox's start lock, so a resume cannot start it while it
    /// is being destroyed; a resume that was waiting finds it destroyed.
    async fn destroy_if_still_past_retention(
        &self,
        listed: sandboxes::Model,
        cutoff: DateTime<Utc>,
    ) -> bool {
        let _start = self.lock_start(&listed.public_id).await;
        let current = match sandboxes::Entity::find_by_id(listed.id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(row)) => row,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(
                    sandbox_id = %listed.public_id,
                    error = %error,
                    "Stopped-sandbox retention: could not re-read the sandbox; trying it next pass"
                );
                return false;
            }
        };
        if !past_retention(&current, cutoff) {
            return false;
        }
        let public_id = current.public_id.clone();
        let stopped_at = current.last_activity_at;
        match self
            .destroy_row(
                current,
                false,
                DestroyMode::Retention {
                    worker_deadline: RETENTION_WORKER_DEADLINE,
                },
            )
            .await
        {
            Ok(outcome) => {
                tracing::info!(
                    sandbox_id = %public_id,
                    %stopped_at,
                    container = ?outcome,
                    "Destroyed an ephemeral sandbox stopped past the retention period"
                );
                true
            }
            Err(error) => {
                tracing::warn!(
                    sandbox_id = %public_id,
                    error = %error,
                    "Stopped-sandbox retention: could not destroy the sandbox; trying it next pass"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    use temps_test_utils::TestDatabase;

    const OWNER: i32 = 5301;

    fn row(lifecycle: &str, status: &str, stopped_days_ago: i64) -> sandboxes::Model {
        let stopped = Utc::now() - chrono::Duration::days(stopped_days_ago);
        sandboxes::Model {
            id: 1,
            node_id: None,
            public_id: "sbx_0000000000000001".to_string(),
            user_id: Some(OWNER),
            agent_run_id: None,
            name: "temps-sandbox-0000000000000001".to_string(),
            status: status.to_string(),
            image: None,
            work_dir: "/workspace".to_string(),
            timeout_secs: 3000,
            metadata: None,
            backend: None,
            created_at: stopped - chrono::Duration::hours(1),
            last_activity_at: stopped,
            expires_at: stopped,
            preview_password_hash: None,
            preview_password_hint: None,
            preview_access: Default::default(),
            preview_allowed_cidrs: Vec::new(),
            public_access: Default::default(),
            egress_policy: Default::default(),
            egress_recording: false,
            lifecycle: lifecycle.to_string(),
            project_id: None,
            source_repo_url: None,
        }
    }

    #[test]
    fn only_ephemeral_sandboxes_stopped_before_the_cutoff_are_past_retention() {
        let cutoff = Utc::now() - chrono::Duration::days(7);
        assert!(past_retention(&row("ephemeral", "stopped", 30), cutoff));
        assert!(
            !past_retention(&row("workspace", "stopped", 30), cutoff),
            "a workspace's state is permanent"
        );
        assert!(!past_retention(&row("ephemeral", "running", 30), cutoff));
        assert!(!past_retention(&row("ephemeral", "destroyed", 30), cutoff));
        assert!(
            !past_retention(&row("ephemeral", "stopped", 3), cutoff),
            "stopped for less than the retention period"
        );
        let mut early_stop = row("ephemeral", "stopped", 30);
        early_stop.expires_at = Utc::now();
        assert!(
            !past_retention(&early_stop, cutoff),
            "its idle deadline is not past the cutoff yet"
        );
        let mut agent_run = row("ephemeral", "stopped", 30);
        agent_run.agent_run_id = Some(4);
        assert!(!past_retention(&agent_run, cutoff), "owned by its run");
        let mut application = row("ephemeral", "stopped", 30);
        application.name = format!("{APPLICATION_WORKSPACE_NAME_PREFIX}app_1");
        assert!(
            !past_retention(&application, cutoff),
            "managed by the application API"
        );
    }

    #[test]
    fn retention_defaults_to_a_week_and_zero_keeps_stopped_sandboxes() {
        let mut settings = temps_config::AgentSandboxSettings::default();
        assert_eq!(
            settings.stopped_sandbox_retention(),
            Some(chrono::Duration::days(7))
        );
        settings.stopped_sandbox_retention_days = Some(0);
        assert_eq!(settings.stopped_sandbox_retention(), None);
        settings.stopped_sandbox_retention_days = Some(30);
        assert_eq!(
            settings.stopped_sandbox_retention(),
            Some(chrono::Duration::days(30))
        );
    }

    async fn insert(
        db: &TestDatabase,
        id: i32,
        lifecycle: &str,
        status: &str,
        name: Option<&str>,
        stopped_days_ago: i64,
    ) -> String {
        let public_id = format!("sbx_{id:016x}");
        let name = name
            .map(str::to_string)
            .unwrap_or_else(|| format!("temps-sandbox-{id:016x}"));
        db.connection()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO sandboxes (id, public_id, name, user_id, status, lifecycle, \
                 backend, timeout_secs, created_at, last_activity_at, expires_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, 'docker', 3000, \
                 now() - make_interval(days => $7) - interval '1 hour', \
                 now() - make_interval(days => $7), now() - make_interval(days => $7))",
                [
                    id.into(),
                    public_id.clone().into(),
                    name.into(),
                    OWNER.into(),
                    status.into(),
                    lifecycle.into(),
                    i32::try_from(stopped_days_ago).expect("days").into(),
                ],
            ))
            .await
            .expect("insert sandbox");
        public_id
    }

    /// Sandboxes whose worker does not answer: the registry cannot reach
    /// their node, so destroying them fails and their rows are kept.
    struct NodeDown {
        node_id: i32,
        sandboxes: std::collections::HashSet<i32>,
    }

    #[async_trait::async_trait]
    impl crate::services::registry::SandboxNodeLookup for NodeDown {
        async fn node_of(
            &self,
            sandbox_id: i32,
        ) -> Result<Option<i32>, temps_agent_core::error::AgentError> {
            if self.sandboxes.contains(&sandbox_id) {
                return Err(
                    temps_agent_core::error::AgentError::SandboxNodeUnavailable {
                        node_id: self.node_id,
                        node_name: "worker-down".to_string(),
                        reason: "it did not answer".to_string(),
                    },
                );
            }
            Ok(None)
        }
    }

    /// The node row the unreachable sandboxes point at.
    async fn unreachable_worker(db: &TestDatabase) -> i32 {
        db.connection()
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
                 labels, capacity) VALUES ('worker-down', 'x', 'https://127.0.0.1:9', \
                 '10.0.0.9', 'worker', 'offline', '{}', '{}') RETURNING id",
            ))
            .await
            .expect("insert node")
            .expect("node id")
            .try_get::<i32>("", "id")
            .expect("id")
    }

    async fn status_of(db: &TestDatabase, public_id: &str) -> String {
        sandboxes::Entity::find()
            .filter(sandboxes::Column::PublicId.eq(public_id))
            .one(db.connection())
            .await
            .expect("query")
            .expect("row")
            .status
    }

    /// The reported case: an ephemeral sandbox with a 50-minute timeout,
    /// stopped months ago, is destroyed; a workspace stopped as long ago, an
    /// ephemeral sandbox stopped recently, a running one and an application
    /// workspace are left exactly as they were.
    #[tokio::test]
    async fn a_pass_destroys_only_ephemeral_sandboxes_stopped_past_retention() {
        let db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            // Skipped only without any database to run on; a configured
            // external database that fails to prepare fails the test.
            Err(error)
                if !temps_test_utils::external_database_configured()
                    && !temps_test_utils::docker_available().await =>
            {
                eprintln!("Docker unavailable, skipping retention test: {error}");
                return;
            }
            Err(error) => panic!("the test database could not be prepared: {error}"),
        };
        db.connection()
            .execute_unprepared(&format!(
                "INSERT INTO users (id, name, email) VALUES ({OWNER}, 'Owner', 'owner@example.com')"
            ))
            .await
            .expect("seed user");
        let old_ephemeral = insert(&db, 1, "ephemeral", "stopped", None, 150).await;
        let old_workspace = insert(&db, 2, "workspace", "stopped", None, 150).await;
        let recent_ephemeral = insert(&db, 3, "ephemeral", "stopped", None, 2).await;
        let running = insert(&db, 4, "ephemeral", "running", None, 150).await;
        let application = insert(
            &db,
            5,
            "ephemeral",
            "stopped",
            Some(&format!("{APPLICATION_WORKSPACE_NAME_PREFIX}app_5")),
            150,
        )
        .await;

        let service = super::super::tests::preview_test_service_with_db(db.connection_arc());
        let pass = service
            .destroy_stopped_before(Utc::now() - chrono::Duration::days(7), None)
            .await
            .expect("retention pass");

        assert_eq!(
            pass,
            RetentionPass {
                destroyed: 1,
                skipped: 0,
                resume_after: None,
            }
        );
        assert_eq!(status_of(&db, &old_ephemeral).await, "destroyed");
        assert_eq!(status_of(&db, &old_workspace).await, "stopped");
        assert_eq!(status_of(&db, &recent_ephemeral).await, "stopped");
        assert_eq!(status_of(&db, &running).await, "running");
        assert_eq!(status_of(&db, &application).await, "stopped");

        // Nothing is left for a second pass.
        let again = service
            .destroy_stopped_before(Utc::now() - chrono::Duration::days(7), None)
            .await
            .expect("second pass");
        assert_eq!(again, RetentionPass::default());
    }

    /// Retention set to zero means "keep stopped sandboxes": the pass reads
    /// the stored setting and destroys nothing.
    #[tokio::test]
    async fn zero_retention_destroys_nothing() {
        let db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            // Skipped only without any database to run on; a configured
            // external database that fails to prepare fails the test.
            Err(error)
                if !temps_test_utils::external_database_configured()
                    && !temps_test_utils::docker_available().await =>
            {
                eprintln!("Docker unavailable, skipping retention test: {error}");
                return;
            }
            Err(error) => panic!("the test database could not be prepared: {error}"),
        };
        db.connection()
            .execute_unprepared(&format!(
                "INSERT INTO users (id, name, email) VALUES ({OWNER}, 'Owner', 'owner@example.com'); \
                 INSERT INTO settings (id, data, created_at, updated_at) VALUES \
                   (1, '{{\"agent_sandbox\": {{\"stopped_sandbox_retention_days\": 0}}}}', \
                    now(), now()) \
                 ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data"
            ))
            .await
            .expect("seed user and settings");
        let old_ephemeral = insert(&db, 1, "ephemeral", "stopped", None, 150).await;

        let service = super::super::tests::preview_test_service_with_db(db.connection_arc());
        let pass = service
            .destroy_expired_stopped_sandboxes(None)
            .await
            .expect("retention pass");

        assert_eq!(pass, RetentionPass::default());
        assert_eq!(status_of(&db, &old_ephemeral).await, "stopped");
    }

    #[test]
    fn the_cursor_moves_on_after_a_full_batch_and_wraps_otherwise() {
        let batch = usize::try_from(RETENTION_BATCH).expect("batch");
        let rows: Vec<_> = (0..batch)
            .map(|i| {
                let mut row = row("ephemeral", "stopped", 30);
                row.id = i32::try_from(i).expect("id") + 1;
                row
            })
            .collect();
        let last = rows.last().expect("rows");
        assert_eq!(next_cursor(&rows), Some((last.last_activity_at, last.id)));
        assert_eq!(next_cursor(&rows[..batch - 1]), None);
        assert_eq!(next_cursor(&[]), None);
    }

    /// A full batch of sandboxes on a worker that is down is skipped. The
    /// next pass starts after them, so a newer sandbox on a healthy host is
    /// still destroyed. The skipped ones are `removal_pending` (their worker
    /// may still remove them): they are no longer the retention's, and the
    /// pending-removal pass retries them, leaving them pending while the
    /// worker stays down.
    #[tokio::test]
    async fn sandboxes_that_keep_failing_do_not_hold_back_newer_ones() {
        let db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            // Skipped only without any database to run on; a configured
            // external database that fails to prepare fails the test.
            Err(error)
                if !temps_test_utils::external_database_configured()
                    && !temps_test_utils::docker_available().await =>
            {
                eprintln!("Docker unavailable, skipping retention test: {error}");
                return;
            }
            Err(error) => panic!("the test database could not be prepared: {error}"),
        };
        db.connection()
            .execute_unprepared(&format!(
                "INSERT INTO users (id, name, email) VALUES ({OWNER}, 'Owner', 'owner@example.com')"
            ))
            .await
            .expect("seed user");
        let worker = unreachable_worker(&db).await;
        let batch = i32::try_from(RETENTION_BATCH).expect("batch");
        // The oldest `batch` sandboxes live on the worker that is down.
        for id in 1..=batch {
            insert(&db, id, "ephemeral", "stopped", None, 200 - i64::from(id)).await;
        }
        db.connection()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE sandboxes SET node_id = $1",
                [worker.into()],
            ))
            .await
            .expect("place on the worker");
        let healthy = insert(&db, batch + 1, "ephemeral", "stopped", None, 30).await;

        let service = super::super::tests::preview_test_service_with_db_and_nodes(
            db.connection_arc(),
            Arc::new(NodeDown {
                node_id: worker,
                sandboxes: (1..=batch).collect(),
            }),
        );
        let cutoff = Utc::now() - chrono::Duration::days(7);
        let first = service
            .destroy_stopped_before(cutoff, None)
            .await
            .expect("first pass");
        assert_eq!(first.destroyed, 0);
        assert_eq!(first.skipped, usize::try_from(batch).expect("batch"));
        assert!(first.resume_after.is_some(), "a full batch moves on");
        assert_eq!(status_of(&db, &healthy).await, "stopped");

        let second = service
            .destroy_stopped_before(cutoff, first.resume_after)
            .await
            .expect("second pass");
        assert_eq!(second.destroyed, 1, "{second:?}");
        assert_eq!(status_of(&db, &healthy).await, "destroyed");
        assert_eq!(second.resume_after, None, "the end was reached");

        // The worker's sandboxes are now retried by the pending-removal pass,
        // not the retention.
        let third = service
            .destroy_stopped_before(cutoff, second.resume_after)
            .await
            .expect("third pass");
        assert_eq!(third, RetentionPass::default());
        let pending = service
            .finish_pending_removals(None)
            .await
            .expect("pending-removal pass");
        assert_eq!(pending.finished, 0, "{pending:?}");
        assert_eq!(
            pending.still_pending,
            usize::try_from(batch).expect("batch"),
            "{pending:?}"
        );
        assert_eq!(
            status_of(&db, "sbx_0000000000000001").await,
            row_status::REMOVAL_PENDING
        );
    }

    #[test]
    fn a_sandbox_counts_from_the_later_of_its_stop_and_its_idle_deadline() {
        let stopped = row("ephemeral", "stopped", 30);
        assert_eq!(
            retention_counted_from(&stopped),
            Some(stopped.last_activity_at)
        );
        let mut early_stop = row("ephemeral", "stopped", 30);
        early_stop.expires_at = early_stop.last_activity_at + chrono::Duration::days(2);
        assert_eq!(
            retention_counted_from(&early_stop),
            Some(early_stop.expires_at)
        );
        assert_eq!(
            retention_counted_from(&row("ephemeral", "running", 30)),
            None
        );
        assert_eq!(
            retention_counted_from(&row("workspace", "stopped", 30)),
            None
        );
    }

    /// A sandbox stopped long before the retention started counting gets a
    /// whole period from that moment; one stopped after it counts from its
    /// own stop.
    #[test]
    fn the_destroy_date_is_never_within_a_period_of_the_clock_start() {
        let week = chrono::Duration::days(7);
        let clock = Utc::now() - chrono::Duration::days(1);
        let long_stopped = clock - chrono::Duration::days(150);
        assert_eq!(
            retention_destroys_at(long_stopped, clock, week),
            clock + week
        );
        let stopped_since = clock + chrono::Duration::hours(3);
        assert_eq!(
            retention_destroys_at(stopped_since, clock, week),
            stopped_since + week
        );
    }

    async fn retention_db() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => {
                db.connection()
                    .execute_unprepared(&format!(
                        "INSERT INTO users (id, name, email) VALUES ({OWNER}, 'Owner', 'owner@example.com')"
                    ))
                    .await
                    .expect("seed user");
                Some(db)
            }
            // Skipped only without any database to run on; a configured
            // external database that fails to prepare fails the test.
            Err(error)
                if !temps_test_utils::external_database_configured()
                    && !temps_test_utils::docker_available().await =>
            {
                eprintln!("Docker unavailable, skipping retention test: {error}");
                None
            }
            Err(error) => panic!("the test database could not be prepared: {error}"),
        }
    }

    async fn set_clock_days_ago(db: &TestDatabase, days: i32) {
        db.connection()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE sandbox_retention_clock SET started_at = now() - make_interval(days => $1)",
                [days.into()],
            ))
            .await
            .expect("move the retention clock");
    }

    /// The upgrade case: sandboxes stopped months before the retention was
    /// introduced are kept until a full period has passed since then, and
    /// destroyed once it has, each with an event saying why.
    #[tokio::test]
    async fn sandboxes_stopped_before_the_upgrade_get_a_full_period_from_it() {
        let Some(db) = retention_db().await else {
            return;
        };
        let old_ephemeral = insert(&db, 1, "ephemeral", "stopped", None, 150).await;
        let service = super::super::tests::preview_test_service_with_db(db.connection_arc());

        // The migration started the clock when it ran, moments ago.
        let pass = service
            .destroy_expired_stopped_sandboxes(None)
            .await
            .expect("first pass");
        assert_eq!(pass, RetentionPass::default());
        assert_eq!(status_of(&db, &old_ephemeral).await, "stopped");

        // Six days after the upgrade: still within the first period.
        set_clock_days_ago(&db, 6).await;
        let pass = service
            .destroy_expired_stopped_sandboxes(None)
            .await
            .expect("pass within the first period");
        assert_eq!(pass, RetentionPass::default());
        assert_eq!(status_of(&db, &old_ephemeral).await, "stopped");

        // A full period after the upgrade it goes, with its own event.
        set_clock_days_ago(&db, 8).await;
        let pass = service
            .destroy_expired_stopped_sandboxes(None)
            .await
            .expect("pass after the first period");
        assert_eq!(pass.destroyed, 1);
        assert_eq!(status_of(&db, &old_ephemeral).await, "destroyed");
        let event = temps_entities::sandbox_events::Entity::find()
            .filter(temps_entities::sandbox_events::Column::SandboxId.eq(1))
            .order_by_desc(temps_entities::sandbox_events::Column::Id)
            .one(db.connection())
            .await
            .expect("query events")
            .expect("an event");
        assert_eq!(event.event_type, RETENTION_DESTROY_EVENT);
        let detail = event.detail.expect("the event says from when it counted");
        assert!(detail.get("stopped_at").is_some(), "{detail}");
        assert!(detail.get("idle_deadline").is_some(), "{detail}");

        // Its owner can still read why it is gone; nobody else can, and
        // nothing that acts on a sandbox finds it.
        let events = service
            .list_events(&old_ephemeral, OWNER, 10)
            .await
            .expect("the owner reads a destroyed sandbox's timeline");
        assert_eq!(events[0].event_type, RETENTION_DESTROY_EVENT);
        assert!(matches!(
            service.list_events(&old_ephemeral, OWNER + 1, 10).await,
            Err(SandboxError::NotFound { .. })
        ));
        assert!(matches!(
            service.find_by_public_id(&old_ephemeral, OWNER).await,
            Err(SandboxError::NotFound { .. })
        ));
    }

    /// Responses say when the retention will destroy a stopped ephemeral
    /// sandbox, and nothing for one it never will.
    #[tokio::test]
    async fn summaries_carry_the_retention_destroy_date() {
        let Some(db) = retention_db().await else {
            return;
        };
        insert(&db, 1, "ephemeral", "stopped", None, 150).await;
        insert(&db, 2, "ephemeral", "stopped", None, 2).await;
        insert(&db, 3, "workspace", "stopped", None, 150).await;
        insert(&db, 4, "ephemeral", "running", None, 150).await;
        // Sandbox 1 stopped long before the clock started, sandbox 2 after.
        set_clock_days_ago(&db, 3).await;
        let clock = retention_clock_started_at(db.connection())
            .await
            .expect("clock");
        let service = super::super::tests::preview_test_service_with_db(db.connection_arc());
        let rows = sandboxes::Entity::find()
            .order_by_asc(sandboxes::Column::Id)
            .all(db.connection())
            .await
            .expect("rows");
        let mut summaries: Vec<SandboxSummary> = rows.iter().map(SandboxSummary::from).collect();

        service.fill_retention_deadlines(&mut summaries).await;

        let week = chrono::Duration::days(7);
        assert_eq!(
            summaries[0].retention_destroys_at,
            Some(clock + week),
            "stopped before the clock started: a full period from it"
        );
        assert_eq!(
            summaries[1].retention_destroys_at,
            Some(rows[1].last_activity_at + week),
            "stopped after the clock started: a period from its stop"
        );
        assert_eq!(summaries[2].retention_destroys_at, None, "a workspace");
        assert_eq!(summaries[3].retention_destroys_at, None, "running");

        // Retention off: nothing is scheduled.
        db.connection()
            .execute_unprepared(
                "INSERT INTO settings (id, data, created_at, updated_at) VALUES \
                 (1, '{\"agent_sandbox\": {\"stopped_sandbox_retention_days\": 0}}', now(), now()) \
                 ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data",
            )
            .await
            .expect("turn retention off");
        let mut summaries: Vec<SandboxSummary> = rows.iter().map(SandboxSummary::from).collect();
        service.fill_retention_deadlines(&mut summaries).await;
        assert!(summaries.iter().all(|s| s.retention_destroys_at.is_none()));
    }
}
