// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The environments an error group was seen in.
//!
//! A group is one bug, whatever environment it happens in:
//! `error_groups.environment_id` is only where it was seen first.
//! `error_group_environments` holds one row per group and environment, added
//! with the first event of the pair, so no reader scans `error_events`.
//!
//! A merge rewrites no row. The groups merged into another one keep theirs,
//! as they keep their events and counts, and readers count them for the
//! surviving group; an unmerge therefore has nothing to restore.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use serde_json::json;

use super::types::ErrorTrackingError;

/// SQL condition: the group `group_id` (a column) was seen in the
/// environment bound as `$environment`, itself or through a group merged
/// into it.
pub(crate) fn seen_in_sql(group_id: &str, environment: usize) -> String {
    format!(
        "{group_id} IN ( \
           SELECT seen.error_group_id FROM error_group_environments seen \
           WHERE seen.environment_id = ${environment} \
           UNION ALL \
           SELECT merged.merged_into_group_id FROM error_group_environments seen \
           JOIN error_groups merged ON merged.id = seen.error_group_id \
           WHERE seen.environment_id = ${environment} \
             AND merged.merged_into_group_id IS NOT NULL)"
    )
}

/// [`seen_in_sql`] as a filter of an `error_groups` query.
pub(crate) fn seen_in(environment_id: i32) -> SimpleExpr {
    Expr::cust_with_values(seen_in_sql("error_groups.id", 1), [environment_id])
}

/// Record that the groups had events in the environments, for `(group,
/// environment, time)` of each event, and return the pairs that are new: no
/// earlier event of the group, or of a group merged into it, was in that
/// environment.
///
/// Runs in the ingest transaction with the group rows locked, so of two
/// concurrent first events exactly one sees the pair as new. A known pair is
/// not written to. An environment that no longer exists is skipped rather
/// than failing the event.
pub(crate) async fn record<C: ConnectionTrait>(
    tx: &C,
    events: impl IntoIterator<Item = (i32, Option<i32>, DateTime<Utc>)>,
) -> Result<HashSet<(i32, i32)>, ErrorTrackingError> {
    let mut pairs: HashMap<(i32, i32), DateTime<Utc>> = HashMap::new();
    for (group_id, environment_id, at) in events {
        if let Some(environment_id) = environment_id {
            let first = pairs.entry((group_id, environment_id)).or_insert(at);
            *first = at.min(*first);
        }
    }
    if pairs.is_empty() {
        return Ok(HashSet::new());
    }
    let pairs = pairs
        .into_iter()
        .map(|((group_id, environment_id), at)| json!({"g": group_id, "e": environment_id, "at": at}))
        .collect();
    let rows = tx
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "WITH added AS ( \
               INSERT INTO error_group_environments (error_group_id, environment_id, first_seen) \
               SELECT t.g, t.e, t.at \
               FROM jsonb_to_recordset($1::jsonb) AS t(g int, e int, at timestamptz) \
               JOIN environments e ON e.id = t.e \
               ON CONFLICT DO NOTHING \
               RETURNING error_group_id, environment_id) \
             SELECT added.error_group_id, added.environment_id FROM added \
             WHERE NOT EXISTS ( \
               SELECT 1 FROM error_group_environments seen \
               JOIN error_groups merged ON merged.id = seen.error_group_id \
               WHERE seen.environment_id = added.environment_id \
                 AND merged.merged_into_group_id = added.error_group_id)",
            [serde_json::Value::Array(pairs).into()],
        ))
        .await?;
    rows.into_iter().map(pair).collect()
}

/// Which of the groups were seen in which of the environments, themselves or
/// through a group merged into them.
pub(crate) async fn seen_pairs<C: ConnectionTrait>(
    db: &C,
    group_ids: Vec<i32>,
    environment_ids: Vec<i32>,
) -> Result<HashSet<(i32, i32)>, ErrorTrackingError> {
    let rows = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT error_group_id, environment_id FROM error_group_environments \
             WHERE error_group_id = ANY($1) AND environment_id = ANY($2) \
             UNION \
             SELECT merged.merged_into_group_id, seen.environment_id \
             FROM error_group_environments seen \
             JOIN error_groups merged ON merged.id = seen.error_group_id \
             WHERE merged.merged_into_group_id = ANY($1) AND seen.environment_id = ANY($2)",
            [group_ids.into(), environment_ids.into()],
        ))
        .await?;
    rows.into_iter().map(pair).collect()
}

/// Whether the group was already seen in the environment when Temps began to
/// record it, so that its arrival there is no news.
pub(crate) async fn known_before_recording<C: ConnectionTrait>(
    db: &C,
    group_id: i32,
    environment_id: i32,
) -> Result<bool, ErrorTrackingError> {
    Ok(db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT 1 AS known FROM error_group_environments seen \
             JOIN error_groups g ON g.id = seen.error_group_id \
             WHERE seen.environment_id = $2 AND seen.backfilled \
               AND (g.id = $1 OR g.merged_into_group_id = $1) LIMIT 1",
            [group_id.into(), environment_id.into()],
        ))
        .await?
        .is_some())
}

/// Give a group split out of another one that group's environments.
///
/// The errors it receives from now on were already happening there, so their
/// next event is not a new issue in any of them.
pub(crate) async fn copy_to_split<C: ConnectionTrait>(
    tx: &C,
    group_id: i32,
    new_group_id: i32,
) -> Result<(), ErrorTrackingError> {
    tx.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO error_group_environments (error_group_id, environment_id, first_seen) \
         SELECT $2, environment_id, first_seen FROM error_group_environments \
         WHERE error_group_id = $1",
        [group_id.into(), new_group_id.into()],
    ))
    .await?;
    Ok(())
}

fn pair(row: sea_orm::QueryResult) -> Result<(i32, i32), ErrorTrackingError> {
    Ok((
        row.try_get("", "error_group_id")?,
        row.try_get("", "environment_id")?,
    ))
}

#[cfg(test)]
mod tests;
