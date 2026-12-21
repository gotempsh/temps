// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Where spilled spans live, so they can be found again (ADR-041 §7c, §8).
//!
//! A spill writes queued Cloud-bound spans back to the local span store: on a
//! disconnect, when a project returns to local storage, when its consent no
//! longer lets the spans leave as queryable data, or when they were queued
//! under a credential the link no longer holds. Those spans are real and
//! local, but their timestamps fall in a window the write-mode ledger gives to
//! Cloud, and the read path serves each window from exactly one store. Without
//! a record of the placement the spans would be on disk and unreadable, and the
//! decommission signal would call the local store unneeded while it holds them.
//!
//! So every spill records the range it wrote ([`record_spill_window`]); the
//! read path treats those ranges as local segments of the ledger
//! ([`overlay_spill_windows`]); and the local span store stays required while
//! any range is within local retention ([`latest_retained_spill`]).
//!
//! A read whose window covers both a spill range and Cloud-served time is
//! clamped to the newest segment, exactly like a cutover straddle: one store
//! per answer, and the clamp is visible.

use std::collections::HashMap;

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, FromQueryResult, Statement,
};
use temps_core::DBDateTime;
use temps_entities::cloud_telemetry_write_mode::CloudTelemetryWriteMode;
use temps_entities::project_telemetry_write_intervals as write_intervals;

/// How close two spills of one project must be to extend one row rather than
/// add another. Spills arrive batch by batch; one row per episode keeps the
/// table, and every read that consults it, small.
const SPILL_EPISODE_GAP_SECONDS: i64 = 300;

/// Record that `spans` spans of `project_id`, starting at `from` and ending
/// by `to`, were written to the local span store.
///
/// Extends the project's row for an overlapping or adjacent range in place,
/// otherwise inserts one. Called **before** the spans are written locally: a
/// recorded range whose write then fails routes a short window to a store that
/// lacks those spans (they stay queued and are retried), while the opposite
/// order could leave written spans with no record and no way to read them.
pub async fn record_spill_window<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
    from: DBDateTime,
    to: DBDateTime,
    spans: i64,
) -> Result<(), DbErr> {
    let (from, to) = if to < from { (to, from) } else { (from, to) };
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "WITH extended AS ( \
             UPDATE telemetry_spill_windows \
                SET window_from = LEAST(window_from, $2), \
                    window_to = GREATEST(window_to, $3), \
                    spans = spans + $4 \
              WHERE id = ( \
                    SELECT id FROM telemetry_spill_windows \
                     WHERE project_id = $1 \
                       AND window_from <= $3 + ($5 * INTERVAL '1 second') \
                       AND window_to >= $2 - ($5 * INTERVAL '1 second') \
                     ORDER BY window_to DESC \
                     LIMIT 1) \
             RETURNING id) \
         INSERT INTO telemetry_spill_windows (project_id, window_from, window_to, spans) \
         SELECT $1, $2, $3, $4 WHERE NOT EXISTS (SELECT 1 FROM extended)",
        vec![
            project_id.into(),
            from.into(),
            to.into(),
            spans.into(),
            SPILL_EPISODE_GAP_SECONDS.into(),
        ],
    ))
    .await?;
    Ok(())
}

#[derive(Debug, FromQueryResult)]
struct SpillRange {
    project_id: i32,
    window_from: DBDateTime,
    window_to: DBDateTime,
}

/// Spill ranges of `project_ids` that overlap `from..=to`, per project. A
/// `None` bound is open on that side.
pub async fn spill_windows_overlapping(
    db: &DatabaseConnection,
    project_ids: &[i32],
    from: Option<DBDateTime>,
    to: Option<DBDateTime>,
) -> Result<HashMap<i32, Vec<(DBDateTime, DBDateTime)>>, DbErr> {
    if project_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = SpillRange::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT project_id, window_from, window_to FROM telemetry_spill_windows \
         WHERE project_id = ANY($1) \
           AND window_from <= COALESCE($3, 'infinity'::timestamptz) \
           AND window_to >= COALESCE($2, '-infinity'::timestamptz) \
         ORDER BY project_id, window_from",
        vec![project_ids.to_vec().into(), from.into(), to.into()],
    ))
    .all(db)
    .await?;
    let mut grouped: HashMap<i32, Vec<(DBDateTime, DBDateTime)>> = HashMap::new();
    for row in rows {
        grouped
            .entry(row.project_id)
            .or_default()
            .push((row.window_from, row.window_to));
    }
    Ok(grouped)
}

/// The end of the newest spill range still within `retention_days` of now:
/// while one exists, the local span store holds spans nothing else holds.
pub async fn latest_retained_spill(
    db: &DatabaseConnection,
    retention_days: u32,
) -> Result<Option<DBDateTime>, DbErr> {
    #[derive(FromQueryResult)]
    struct Latest {
        latest: Option<DBDateTime>,
    }
    Ok(Latest::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT MAX(window_to) AS latest FROM telemetry_spill_windows \
         WHERE window_to > NOW() - ($1 * INTERVAL '1 day')",
        vec![(retention_days as i64).into()],
    ))
    .one(db)
    .await?
    .and_then(|row| row.latest))
}

/// Whether any of `intervals` is Cloud-served: only then can a spill range
/// change which store answers.
pub fn any_cloud_interval(intervals: &[write_intervals::Model]) -> bool {
    intervals
        .iter()
        .any(|interval| interval.mode == CloudTelemetryWriteMode::Cloud)
}

/// The ledger with every spill range carved out of the Cloud intervals it
/// overlaps and served locally instead.
///
/// Pure, so the rule is testable without a database. Local intervals are left
/// alone (a spill inside one is already local); each Cloud interval is split
/// into the Cloud fragments around the spill ranges and a local fragment for
/// each range inside it. The result feeds the ordinary window resolution, so a
/// read inside a spill range goes to the local store, and a read spanning a
/// spill range and Cloud-served time is clamped to the newest fragment.
pub fn overlay_spill_windows(
    intervals: &[write_intervals::Model],
    spills: &[(DBDateTime, DBDateTime)],
) -> Vec<write_intervals::Model> {
    let merged = merge_ranges(spills);
    if merged.is_empty() {
        return intervals.to_vec();
    }
    let mut out = Vec::with_capacity(intervals.len() + merged.len() * 2);
    for interval in intervals {
        if interval.mode != CloudTelemetryWriteMode::Cloud {
            out.push(interval.clone());
            continue;
        }
        let end = interval.effective_to.unwrap_or(DBDateTime::MAX_UTC);
        let mut cursor = interval.effective_from;
        for (spill_from, spill_to) in &merged {
            if *spill_to < cursor || *spill_from > end {
                continue;
            }
            let local_from = (*spill_from).max(cursor);
            // A spill range includes its last span's end; ledger intervals end
            // just before the next one starts. The local stretch therefore runs
            // one tick past the range, so a read ending on that last span does
            // not touch the Cloud time after it.
            let local_to = spill_to
                .checked_add_signed(chrono::Duration::microseconds(1))
                .unwrap_or(*spill_to)
                .min(end);
            if local_from > cursor {
                out.push(fragment(
                    interval,
                    CloudTelemetryWriteMode::Cloud,
                    cursor,
                    Some(local_from),
                ));
            }
            out.push(fragment(
                interval,
                CloudTelemetryWriteMode::Local,
                local_from,
                Some(local_to),
            ));
            cursor = local_to;
        }
        if cursor < end || interval.effective_to.is_none() {
            out.push(fragment(
                interval,
                CloudTelemetryWriteMode::Cloud,
                cursor,
                interval.effective_to,
            ));
        }
    }
    out.sort_by_key(|interval| interval.effective_from);
    coalesce_adjacent(out)
}

/// Join neighbouring intervals of the same mode, so a spill range that ends
/// where the ledger already turns local reads as one local stretch rather
/// than clamping the answer at the seam between them.
fn coalesce_adjacent(sorted: Vec<write_intervals::Model>) -> Vec<write_intervals::Model> {
    let mut out: Vec<write_intervals::Model> = Vec::with_capacity(sorted.len());
    for interval in sorted {
        match out.last_mut() {
            Some(last)
                if last.mode == interval.mode
                    && last.effective_to == Some(interval.effective_from) =>
            {
                last.effective_to = interval.effective_to;
            }
            _ => out.push(interval),
        }
    }
    out
}

fn fragment(
    of: &write_intervals::Model,
    mode: CloudTelemetryWriteMode,
    from: DBDateTime,
    to: Option<DBDateTime>,
) -> write_intervals::Model {
    write_intervals::Model {
        mode,
        effective_from: from,
        effective_to: to,
        ..of.clone()
    }
}

/// Sorted, with overlapping ranges merged.
fn merge_ranges(ranges: &[(DBDateTime, DBDateTime)]) -> Vec<(DBDateTime, DBDateTime)> {
    let mut sorted: Vec<(DBDateTime, DBDateTime)> = ranges
        .iter()
        .map(|(a, b)| if b < a { (*b, *a) } else { (*a, *b) })
        .collect();
    sorted.sort();
    let mut merged: Vec<(DBDateTime, DBDateTime)> = Vec::with_capacity(sorted.len());
    for (from, to) in sorted {
        match merged.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => merged.push((from, to)),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::telemetry_write_mode::resolve_window;
    use chrono::{Duration, TimeZone, Utc};
    use temps_entities::project_telemetry_write_intervals::{
        TelemetrySignalGroup, TelemetryWriteIntervalReason,
    };

    /// The one-microsecond step past a spill range's inclusive end.
    const TICK: Duration = Duration::microseconds(1);

    fn at(hour: u32) -> DBDateTime {
        Utc.with_ymd_and_hms(2026, 12, 1, hour, 0, 0)
            .single()
            .expect("valid test instant")
    }

    fn interval(
        mode: CloudTelemetryWriteMode,
        from: DBDateTime,
        to: Option<DBDateTime>,
    ) -> write_intervals::Model {
        write_intervals::Model {
            id: 1,
            project_id: 7,
            signal_group: TelemetrySignalGroup::Spans,
            mode,
            effective_from: from,
            effective_to: to,
            reason: TelemetryWriteIntervalReason::Operator,
        }
    }

    #[test]
    fn a_read_inside_a_spill_range_of_a_cloud_interval_goes_to_the_local_store() {
        let ledger = vec![interval(CloudTelemetryWriteMode::Cloud, at(1), None)];
        let overlaid = overlay_spill_windows(&ledger, &[(at(4), at(5))]);

        let inside = resolve_window(
            &overlaid,
            at(4) + Duration::minutes(10),
            at(4) + Duration::minutes(50),
        );
        assert_eq!(inside.source, CloudTelemetryWriteMode::Local);

        let before = resolve_window(&overlaid, at(2), at(3));
        assert_eq!(before.source, CloudTelemetryWriteMode::Cloud);
        assert_eq!(before.window_clamped_at, None);

        let after = resolve_window(&overlaid, at(6), at(7));
        assert_eq!(after.source, CloudTelemetryWriteMode::Cloud);
        assert_eq!(after.window_clamped_at, None);
    }

    #[test]
    fn a_read_spanning_a_spill_and_later_cloud_time_is_clamped_visibly() {
        let ledger = vec![interval(CloudTelemetryWriteMode::Cloud, at(1), None)];
        let overlaid = overlay_spill_windows(&ledger, &[(at(4), at(5))]);

        let spanning = resolve_window(&overlaid, at(3), at(8));
        assert_eq!(spanning.source, CloudTelemetryWriteMode::Cloud);
        assert_eq!(spanning.window_clamped_at, Some(at(5) + TICK));
    }

    #[test]
    fn a_read_ending_on_the_last_spilled_span_stays_local() {
        // The range includes its last span's end, so a read that stops right
        // there must not be clamped onto the Cloud time that follows.
        let ledger = vec![interval(CloudTelemetryWriteMode::Cloud, at(1), None)];
        let overlaid = overlay_spill_windows(&ledger, &[(at(4), at(5))]);

        let exact = resolve_window(&overlaid, at(4), at(5));
        assert_eq!(exact.source, CloudTelemetryWriteMode::Local);
        assert_eq!((exact.from, exact.to), (at(4), at(5)), "the whole range");
    }

    #[test]
    fn a_spill_just_before_a_switch_to_local_extends_the_local_answer_back() {
        // The usual shape: a disconnect spills the queue's tail, then the
        // project is local from the switch on.
        let ledger = vec![
            interval(CloudTelemetryWriteMode::Cloud, at(1), Some(at(5))),
            interval(CloudTelemetryWriteMode::Local, at(5), None),
        ];
        let overlaid = overlay_spill_windows(&ledger, &[(at(4), at(5))]);

        let recent = resolve_window(&overlaid, at(3), at(8));
        assert_eq!(recent.source, CloudTelemetryWriteMode::Local);
        assert_eq!(recent.window_clamped_at, Some(at(4)));
    }

    #[test]
    fn local_intervals_and_spills_outside_cloud_time_change_nothing() {
        let ledger = vec![interval(CloudTelemetryWriteMode::Local, at(1), None)];
        assert_eq!(overlay_spill_windows(&ledger, &[(at(4), at(5))]), ledger);
        let cloud = vec![interval(CloudTelemetryWriteMode::Cloud, at(6), None)];
        let overlaid = overlay_spill_windows(&cloud, &[(at(1), at(2))]);
        assert_eq!(overlaid.len(), 1);
        assert_eq!(overlaid[0].mode, CloudTelemetryWriteMode::Cloud);
    }

    #[test]
    fn overlapping_spill_ranges_merge_into_one_local_fragment() {
        let ledger = vec![interval(CloudTelemetryWriteMode::Cloud, at(1), Some(at(9)))];
        let overlaid =
            overlay_spill_windows(&ledger, &[(at(3), at(5)), (at(4), at(6)), (at(7), at(8))]);
        let modes: Vec<(CloudTelemetryWriteMode, DBDateTime)> = overlaid
            .iter()
            .map(|fragment| (fragment.mode, fragment.effective_from))
            .collect();
        assert_eq!(
            modes,
            vec![
                (CloudTelemetryWriteMode::Cloud, at(1)),
                (CloudTelemetryWriteMode::Local, at(3)),
                (CloudTelemetryWriteMode::Cloud, at(6) + TICK),
                (CloudTelemetryWriteMode::Local, at(7)),
                (CloudTelemetryWriteMode::Cloud, at(8) + TICK),
            ]
        );
        assert!(any_cloud_interval(&ledger));
    }
}
