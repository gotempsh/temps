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

use super::error_ingestion_service::MAX_RECEIVE_AGE_DAYS;
use super::types::ErrorTrackingError;

/// The migration that began to record environments, by its name in
/// `seaql_migrations`.
const RECORDING_BEGAN: &str = "m20261231_000001_create_error_group_environments";

/// How long after that migration a server of the earlier release may still
/// store events. It runs until the upgrade restarts it, and records nothing.
const EARLIER_SERVER_DAYS: i32 = 7;

/// How long before that migration an event stored after it can be dated: it
/// keeps the time it was received at, and the two clocks may differ.
const EARLIER_EVENT_DAYS: i32 = MAX_RECEIVE_AGE_DAYS as i32 + 1;

/// How often [`reconcile`] runs while an earlier server may be writing.
pub(crate) const RECONCILE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

/// When [`reconcile`] first runs after a start, so that a server that hands
/// over to this one has stopped.
pub(crate) const RECONCILE_DELAY: std::time::Duration = std::time::Duration::from_secs(300);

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
/// environment. `event_ids` are the rows of those same events.
///
/// Runs in the ingest transaction with the group rows locked, so of two
/// concurrent first events exactly one sees the pair as new. A known pair is
/// not written to. An environment that no longer exists is skipped rather
/// than failing the event.
pub(crate) async fn record<C: ConnectionTrait>(
    tx: &C,
    events: impl IntoIterator<Item = (i32, Option<i32>, DateTime<Utc>)>,
    event_ids: &[i64],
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
    let mut added = rows.into_iter().map(pair).collect::<Result<_, _>>()?;
    forget_known(tx, &mut added, event_ids).await?;
    Ok(added)
}

/// Take out of `added` the pairs an earlier server stored an event of after
/// the migration, for the group or one merged into it, and mark them as
/// known: it was not recorded, but it was the group's first event there. Costs a query only when a pair is new, and
/// reads events only while an earlier server may have been writing.
async fn forget_known<C: ConnectionTrait>(
    tx: &C,
    added: &mut HashSet<(i32, i32)>,
    event_ids: &[i64],
) -> Result<(), ErrorTrackingError> {
    if added.is_empty() {
        return Ok(());
    }
    let (groups, environments): (Vec<i32>, Vec<i32>) = added.iter().copied().unzip();
    let known = tx
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE error_group_environments seen SET backfilled = TRUE \
             FROM unnest($1::int[], $2::int[]) AS added(g, e), \
                  (SELECT to_timestamp(applied_at) AS at FROM seaql_migrations \
                   WHERE version = $4 \
                     AND to_timestamp(applied_at) > NOW() - make_interval(days => $5)) began \
             WHERE seen.error_group_id = added.g AND seen.environment_id = added.e \
               AND EXISTS (SELECT 1 FROM error_groups source \
                 JOIN error_events ev ON ev.error_group_id = source.id \
                 WHERE (source.id = added.g OR source.merged_into_group_id = added.g) \
                   AND ev.environment_id = added.e \
                   AND ev.timestamp >= began.at - make_interval(days => $6) \
                   AND ev.id <> ALL($3::bigint[])) \
             RETURNING seen.error_group_id, seen.environment_id",
            [
                groups.into(),
                environments.into(),
                event_ids.to_vec().into(),
                RECORDING_BEGAN.into(),
                EARLIER_SERVER_DAYS.into(),
                EARLIER_EVENT_DAYS.into(),
            ],
        ))
        .await?;
    for row in known {
        added.remove(&pair(row)?);
    }
    Ok(())
}

/// Record, as already known, the pairs of the events an earlier server stored
/// between the migration and its own restart. Returns how many there were, or
/// `None` once no earlier server can be writing any more.
///
/// An event and its pair are committed together by this server, so whatever
/// has no pair here is an earlier server's.
pub(crate) async fn reconcile<C: ConnectionTrait>(
    db: &C,
) -> Result<Option<u64>, ErrorTrackingError> {
    let began: Option<DateTime<Utc>> = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT to_timestamp(applied_at) AS at FROM seaql_migrations \
             WHERE version = $1 AND to_timestamp(applied_at) > NOW() - make_interval(days => $2)",
            [RECORDING_BEGAN.into(), EARLIER_SERVER_DAYS.into()],
        ))
        .await?
        .map(|row| row.try_get("", "at"))
        .transpose()?;
    let Some(began) = began else {
        return Ok(None);
    };
    let added = db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_environments \
               (error_group_id, environment_id, first_seen, backfilled) \
             SELECT s.error_group_id, s.environment_id, s.first_seen, TRUE \
             FROM (SELECT project_id, error_group_id, environment_id, \
                          MIN(timestamp) AS first_seen \
                   FROM error_events \
                   WHERE timestamp >= $1 AND environment_id IS NOT NULL \
                   GROUP BY project_id, error_group_id, environment_id) s \
             JOIN error_groups g ON g.id = s.error_group_id AND g.project_id = s.project_id \
             JOIN environments e ON e.id = s.environment_id AND e.project_id = s.project_id \
             WHERE NOT EXISTS (SELECT 1 FROM error_group_environments seen \
               WHERE seen.error_group_id = s.error_group_id \
                 AND seen.environment_id = s.environment_id) \
             ORDER BY s.error_group_id, s.environment_id \
             ON CONFLICT DO NOTHING",
            [(began - chrono::Duration::days(EARLIER_EVENT_DAYS.into())).into()],
        ))
        .await?
        .rows_affected();
    Ok(Some(added))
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

/// Whether the group's arrival in the environment is no news: it was split
/// from one that was announced there, or it was already there when Temps began
/// to record it. The latter says nothing about the environment the group was
/// `first` seen in: rules were always evaluated for it there, so one that
/// still waits for its minimum number of events may announce it.
pub(crate) async fn known_before_recording<C: ConnectionTrait>(
    db: &C,
    group_id: i32,
    environment_id: i32,
    first: bool,
) -> Result<bool, ErrorTrackingError> {
    Ok(db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT 1 AS known FROM error_group_environments seen \
             JOIN error_groups g ON g.id = seen.error_group_id \
             WHERE seen.environment_id = $2 \
               AND (seen.announced OR (seen.backfilled AND NOT $3)) \
               AND (g.id = $1 OR g.merged_into_group_id = $1) LIMIT 1",
            [group_id.into(), environment_id.into(), first.into()],
        ))
        .await?
        .is_some())
}

/// Give a group split out of another one that group's environments, those of
/// the groups merged into it included.
///
/// The errors it receives from now on were already happening there, so their
/// next event is not a new issue in any of them. Where the original was
/// announced before, the new group counts as announced, or a rule that waits
/// for a minimum number of events would announce the same errors again.
pub(crate) async fn copy_to_split<C: ConnectionTrait>(
    tx: &C,
    group_id: i32,
    new_group_id: i32,
) -> Result<(), ErrorTrackingError> {
    tx.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO error_group_environments \
           (error_group_id, environment_id, first_seen, backfilled, announced) \
         SELECT $2, seen.environment_id, MIN(seen.first_seen), BOOL_OR(seen.backfilled), \
           BOOL_OR(seen.announced OR EXISTS ( \
             SELECT 1 FROM error_alert_fires fired \
             JOIN error_alert_rules rule ON rule.id = fired.rule_id \
             WHERE fired.error_group_id = seen.error_group_id \
               AND rule.trigger_type = 'new_issue' \
               AND rule.environment_filter = seen.environment_id)) \
         FROM error_group_environments seen \
         JOIN error_groups source ON source.id = seen.error_group_id \
         WHERE source.id = $1 OR source.merged_into_group_id = $1 \
         GROUP BY seen.environment_id",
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
