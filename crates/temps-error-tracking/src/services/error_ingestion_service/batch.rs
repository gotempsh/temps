// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Storing a batch of error events in one transaction, with a fixed number
//! of statements however many events it holds.
//!
//! The spool digester used to store each event in a transaction of its own:
//! about a dozen round trips an event, and every event of a group waiting
//! for the group's row lock. A batch now takes its locks, looks up its
//! duplicates and groups, inserts its events and counts them with
//! set-based statements. The guarantees are the per-event path's:
//!
//! - **Dedup.** The same advisory lock per SDK event id, then one lookup of
//!   the stored receipts (and of events stored before receipts existed) for
//!   the whole batch. A repeat inside the batch is a duplicate of its first
//!   occurrence.
//! - **Grouping.** The same advisory lock per fingerprint, then the groups,
//!   locked in id order and followed through a merge, as one event locks
//!   one. An event whose fingerprint has no group yet is stored alone first,
//!   through the per-event path (similarity, ownership); the rest of its
//!   group then joins the batch.
//! - **Order.** Event ids are taken in one statement and handed out in the
//!   batch's order, which is the spool's.
//! - **Counting.** An open (`unresolved`) group is counted once for all its
//!   events: an event never changes its status. A resolved or ignored group
//!   is counted event by event, in order, because one event can reopen it.
//! - **Environments.** One statement records the environments the batch's
//!   groups were seen in and says which are new.
//!
//! Anything the batch cannot place (a group deleted between its lookup and
//! its lock) is stored alone after the batch commits.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseBackend, EntityTrait, Set, Statement, TransactionTrait};
use serde_json::json;
use temps_entities::error_events;

use super::{
    error_event_model, is_transaction_abort, receive_time, sdk_event_id, ErrorIngestionService,
    IngestedError,
};
use crate::services::group_environments;
use crate::services::group_workflow::count_event::count_event_in_group;
use crate::services::types::{CreateErrorEventData, ErrorTrackingError};

/// Most rows of one multi-row event insert, so a statement stays far
/// inside Postgres' bind-parameter limit.
const INSERT_ROWS: usize = 64;

/// How a batch's rows are split into inserts: the largest power of two
/// that fits, at most [`INSERT_ROWS`]. Every distinct row count is a
/// distinct statement each pooled connection prepares and caches; this way
/// there are seven, not one per batch size, and an insert of 200 rows is
/// four statements.
fn insert_chunks(rows: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    let mut start = 0;
    std::iter::from_fn(move || {
        let left = rows - start;
        if left == 0 {
            return None;
        }
        let size = 1 << left.min(INSERT_ROWS).ilog2();
        let range = start..start + size;
        start += size;
        Some(range)
    })
}

/// An event ready to store: its data and the fingerprints it is grouped by.
pub(in crate::services) struct PreparedEvent {
    pub data: CreateErrorEventData,
    pub fingerprint: String,
    pub previous_fingerprint: Option<String>,
}

/// What became of each event of a batch, in the batch's order.
pub(in crate::services) type BatchResults = Vec<Result<IngestedError, ErrorTrackingError>>;

/// A batch that failed as a whole, with the events it had already committed
/// (by position in the batch) when it failed.
pub(in crate::services) struct BatchFailure {
    pub committed: Vec<(usize, IngestedError)>,
    pub error: ErrorTrackingError,
}

impl std::fmt::Debug for BatchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchFailure")
            .field("committed", &self.committed.len())
            .field("error", &self.error)
            .finish()
    }
}

/// A stored event an SDK event id already names.
struct StoredIdentity {
    group_id: i32,
    environment_id: Option<i32>,
    deployment_id: Option<i32>,
}

/// What the batch transaction decided for one pending event.
enum Placed {
    Done(Result<IngestedError, ErrorTrackingError>),
    /// A repeat, inside the batch, of the pending event at this position.
    RepeatOf(usize),
    /// To store alone, after the batch.
    Alone,
}

/// Let the first event, in the batch's order, of a group in an environment be
/// the one that reached it. An event with a new fingerprint is stored ahead of
/// the others and can join a group they are in; one at a time, the earlier
/// event would have come first. The event that created its group stays.
fn reach_in_order(
    events: &[PreparedEvent],
    results: &mut [Option<Result<IngestedError, ErrorTrackingError>>],
) {
    let mut first: HashMap<(i32, i32), usize> = HashMap::new();
    for (index, event) in events.iter().enumerate() {
        let (Some(environment_id), Some(Some(Ok(outcome)))) =
            (event.data.environment_id, results.get_mut(index))
        else {
            continue;
        };
        if !outcome.inserted {
            continue;
        }
        let earliest = *first
            .entry((outcome.group_id, environment_id))
            .or_insert(index);
        if earliest == index || outcome.created || !outcome.reached_environment {
            continue;
        }
        outcome.reached_environment = false;
        if let Some(Some(Ok(outcome))) = results.get_mut(earliest) {
            outcome.reached_environment = true;
        }
    }
}

struct BatchOutcome {
    placed: Vec<(usize, Placed)>,
    refresh: Option<DateTime<Utc>>,
}

impl ErrorIngestionService {
    /// Store `events` and say, per event and in order, what became of it.
    ///
    /// An `Err` means the batch failed as a whole and nothing of the
    /// transaction was stored; a database error from an event stored alone
    /// fails the batch the same way, so the caller can tell an outage from
    /// one bad event and retry. Every event carries an identity (an SDK id or
    /// a dedup key), so a retried batch stores nothing twice.
    ///
    /// A failure can come after some events were committed: a new group's
    /// first event is stored alone before the batch, and events the batch
    /// could not place are stored alone after it. Those events are dedup'd
    /// on the retry, which then never reports them as stored, so the failure
    /// carries their outcomes for the caller to finish (ownership, alerts,
    /// automatic issues) now.
    pub(in crate::services) async fn process_batch(
        &self,
        events: Vec<PreparedEvent>,
    ) -> Result<BatchResults, Box<BatchFailure>> {
        let mut results: Vec<Option<Result<IngestedError, ErrorTrackingError>>> =
            (0..events.len()).map(|_| None).collect();
        let stored = self.process_batch_into(&events, &mut results).await;
        reach_in_order(&events, &mut results);
        match stored {
            Ok(()) => Ok(results
                .into_iter()
                .map(|result| result.unwrap_or(Err(ErrorTrackingError::GroupNotFound)))
                .collect()),
            Err(error) => Err(Box::new(BatchFailure {
                committed: results
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, result)| match result {
                        Some(Ok(outcome)) if outcome.inserted => Some((index, outcome)),
                        _ => None,
                    })
                    .collect(),
                error,
            })),
        }
    }

    async fn process_batch_into(
        &self,
        events: &[PreparedEvent],
        results: &mut [Option<Result<IngestedError, ErrorTrackingError>>],
    ) -> Result<(), ErrorTrackingError> {
        let mut observed = HashSet::new();
        for event in events {
            let data = &event.data;
            if observed.insert((data.project_id, data.release_version.clone())) {
                self.releases
                    .observe(
                        data.project_id,
                        data.release_version.as_deref(),
                        data.deployment_id,
                    )
                    .await?;
            }
        }

        // The first event with an SDK id is the one stored; a later one with
        // the same id is its duplicate, settled from it at the end. Chosen
        // before new groups are seeded, so a later duplicate with a new
        // fingerprint is never stored ahead of the first.
        let mut first_with_id: HashMap<(i32, String), usize> = HashMap::new();
        let mut early_repeats = Vec::new();
        for (index, event) in events.iter().enumerate() {
            if let Some(id) = sdk_event_id(&event.data) {
                match first_with_id.entry((event.data.project_id, id)) {
                    std::collections::hash_map::Entry::Occupied(first) => {
                        let first_data = &events[*first.get()].data;
                        if first_data.environment_id != event.data.environment_id
                            || first_data.deployment_id != event.data.deployment_id
                        {
                            // The id is the first event's: another scope may
                            // not reuse it.
                            results[index] = Some(Err(scope_conflict()));
                        } else {
                            early_repeats.push((index, *first.get()));
                        }
                    }
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(index);
                    }
                }
            }
        }
        let is_repeat: HashSet<usize> = early_repeats
            .iter()
            .map(|(index, _)| *index)
            .chain((0..events.len()).filter(|index| results[*index].is_some()))
            .collect();

        // An event whose fingerprint has no group yet creates it alone.
        let known = self.known_fingerprints(events).await?;
        let mut seeded = HashSet::new();
        for (index, event) in events.iter().enumerate() {
            if is_repeat.contains(&index) {
                continue;
            }
            let project_id = event.data.project_id;
            let has_group = known.contains(&(project_id, event.fingerprint.clone()))
                || event
                    .previous_fingerprint
                    .as_ref()
                    .is_some_and(|previous| known.contains(&(project_id, previous.clone())));
            if has_group || !seeded.insert((project_id, event.fingerprint.clone())) {
                continue;
            }
            results[index] = Some(self.store_alone(event).await?);
        }

        let pending: Vec<usize> = (0..events.len())
            .filter(|index| results[*index].is_none() && !is_repeat.contains(index))
            .collect();
        let mut alone = Vec::new();
        let mut repeats = early_repeats;
        if !pending.is_empty() {
            let mut attempt = 0_u32;
            let outcome = loop {
                match self.batch_once(events, &pending).await {
                    Err(error) if attempt < 4 && is_transaction_abort(&error) => {
                        self.chunk_range.store(None);
                        attempt += 1;
                        tracing::debug!(attempt, "Retrying aborted error ingestion batch");
                        tokio::time::sleep(std::time::Duration::from_millis(50 << attempt)).await;
                    }
                    other => break other?,
                }
            };
            for (index, placed) in outcome.placed {
                match placed {
                    Placed::Done(result) => results[index] = Some(result),
                    Placed::RepeatOf(first) => repeats.push((index, first)),
                    Placed::Alone => alone.push(index),
                }
            }
            if let Some(at) = outcome.refresh {
                if let Some(range) = Self::lookup_chunk(self.db.as_ref(), at).await? {
                    self.chunk_range.store(Some(std::sync::Arc::new(range)));
                }
            }
            for index in alone {
                results[index] = Some(self.store_alone(&events[index]).await?);
            }
        }
        // Duplicates last, once the event each repeats is settled.
        for (index, first) in repeats {
            results[index] = Some(match &results[first] {
                Some(Ok(stored)) => Ok(IngestedError {
                    group_id: stored.group_id,
                    created: false,
                    previous_status: String::new(),
                    current_status: String::new(),
                    inserted: false,
                    event_id: None,
                    reached_environment: false,
                    owner: None,
                }),
                // The first occurrence failed: this one is tried alone.
                _ => self.store_alone(&events[index]).await?,
            });
        }
        Ok(())
    }

    /// Store one event through the per-event path. A database error fails
    /// the batch; any other error is this event's.
    async fn store_alone(
        &self,
        event: &PreparedEvent,
    ) -> Result<Result<IngestedError, ErrorTrackingError>, ErrorTrackingError> {
        match self
            .process_with_fingerprint(
                event.data.clone(),
                event.fingerprint.clone(),
                event.previous_fingerprint.clone(),
            )
            .await
        {
            Err(error @ ErrorTrackingError::Database(_)) => Err(error),
            other => Ok(other),
        }
    }

    /// The (project, fingerprint) pairs of the batch that already name a
    /// group, current or previous fingerprint alike.
    async fn known_fingerprints(
        &self,
        events: &[PreparedEvent],
    ) -> Result<HashSet<(i32, String)>, ErrorTrackingError> {
        let keys: Vec<serde_json::Value> = events
            .iter()
            .flat_map(|event| {
                std::iter::once(&event.fingerprint)
                    .chain(event.previous_fingerprint.as_ref())
                    .map(|fingerprint| json!({"p": event.data.project_id, "f": fingerprint}))
            })
            .collect();
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT DISTINCT f.project_id, f.fingerprint_hash \
                 FROM jsonb_to_recordset($1::jsonb) AS t(p int, f text) \
                 JOIN error_group_fingerprints f \
                   ON f.project_id = t.p AND f.fingerprint_hash = t.f",
                [serde_json::Value::Array(keys).into()],
            ))
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get("", "project_id")?,
                    row.try_get("", "fingerprint_hash")?,
                ))
            })
            .collect()
    }

    async fn batch_once(
        &self,
        events: &[PreparedEvent],
        pending: &[usize],
    ) -> Result<BatchOutcome, ErrorTrackingError> {
        let now = Utc::now();
        let tx = self.db.begin().await?;
        let ids: Vec<Option<String>> = pending
            .iter()
            .map(|index| sdk_event_id(&events[*index].data))
            .collect();

        // Dedup: the per-event path's lock for every id, then the stored ones.
        let mut identities = Vec::new();
        let mut locks = Vec::new();
        for (index, id) in pending.iter().zip(&ids) {
            if let Some(id) = id {
                let project_id = events[*index].data.project_id;
                identities.push(json!({"p": project_id, "k": id}));
                locks.push(json!({"p": project_id, "k": format!("sentry-event:{id}")}));
            }
        }
        let mut stored = HashMap::new();
        if !identities.is_empty() {
            lock_keys(&tx, locks).await?;
            stored = stored_identities(&tx, identities).await?;
        }

        let mut placed = Vec::with_capacity(pending.len());
        let mut first_of: HashMap<(i32, String), usize> = HashMap::new();
        let mut to_store = Vec::new();
        for (position, (index, id)) in pending.iter().zip(&ids).enumerate() {
            let data = &events[*index].data;
            let Some(id) = id else {
                to_store.push(position);
                continue;
            };
            let key = (data.project_id, id.clone());
            if let Some(identity) = stored.get(&key) {
                placed.push((*index, Placed::Done(duplicate_of(identity, data))));
            } else if let Some(first) = first_of.get(&key) {
                let first_data = &events[pending[*first]].data;
                if first_data.environment_id != data.environment_id
                    || first_data.deployment_id != data.deployment_id
                {
                    placed.push((*index, Placed::Done(Err(scope_conflict()))));
                } else {
                    placed.push((*index, Placed::RepeatOf(pending[*first])));
                }
            } else {
                first_of.insert(key, position);
                to_store.push(position);
            }
        }

        let times: Vec<DateTime<Utc>> = to_store
            .iter()
            .map(|position| receive_time(&events[pending[*position]].data, now))
            .collect();
        // The cold-chunk gate, before any group or event write. Once one
        // event took the cold lock, every chunk this batch creates is under it.
        let mut refresh = None;
        for at in &times {
            if refresh.is_some() {
                break;
            }
            if self.enter_chunk_gate(&tx, *at).await? {
                refresh = Some(*at);
            }
        }

        // Grouping: the per-event path's fingerprint locks, then the groups.
        let fingerprints: Vec<serde_json::Value> = to_store
            .iter()
            .map(|position| {
                let event = &events[pending[*position]];
                json!({"k": event.fingerprint, "p": event.data.project_id})
            })
            .collect();
        lock_keys(&tx, fingerprints).await?;
        let groups = self.groups_of(&tx, events, pending, &to_store).await?;
        let locked = lock_groups(&tx, groups.values().copied().collect()).await?;

        let mut rows = Vec::new();
        for (position, at) in to_store.iter().zip(&times) {
            let index = pending[*position];
            let event = &events[index];
            let group = groups
                .get(&(event.data.project_id, event.fingerprint.clone()))
                .and_then(|group| locked.get(group));
            match group {
                Some((group_id, _)) => rows.push((index, *group_id, *at)),
                None => placed.push((index, Placed::Alone)),
            }
        }
        if rows.is_empty() {
            tx.commit().await?;
            return Ok(BatchOutcome { placed, refresh });
        }

        let links: Vec<serde_json::Value> = rows
            .iter()
            .map(|(index, group_id, _)| {
                let event = &events[*index];
                json!({"p": event.data.project_id, "f": event.fingerprint, "g": group_id})
            })
            .collect();
        tx.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_fingerprints(project_id, fingerprint_hash, error_group_id) \
             SELECT DISTINCT t.p, t.f, t.g FROM jsonb_to_recordset($1::jsonb) AS t(p int, f text, g int) \
             ON CONFLICT DO NOTHING",
            [serde_json::Value::Array(links).into()],
        ))
        .await?;

        // Ids in the batch's order, then the rows.
        let event_ids = next_event_ids(&tx, rows.len()).await?;
        for chunk in insert_chunks(rows.len()) {
            let models = rows[chunk.clone()].iter().zip(&event_ids[chunk]).map(
                |((index, group_id, at), id)| {
                    let event = &events[*index];
                    let mut model =
                        error_event_model(&event.data, *group_id, &event.fingerprint, *at);
                    model.id = Set(*id);
                    model
                },
            );
            error_events::Entity::insert_many(models)
                .exec_without_returning(&tx)
                .await?;
        }
        let receipts: Vec<serde_json::Value> = rows
            .iter()
            .zip(&event_ids)
            .filter_map(|((index, group_id, _), event_id)| {
                let data = &events[*index].data;
                sdk_event_id(data).map(|id| {
                    json!({"p": data.project_id, "k": id, "e": data.environment_id,
                           "d": data.deployment_id, "g": group_id, "i": event_id})
                })
            })
            .collect();
        if !receipts.is_empty() {
            tx.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO error_event_source_keys(project_id, sdk_event_id, environment_id, \
                   deployment_id, error_group_id, error_event_id, received_at) \
                 SELECT t.p, t.k, t.e, t.d, t.g, t.i, NOW() \
                 FROM jsonb_to_recordset($1::jsonb) AS t(p int, k text, e int, d int, g int, i bigint) \
                 ON CONFLICT(project_id, sdk_event_id) DO UPDATE SET \
                   environment_id = EXCLUDED.environment_id, deployment_id = EXCLUDED.deployment_id, \
                   error_group_id = EXCLUDED.error_group_id, error_event_id = EXCLUDED.error_event_id, \
                   received_at = EXCLUDED.received_at",
                [serde_json::Value::Array(receipts).into()],
            ))
            .await?;
        }

        // The first event, in order, of each new (group, environment) pair is
        // the one that reached the environment.
        let mut reached = group_environments::record(
            &tx,
            rows.iter()
                .map(|(index, group_id, at)| (*group_id, events[*index].data.environment_id, *at)),
            &event_ids,
        )
        .await?;

        // Counting: open groups once, the others event by event.
        let mut open: HashMap<i32, (i32, DateTime<Utc>, DateTime<Utc>)> = HashMap::new();
        let mut status_now: HashMap<i32, String> = locked
            .values()
            .map(|(group_id, status)| (*group_id, status.clone()))
            .collect();
        for ((index, group_id, at), event_id) in rows.iter().zip(&event_ids) {
            let status = status_now.get(group_id).cloned().unwrap_or_default();
            let reached_environment = events[*index]
                .data
                .environment_id
                .is_some_and(|environment_id| reached.remove(&(*group_id, environment_id)));
            if status == "unresolved" {
                let entry = open.entry(*group_id).or_insert((0, *at, *at));
                entry.0 += 1;
                entry.1 = entry.1.min(*at);
                entry.2 = entry.2.max(*at);
                placed.push((
                    *index,
                    Placed::Done(Ok(stored_in(
                        *group_id,
                        *event_id,
                        &status,
                        &status,
                        reached_environment,
                    ))),
                ));
            } else {
                let after =
                    count_event_in_group(&tx, *group_id, &status, *at, &events[*index].data)
                        .await?;
                placed.push((
                    *index,
                    Placed::Done(Ok(stored_in(
                        *group_id,
                        *event_id,
                        &status,
                        &after,
                        reached_environment,
                    ))),
                ));
                status_now.insert(*group_id, after);
            }
        }
        if !open.is_empty() {
            let counts: Vec<serde_json::Value> = open
                .iter()
                .map(|(group_id, (n, first, last))| {
                    json!({"id": group_id, "n": n, "lo": first, "hi": last})
                })
                .collect();
            tx.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE error_groups g SET total_count = g.total_count + t.n, \
                   first_seen = LEAST(g.first_seen, t.lo), last_seen = GREATEST(g.last_seen, t.hi), \
                   updated_at = NOW() \
                 FROM jsonb_to_recordset($1::jsonb) AS t(id int, n int, lo timestamptz, hi timestamptz) \
                 WHERE g.id = t.id",
                [serde_json::Value::Array(counts).into()],
            ))
            .await?;
        }
        tx.commit().await?;
        Ok(BatchOutcome { placed, refresh })
    }

    /// The group each pending event to store belongs to, keyed by its
    /// current fingerprint, from either of its fingerprints.
    async fn groups_of<C: ConnectionTrait>(
        &self,
        tx: &C,
        events: &[PreparedEvent],
        pending: &[usize],
        to_store: &[usize],
    ) -> Result<HashMap<(i32, String), i32>, ErrorTrackingError> {
        let mut keys = Vec::new();
        for position in to_store {
            let event = &events[pending[*position]];
            keys.push(json!({"p": event.data.project_id, "f": event.fingerprint}));
            if let Some(previous) = &event.previous_fingerprint {
                keys.push(json!({"p": event.data.project_id, "f": previous}));
            }
        }
        let rows = tx
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT DISTINCT f.project_id, f.fingerprint_hash, f.error_group_id \
                 FROM jsonb_to_recordset($1::jsonb) AS t(p int, f text) \
                 JOIN error_group_fingerprints f \
                   ON f.project_id = t.p AND f.fingerprint_hash = t.f",
                [serde_json::Value::Array(keys).into()],
            ))
            .await?;
        let mut found = HashMap::new();
        for row in rows {
            let key: (i32, String) = (
                row.try_get("", "project_id")?,
                row.try_get("", "fingerprint_hash")?,
            );
            found.insert(key, row.try_get::<i32>("", "error_group_id")?);
        }
        let mut groups = HashMap::new();
        for position in to_store {
            let event = &events[pending[*position]];
            let project_id = event.data.project_id;
            // A captured message's previous key is shared by every message
            // its function sent; the per-event path checks the issue holds
            // this message before reusing it.
            let group = found
                .get(&(project_id, event.fingerprint.clone()))
                .or_else(|| {
                    event
                        .previous_fingerprint
                        .as_ref()
                        .filter(|_| !self.message_with_stack(&event.data))
                        .and_then(|previous| found.get(&(project_id, previous.clone())))
                });
            // The first event to name a new fingerprint decides its group,
            // as one at a time: the per-event path registers the fingerprint
            // for that event's group, and later events find it there.
            if let Some(group) = group {
                groups
                    .entry((project_id, event.fingerprint.clone()))
                    .or_insert(*group);
            }
        }
        Ok(groups)
    }
}

/// Take a transaction advisory lock on every `{"k": text, "p": bigint}`
/// key, the per-event path's `hashtextextended(k, p)`, in hash order so two
/// batches never wait on each other in a cycle.
async fn lock_keys<C: ConnectionTrait>(
    tx: &C,
    keys: Vec<serde_json::Value>,
) -> Result<(), ErrorTrackingError> {
    if keys.is_empty() {
        return Ok(());
    }
    tx.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT count(pg_advisory_xact_lock(h)) FROM ( \
           SELECT DISTINCT hashtextextended(t.k, t.p) AS h \
           FROM jsonb_to_recordset($1::jsonb) AS t(k text, p bigint) ORDER BY 1) s",
        [serde_json::Value::Array(keys).into()],
    ))
    .await?;
    Ok(())
}

/// The stored events the batch's SDK ids already name, from the receipts
/// of the last seven days, else from events stored before receipts existed
/// (whose receipt is then written).
async fn stored_identities<C: ConnectionTrait>(
    tx: &C,
    identities: Vec<serde_json::Value>,
) -> Result<HashMap<(i32, String), StoredIdentity>, ErrorTrackingError> {
    let identities = serde_json::Value::Array(identities);
    let rows = tx
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT s.project_id, s.sdk_event_id, s.error_group_id, s.environment_id, \
                    s.deployment_id, FALSE AS legacy, s.error_event_id, s.received_at \
             FROM jsonb_to_recordset($1::jsonb) AS t(p int, k text) \
             JOIN error_event_source_keys s ON s.project_id = t.p AND s.sdk_event_id = t.k \
             WHERE s.received_at >= NOW() - INTERVAL '7 days' \
             UNION ALL \
             SELECT t.p, t.k, e.error_group_id, e.environment_id, e.deployment_id, TRUE, \
                    e.id, e.timestamp \
             FROM jsonb_to_recordset($1::jsonb) AS t(p int, k text) \
             CROSS JOIN LATERAL ( \
               SELECT error_group_id, environment_id, deployment_id, id, timestamp \
               FROM error_events \
               WHERE project_id = t.p AND data #>> '{sentry,event_id}' = t.k \
                 AND timestamp >= NOW() - INTERVAL '7 days' \
               ORDER BY timestamp, id LIMIT 1) e \
             WHERE NOT EXISTS (SELECT 1 FROM error_event_source_keys s \
               WHERE s.project_id = t.p AND s.sdk_event_id = t.k \
                 AND s.received_at >= NOW() - INTERVAL '7 days')",
            [identities.into()],
        ))
        .await?;
    let mut stored = HashMap::new();
    let mut backfill = Vec::new();
    for row in rows {
        let project_id: i32 = row.try_get("", "project_id")?;
        let sdk_event_id: String = row.try_get("", "sdk_event_id")?;
        let identity = StoredIdentity {
            group_id: row.try_get("", "error_group_id")?,
            environment_id: row.try_get("", "environment_id")?,
            deployment_id: row.try_get("", "deployment_id")?,
        };
        if row.try_get::<bool>("", "legacy")? {
            let event_id: i64 = row.try_get("", "error_event_id")?;
            let received_at: DateTime<Utc> = row.try_get("", "received_at")?;
            backfill.push(json!({"p": project_id, "k": sdk_event_id, "e": identity.environment_id,
                "d": identity.deployment_id, "g": identity.group_id, "i": event_id, "r": received_at}));
        }
        stored.entry((project_id, sdk_event_id)).or_insert(identity);
    }
    if !backfill.is_empty() {
        tx.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_event_source_keys(project_id, sdk_event_id, environment_id, \
               deployment_id, error_group_id, error_event_id, received_at) \
             SELECT t.p, t.k, t.e, t.d, t.g, t.i, t.r FROM jsonb_to_recordset($1::jsonb) \
               AS t(p int, k text, e int, d int, g int, i bigint, r timestamptz) \
             ON CONFLICT DO NOTHING",
            [serde_json::Value::Array(backfill).into()],
        ))
        .await?;
    }
    Ok(stored)
}

/// Lock `groups` in id order, following a merge to the surviving group as
/// the per-event path does; the locked group and its status for each.
async fn lock_groups<C: ConnectionTrait>(
    tx: &C,
    groups: Vec<i32>,
) -> Result<HashMap<i32, (i32, String)>, ErrorTrackingError> {
    let mut locked = HashMap::new();
    if groups.is_empty() {
        return Ok(locked);
    }
    let lock = |ids: Vec<i32>| {
        Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id, status, merged_into_group_id FROM error_groups \
             WHERE id = ANY($1::int4[]) ORDER BY id FOR UPDATE",
            [ids.into()],
        )
    };
    let mut merged = Vec::new();
    for row in tx.query_all(lock(groups)).await? {
        let id: i32 = row.try_get("", "id")?;
        match row.try_get::<Option<i32>>("", "merged_into_group_id")? {
            Some(target) => merged.push((id, target)),
            None => {
                locked.insert(id, (id, row.try_get("", "status")?));
            }
        }
    }
    if !merged.is_empty() {
        let targets: Vec<i32> = merged.iter().map(|(_, target)| *target).collect();
        let mut statuses = HashMap::new();
        for row in tx.query_all(lock(targets)).await? {
            let id: i32 = row.try_get("", "id")?;
            statuses.insert(id, row.try_get::<String>("", "status")?);
        }
        for (id, target) in merged {
            if let Some(status) = statuses.get(&target) {
                locked.insert(id, (target, status.clone()));
            }
        }
    }
    Ok(locked)
}

/// `count` event ids from the events' sequence, ascending.
async fn next_event_ids<C: ConnectionTrait>(
    tx: &C,
    count: usize,
) -> Result<Vec<i64>, ErrorTrackingError> {
    let rows = tx
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT nextval(pg_get_serial_sequence('error_events', 'id')) AS id \
             FROM generate_series(1, $1)",
            [i32::try_from(count).unwrap_or(i32::MAX).into()],
        ))
        .await?;
    let mut ids = rows
        .into_iter()
        .map(|row| row.try_get::<i64>("", "id"))
        .collect::<Result<Vec<_>, _>>()?;
    ids.sort_unstable();
    Ok(ids)
}

fn stored_in(
    group_id: i32,
    event_id: i64,
    previous_status: &str,
    current_status: &str,
    reached_environment: bool,
) -> IngestedError {
    IngestedError {
        group_id,
        created: false,
        previous_status: previous_status.to_string(),
        current_status: current_status.to_string(),
        inserted: true,
        event_id: Some(event_id),
        reached_environment,
        owner: None,
    }
}

fn duplicate_of(
    identity: &StoredIdentity,
    data: &CreateErrorEventData,
) -> Result<IngestedError, ErrorTrackingError> {
    if identity.environment_id != data.environment_id
        || identity.deployment_id != data.deployment_id
    {
        return Err(scope_conflict());
    }
    Ok(IngestedError {
        group_id: identity.group_id,
        created: false,
        previous_status: String::new(),
        current_status: String::new(),
        inserted: false,
        event_id: None,
        reached_environment: false,
        owner: None,
    })
}

fn scope_conflict() -> ErrorTrackingError {
    ErrorTrackingError::Validation(
        "Sentry event identity conflicts with its authenticated scope".into(),
    )
}

#[cfg(test)]
mod tests;
