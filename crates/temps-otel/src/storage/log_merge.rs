// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One answer from logs that live in two stores: the ones written to
//! ClickHouse, and the ones still in PostgreSQL from before it was turned on.
//!
//! Each store returns its rows sorted, and these functions walk the two
//! sorted streams once. Memory does not depend on how many rows match.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::pin::Pin;

use futures::{Stream, StreamExt};

use super::StorageResult;
use crate::types::{LogDestination, LogRecord};

pub(crate) type RowStream<'a, T> = Pin<Box<dyn Stream<Item = StorageResult<T>> + Send + 'a>>;

/// Wait until `rows` has its first row, or its error, and return all of them.
///
/// The PostgreSQL side of a merge holds a pooled connection for as long as its
/// rows are read, so it is started only once ClickHouse has answered.
pub(crate) async fn answered<'a, T: Send + 'a>(
    mut rows: RowStream<'a, T>,
) -> StorageResult<RowStream<'a, T>> {
    let first = rows.next().await.transpose()?;
    Ok(futures::stream::iter(first.map(Ok)).chain(rows).boxed())
}

/// What a page of logs is ordered by, greatest first: the timestamp in
/// microseconds, then the Sentry SDK's own order as
/// [`crate::storage::clickhouse::logs::numeric::sort_key`]s, absent last.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LogOrderKey {
    pub timestamp_micros: i64,
    pub sentry_time: Option<String>,
    pub sentry_sequence: Option<String>,
}

/// Which rows of each store make up a page. The `new` store still receives
/// rows, which moves every later position, so its rows are named. Nothing is
/// added to the `old` one, whose part of the page is a run of positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageSplit<R> {
    pub new_rows: Vec<R>,
    pub old_offset: u64,
    pub old_limit: u64,
}

/// Find the page `offset`, `limit` of the merged order. Rows that tie go
/// `new` store first. Holds one page of row names.
pub(crate) async fn split_page<R: Send>(
    mut new: RowStream<'_, (LogOrderKey, R)>,
    mut old: RowStream<'_, LogOrderKey>,
    offset: u64,
    limit: u64,
) -> StorageResult<PageSplit<R>> {
    let mut split = PageSplit {
        new_rows: Vec::new(),
        old_offset: 0,
        old_limit: 0,
    };
    let mut next_new = new.next().await.transpose()?;
    let mut next_old = old.next().await.transpose()?;
    for position in 0..offset.saturating_add(limit) {
        let on_page = position >= offset;
        let from_new = match (&next_new, &next_old) {
            (None, None) => break,
            (Some((new, _)), Some(old)) if new < old => None,
            _ => next_new.take(),
        };
        if let Some((_, row)) = from_new {
            if on_page {
                split.new_rows.push(row);
            }
            next_new = new.next().await.transpose()?;
        } else {
            if on_page {
                split.old_limit += 1;
            } else {
                split.old_offset += 1;
            }
            next_old = old.next().await.transpose()?;
        }
    }
    Ok(split)
}

/// Merge two sorted pages and keep the first `limit` rows. Rows that tie go
/// `new` store first.
pub(crate) fn merge_pages(
    new: Vec<LogRecord>,
    old: Vec<LogRecord>,
    limit: usize,
    key: fn(&LogRecord) -> LogOrderKey,
) -> Vec<LogRecord> {
    let mut merged = Vec::with_capacity(limit.min(new.len() + old.len()));
    let keyed = |records: Vec<LogRecord>| {
        records
            .into_iter()
            .map(move |record| (key(&record), record))
            .peekable()
    };
    let (mut new, mut old) = (keyed(new), keyed(old));
    while merged.len() < limit {
        let next = match (new.peek(), old.peek()) {
            (None, None) => break,
            (Some((a, _)), Some((b, _))) if a < b => old.next(),
            (None, Some(_)) => old.next(),
            (Some(_), _) => new.next(),
        };
        merged.extend(next.map(|(_, record)| record));
    }
    merged
}

/// What a destination is identified by, ordered as both stores sort their
/// groups: bytewise, absent first.
fn destination_key(
    destination: &LogDestination,
) -> (&Option<String>, &Option<String>, &Option<String>) {
    (&destination.host, &destination.port, &destination.address)
}

/// Ordered by how a destination list is: the most connections first, then
/// host, port and address with absent values last.
struct Ranked(LogDestination);

impl Ranked {
    fn rank(&self) -> impl Ord + '_ {
        fn absent_last(value: &Option<String>) -> (bool, &Option<String>) {
            (value.is_none(), value)
        }
        (
            Reverse(self.0.connections),
            absent_last(&self.0.host),
            absent_last(&self.0.port),
            absent_last(&self.0.address),
        )
    }
}

impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank().cmp(&other.rank())
    }
}

/// Add up the destinations of both stores and return the `limit` most used.
/// Both streams are sorted by [`destination_key`]. Holds `limit` rows.
pub(crate) async fn merge_destinations(
    mut new: RowStream<'_, LogDestination>,
    mut old: RowStream<'_, LogDestination>,
    limit: usize,
) -> StorageResult<Vec<LogDestination>> {
    // The heap's greatest element is the one ranked last, so it is the one
    // to drop.
    let mut most_used: BinaryHeap<Ranked> = BinaryHeap::new();
    let mut next_new = new.next().await.transpose()?;
    let mut next_old = old.next().await.transpose()?;
    loop {
        let destination = match (next_new.take(), next_old.take()) {
            (None, None) => break,
            (Some(a), None) => {
                next_new = new.next().await.transpose()?;
                a
            }
            (None, Some(b)) => {
                next_old = old.next().await.transpose()?;
                b
            }
            (Some(a), Some(b)) => match destination_key(&a).cmp(&destination_key(&b)) {
                Ordering::Less => {
                    next_old = Some(b);
                    next_new = new.next().await.transpose()?;
                    a
                }
                Ordering::Greater => {
                    next_new = Some(a);
                    next_old = old.next().await.transpose()?;
                    b
                }
                Ordering::Equal => {
                    next_new = new.next().await.transpose()?;
                    next_old = old.next().await.transpose()?;
                    LogDestination {
                        connections: a.connections.saturating_add(b.connections),
                        first_seen: a.first_seen.min(b.first_seen),
                        last_seen: a.last_seen.max(b.last_seen),
                        ..a
                    }
                }
            },
        };
        most_used.push(Ranked(destination));
        if most_used.len() > limit {
            most_used.pop();
        }
    }
    Ok(most_used
        .into_sorted_vec()
        .into_iter()
        .map(|Ranked(destination)| destination)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{LogSeverity, ResourceInfo};
    use chrono::{DateTime, Utc};
    use futures::stream;

    fn rows<T: Send + 'static>(rows: Vec<T>) -> RowStream<'static, T> {
        stream::iter(rows.into_iter().map(Ok)).boxed()
    }

    fn at(timestamp_micros: i64) -> LogOrderKey {
        LogOrderKey {
            timestamp_micros,
            sentry_time: None,
            sentry_sequence: None,
        }
    }

    fn record(timestamp_micros: i64, body: &str) -> LogRecord {
        let time = DateTime::from_timestamp_micros(timestamp_micros).unwrap();
        LogRecord {
            ingest_identity: None,
            project_id: Some(1),
            deployment_id: None,
            workload: None,
            resource: ResourceInfo::default(),
            timestamp: time,
            observed_timestamp: time,
            severity: LogSeverity::Info,
            severity_text: String::new(),
            body: body.into(),
            trace_id: None,
            span_id: None,
            attributes: Default::default(),
            attribute_types: Default::default(),
        }
    }

    fn key_of(record: &LogRecord) -> LogOrderKey {
        at(record.timestamp.timestamp_micros())
    }

    /// Every page of an interleaved history, whatever its size, is the page
    /// of the fully merged list.
    #[tokio::test]
    async fn every_page_is_the_same_slice_of_the_merged_order() {
        let new = [90, 80, 70, 40, 40, 10];
        let old = [85, 70, 60, 50, 40, 20, 5];
        let all: Vec<String> = merge_pages(
            new.iter()
                .map(|t| record(*t, &format!("new {t}")))
                .collect(),
            old.iter()
                .map(|t| record(*t, &format!("old {t}")))
                .collect(),
            100,
            key_of,
        )
        .into_iter()
        .map(|record| record.body)
        .collect();
        assert_eq!(all.len(), new.len() + old.len());
        assert_eq!(all[..5], ["new 90", "old 85", "new 80", "new 70", "old 70"]);

        for limit in 1..=5u64 {
            for offset in 0..=14u64 {
                let split = split_page(
                    rows(new.iter().map(|t| at(*t)).zip(0..).collect()),
                    rows(old.iter().map(|t| at(*t)).collect()),
                    offset,
                    limit,
                )
                .await
                .unwrap();
                let page: Vec<String> = merge_pages(
                    split
                        .new_rows
                        .iter()
                        .map(|row: &usize| record(new[*row], &format!("new {}", new[*row])))
                        .collect(),
                    old.iter()
                        .skip(split.old_offset as usize)
                        .take(split.old_limit as usize)
                        .map(|t| record(*t, &format!("old {t}")))
                        .collect(),
                    limit as usize,
                    key_of,
                )
                .into_iter()
                .map(|record| record.body)
                .collect();
                let expected: Vec<String> = all
                    .iter()
                    .skip(offset as usize)
                    .take(limit as usize)
                    .cloned()
                    .collect();
                assert_eq!(page, expected, "offset {offset}, limit {limit}");
            }
        }
    }

    #[test]
    fn the_sdk_order_breaks_ties_and_a_log_without_one_comes_last() {
        let with = |time: Option<&str>, sequence: Option<&str>| LogOrderKey {
            timestamp_micros: 1,
            sentry_time: time.map(Into::into),
            sentry_sequence: sequence.map(Into::into),
        };
        let mut keys = vec![
            with(None, None),
            with(Some("21"), Some("23")),
            with(Some("22"), None),
            with(Some("21"), Some("25")),
            with(Some("21"), None),
        ];
        keys.sort_by(|a, b| b.cmp(a));
        assert_eq!(
            keys,
            vec![
                with(Some("22"), None),
                with(Some("21"), Some("25")),
                with(Some("21"), Some("23")),
                with(Some("21"), None),
                with(None, None),
            ]
        );
    }

    fn destination(host: Option<&str>, connections: u64, first: i64, last: i64) -> LogDestination {
        let time = |t| DateTime::<Utc>::from_timestamp(t, 0).unwrap();
        LogDestination {
            host: host.map(Into::into),
            port: Some("443".into()),
            address: Some("192.0.2.1".into()),
            connections,
            first_seen: time(first),
            last_seen: time(last),
        }
    }

    /// `b` is not among the two most used of either store, and is the most
    /// used of both together.
    #[tokio::test]
    async fn destinations_are_ranked_after_both_stores_are_added_up() {
        let new = vec![
            destination(None, 1, 9, 9),
            destination(Some("a"), 10, 5, 6),
            destination(Some("b"), 8, 5, 6),
            destination(Some("c"), 9, 5, 6),
        ];
        let old = vec![
            destination(Some("b"), 8, 1, 2),
            destination(Some("d"), 9, 1, 2),
            destination(Some("e"), 9, 1, 2),
        ];
        let merged = merge_destinations(rows(new), rows(old), 3).await.unwrap();
        assert_eq!(
            merged,
            vec![
                destination(Some("b"), 16, 1, 6),
                destination(Some("a"), 10, 5, 6),
                destination(Some("c"), 9, 5, 6),
            ]
        );
        assert!(merge_destinations(rows(vec![]), rows(vec![]), 3)
            .await
            .unwrap()
            .is_empty());
    }
}
