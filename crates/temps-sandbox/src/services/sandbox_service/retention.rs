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
use sea_orm::{QueryOrder, QuerySelect, Select};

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

/// What one retention pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionPass {
    /// Sandboxes destroyed.
    pub destroyed: usize,
    /// Sandboxes left for a later pass: their node did not answer, they were
    /// resumed meanwhile, or the destroy failed.
    pub skipped: usize,
}

/// Ephemeral sandboxes stopped since before `cutoff`, oldest first.
///
/// `last_activity_at` is set when a sandbox stops (idle expiry or an explicit
/// stop) and a stopped ephemeral sandbox cannot be used, so it is when the
/// sandbox stopped. `expires_at` is checked too: a sandbox stopped early has
/// an idle deadline still ahead of it, and is kept until both are past.
pub(crate) fn stopped_ephemeral_sandboxes(cutoff: DateTime<Utc>) -> Select<sandboxes::Entity> {
    sandboxes::Entity::find()
        .filter(sandboxes::Column::Status.eq("stopped"))
        .filter(sandboxes::Column::Lifecycle.eq(SandboxLifecycle::Ephemeral.as_str()))
        .filter(sandboxes::Column::AgentRunId.is_null())
        .filter(
            sandboxes::Column::Name
                .not_like(format!("{APPLICATION_WORKSPACE_NAME_PREFIX}%").as_str()),
        )
        .filter(sandboxes::Column::LastActivityAt.lt(cutoff))
        .filter(sandboxes::Column::ExpiresAt.lt(cutoff))
        .order_by_asc(sandboxes::Column::LastActivityAt)
        .limit(RETENTION_BATCH)
}

/// Whether `row` may be destroyed by a retention pass with `cutoff`: the same
/// rule as [`stopped_ephemeral_sandboxes`], checked again on the current row
/// before destroying it.
pub(crate) fn past_retention(row: &sandboxes::Model, cutoff: DateTime<Utc>) -> bool {
    row.status == "stopped"
        && row.lifecycle == SandboxLifecycle::Ephemeral.as_str()
        && row.agent_run_id.is_none()
        && !row.name.starts_with(APPLICATION_WORKSPACE_NAME_PREFIX)
        && row.last_activity_at < cutoff
        && row.expires_at < cutoff
}

impl SandboxService {
    /// Run [`Self::destroy_expired_stopped_sandboxes`] every
    /// [`RETENTION_INTERVAL`], forever. Spawned by the plugin; a failed pass
    /// is logged and the next one runs on schedule.
    pub async fn run_stopped_sandbox_retention(&self) {
        tracing::info!(
            interval_secs = RETENTION_INTERVAL.as_secs(),
            "Stopped-sandbox retention started"
        );
        loop {
            tokio::time::sleep(RETENTION_INTERVAL).await;
            if let Err(error) = self.destroy_expired_stopped_sandboxes().await {
                tracing::error!(error = %error, "Stopped-sandbox retention pass failed");
            }
        }
    }

    /// Destroy ephemeral sandboxes stopped for longer than the retention
    /// period, at most [`RETENTION_BATCH`] per call.
    ///
    /// The policy is read from the stored settings on every pass and never
    /// assumed: when it cannot be read the pass destroys nothing.
    pub async fn destroy_expired_stopped_sandboxes(&self) -> Result<RetentionPass, SandboxError> {
        let settings = self
            .platform_config
            .get_agent_sandbox_settings()
            .await
            .map_err(|source| SandboxError::RetentionSettings { source })?;
        let Some(retention) = settings.stopped_sandbox_retention() else {
            return Ok(RetentionPass::default());
        };
        self.destroy_stopped_before(Utc::now() - retention).await
    }

    /// [`Self::destroy_expired_stopped_sandboxes`] for a given cutoff.
    pub(crate) async fn destroy_stopped_before(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<RetentionPass, SandboxError> {
        let rows = stopped_ephemeral_sandboxes(cutoff)
            .all(self.db.as_ref())
            .await?;
        let mut pass = RetentionPass::default();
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
                DestroyMode::Single {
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
            Err(error) if !temps_test_utils::docker_available().await => {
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
            .destroy_stopped_before(Utc::now() - chrono::Duration::days(7))
            .await
            .expect("retention pass");

        assert_eq!(
            pass,
            RetentionPass {
                destroyed: 1,
                skipped: 0
            }
        );
        assert_eq!(status_of(&db, &old_ephemeral).await, "destroyed");
        assert_eq!(status_of(&db, &old_workspace).await, "stopped");
        assert_eq!(status_of(&db, &recent_ephemeral).await, "stopped");
        assert_eq!(status_of(&db, &running).await, "running");
        assert_eq!(status_of(&db, &application).await, "stopped");

        // Nothing is left for a second pass.
        let again = service
            .destroy_stopped_before(Utc::now() - chrono::Duration::days(7))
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
            Err(error) if !temps_test_utils::docker_available().await => {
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
            .destroy_expired_stopped_sandboxes()
            .await
            .expect("retention pass");

        assert_eq!(pass, RetentionPass::default());
        assert_eq!(status_of(&db, &old_ephemeral).await, "stopped");
    }
}
