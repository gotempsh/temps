// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Auto-resolve: a project can resolve issues that have had no event for a
//! number of hours, so the inbox does not fill with errors that stopped
//! weeks ago.
//!
//! The setting is `error_project_settings.auto_resolve_after_hours`, off
//! (`NULL`) by default. A background pass ([`GroupWorkflowService::run_auto_resolve`])
//! resolves, per opted-in project, unresolved groups whose `last_seen` is
//! older than the window, in batches of [`AUTO_RESOLVE_BATCH`], and stamps
//! `error_groups.status_changed_at` like any other status change. It skips a
//! group whose status was changed within the window (a person reopened it,
//! so it stays open until the window passes again; read from
//! `error_groups.status_changed_at`, set with the status), merged
//! groups, and anything that is not an error or performance issue. Each
//! resolved group gets an `auto_resolved` activity entry. A new event
//! reopens the group through the normal regression path, so regression
//! alerts fire as for any resolved issue.

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

use super::super::types::ErrorTrackingError;
use super::GroupWorkflowService;

/// Shortest window: one hour.
pub const MIN_AUTO_RESOLVE_HOURS: i32 = 1;
/// Longest window: 30 days.
pub const MAX_AUTO_RESOLVE_HOURS: i32 = 30 * 24;
/// Groups resolved per statement.
pub const AUTO_RESOLVE_BATCH: u64 = 500;
/// Batches per project per pass, so one project with a large backlog cannot
/// hold the pass; the rest are resolved on the next pass.
pub const AUTO_RESOLVE_MAX_BATCHES_PER_PROJECT: u64 = 20;
/// How often the background pass runs.
pub const AUTO_RESOLVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// A project's auto-resolve setting and its effect right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoResolveSetting {
    /// Resolve issues without an event for this many hours; `None` is off.
    pub after_hours: Option<i32>,
    /// Unresolved issues a pass would resolve now with `preview_hours`, or
    /// with `after_hours` when no preview was asked for; 0 when off.
    pub would_resolve: u64,
    /// The window `would_resolve` was counted for.
    pub preview_hours: Option<i32>,
}

/// What one background pass resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutoResolveRun {
    /// Opted-in projects looked at.
    pub projects: u64,
    /// `(project_id, group_id)` of every group resolved.
    pub resolved: Vec<(i32, i32)>,
}

/// Fails unless `hours` is a valid window.
/// Mark the resolved groups of a page that were last resolved by the
/// auto-resolve pass, in one query: the newest status entry of each says.
/// Groups resolved in a release keep that resolution.
pub(crate) async fn attach_auto_resolution<C: ConnectionTrait>(
    db: &C,
    groups: &mut [crate::services::types::ErrorGroupDomain],
) -> Result<(), ErrorTrackingError> {
    let ids: Vec<i32> = groups
        .iter()
        .filter(|group| group.status == "resolved" && group.resolution.is_none())
        .map(|group| group.id)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let rows = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT DISTINCT ON (error_group_id) error_group_id, kind, \
                    (details->>'inactive_hours')::int AS inactive_hours \
             FROM error_group_activity \
             WHERE error_group_id = ANY($1) \
               AND kind IN ('status_changed', 'auto_resolved', 'resolved_by_commit', 'regressed') \
             ORDER BY error_group_id, created_at DESC, id DESC",
            [ids.into()],
        ))
        .await?;
    let mut auto = std::collections::HashMap::new();
    for row in rows {
        let kind: String = row.try_get("", "kind")?;
        if kind == "auto_resolved" {
            let id: i32 = row.try_get("", "error_group_id")?;
            let hours: Option<i32> = row.try_get("", "inactive_hours")?;
            auto.insert(id, hours);
        }
    }
    for group in groups {
        if let Some(hours) = auto.get(&group.id) {
            group.resolution = Some(crate::services::types::GroupResolutionState {
                in_next_release: false,
                after_release_id: None,
                after_release: None,
                in_release: None,
                auto_resolved_after_hours: *hours,
            });
        }
    }
    Ok(())
}

pub fn validate_auto_resolve_hours(hours: Option<i32>) -> Result<(), ErrorTrackingError> {
    match hours {
        Some(h) if !(MIN_AUTO_RESOLVE_HOURS..=MAX_AUTO_RESOLVE_HOURS).contains(&h) => {
            Err(ErrorTrackingError::Validation(format!(
                "auto-resolve window must be between {MIN_AUTO_RESOLVE_HOURS} and \
                 {MAX_AUTO_RESOLVE_HOURS} hours, not {h}"
            )))
        }
        _ => Ok(()),
    }
}

/// Conditions selecting the groups of project `$1` a pass resolves with a
/// window of `$2` hours, for alias `g`.
///
/// A manual status change within the window is read from
/// `g.status_changed_at`, written in the same statement as the status, so a
/// pass never sees a reopened group without its guard. The activity check
/// covers changes made before that column existed.
const ELIGIBLE: &str = "g.project_id = $1 AND g.status = 'unresolved' \
     AND g.merged_into_group_id IS NULL AND g.issue_type IN ('error', 'performance') \
     AND g.last_seen < NOW() - make_interval(hours => $2::int) \
     AND (g.status_changed_at IS NULL \
          OR g.status_changed_at < NOW() - make_interval(hours => $2::int)) \
     AND NOT EXISTS (SELECT 1 FROM error_group_activity a \
         WHERE a.error_group_id = g.id AND a.kind = 'status_changed' \
           AND a.actor_user_id IS NOT NULL \
           AND a.created_at >= NOW() - make_interval(hours => $2::int))";

impl GroupWorkflowService {
    /// The project's setting and how many issues it would resolve now, or
    /// with `preview_hours` instead when given.
    pub async fn auto_resolve_setting(
        &self,
        project_id: i32,
        preview_hours: Option<i32>,
    ) -> Result<AutoResolveSetting, ErrorTrackingError> {
        validate_auto_resolve_hours(preview_hours)?;
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT p.id, s.auto_resolve_after_hours FROM projects p \
                 LEFT JOIN error_project_settings s ON s.project_id = p.id WHERE p.id = $1",
                [project_id.into()],
            ))
            .await?
            .ok_or(ErrorTrackingError::ProjectNotFound { project_id })?;
        let after_hours: Option<i32> = row.try_get("", "auto_resolve_after_hours")?;
        let window = preview_hours.or(after_hours);
        let would_resolve = match window {
            Some(hours) => self.count_auto_resolvable(project_id, hours).await?,
            None => 0,
        };
        Ok(AutoResolveSetting {
            after_hours,
            would_resolve,
            preview_hours: window,
        })
    }

    /// Change the project's setting; `None` turns auto-resolve off.
    pub async fn set_auto_resolve(
        &self,
        project_id: i32,
        after_hours: Option<i32>,
    ) -> Result<AutoResolveSetting, ErrorTrackingError> {
        validate_auto_resolve_hours(after_hours)?;
        let written = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO error_project_settings (project_id, auto_resolve_after_hours) \
                 SELECT id, $2 FROM projects WHERE id = $1 \
                 ON CONFLICT (project_id) DO UPDATE \
                 SET auto_resolve_after_hours = EXCLUDED.auto_resolve_after_hours, updated_at = NOW()",
                [project_id.into(), after_hours.into()],
            ))
            .await?;
        if written.rows_affected() == 0 {
            return Err(ErrorTrackingError::ProjectNotFound { project_id });
        }
        self.auto_resolve_setting(project_id, None).await
    }

    async fn count_auto_resolvable(
        &self,
        project_id: i32,
        hours: i32,
    ) -> Result<u64, ErrorTrackingError> {
        let count: i64 = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!("SELECT COUNT(*) AS n FROM error_groups g WHERE {ELIGIBLE}"),
                [project_id.into(), hours.into()],
            ))
            .await?
            .map(|row| row.try_get("", "n"))
            .transpose()?
            .unwrap_or(0);
        Ok(count.max(0) as u64)
    }

    /// One pass over every opted-in project. A project that fails is logged
    /// and skipped; the others still run.
    pub async fn run_auto_resolve(&self) -> Result<AutoResolveRun, ErrorTrackingError> {
        let projects = self
            .db
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT project_id, auto_resolve_after_hours FROM error_project_settings \
                 WHERE auto_resolve_after_hours IS NOT NULL ORDER BY project_id",
            ))
            .await?;
        let mut run = AutoResolveRun::default();
        for row in projects {
            let project_id: i32 = row.try_get("", "project_id")?;
            let hours: i32 = row.try_get("", "auto_resolve_after_hours")?;
            run.projects += 1;
            match self.auto_resolve_project(project_id, hours).await {
                Ok(ids) => run
                    .resolved
                    .extend(ids.into_iter().map(|id| (project_id, id))),
                Err(error) => tracing::error!(
                    project_id,
                    hours,
                    "auto-resolve of inactive error groups failed: {error}"
                ),
            }
        }
        Ok(run)
    }

    /// Resolve a project's inactive groups, oldest first, batch by batch.
    pub(crate) async fn auto_resolve_project(
        &self,
        project_id: i32,
        hours: i32,
    ) -> Result<Vec<i32>, ErrorTrackingError> {
        validate_auto_resolve_hours(Some(hours))?;
        let mut resolved = Vec::new();
        for _ in 0..AUTO_RESOLVE_MAX_BATCHES_PER_PROJECT {
            // The outer conditions are evaluated again on the locked row, so
            // a group an event touched meanwhile is left unresolved. The
            // project's setting is read again too: the sweep listed the
            // windows before it started, and one turned off or lengthened
            // since must not resolve anything under the old window.
            let ids = self
                .db
                .query_all(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    format!(
                        "WITH resolved AS ( \
                           UPDATE error_groups SET status = 'resolved', updated_at = NOW(), \
                             status_changed_at = NOW(), resolved_in_next_release = FALSE, resolved_in_release_after_id = NULL, \
                             resolved_in_release = NULL \
                           WHERE id IN (SELECT g.id FROM error_groups g WHERE {ELIGIBLE} \
                                        ORDER BY g.last_seen LIMIT $3 FOR UPDATE SKIP LOCKED) \
                             AND status = 'unresolved' \
                             AND last_seen < NOW() - make_interval(hours => $2::int) \
                             AND EXISTS (SELECT 1 FROM error_project_settings s \
                                         WHERE s.project_id = $1 \
                                           AND s.auto_resolve_after_hours = $2::int) \
                           RETURNING id, project_id) \
                         INSERT INTO error_group_activity \
                           (project_id, error_group_id, kind, actor_user_id, details) \
                         SELECT project_id, id, 'auto_resolved', NULL, \
                           jsonb_build_object('status', 'resolved', 'inactive_hours', $2::int) \
                         FROM resolved RETURNING error_group_id"
                    ),
                    [
                        project_id.into(),
                        hours.into(),
                        (AUTO_RESOLVE_BATCH as i64).into(),
                    ],
                ))
                .await?
                .into_iter()
                .map(|row| row.try_get::<i32>("", "error_group_id"))
                .collect::<Result<Vec<i32>, _>>()?;
            let batch = ids.len() as u64;
            resolved.extend(ids);
            if batch < AUTO_RESOLVE_BATCH {
                break;
            }
        }
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_one_hour_to_thirty_days() {
        assert!(validate_auto_resolve_hours(None).is_ok());
        assert!(validate_auto_resolve_hours(Some(1)).is_ok());
        assert!(validate_auto_resolve_hours(Some(720)).is_ok());
        for hours in [0, -1, 721] {
            let error = validate_auto_resolve_hours(Some(hours)).expect_err("out of range");
            assert!(error.to_string().contains(&hours.to_string()), "{error}");
        }
    }
}
