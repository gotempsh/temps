// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Renaming the error groups a newly uploaded mapping deobfuscates.
//!
//! A crash stored before its build's mapping keeps the obfuscated type
//! (`b: Points expired`) and so does its group. Reading the group renames
//! it, but the issue list would show the obfuscated title until someone
//! opened each issue. So an upload renames, right away, the groups whose
//! newest event is waiting for that mapping.
//!
//! Bounded: only the [`SCAN_GROUPS`] most recently seen groups of the last
//! [`WINDOW_DAYS`] days are looked at, the database picks the ones whose
//! newest event names the mapping, and [`CHUNK_GROUPS`] groups at a time
//! have their stacks read (never whole events) and are renamed in one
//! statement. A group past the bound is still renamed when it is read.

use sea_orm::{ConnectionTrait, DbBackend, DbErr, Statement};
use serde_json::Value;

use super::super::SourceMapService;
use crate::services::error_crud_service::{rename_deobfuscated_groups, DeobfuscatedRename};

/// Most recently seen groups of a project an upload looks at, at most.
const SCAN_GROUPS: i64 = 500;
/// Groups last seen longer ago than this are left to the read path.
const WINDOW_DAYS: i32 = 30;
/// Groups whose stacks are read in one query.
const CHUNK_GROUPS: usize = 25;

/// The newest event of each candidate group, as a lateral subquery over
/// `idx_error_events_group_timestamp`. `$1` is the project.
const NEWEST_EVENT: &str = "CROSS JOIN LATERAL ( \
       SELECT exception_type, data FROM error_events \
       WHERE error_group_id = g.id AND project_id = $1 \
       ORDER BY timestamp DESC LIMIT 1) e";

/// The frames of a stored event, where a missing mapping leaves its note.
const STACKS: &str = "jsonb_build_object( \
       'exception', e.data #> '{sentry,exception}', \
       'threads', e.data #> '{sentry,threads}', \
       'stacktrace', e.data #> '{sentry,stacktrace}')";

impl SourceMapService {
    /// Rename the groups whose newest event waits for the mapping `uuid`
    /// to the type it reveals. A failure is logged and leaves the groups
    /// to be renamed when read: the upload itself succeeded. The number of
    /// groups renamed.
    pub(super) async fn rename_groups_waiting_for(
        &self,
        project_id: i32,
        uuid: uuid::Uuid,
    ) -> usize {
        match self.try_rename_groups_waiting_for(project_id, uuid).await {
            Ok(renamed) => {
                if renamed > 0 {
                    tracing::info!(
                        project_id,
                        %uuid,
                        renamed,
                        "Renamed error groups deobfuscated by an uploaded ProGuard mapping"
                    );
                }
                renamed
            }
            Err(error) => {
                tracing::warn!(
                    project_id,
                    %uuid,
                    %error,
                    "Could not rename the error groups an uploaded ProGuard mapping \
                     deobfuscates; they are renamed when read"
                );
                0
            }
        }
    }

    async fn try_rename_groups_waiting_for(
        &self,
        project_id: i32,
        uuid: uuid::Uuid,
    ) -> Result<usize, DbErr> {
        // The note a frame carries while this mapping is missing (see
        // `missing_note`). A group whose type was changed since its newest
        // event (renamed, or regrouped) is not a candidate.
        let note = format!("proguard:{uuid}");
        let groups: Vec<i32> = self
            .db
            .query_all(Statement::from_sql_and_values(
                DbBackend::Postgres,
                format!(
                    "SELECT g.id FROM ( \
                       SELECT id, error_type FROM error_groups \
                       WHERE project_id = $1 \
                         AND last_seen >= NOW() - make_interval(days => $2) \
                       ORDER BY last_seen DESC LIMIT $3) g \
                     {NEWEST_EVENT} \
                     WHERE e.exception_type = g.error_type \
                       AND position($4 in {STACKS}::text) > 0"
                ),
                [
                    project_id.into(),
                    WINDOW_DAYS.into(),
                    SCAN_GROUPS.into(),
                    note.into(),
                ],
            ))
            .await?
            .into_iter()
            .map(|row| row.try_get::<i32>("", "id"))
            .collect::<Result<_, _>>()?;

        let mut renamed = 0;
        for chunk in groups.chunks(CHUNK_GROUPS) {
            let rows = self
                .db
                .query_all(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!(
                        "SELECT g.id, e.exception_type, {STACKS} AS stacks \
                         FROM (SELECT id FROM error_groups \
                               WHERE project_id = $1 AND id = ANY($2)) g \
                         {NEWEST_EVENT}"
                    ),
                    [project_id.into(), chunk.to_vec().into()],
                ))
                .await?;
            let mut renames = Vec::with_capacity(rows.len());
            for row in rows {
                let group_id: i32 = row.try_get("", "id")?;
                let stored_type: String = row.try_get("", "exception_type")?;
                let stacks: Value = row.try_get("", "stacks")?;
                let event = serde_json::json!({ "sentry": stacks });
                if let Some(revealed) = self.proguard_exception_type(project_id, &event).await {
                    renames.push(DeobfuscatedRename {
                        group_id,
                        from: stored_type,
                        to: revealed,
                    });
                }
            }
            // One statement per chunk. Only a group still carrying the
            // newest event's stored type is renamed: one renamed in between
            // keeps its name.
            renamed += rename_deobfuscated_groups(self.db.as_ref(), project_id, &renames).await?;
        }
        Ok(renamed)
    }
}
