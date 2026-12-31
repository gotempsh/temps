// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use arc_swap::ArcSwapOption;
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, FromQueryResult, Set,
    Statement, TransactionTrait,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use temps_entities::{error_events, error_groups};

use super::types::{CreateErrorEventData, ErrorTrackingError};
use crate::tokenizer::{create_embedding_from_tokens, HashTokenizer};

mod batch;
pub(super) use batch::{BatchFailure, PreparedEvent};

/// Pull a 32-hex-char OTel trace_id out of an error event's JSONB `data`
/// blob. Probes both the Sentry layout (`contexts.trace.trace_id`) and our
/// internal layout (`trace.trace_id`). Returns `None` when no valid
/// trace_id is present so the indexed column stays NULL for legacy events.
fn extract_trace_id_from_data(data: &serde_json::Value) -> Option<String> {
    fn validate(v: &serde_json::Value) -> Option<String> {
        let s = v.as_str()?.trim().to_ascii_lowercase();
        if s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit()) && s.chars().any(|c| c != '0')
        {
            Some(s)
        } else {
            None
        }
    }

    // Sentry / our internal wrapper: data.sentry.contexts.trace.trace_id
    if let Some(v) = data.pointer("/sentry/contexts/trace/trace_id") {
        if let Some(s) = validate(v) {
            return Some(s);
        }
    }
    // Top-level Sentry payload: data.contexts.trace.trace_id
    if let Some(v) = data.pointer("/contexts/trace/trace_id") {
        if let Some(s) = validate(v) {
            return Some(s);
        }
    }
    // Custom layout via TraceContext: data.trace.trace_id
    if let Some(v) = data.pointer("/trace/trace_id") {
        if let Some(s) = validate(v) {
            return Some(s);
        }
    }
    None
}

fn primary_exception(data: &CreateErrorEventData) -> Option<&super::types::ExceptionData> {
    if data.source.as_deref() == Some("sentry") {
        data.exceptions.last()
    } else {
        data.exceptions.first()
    }
}

/// Whether a Sentry event is a captured message: no exception, so the mapper
/// stands a `Message` in for one.
fn captured_message(data: &CreateErrorEventData) -> bool {
    if data.source.as_deref() != Some("sentry") {
        return false;
    }
    let sent_exception = data.raw_sentry_event.as_ref().is_some_and(|raw| {
        raw.get("exception")
            .and_then(|v| {
                v.as_array()
                    .or_else(|| v.get("values").and_then(|v| v.as_array()))
            })
            .is_some_and(|values| !values.is_empty())
    });
    !sent_exception
        && primary_exception(data).is_some_and(|exception| exception.exception_type == "Message")
}

fn sdk_fingerprint(data: &CreateErrorEventData) -> Option<Vec<&str>> {
    if data.source.as_deref() != Some("sentry") {
        return None;
    }
    let values = data
        .raw_sentry_event
        .as_ref()?
        .get("fingerprint")?
        .as_array()?;
    if values.is_empty() {
        return None;
    }
    values.iter().map(|v| v.as_str()).collect()
}

fn default_placeholder(value: &str) -> bool {
    matches!(value, "{{ default }}" | "{{default}}")
}

/// SHA-256 of `value`, hex encoded.
pub(crate) fn keyed_hex(value: &str) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(value.as_bytes());
    hex::encode(hasher.finalize())
}

/// Whether the event carries an identity a retry or a replay is
/// deduplicated by: a dedup key or a valid Sentry event id.
pub(crate) fn has_sdk_event_id(data: &CreateErrorEventData) -> bool {
    sdk_event_id(data).is_some()
}

/// How far back a spooled event's receive time is honoured. The dedup window
/// and the chunk lookups cover a week; an older time (a clock that jumped, a
/// spool restored from an old disk) is stored as the oldest allowed instead.
pub(crate) const MAX_RECEIVE_AGE_DAYS: i64 = 7;

/// The time an event is stored and counted at: when the server accepted it,
/// never in the future and never older than [`MAX_RECEIVE_AGE_DAYS`].
fn receive_time(data: &CreateErrorEventData, now: DateTime<Utc>) -> DateTime<Utc> {
    match data.received_at {
        Some(at) => at.clamp(now - chrono::Duration::days(MAX_RECEIVE_AGE_DAYS), now),
        None => now,
    }
}

fn sdk_event_id(data: &CreateErrorEventData) -> Option<String> {
    if let Some(key) = data.dedup_key.as_deref() {
        return Some(keyed_hex(&format!("dedup:{key}"))[..32].to_string());
    }
    if data.source.as_deref() != Some("sentry") {
        return None;
    }
    let id = data.raw_sentry_event.as_ref()?.get("event_id")?.as_str()?;
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) && id.bytes().any(|b| b != b'0'))
        .then(|| id.to_ascii_lowercase())
}

/// The exception type and message a group is created from, from the first
/// exception (last for Sentry chains) or else the legacy top-level fields. When the message is
/// missing (most `captureMessage` payloads and Sentry SDKs that send only an
/// event-level message), probe the raw event for a usable one so the title
/// doesn't render as the useless literal "Error: Unknown error".
///
/// The similarity lookup embeds the same text (message, else type), so an
/// incoming event is compared against what each group was embedded from.
fn group_type_and_message(error_data: &CreateErrorEventData) -> (String, Option<String>) {
    let raw_message = || extract_message_from_raw(error_data.raw_sentry_event.as_ref());
    match primary_exception(error_data) {
        Some(first_exception) => (
            first_exception.exception_type.clone(),
            first_exception
                .exception_value
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(raw_message),
        ),
        None => (
            error_data
                .exception_type
                .clone()
                .unwrap_or_else(|| "Error".to_string()),
            error_data
                .exception_value
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(raw_message),
        ),
    }
}

/// Probe a raw Sentry payload for a usable human-readable message.
///
/// SDKs that send `captureMessage()` (no exception) put the text in
/// `logentry.formatted` (the rendered string after parameter
/// substitution) or `logentry.message` (the template). SDKs sending
/// `captureException()` put it in `exception.values[0].value`. Some
/// older SDKs use the deprecated top-level `message`. We probe in
/// priority order and return the first non-empty hit.
pub fn extract_message_from_raw(raw: Option<&serde_json::Value>) -> Option<String> {
    let raw = raw?;
    let candidates = [
        "/logentry/formatted",
        "/logentry/message",
        "/message",
        "/exception/values/0/value",
        "/breadcrumbs/values/0/message",
        "/extra/message",
    ];
    for path in candidates {
        if let Some(s) = raw.pointer(path).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[derive(FromQueryResult)]
struct ErrorChunkRange {
    range_start: DateTime<Utc>,
    range_end: DateTime<Utc>,
}

pub(in crate::services) struct IngestedError {
    pub group_id: i32,
    pub created: bool,
    pub previous_status: String,
    /// The group's status after this event was counted. Equal to
    /// `previous_status` unless the event reopened the group; an ignored group
    /// whose conditions are not met yet stays `ignored` (ADR 111, D1.3).
    pub current_status: String,
    pub inserted: bool,
    /// The stored event's row ID, when this call inserted it.
    pub event_id: Option<i64>,
    /// This is the group's first event in the event's environment.
    pub reached_environment: bool,
    /// The ownership rule that matched the event creating the group.
    pub owner: Option<super::source_control::ownership::OwnershipMatch>,
}

fn is_transaction_abort(error: &ErrorTrackingError) -> bool {
    use sea_orm::{sqlx::Error as SqlxError, DbErr, RuntimeErr};
    match error {
        ErrorTrackingError::Database(
            DbErr::Exec(RuntimeErr::SqlxError(SqlxError::Database(error)))
            | DbErr::Query(RuntimeErr::SqlxError(SqlxError::Database(error))),
        ) => matches!(error.code().as_deref(), Some("40P01" | "40001")),
        _ => false,
    }
}

/// Service for ingesting and processing error events
pub struct ErrorIngestionService {
    db: Arc<DatabaseConnection>,
    tokenizer: HashTokenizer,
    // One lock-free range per service/database, never a per-project/key cache.
    chunk_range: ArcSwapOption<ErrorChunkRange>,
    /// Releases already registered for "resolve in the next release"
    /// (ADR 111, D1.5); bounded, so a release costs one statement per process.
    releases: super::group_workflow::ReleaseRegistry,
    /// Ownership rules matched when an event creates a group (ADR 111, D5).
    ownership: Option<Arc<super::source_control::ownership::OwnershipService>>,
}

impl ErrorIngestionService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            releases: super::group_workflow::ReleaseRegistry::new(db.clone()),
            db,
            tokenizer: HashTokenizer::new(10000),
            chunk_range: ArcSwapOption::empty(),
            ownership: None,
        }
    }

    /// Match ownership rules when an event creates a group.
    pub fn with_ownership(
        mut self,
        ownership: Arc<super::source_control::ownership::OwnershipService>,
    ) -> Self {
        self.ownership = Some(ownership);
        self
    }

    /// Create an embedding from error message
    fn create_embedding(&self, message: &str) -> Option<error_groups::PgVector> {
        // Tokenize the message
        let tokens = self.tokenizer.encode(message);

        // Create embedding from tokens (384 dimensions to match database)
        let embedding = create_embedding_from_tokens(&tokens, 384);

        Some(embedding)
    }

    /// Process a new error event - core entry point
    pub async fn process_error_event(
        &self,
        error_data: CreateErrorEventData,
    ) -> Result<i32, ErrorTrackingError> {
        Ok(self.process_with_outcome(error_data).await?.group_id)
    }

    pub(super) async fn process_with_outcome(
        &self,
        error_data: CreateErrorEventData,
    ) -> Result<IngestedError, ErrorTrackingError> {
        let (fingerprint, previous) = self.generate_fingerprint_versions(&error_data);
        self.process_with_fingerprint(error_data, fingerprint, previous)
            .await
    }

    /// Register a release seen outside an error event (in sessions), once
    /// per process like the releases of events (ADR 111, D3).
    pub async fn observe_release(
        &self,
        project_id: i32,
        release: &str,
        deployment_id: Option<i32>,
    ) -> Result<(), ErrorTrackingError> {
        self.releases
            .observe(project_id, Some(release), deployment_id)
            .await
    }

    /// The orchestrator may capture submitted-frame identity before symbolication.
    ///
    /// `previous_fingerprint` is the key the previous message normalizer
    /// gives, when it differs: a group keyed by it is joined, and gets the
    /// current key too.
    pub(super) async fn process_with_fingerprint(
        &self,
        error_data: CreateErrorEventData,
        fingerprint: String,
        previous_fingerprint: Option<String>,
    ) -> Result<IngestedError, ErrorTrackingError> {
        // Registered before the event's transaction so it is committed even if
        // that transaction is retried, and so the counter statement can order
        // the event's release against the one a group was resolved after.
        self.releases
            .observe(
                error_data.project_id,
                error_data.release_version.as_deref(),
                error_data.deployment_id,
            )
            .await?;
        let mut attempt = 0;
        loop {
            let result = self
                .process_once(&error_data, &fingerprint, previous_fingerprint.as_deref())
                .await;
            match &result {
                Err(error) if attempt < 4 && is_transaction_abort(error) => {
                    // Timescale's first-chunk FK creation can deadlock concurrent
                    // group inserts. PostgreSQL explicitly aborted this entire
                    // transaction, so retrying cannot duplicate an event/count.
                    // Connection/unknown-commit failures are never retried here.
                    self.chunk_range.store(None);
                    let delay = 50 * (1u64 << attempt) + u64::from(fingerprint.as_bytes()[0] % 17);
                    attempt += 1;
                    tracing::debug!(attempt, "Retrying aborted error ingestion transaction");
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
                _ => return result,
            }
        }
    }

    async fn process_once(
        &self,
        error_data: &CreateErrorEventData,
        fingerprint: &str,
        previous_fingerprint: Option<&str>,
    ) -> Result<IngestedError, ErrorTrackingError> {
        let event_time = receive_time(error_data, Utc::now());
        let tx = self.db.begin().await?;
        let source_id = sdk_event_id(error_data);
        if let Some(id) = &source_id {
            tx.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT pg_advisory_xact_lock(hashtextextended($1,$2))",
                [
                    format!("sentry-event:{id}").into(),
                    i64::from(error_data.project_id).into(),
                ],
            ))
            .await?;
            let cached=tx.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres,
                "SELECT error_group_id,environment_id,deployment_id,error_event_id,received_at FROM error_event_source_keys WHERE project_id=$1 AND sdk_event_id=$2 AND received_at >= NOW() - INTERVAL '7 days'",
                [error_data.project_id.into(),id.clone().into()])).await?;
            let needs_cache = cached.is_none();
            let previous=match cached {
                Some(row)=>Some(row),
                None=>tx.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres,
                    "SELECT error_group_id,environment_id,deployment_id,id AS error_event_id,timestamp AS received_at FROM error_events WHERE project_id=$1 AND data #>> '{sentry,event_id}'=$2 AND timestamp >= NOW() - INTERVAL '7 days' ORDER BY timestamp,id LIMIT 1",
                    [error_data.project_id.into(),id.clone().into()])).await?,
            };
            if let Some(row) = previous {
                let environment: Option<i32> = row.try_get("", "environment_id")?;
                let deployment: Option<i32> = row.try_get("", "deployment_id")?;
                if environment != error_data.environment_id
                    || deployment != error_data.deployment_id
                {
                    return Err(ErrorTrackingError::Validation(
                        "Sentry event identity conflicts with its authenticated scope".into(),
                    ));
                }
                let group_id: i32 = row.try_get("", "error_group_id")?;
                if needs_cache {
                    let record_id: i64 = row.try_get("", "error_event_id")?;
                    let received_at: DateTime<Utc> = row.try_get("", "received_at")?;
                    tx.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
                        "INSERT INTO error_event_source_keys(project_id,sdk_event_id,environment_id,deployment_id,error_group_id,error_event_id,received_at) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
                        [error_data.project_id.into(),id.clone().into(),environment.into(),deployment.into(),group_id.into(),record_id.into(),received_at.into()])).await?;
                }
                tx.commit().await?;
                return Ok(IngestedError {
                    group_id,
                    created: false,
                    previous_status: String::new(),
                    current_status: String::new(),
                    inserted: false,
                    event_id: None,
                    reached_environment: false,
                    owner: None,
                });
            }
        }
        // Acquire the cold-chunk gate BEFORE group/FK writes. Timescale clones
        // child FKs during chunk creation and needs parent table locks.
        let refresh_chunk = self.enter_chunk_gate(&tx, event_time).await?;
        // A transaction-scoped PostgreSQL lock works across instances, releases
        // on rollback, and allocates no application-side per-fingerprint state.
        // Hash collisions only serialize unrelated fingerprints, never merge them.
        tx.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtextextended($1, $2))",
            [fingerprint.into(), i64::from(error_data.project_id).into()],
        ))
        .await?;
        let mut existing = self
            .find_group_by_fingerprint_on(&tx, fingerprint, error_data.project_id)
            .await?;
        if existing.is_none() {
            if let Some(previous) = previous_fingerprint {
                // Created before the normalizer changed; the insert below
                // records the current key for it.
                existing = self
                    .find_group_by_fingerprint_on(&tx, previous, error_data.project_id)
                    .await?;
                if let Some(group_id) = existing {
                    if self.message_with_stack(error_data)
                        && !self
                            .legacy_group_holds_message(&tx, group_id, error_data)
                            .await?
                    {
                        existing = None;
                    }
                }
            }
        }
        let mut created = false;
        let mut owner = None;
        let group_id = if let Some(id) = existing {
            id
        } else {
            let (exception_type, exception_value) = group_type_and_message(error_data);
            let text = exception_value.unwrap_or_else(|| exception_type.clone());
            let similar = if error_data.source.as_deref() == Some("sentry") {
                None
            } else if let Some(embedding) = self.create_embedding(&text) {
                self.find_similar_group_by_embedding_on(
                    &tx,
                    &embedding,
                    error_data.project_id,
                    &exception_type,
                )
                .await?
            } else {
                None
            };
            match similar {
                Some(id) => id,
                None => {
                    created = true;
                    if let Some(ownership) = &self.ownership {
                        owner = ownership.match_new_group(&tx, error_data).await;
                    }
                    self.create_error_group_on(&tx, error_data, fingerprint, event_time)
                        .await?
                }
            }
        };
        let (group_id, previous_status) = Self::lock_group_following_merge(&tx, group_id).await?;
        tx.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "INSERT INTO error_group_fingerprints(project_id,fingerprint_hash,error_group_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
            [error_data.project_id.into(),fingerprint.into(),group_id.into()])).await?;
        let event_id = self
            .create_error_event_on(&tx, error_data, group_id, fingerprint, event_time)
            .await?;
        if let Some(id) = source_id {
            tx.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
                "INSERT INTO error_event_source_keys(project_id,sdk_event_id,environment_id,deployment_id,error_group_id,error_event_id,received_at) VALUES($1,$2,$3,$4,$5,$6,NOW()) ON CONFLICT(project_id,sdk_event_id) DO UPDATE SET environment_id=EXCLUDED.environment_id,deployment_id=EXCLUDED.deployment_id,error_group_id=EXCLUDED.error_group_id,error_event_id=EXCLUDED.error_event_id,received_at=EXCLUDED.received_at",
                [error_data.project_id.into(),id.into(),error_data.environment_id.into(),error_data.deployment_id.into(),group_id.into(),event_id.into()])).await?;
        }
        let reached = super::group_environments::record(
            &tx,
            [(group_id, error_data.environment_id, event_time)],
            &[event_id],
        )
        .await?;
        let current_status = super::group_workflow::count_event::count_event_in_group(
            &tx,
            group_id,
            &previous_status,
            event_time,
            error_data,
        )
        .await?;
        let observed_chunk = if refresh_chunk {
            Self::lookup_chunk(&tx, event_time).await?
        } else {
            None
        };
        tx.commit().await?;
        if let Some(range) = observed_chunk {
            self.chunk_range.store(Some(Arc::new(range)));
        }
        Ok(IngestedError {
            group_id,
            created,
            previous_status,
            current_status,
            inserted: true,
            event_id: Some(event_id),
            reached_environment: !reached.is_empty(),
            owner,
        })
    }

    /// Lock the group an event is about to be counted in, and return its id
    /// and status.
    ///
    /// The fingerprint lookup happens before the row lock, so a merge (ADR
    /// 074, D1.2) can commit in between: the alias read a moment ago then
    /// names a group that has just been merged away. Merges are one level
    /// deep (a merge target cannot itself be merged away), so following
    /// `merged_into_group_id` once reaches the surviving group, which keeps
    /// the merged group's count frozen and the survivor's count exact. The
    /// common path is the same single locking read as before.
    pub(crate) async fn lock_group_following_merge<C: ConnectionTrait>(
        tx: &C,
        group_id: i32,
    ) -> Result<(i32, String), ErrorTrackingError> {
        let row = tx
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT status, merged_into_group_id FROM error_groups WHERE id=$1 FOR UPDATE",
                [group_id.into()],
            ))
            .await?
            .ok_or(ErrorTrackingError::GroupNotFound)?;
        let merged_into: Option<i32> = row.try_get("", "merged_into_group_id")?;
        let Some(target) = merged_into else {
            return Ok((group_id, row.try_get("", "status")?));
        };
        let status: String = tx
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT status FROM error_groups WHERE id=$1 FOR UPDATE",
                [target.into()],
            ))
            .await?
            .ok_or(ErrorTrackingError::GroupNotFound)?
            .try_get("", "status")?;
        Ok((target, status))
    }

    // error_events also hash-partitions on id. A time range is warm only
    // after every space partition exists; one chunk alone is insufficient.
    async fn lookup_chunk<C: ConnectionTrait>(
        db: &C,
        at: DateTime<Utc>,
    ) -> Result<Option<ErrorChunkRange>, ErrorTrackingError> {
        Ok(ErrorChunkRange::find_by_statement(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "SELECT range_start,range_end FROM timescaledb_information.chunks WHERE hypertable_schema=current_schema() AND hypertable_name='error_events' AND range_start <= $1 AND range_end > $1 GROUP BY range_start,range_end HAVING count(*) >= COALESCE((SELECT max(num_partitions) FROM timescaledb_information.dimensions WHERE hypertable_schema=current_schema() AND hypertable_name='error_events'),1) LIMIT 1",[at.into()])).one(db).await?)
    }

    async fn enter_chunk_gate<C: ConnectionTrait>(
        &self,
        db: &C,
        at: DateTime<Utc>,
    ) -> Result<bool, ErrorTrackingError> {
        if self
            .chunk_range
            .load()
            .as_ref()
            .is_some_and(|range| at >= range.range_start && at < range.range_end)
        {
            return Ok(false);
        }
        if let Some(range) = Self::lookup_chunk(db, at).await? {
            self.chunk_range.store(Some(Arc::new(range)));
            return Ok(false);
        }
        // Shared across projects and processes, scoped to this schema. Cold
        // contenders wait without holding parent/group write locks. Steady-state
        // requests use the single cached range and never pay this query/lock.
        db.execute(Statement::from_string(DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtextextended(current_schema() || '.temps.error_events.chunk',0))")).await?;
        Ok(true)
    }

    /// Bounded indexed cleanup; a quiet instance performs no payload scans.
    pub async fn cleanup_source_keys(&self) -> Result<u64, ErrorTrackingError> {
        Ok(self.db.execute(Statement::from_string(DatabaseBackend::Postgres,
            "DELETE FROM error_event_source_keys WHERE (project_id,sdk_event_id) IN (SELECT project_id,sdk_event_id FROM error_event_source_keys WHERE received_at < NOW() - INTERVAL '7 days' ORDER BY received_at LIMIT 2000)")).await?.rows_affected())
    }

    /// Generate a fingerprint for error matching, with the current message
    /// normalizer.
    pub fn generate_fingerprint(&self, error_data: &CreateErrorEventData) -> String {
        self.fingerprint_with(error_data, NormalizerVersion::CURRENT)
    }

    /// The current fingerprint, and the one the previous message normalizer
    /// gives when it differs. Groups created before the normalizer changed
    /// are keyed by the previous one; an event matches either, so an issue
    /// does not fork on upgrade.
    pub fn generate_fingerprint_versions(
        &self,
        error_data: &CreateErrorEventData,
    ) -> (String, Option<String>) {
        let current = self.fingerprint_with(error_data, NormalizerVersion::CURRENT);
        // A captured message with a stack used to be keyed by its stack
        // alone; its existing issue keeps it when that issue holds the same
        // message (`legacy_group_holds_message`).
        let previous = if self.message_with_stack(error_data) {
            self.fingerprint_keyed(error_data, NormalizerVersion::CURRENT, false)
        } else {
            self.fingerprint_with(error_data, NormalizerVersion::V1)
        };
        let previous = (previous != current).then_some(previous);
        (current, previous)
    }

    /// Whether this is a captured message (no exception) that carries a
    /// stack, such as the calling thread's stack the Python SDK attaches.
    /// Its previous key is the stack-only key every message from the same
    /// function shared, so a match through it must be checked.
    pub(super) fn message_with_stack(&self, error_data: &CreateErrorEventData) -> bool {
        captured_message(error_data)
            && primary_exception(error_data)
                .is_some_and(|exception| self.sentry_signature(&exception.stack_trace) != "unknown")
    }

    /// Whether `group_id`, found through a message event's old stack-only
    /// key, is the issue of this same message. Different messages from one
    /// function were merged under that key; only the issue whose message
    /// normalizes like this one keeps receiving it.
    pub(super) async fn legacy_group_holds_message<C: ConnectionTrait>(
        &self,
        db: &C,
        group_id: i32,
        error_data: &CreateErrorEventData,
    ) -> Result<bool, ErrorTrackingError> {
        let row = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT message_template FROM error_groups WHERE id = $1 AND project_id = $2",
                [group_id.into(), error_data.project_id.into()],
            ))
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let held: Option<String> = row.try_get("", "message_template")?;
        let (exception_type, message) = group_type_and_message(error_data);
        let message = message.unwrap_or(exception_type);
        Ok(held.is_some_and(|held| {
            normalize_message(&held, NormalizerVersion::CURRENT)
                == normalize_message(&message, NormalizerVersion::CURRENT)
        }))
    }

    fn fingerprint_with(
        &self,
        error_data: &CreateErrorEventData,
        normalizer: NormalizerVersion,
    ) -> String {
        self.fingerprint_keyed(error_data, normalizer, true)
    }

    /// The fingerprint. A captured message is keyed by its normalized text
    /// and its stack, unless `message_keyed` is false (the key it had before).
    fn fingerprint_keyed(
        &self,
        error_data: &CreateErrorEventData,
        normalizer: NormalizerVersion,
        message_keyed: bool,
    ) -> String {
        // Use first exception for fingerprint, or fall back to legacy fields
        let (exception_type, exception_value, stack_trace) =
            if let Some(first_exception) = primary_exception(error_data) {
                (
                    first_exception.exception_type.clone(),
                    first_exception.exception_value.clone().unwrap_or_default(),
                    &first_exception.stack_trace,
                )
            } else {
                (
                    error_data.exception_type.clone().unwrap_or_default(),
                    error_data.exception_value.clone().unwrap_or_default(),
                    &error_data.stack_trace,
                )
            };

        let signature = if error_data.source.as_deref() == Some("sentry") {
            self.sentry_signature(stack_trace)
        } else {
            self.extract_stack_signature(stack_trace, 3)
        };
        let template = error_data
            .raw_sentry_event
            .as_ref()
            .and_then(|v| v.pointer("/logentry/message"))
            .and_then(|v| v.as_str())
            .unwrap_or(&exception_value);
        // An exception with a stack is keyed by its stack; a captured
        // message by its text too, or every message one function sends
        // would be one issue.
        let components = if error_data.source.as_deref() == Some("sentry")
            && signature != "unknown"
            && !(message_keyed && captured_message(error_data))
        {
            vec![exception_type, signature]
        } else {
            vec![
                exception_type,
                normalize_message(template, normalizer),
                signature,
            ]
        };
        let mut hasher = Sha256::new();
        hasher.update(components.join("||").as_bytes());
        let default = hex::encode(hasher.finalize());
        match sdk_fingerprint(error_data) {
            None => default,
            Some(values) if values.len() == 1 && default_placeholder(values[0]) => default,
            Some(values) => {
                // Length framing preserves component boundaries without a JSON
                // allocation or ambiguous delimiter joins.
                let mut hasher = Sha256::new();
                hasher.update(b"temps.sentry.fingerprint.v1\0");
                for value in values {
                    let value = if default_placeholder(value) {
                        default.as_str()
                    } else {
                        value
                    };
                    hasher.update((value.len() as u64).to_be_bytes());
                    hasher.update(value.as_bytes());
                }
                hex::encode(hasher.finalize())
            }
        }
    }

    /// The top three frames of a Sentry stack, in-app frames only when it
    /// has any, as `file:function`, or "unknown" with no usable frame.
    fn sentry_signature(&self, stack_trace: &Option<serde_json::Value>) -> String {
        let frames = stack_trace.as_ref().and_then(|v| {
            v.as_array()
                .or_else(|| v.get("frames").and_then(|v| v.as_array()))
        });
        let Some(frames) = frames else {
            return "unknown".into();
        };
        let app_only = frames
            .iter()
            .any(|v| v.get("in_app").and_then(|v| v.as_bool()) == Some(true));
        let signature = frames
            .iter()
            .rev()
            .filter(|v| !app_only || v.get("in_app").and_then(|v| v.as_bool()) == Some(true))
            .filter_map(|frame| {
                let filename = frame
                    .get("filename")
                    .or_else(|| frame.get("abs_path"))
                    .and_then(|v| v.as_str());
                let function = frame.get("function").and_then(|v| v.as_str());
                if filename.is_none() && function.is_none() {
                    return None;
                }
                Some(format!(
                    "{}:{}",
                    self.normalize_filename(filename.unwrap_or("unknown")),
                    function.unwrap_or("anonymous")
                ))
            })
            .take(3)
            .collect::<Vec<_>>()
            .join("|");
        if signature.is_empty() {
            "unknown".into()
        } else {
            signature
        }
    }

    /// Normalize error messages for consistent grouping, with the current
    /// normalizer. Replaces dynamic values (IDs, UUIDs, numbers, paths, URLs,
    /// durations, dates, MAC addresses) with placeholders.
    #[cfg(test)]
    fn normalize_error_message(&self, message: &str) -> String {
        normalize_message(message, NormalizerVersion::CURRENT)
    }

    /// Extract stack trace signature for fingerprinting
    fn extract_stack_signature(
        &self,
        stack_trace: &Option<serde_json::Value>,
        depth: usize,
    ) -> String {
        if let Some(stack) = stack_trace {
            if let Some(frames) = stack.as_array() {
                return frames
                    .iter()
                    .take(depth)
                    .filter_map(|frame| {
                        let filename = frame.get("filename")?.as_str()?;
                        let function = frame.get("function")?.as_str().unwrap_or("anonymous");
                        Some(format!(
                            "{}:{}",
                            self.normalize_filename(filename),
                            function
                        ))
                    })
                    .collect::<Vec<_>>()
                    .join("|");
            }
        }
        "unknown".to_string()
    }

    /// Normalize filenames for consistent grouping
    fn normalize_filename(&self, filename: &str) -> String {
        // Remove absolute paths, keep relative structure
        filename
            .split('/')
            .next_back()
            .unwrap_or(filename)
            .to_string()
    }

    /// Public wrapper for checking if a fingerprint already exists.
    /// Returns the group_id if found.
    pub async fn find_group_by_fingerprint_public(
        &self,
        fingerprint: &str,
        project_id: i32,
    ) -> Option<i32> {
        self.find_group_by_fingerprint(fingerprint, project_id)
            .await
            .ok()
            .flatten()
    }

    /// Find existing group by fingerprint hash within the same project
    async fn find_group_by_fingerprint(
        &self,
        fingerprint: &str,
        project_id: i32,
    ) -> Result<Option<i32>, ErrorTrackingError> {
        self.find_group_by_fingerprint_on(self.db.as_ref(), fingerprint, project_id)
            .await
    }

    async fn find_group_by_fingerprint_on<C: ConnectionTrait>(
        &self,
        db: &C,
        fingerprint: &str,
        project_id: i32,
    ) -> Result<Option<i32>, ErrorTrackingError> {
        if let Some(row)=db.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "SELECT error_group_id FROM error_group_fingerprints WHERE project_id=$1 AND fingerprint_hash=$2",
            [project_id.into(),fingerprint.into()])).await? {
            return Ok(Some(row.try_get("","error_group_id")?));
        }
        // Legacy fingerprints not yet indexed are resolved once and cached by
        // process_error_event. The lowest group ID keeps future events stable
        // without merging historical issues or changing their triage state.
        // error_events can outlive its group (compressed hypertable chunks), so
        // only a group that still exists in this project is a valid answer;
        // otherwise the caller's group lock would fail with GroupNotFound on
        // every event carrying this fingerprint.
        let row = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT e.error_group_id FROM error_events e JOIN error_groups g ON g.id=e.error_group_id AND g.project_id=e.project_id WHERE e.project_id=$1 AND e.fingerprint_hash=$2 ORDER BY e.error_group_id LIMIT 1",
                [project_id.into(), fingerprint.into()],
            ))
            .await?;
        row.map(|row| row.try_get("", "error_group_id"))
            .transpose()
            .map_err(Into::into)
    }

    /// Find similar error group using vector cosine similarity
    ///
    /// Uses pgvector's cosine distance operator (<=>)
    /// Hardcoded similarity threshold: 0.15 (lower = more similar, 0 = identical)
    ///
    /// Only searches unresolved and assigned groups (excludes resolved and ignored)
    /// of the same `error_type`: the embedding is built from the message alone.
    async fn find_similar_group_by_embedding_on<C: ConnectionTrait>(
        &self,
        db: &C,
        embedding: &error_groups::PgVector,
        project_id: i32,
        error_type: &str,
    ) -> Result<Option<i32>, ErrorTrackingError> {
        #[derive(Debug, FromQueryResult)]
        struct SimilarGroup {
            id: i32,
            // pgvector's `<=>` returns `double precision`: decoding it as
            // `f32` failed every lookup that matched a row, which rejected
            // the event instead of grouping it.
            distance: f64,
        }

        // Cosine distance threshold, bound as FLOAT8 like the `<=>` result.
        const SIMILARITY_THRESHOLD: f64 = 0.15;

        // Convert embedding to array string for SQL
        let embedding_array = format!(
            "[{}]",
            embedding
                .0
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );

        // Query for similar error groups using pgvector cosine distance
        let sql = r#"
            SELECT id, embedding <=> $1::vector AS distance
            FROM error_groups
            WHERE project_id = $2
              AND error_type = $4
              AND embedding IS NOT NULL
              AND status IN ('unresolved', 'assigned')
              AND embedding <=> $1::vector < $3
            ORDER BY distance ASC
            LIMIT 1
            "#
        .to_string();

        let result: Option<SimilarGroup> =
            sea_orm::FromQueryResult::find_by_statement(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                &sql,
                vec![
                    embedding_array.into(),
                    project_id.into(),
                    SIMILARITY_THRESHOLD.into(),
                    error_type.into(),
                ],
            ))
            .one(db)
            .await?;

        if let Some(group) = &result {
            tracing::debug!(
                group_id = group.id,
                distance = group.distance,
                "error grouped by embedding similarity"
            );
        }
        Ok(result.map(|r| r.id))
    }

    /// Create a new error group with embedding
    async fn create_error_group_on<C: ConnectionTrait>(
        &self,
        db: &C,
        error_data: &CreateErrorEventData,
        _fingerprint: &str,
        event_time: DateTime<Utc>,
    ) -> Result<i32, ErrorTrackingError> {
        let (exception_type, exception_value) = group_type_and_message(error_data);

        let title = match exception_value.as_deref() {
            Some(v) if !v.trim().is_empty() => format!(
                "{}: {}",
                exception_type,
                v.chars().take(100).collect::<String>()
            ),
            _ => exception_type.clone(),
        };
        // `exception_value` flows on into the embedding; fall back to the
        // type so we still get a meaningful similarity vector.
        let exception_value = exception_value.unwrap_or_else(|| exception_type.clone());

        // Create embedding from error message for similarity search (reuse exception_value from above)
        let embedding = self.create_embedding(&exception_value);

        let new_group = error_groups::ActiveModel {
            title: Set(title.clone()),
            error_type: Set(exception_type.clone()),
            message_template: Set(Some(exception_value.clone())),
            embedding: Set(embedding),
            issue_type: Set(error_data
                .issue_type
                .clone()
                .unwrap_or_else(|| "error".to_string())),
            first_seen: Set(event_time),
            last_seen: Set(event_time),
            total_count: Set(0),
            status: Set("unresolved".to_string()),
            assigned_to: Set(None),
            project_id: Set(error_data.project_id),
            environment_id: Set(error_data.environment_id),
            deployment_id: Set(error_data.deployment_id),
            visitor_id: Set(error_data.visitor_id),
            created_at: Set(event_time),
            updated_at: Set(event_time),
            ..Default::default()
        };

        let group = new_group.insert(db).await?;
        Ok(group.id)
    }

    /// Create an error event within a group
    async fn create_error_event_on<C: ConnectionTrait>(
        &self,
        db: &C,
        error_data: &CreateErrorEventData,
        group_id: i32,
        fingerprint: &str,
        event_time: DateTime<Utc>,
    ) -> Result<i64, ErrorTrackingError> {
        let event = error_event_model(error_data, group_id, fingerprint, event_time)
            .insert(db)
            .await?;
        Ok(event.id)
    }
}

/// The row an error event is stored as, without its id.
fn error_event_model(
    error_data: &CreateErrorEventData,
    group_id: i32,
    fingerprint: &str,
    event_time: DateTime<Utc>,
) -> error_events::ActiveModel {
    {
        // Populate native typed context for every source, while retaining the
        // original Sentry document for wire fields without a native equivalent.
        let data_json = {
            use temps_entities::error_events::{
                DeviceContext, EnvironmentContext, ErrorEventData, RequestContext, StackFrame,
                TraceContext, UserContext,
            };

            // Build structured data from individual fields (for non-Sentry sources)
            let event_data = ErrorEventData {
                source: Some(error_data.source.clone().unwrap_or_else(|| "custom".into())),
                user: Some(UserContext {
                    user_id: error_data.user_id.clone(),
                    email: error_data.user_email.clone(),
                    username: error_data.user_username.clone(),
                    ip_address: error_data.user_ip_address.clone(),
                    segment: error_data.user_segment.clone(),
                    session_id: error_data.session_id.clone(),
                    custom: error_data.user_context.clone(),
                }),
                device: Some(DeviceContext {
                    browser: error_data.browser.clone(),
                    browser_version: error_data.browser_version.clone(),
                    os: error_data.operating_system.clone(),
                    os_version: error_data.operating_system_version.clone(),
                    os_build: error_data.os_build.clone(),
                    os_kernel_version: error_data.os_kernel_version.clone(),
                    device_type: error_data.device_type.clone(),
                    device_arch: error_data.device_arch.clone(),
                    screen_width: error_data.screen_width,
                    screen_height: error_data.screen_height,
                    viewport_width: error_data.viewport_width,
                    viewport_height: error_data.viewport_height,
                    locale: error_data.locale.clone(),
                    timezone: error_data.timezone.clone(),
                    processor_count: error_data.device_processor_count,
                    processor_frequency: error_data.device_processor_frequency,
                    memory_size: error_data.device_memory_size,
                    free_memory: error_data.device_free_memory,
                    boot_time: error_data.device_boot_time.map(|dt| dt.to_string()),
                }),
                request: Some(RequestContext {
                    url: error_data.url.clone(),
                    method: error_data.method.clone(),
                    user_agent: error_data.user_agent.clone(),
                    referrer: error_data.referrer.clone(),
                    headers: error_data.headers.clone(),
                    cookies: error_data.request_cookies.clone(),
                    query_string: error_data.request_query_string.clone(),
                    post_data: error_data.request_data.clone(),
                }),
                // Try to parse stack trace into our format, extract frames if it's a Sentry stacktrace object
                stack_trace: error_data.stack_trace.as_ref().and_then(|st| {
                    // If it's a Sentry stacktrace object with "frames" field, extract the frames
                    if let serde_json::Value::Object(obj) = st {
                        if let Some(frames) = obj.get("frames") {
                            return serde_json::from_value::<Vec<StackFrame>>(frames.clone()).ok();
                        }
                    }
                    // Otherwise try to parse the whole thing as Vec<StackFrame>
                    serde_json::from_value::<Vec<StackFrame>>(st.clone()).ok()
                }),
                environment: Some(EnvironmentContext {
                    sdk_name: error_data.sdk_name.clone(),
                    sdk_version: error_data.sdk_version.clone(),
                    sdk_integrations: error_data
                        .sdk_integrations
                        .as_ref()
                        .and_then(|v| serde_json::from_value(v.clone()).ok()),
                    platform: error_data.platform.clone(),
                    release: error_data.release_version.clone(),
                    build: error_data.build_number.clone(),
                    server_name: error_data.server_name.clone(),
                    environment: error_data.environment.clone(),
                    runtime_name: error_data.runtime_name.clone(),
                    runtime_version: error_data.runtime_version.clone(),
                    app_start_time: error_data.app_start_time.map(|dt| dt.to_string()),
                    app_memory: error_data.app_memory,
                }),
                trace: Some(TraceContext {
                    transaction: error_data.transaction_name.clone(),
                    breadcrumbs: error_data
                        .breadcrumbs
                        .as_ref()
                        .and_then(|v| serde_json::from_value(v.clone()).ok()),
                    extra: error_data.extra_context.clone(),
                    contexts: error_data.contexts.clone(),
                }),
                sentry: error_data.raw_sentry_event.clone(),
            };
            event_data
                .to_json_value()
                .unwrap_or_else(|| serde_json::json!({}))
        };

        // Preserve legacy ordering; Sentry chains end with the primary exception.
        let (event_exception_type, event_exception_value) =
            if let Some(first_exception) = primary_exception(error_data) {
                (
                    first_exception.exception_type.clone(),
                    first_exception.exception_value.clone(),
                )
            } else {
                (
                    error_data
                        .exception_type
                        .clone()
                        .unwrap_or_else(|| "Error".to_string()),
                    error_data.exception_value.clone(),
                )
            };

        // Promote the OTel trace_id (if any) from the JSONB data blob to the
        // top-level `trace_id_indexed` column so the unified Observe view can
        // join error rows to their originating request/span without a JSON
        // probe. Probes both the Sentry layout (`contexts.trace.trace_id`)
        // and our internal layout (`trace.trace_id`); validates 32-hex
        // before persisting.
        let trace_id_indexed = extract_trace_id_from_data(&data_json);

        error_events::ActiveModel {
            error_group_id: Set(group_id),
            fingerprint_hash: Set(fingerprint.to_string()),
            timestamp: Set(event_time),
            exception_type: Set(event_exception_type),
            exception_value: Set(event_exception_value),
            source: Set(error_data.source.clone()),
            data: Set(Some(data_json)),
            project_id: Set(error_data.project_id),
            environment_id: Set(error_data.environment_id),
            deployment_id: Set(error_data.deployment_id),
            visitor_id: Set(error_data.visitor_id),
            ip_geolocation_id: Set(error_data.ip_geolocation_id),
            trace_id_indexed: Set(trace_id_indexed),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
    }
}

/// Versions of the message normalizer. A new version only adds rules, and
/// the previous one stays available so groups keyed by it still match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NormalizerVersion {
    /// IDs, UUIDs, hex, URLs, emails, paths, IPv4, table refs, numbers,
    /// long quoted strings.
    V1,
    /// V1 plus MAC addresses, dates and times, and durations.
    V2,
}

impl NormalizerVersion {
    pub(crate) const CURRENT: Self = Self::V2;
}

/// Replace the dynamic values of `message` with placeholders, as `version`
/// does.
pub(crate) fn normalize_message(message: &str, version: NormalizerVersion) -> String {
    use regex::Regex;
    use std::sync::LazyLock;

    /// Compile one of the fixed patterns below. Every caller passes a
    /// string literal, and every pattern is exercised by this module's
    /// normalization tests, so compilation cannot fail at runtime.
    #[allow(
        clippy::expect_used,
        reason = "only called with the compile-time literal patterns below, all covered by the normalize_error_message tests"
    )]
    fn literal_regex(pattern: &str) -> Regex {
        Regex::new(pattern).expect("error normalization regex literal must compile")
    }

    static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
        literal_regex(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
    });
    static HEX_RE: LazyLock<Regex> = LazyLock::new(|| literal_regex(r"\b(0x)?[0-9a-f]{8,}\b"));
    static URL_RE: LazyLock<Regex> = LazyLock::new(|| literal_regex(r"https?://[\w./\-?=&%]+"));
    static EMAIL_RE: LazyLock<Regex> =
        LazyLock::new(|| literal_regex(r"\b[\w._%+-]+@[\w.-]+\.[a-z]{2,}\b"));
    static UNIX_PATH_RE: LazyLock<Regex> = LazyLock::new(|| literal_regex(r"/[\w/.]+\.[\w]+"));
    static WIN_PATH_RE: LazyLock<Regex> =
        LazyLock::new(|| literal_regex(r"[a-z]:\\[\w\\]+\.[\w]+"));
    static IP_RE: LazyLock<Regex> =
        LazyLock::new(|| literal_regex(r"\b\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}\b"));
    static TABLE_REF_RE: LazyLock<Regex> = LazyLock::new(|| literal_regex(r"\b(\w+)_\d+\b"));
    static NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| literal_regex(r"\b\d{4,}\b"));
    static QUOTED_RE: LazyLock<Regex> = LazyLock::new(|| literal_regex(r#"["']([^"']{10,})["']"#));
    // V2. MAC-48 with colons or dashes (`00:1a:2b:3c:4d:5e`).
    static MAC_RE: LazyLock<Regex> =
        LazyLock::new(|| literal_regex(r"\b[0-9a-f]{2}(?:[:-][0-9a-f]{2}){5}\b"));
    // V2. ISO dates with an optional time and zone
    // (`2024-03-01`, `2024-03-01t10:22:31.120z`), and d/m/y or m/d/y.
    static DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
        literal_regex(
            r"\b\d{4}-\d{2}-\d{2}(?:[t ]\d{2}:\d{2}(?::\d{2}(?:[.,]\d+)?)?(?:z|[+-]\d{2}:?\d{2})?)?\b|\b\d{1,2}/\d{1,2}/\d{2,4}\b",
        )
    });
    // V2. Clock times (`10:22:31`, `10:22:31.120`).
    static TIME_RE: LazyLock<Regex> =
        LazyLock::new(|| literal_regex(r"\b\d{1,2}:\d{2}:\d{2}(?:[.,]\d+)?\b"));
    // V2. A number with a time unit (`3021ms`, `1.5 s`, `30 seconds`).
    static DURATION_RE: LazyLock<Regex> = LazyLock::new(|| {
        literal_regex(
            r"\b\d+(?:\.\d+)?\s?(?:ns|µs|us|ms|s|secs?|seconds?|m|mins?|minutes?|h|hrs?|hours?|d|days?)\b",
        )
    });

    let mut normalized = message.to_lowercase();

    // Replace UUIDs (e.g., 550e8400-e29b-41d4-a716-446655440000) - FIRST
    normalized = UUID_RE.replace_all(&normalized, "<uuid>").to_string();
    if version == NormalizerVersion::V2 {
        // Before hex IDs and numbers, which would otherwise take parts
        // of them.
        normalized = MAC_RE.replace_all(&normalized, "<mac>").to_string();
        normalized = DATE_RE.replace_all(&normalized, "<date>").to_string();
        normalized = TIME_RE.replace_all(&normalized, "<time>").to_string();
        normalized = DURATION_RE
            .replace_all(&normalized, "<duration>")
            .to_string();
    }
    // Replace hex IDs (e.g., 0x1a2b3c4d, deadbeef) - SECOND
    normalized = HEX_RE.replace_all(&normalized, "<hex_id>").to_string();
    // Replace URLs (http/https) - BEFORE paths
    normalized = URL_RE.replace_all(&normalized, "<url>").to_string();
    // Replace email addresses - BEFORE paths
    normalized = EMAIL_RE.replace_all(&normalized, "<email>").to_string();
    // Replace file paths (Unix and Windows style) - AFTER URLs/emails
    normalized = UNIX_PATH_RE.replace_all(&normalized, "<path>").to_string();
    normalized = WIN_PATH_RE.replace_all(&normalized, "<path>").to_string();
    // Replace IP addresses (v4) - BEFORE table refs and numbers
    normalized = IP_RE.replace_all(&normalized, "<ip>").to_string();
    // Replace database table references (table_123, users_456)
    normalized = TABLE_REF_RE
        .replace_all(&normalized, "${1}_<id>")
        .to_string();
    // Replace numeric IDs and timestamps (standalone numbers of 4+ digits)
    normalized = NUMBER_RE.replace_all(&normalized, "<num>").to_string();
    // Replace quoted strings (often dynamic user input) - FINAL
    normalized = QUOTED_RE
        .replace_all(&normalized, r#""<string>""#)
        .to_string();

    // Truncate to 200 characters
    normalized.chars().take(200).collect::<String>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
    use std::sync::Arc;
    use temps_entities::{error_events, error_groups, projects};
    use temps_test_utils::TestDatabase;

    async fn create_test_project(db: &Arc<DatabaseConnection>) -> i32 {
        use temps_entities::preset::Preset;
        use uuid::Uuid;

        let unique_slug = format!("test-project-{}", Uuid::new_v4());
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/test".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(unique_slug),
            preset: Set(Preset::NextJs),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        };

        project
            .insert(db.as_ref())
            .await
            .expect("Failed to create project")
            .id
    }

    fn create_test_error_data(project_id: i32) -> CreateErrorEventData {
        CreateErrorEventData {
            source: Some("test".to_string()),
            exception_type: Some("TypeError".to_string()),
            exception_value: Some("Cannot read property 'foo' of undefined".to_string()),
            stack_trace: Some(serde_json::json!([
                {
                    "filename": "/app/index.js",
                    "function": "doSomething",
                    "lineno": 42
                }
            ])),
            project_id,
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn concurrent_distinct_groups_survive_first_timescale_chunk_creation() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let first = create_test_project(&db).await;
        let second = create_test_project(&db).await;
        let service = Arc::new(ErrorIngestionService::new(db.clone()));
        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..8 {
            let service = service.clone();
            tasks.spawn(async move {
                let mut data = create_test_error_data(if index % 2 == 0 { first } else { second });
                data.exception_type = Some(format!("SyntheticType{index}"));
                service.process_error_event(data).await.unwrap()
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
        let groups = error_groups::Entity::find().all(db.as_ref()).await.unwrap();
        assert_eq!(groups.len(), 8);
        assert!(groups.iter().all(|group| group.total_count == 1));
        assert_eq!(
            error_events::Entity::find()
                .count(db.as_ref())
                .await
                .unwrap(),
            8
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn concurrent_first_and_repeated_events_have_one_group_and_exact_count() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let project = create_test_project(&db).await;
        let other_project = create_test_project(&db).await;
        let service = Arc::new(ErrorIngestionService::new(db.clone()));
        let mut created_count = 0;
        let mut regressions = 0;
        for wave in 0..2 {
            if wave == 1 {
                db.execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "UPDATE error_groups SET status='resolved' WHERE project_id=$1",
                    [project.into()],
                ))
                .await
                .unwrap();
            }
            let mut tasks = tokio::task::JoinSet::new();
            for _ in 0..24 {
                let service = service.clone();
                tasks.spawn(async move {
                    service
                        .process_with_outcome(create_test_error_data(project))
                        .await
                        .unwrap()
                });
            }
            while let Some(result) = tasks.join_next().await {
                let outcome = result.unwrap();
                if outcome.created {
                    created_count += 1;
                }
                if outcome.previous_status == "resolved" {
                    regressions += 1;
                }
            }
        }
        assert_eq!(
            created_count, 1,
            "only the transaction creating the group owns its new-issue outcome"
        );
        assert_eq!(
            regressions, 1,
            "only one concurrent event reopens a resolved issue"
        );
        let groups = error_groups::Entity::find()
            .filter(error_groups::Column::ProjectId.eq(project))
            .all(db.as_ref())
            .await
            .unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].total_count, 48);
        assert_eq!(
            error_events::Entity::find()
                .filter(error_events::Column::ErrorGroupId.eq(groups[0].id))
                .count(db.as_ref())
                .await
                .unwrap(),
            48
        );
        let isolated = service
            .process_error_event(create_test_error_data(other_project))
            .await
            .unwrap();
        assert_ne!(isolated, groups[0].id);
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE error_groups SET total_count=2 WHERE id=$1",
            [groups[0].id.into()],
        ))
        .await
        .unwrap();
        use temps_migrations::MigrationTrait;
        temps_migrations::ReconcileErrorGroupCountsMigration
            .up(&temps_migrations::SchemaManager::new(db.as_ref()))
            .await
            .unwrap();
        assert_eq!(
            error_groups::Entity::find_by_id(groups[0].id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .total_count,
            48
        );
        // A failed event insert rolls back both its new group and its counter.
        let mut invalid = create_test_error_data(project);
        invalid.exception_type = Some("RollbackSyntheticError".into());
        invalid.raw_sentry_event =
            Some(serde_json::json!({"message":"invalid \u{0000} JSONB text"}));
        assert!(service.process_error_event(invalid).await.is_err());
        assert_eq!(
            error_groups::Entity::find()
                .filter(error_groups::Column::ProjectId.eq(project))
                .count(db.as_ref())
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            error_groups::Entity::find_by_id(groups[0].id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .total_count,
            48
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_process_error_event_creates_new_group() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());

        let project_id = create_test_project(&db).await;
        let error_data = create_test_error_data(project_id);

        let group_id = service
            .process_error_event(error_data)
            .await
            .expect("Failed to process error event");

        // Verify group was created
        let group = error_groups::Entity::find_by_id(group_id)
            .one(db.as_ref())
            .await
            .expect("Failed to fetch group")
            .expect("Group not found");

        assert_eq!(group.project_id, project_id);
        assert_eq!(group.total_count, 1);
        assert_eq!(group.status, "unresolved");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_process_error_event_groups_similar_errors() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());

        let project_id = create_test_project(&db).await;

        // Process first error
        let error_data1 = create_test_error_data(project_id);
        let group_id1 = service
            .process_error_event(error_data1.clone())
            .await
            .expect("Failed to process first error");

        // Process second identical error
        let error_data2 = error_data1.clone();
        let group_id2 = service
            .process_error_event(error_data2)
            .await
            .expect("Failed to process second error");

        // Should be grouped together
        assert_eq!(group_id1, group_id2);

        // Verify count was incremented
        let group = error_groups::Entity::find_by_id(group_id1)
            .one(db.as_ref())
            .await
            .expect("Failed to fetch group")
            .expect("Group not found");

        assert_eq!(group.total_count, 2);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_generate_fingerprint_is_consistent() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let error_data = CreateErrorEventData {
            exception_type: Some("TypeError".to_string()),
            exception_value: Some("Test error".to_string()),
            stack_trace: Some(serde_json::json!([{"filename": "test.js", "function": "test"}])),
            project_id: 1,
            ..Default::default()
        };

        let fingerprint1 = service.generate_fingerprint(&error_data);
        let fingerprint2 = service.generate_fingerprint(&error_data);

        assert_eq!(fingerprint1, fingerprint2);
        assert!(!fingerprint1.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_generate_fingerprint_differs_for_different_errors() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let error_data1 = CreateErrorEventData {
            exception_type: Some("TypeError".to_string()),
            exception_value: Some("Error 1".to_string()),
            stack_trace: None,
            project_id: 1,
            ..Default::default()
        };

        let error_data2 = CreateErrorEventData {
            exception_type: Some("ReferenceError".to_string()),
            exception_value: Some("Error 2".to_string()),
            stack_trace: None,
            project_id: 1,
            ..Default::default()
        };

        let fingerprint1 = service.generate_fingerprint(&error_data1);
        let fingerprint2 = service.generate_fingerprint(&error_data2);

        assert_ne!(fingerprint1, fingerprint2);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_normalize_error_message() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let message1 = "Error: Connection failed at line 123";
        let message2 = "ERROR: CONNECTION FAILED AT LINE 123";

        let normalized1 = service.normalize_error_message(message1);
        let normalized2 = service.normalize_error_message(message2);

        assert_eq!(normalized1, normalized2);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_process_error_event_creates_event() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());

        let project_id = create_test_project(&db).await;
        let error_data = create_test_error_data(project_id);

        let group_id = service
            .process_error_event(error_data)
            .await
            .expect("Failed to process error event");

        // Verify event was created
        let events = error_events::Entity::find()
            .filter(error_events::Column::ErrorGroupId.eq(group_id))
            .all(db.as_ref())
            .await
            .expect("Failed to fetch events");

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].exception_type, "TypeError");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn legacy_fingerprint_fallback_ignores_events_of_deleted_group() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());
        let project_id = create_test_project(&db).await;
        let deleted_group = service
            .process_error_event(create_test_error_data(project_id))
            .await
            .expect("Failed to process first error event");

        // Leave the event behind as an orphan of its group, and un-index the
        // fingerprint so the next ingest takes the legacy error_events path.
        let tx = db.begin().await.unwrap();
        tx.execute_unprepared("SET LOCAL session_replication_role = replica")
            .await
            .unwrap();
        tx.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "DELETE FROM error_groups WHERE id=$1",
            [deleted_group.into()],
        ))
        .await
        .unwrap();
        tx.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "DELETE FROM error_group_fingerprints WHERE error_group_id=$1",
            [deleted_group.into()],
        ))
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let group_id = service
            .process_error_event(create_test_error_data(project_id))
            .await
            .expect("an orphaned legacy event must not block ingest of its fingerprint");

        assert_ne!(group_id, deleted_group);
        let group = error_groups::Entity::find_by_id(group_id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("new group should exist");
        assert_eq!(group.project_id, project_id);
        assert_eq!(group.total_count, 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_extract_stack_signature() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let stack_trace = Some(serde_json::json!([
            {"filename": "/app/src/index.js", "function": "main"},
            {"filename": "/app/src/utils.js", "function": "helper"},
            {"filename": "/app/src/lib.js", "function": "doWork"},
        ]));

        let signature = service.extract_stack_signature(&stack_trace, 3);

        assert!(signature.contains("index.js"));
        assert!(signature.contains("main"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_normalize_error_message_replaces_uuids() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let message = "Error: Resource 550e8400-e29b-41d4-a716-446655440000 not found";
        let normalized = service.normalize_error_message(message);

        assert!(normalized.contains("<uuid>"));
        assert!(!normalized.contains("550e8400"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_normalize_error_message_replaces_hex_ids() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let message = "Error: Transaction 0xdeadbeef1234 failed";
        let normalized = service.normalize_error_message(message);

        assert!(normalized.contains("<hex_id>"));
        assert!(!normalized.contains("deadbeef"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_normalize_error_message_replaces_numbers() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let message = "Error: User 123456 failed to authenticate";
        let normalized = service.normalize_error_message(message);

        assert!(normalized.contains("<num>"));
        assert!(!normalized.contains("123456"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_normalize_error_message_replaces_paths() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let message1 = "Error: Cannot read /home/user/app/config.json";
        let normalized1 = service.normalize_error_message(message1);
        assert!(normalized1.contains("<path>"));

        let message2 = "Error: File C:\\Users\\Admin\\file.txt not found";
        let normalized2 = service.normalize_error_message(message2);
        assert!(normalized2.contains("<path>"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_normalize_error_message_replaces_urls() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let message = "Error: Failed to fetch https://api.example.com/users/123";
        let normalized = service.normalize_error_message(message);

        assert!(normalized.contains("<url>"));
        assert!(!normalized.contains("example.com"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_normalize_error_message_replaces_emails() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let message = "Error: Email user@example.com already exists";
        let normalized = service.normalize_error_message(message);

        assert!(normalized.contains("<email>"));
        assert!(!normalized.contains("user@example"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_normalize_error_message_replaces_ips() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let message = "Error: Connection to 192.168.1.100 timeout";
        let normalized = service.normalize_error_message(message);

        assert!(normalized.contains("<ip>"));
        assert!(!normalized.contains("192.168"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_normalize_error_message_replaces_table_refs() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        let message = "Error: Foreign key constraint failed on table users_123";
        let normalized = service.normalize_error_message(message);

        assert!(normalized.contains("users_<id>"));
        assert!(!normalized.contains("users_123"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_normalize_error_message_groups_similar_errors() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db);

        // These errors should normalize to the same message
        let message1 = "Error: User 12345 not found at 192.168.1.100";
        let message2 = "Error: User 67890 not found at 10.0.0.5";
        let message3 = "Error: User 99999 not found at 172.16.0.1";

        let normalized1 = service.normalize_error_message(message1);
        let normalized2 = service.normalize_error_message(message2);
        let normalized3 = service.normalize_error_message(message3);

        // All should normalize to the same pattern
        assert_eq!(normalized1, normalized2);
        assert_eq!(normalized2, normalized3);
        assert!(normalized1.contains("<num>"));
        assert!(normalized1.contains("<ip>"));
    }

    /// Same message, different stack: the fingerprints differ, so grouping has to
    /// go through the pgvector similarity lookup.
    fn error_data_with_frame(
        project_id: i32,
        filename: &str,
        function: &str,
    ) -> CreateErrorEventData {
        CreateErrorEventData {
            stack_trace: Some(serde_json::json!([
                {
                    "filename": filename,
                    "function": function,
                    "lineno": 7
                }
            ])),
            ..create_test_error_data(project_id)
        }
    }

    /// Regression: `embedding <=> $1::vector` is FLOAT8, and decoding it into an
    /// `f32` failed the whole ingest with a ColumnDecode error as soon as the
    /// similarity query matched a row, so the event was dropped.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_process_error_event_groups_by_embedding_when_fingerprint_differs() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());
        let project_id = create_test_project(&db).await;

        let first = error_data_with_frame(project_id, "/app/a.js", "handlerA");
        let second = error_data_with_frame(project_id, "/app/b.js", "handlerB");
        assert_ne!(
            service.generate_fingerprint(&first),
            service.generate_fingerprint(&second),
            "precondition: the two events must not share a fingerprint"
        );

        let group_a = service
            .process_error_event(first)
            .await
            .expect("first event must be stored");
        let group_b = service
            .process_error_event(second)
            .await
            .expect("an event matched by embedding similarity must be stored, not rejected");

        assert_eq!(
            group_a, group_b,
            "similar event must join the existing group"
        );

        let group = error_groups::Entity::find_by_id(group_a)
            .one(db.as_ref())
            .await
            .expect("Failed to fetch group")
            .expect("Group not found");
        assert_eq!(group.total_count, 2);

        let events = error_events::Entity::find()
            .filter(error_events::Column::ErrorGroupId.eq(group_a))
            .count(db.as_ref())
            .await
            .expect("Failed to count events");
        assert_eq!(events, 2, "both events must be persisted");
    }

    /// Resolved groups are excluded from the similarity lookup: a similar event
    /// opens a new group instead of reviving the resolved one.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_similarity_lookup_skips_resolved_groups() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());
        let project_id = create_test_project(&db).await;

        let group_a = service
            .process_error_event(error_data_with_frame(project_id, "/app/a.js", "handlerA"))
            .await
            .expect("first event must be stored");

        let mut resolved: error_groups::ActiveModel = error_groups::Entity::find_by_id(group_a)
            .one(db.as_ref())
            .await
            .expect("Failed to fetch group")
            .expect("Group not found")
            .into();
        resolved.status = Set("resolved".to_string());
        resolved
            .update(db.as_ref())
            .await
            .expect("Failed to resolve group");

        let group_b = service
            .process_error_event(error_data_with_frame(project_id, "/app/b.js", "handlerB"))
            .await
            .expect("second event must be stored");

        assert_ne!(
            group_a, group_b,
            "a resolved group must not absorb new events"
        );
    }

    /// The similarity lookup is scoped to the event's project.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_similarity_lookup_is_scoped_to_project() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());
        let project_a = create_test_project(&db).await;
        let project_b = create_test_project(&db).await;

        let group_a = service
            .process_error_event(error_data_with_frame(project_a, "/app/a.js", "handlerA"))
            .await
            .expect("first event must be stored");
        let group_b = service
            .process_error_event(error_data_with_frame(project_b, "/app/b.js", "handlerB"))
            .await
            .expect("second event must be stored");

        assert_ne!(
            group_a, group_b,
            "groups must never be shared across projects"
        );
    }

    /// The embedding covers the message only, so two exception types with the
    /// same message embed identically; the lookup must keep them apart.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_similarity_lookup_requires_same_error_type() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());
        let project_id = create_test_project(&db).await;

        let type_error = error_data_with_frame(project_id, "/app/a.js", "handlerA");
        let range_error = CreateErrorEventData {
            exception_type: Some("RangeError".to_string()),
            ..error_data_with_frame(project_id, "/app/b.js", "handlerB")
        };

        let group_a = service
            .process_error_event(type_error)
            .await
            .expect("first event must be stored");
        let group_b = service
            .process_error_event(range_error)
            .await
            .expect("second event must be stored");

        assert_ne!(
            group_a, group_b,
            "a RangeError must not join a TypeError group with the same message"
        );
    }

    /// Sentry-style payloads carry an `exceptions` array. Same message, different
    /// frames: the second event must join the first group through the similarity
    /// lookup, which exercises the pgvector distance decode on that path too.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_similarity_grouping_for_exception_array_payloads() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());
        let project_id = create_test_project(&db).await;

        let event = |filename: &str| CreateErrorEventData {
            exceptions: vec![super::super::types::ExceptionData {
                exception_type: "RangeError".to_string(),
                exception_value: Some("Maximum call stack size exceeded".to_string()),
                stack_trace: Some(serde_json::json!([
                    { "filename": filename, "function": "recurse", "lineno": 3 }
                ])),
                mechanism: None,
                module: None,
                thread_id: None,
            }],
            source: Some("test".to_string()),
            project_id,
            ..Default::default()
        };

        let first = event("/app/a.js");
        let second = event("/app/b.js");
        assert_ne!(
            service.generate_fingerprint(&first),
            service.generate_fingerprint(&second),
            "precondition: the two events must not share a fingerprint"
        );

        let group_a = service
            .process_error_event(first)
            .await
            .expect("first event must be stored");
        let group_b = service
            .process_error_event(second)
            .await
            .expect("an event matched by embedding similarity must be stored, not rejected");
        assert_eq!(group_a, group_b);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn sdk_retries_grouping_queries_and_rollback_are_atomic() {
        use super::super::{error_crud_service::ErrorCRUDService, types::ErrorEventFilter};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("SDK atomic ingestion test not run: container runtime unavailable");
                return;
            }
            Err(error) => panic!("SDK atomic ingestion test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = create_test_project(&db).await;
        let other_project = create_test_project(&db).await;
        let service = Arc::new(ErrorIngestionService::new(db.clone()));
        let data = |project_id, id: u128, fingerprint: &str, ty: &str| CreateErrorEventData {
            source: Some("sentry".into()),
            raw_sentry_event: Some(serde_json::json!({
                "event_id":format!("{id:032x}"), "fingerprint":[fingerprint],
                "request":{"url":"https://synthetic.example/path","custom":null},
                "custom":{"large":9007199254740993_u64}
            })),
            project_id,
            exception_type: Some(ty.into()),
            exception_value: Some("Synthetic same message".into()),
            user_id: Some("synthetic-user".into()),
            browser: Some("SyntheticBrowser".into()),
            extra_context: Some(serde_json::json!({"tags":{"synthetic.key":"test'value"}})),
            ..Default::default()
        };
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..48 {
            let service = service.clone();
            let event = data(project, 1, "same", "TypeError");
            tasks.spawn(async move { service.process_with_outcome(event).await.unwrap() });
        }
        let mut stored = 0;
        let mut group = 0;
        while let Some(result) = tasks.join_next().await {
            let result = result.unwrap();
            stored += usize::from(result.inserted);
            if group != 0 {
                assert_eq!(group, result.group_id);
            }
            group = result.group_id;
        }
        assert_eq!(stored, 1);
        assert_eq!(
            error_events::Entity::find()
                .count(db.as_ref())
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            error_groups::Entity::find_by_id(group)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .total_count,
            1
        );
        // Upgrade path: a stored event without a receipt remains deduplicated.
        db.execute_unprepared("DELETE FROM error_event_source_keys")
            .await
            .unwrap();
        assert!(
            !service
                .process_with_outcome(data(project, 1, "same", "TypeError"))
                .await
                .unwrap()
                .inserted
        );
        assert_eq!(
            service
                .process_with_outcome(data(project, 2, "same", "RangeError"))
                .await
                .unwrap()
                .group_id,
            group
        );
        assert_ne!(
            service
                .process_with_outcome(data(project, 3, "different", "TypeError"))
                .await
                .unwrap()
                .group_id,
            group
        );
        let other = service
            .process_with_outcome(data(other_project, 1, "same", "TypeError"))
            .await
            .unwrap();
        assert!(other.inserted);
        assert_ne!(other.group_id, group);
        let mut bad_scope = data(project, 1, "same", "TypeError");
        bad_scope.environment_id = Some(999);
        assert!(matches!(
            service.process_with_outcome(bad_scope).await,
            Err(ErrorTrackingError::Validation(_))
        ));
        let crud = ErrorCRUDService::new(db.clone());
        let filter = ErrorEventFilter {
            user_id: Some("synthetic-user".into()),
            tag_key: Some("synthetic.key".into()),
            tag_value: Some("test'value".into()),
        };
        let (events, count) = crud
            .list_error_events_filtered(group, project, None, None, &filter)
            .await
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(events[0].browser.as_deref(), Some("SyntheticBrowser"));
        assert_eq!(
            events[0]
                .data
                .as_ref()
                .unwrap()
                .pointer("/sentry/custom/large")
                .and_then(|v| v.as_u64()),
            Some(9007199254740993)
        );
        assert_eq!(
            crud.list_error_events_filtered(group, other_project, None, None, &filter)
                .await
                .unwrap()
                .1,
            0
        );
        let unmatched = ErrorEventFilter {
            user_id: Some("absent".into()),
            ..Default::default()
        };
        assert_eq!(
            crud.list_error_events_filtered(group, project, None, None, &unmatched)
                .await
                .unwrap()
                .1,
            0
        );
        let invalid = ErrorEventFilter {
            tag_key: Some("unpaired".into()),
            ..Default::default()
        };
        assert!(matches!(
            crud.list_error_events_filtered(group, project, None, None, &invalid)
                .await,
            Err(ErrorTrackingError::Validation(_))
        ));
        // Historical Sentry pairs remain queryable without rewriting the raw
        // event or requiring a data migration. Reversed pairs must not match.
        db.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "UPDATE error_events SET data=jsonb_set(data,'{trace,extra,tags}',$1::jsonb) WHERE project_id=$2 AND error_group_id=$3",
            [serde_json::json!([["synthetic.key", "test'value"]]).into(), project.into(), group.into()])).await.unwrap();
        assert_eq!(
            crud.list_error_events_filtered(group, project, None, None, &filter)
                .await
                .unwrap()
                .1,
            2
        );
        let reversed = ErrorEventFilter {
            tag_key: Some("test'value".into()),
            tag_value: Some("synthetic.key".into()),
            ..Default::default()
        };
        assert_eq!(
            crud.list_error_events_filtered(group, project, None, None, &reversed)
                .await
                .unwrap()
                .1,
            0
        );
        // Force a permanent native write failure; no group, count or receipt may leak.
        db.execute_unprepared("ALTER TABLE error_events ADD CONSTRAINT synthetic_reject CHECK (exception_type <> 'SyntheticRejected')").await.unwrap();
        assert!(service
            .process_with_outcome(data(project, 4, "rollback", "SyntheticRejected"))
            .await
            .is_err());
        assert_eq!(
            error_events::Entity::find()
                .count(db.as_ref())
                .await
                .unwrap(),
            4
        );
        assert_eq!(
            error_groups::Entity::find()
                .count(db.as_ref())
                .await
                .unwrap(),
            3
        );
        db.execute_unprepared("ALTER TABLE error_events DROP CONSTRAINT synthetic_reject")
            .await
            .unwrap();
        assert!(
            service
                .process_with_outcome(data(project, 4, "rollback", "SyntheticRejected"))
                .await
                .unwrap()
                .inserted
        );
        let mut default_event = data(project, 5, "same", "TypeError");
        default_event.raw_sentry_event.as_mut().unwrap()["fingerprint"] = serde_json::Value::Null;
        assert_ne!(
            service
                .process_with_outcome(default_event)
                .await
                .unwrap()
                .group_id,
            group,
            "default grouping must not fuzzily join a custom fingerprint"
        );
        db.execute_unprepared(
            "UPDATE error_event_source_keys SET received_at=NOW()-INTERVAL '8 days'",
        )
        .await
        .unwrap();
        assert_eq!(service.cleanup_source_keys().await.unwrap(), 6);
        // The surviving native row still protects retries even after receipt expiry.
        assert!(
            !service
                .process_with_outcome(data(project, 4, "rollback", "SyntheticRejected"))
                .await
                .unwrap()
                .inserted
        );
    }
}

#[cfg(test)]
mod trace_id_extraction_tests {
    use super::extract_trace_id_from_data;
    use serde_json::json;

    #[test]
    fn extracts_from_sentry_wrapped_layout() {
        let data = json!({
            "source": "sentry",
            "sentry": {
                "contexts": {
                    "trace": { "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736" }
                }
            }
        });
        assert_eq!(
            extract_trace_id_from_data(&data),
            Some("4bf92f3577b34da6a3ce929d0e0e4736".to_string())
        );
    }

    #[test]
    fn extracts_from_top_level_contexts_layout() {
        let data = json!({
            "contexts": {
                "trace": { "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736" }
            }
        });
        assert_eq!(
            extract_trace_id_from_data(&data),
            Some("4bf92f3577b34da6a3ce929d0e0e4736".to_string())
        );
    }

    #[test]
    fn extracts_from_internal_trace_layout() {
        let data = json!({
            "trace": { "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736" }
        });
        assert_eq!(
            extract_trace_id_from_data(&data),
            Some("4bf92f3577b34da6a3ce929d0e0e4736".to_string())
        );
    }

    #[test]
    fn returns_none_when_missing() {
        let data = json!({ "exception": "boom" });
        assert_eq!(extract_trace_id_from_data(&data), None);
    }

    #[test]
    fn rejects_invalid_lengths_and_chars() {
        let bad = json!({ "trace": { "trace_id": "deadbeef" } });
        assert_eq!(extract_trace_id_from_data(&bad), None);

        let nonhex = json!({ "trace": { "trace_id": "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz" } });
        assert_eq!(extract_trace_id_from_data(&nonhex), None);
    }

    #[test]
    fn rejects_all_zero_invalid_trace_id() {
        let data = json!({
            "trace": { "trace_id": "00000000000000000000000000000000" }
        });
        assert_eq!(extract_trace_id_from_data(&data), None);
    }

    #[test]
    fn lowercases_input() {
        let data = json!({
            "trace": { "trace_id": "4BF92F3577B34DA6A3CE929D0E0E4736" }
        });
        assert_eq!(
            extract_trace_id_from_data(&data),
            Some("4bf92f3577b34da6a3ce929d0e0e4736".to_string())
        );
    }
}

#[cfg(test)]
mod sdk_grouping_tests {
    use super::*;
    use serde_json::json;

    /// A message captured the way sentry-python 3.x sends it: the text in
    /// `logentry` and the calling thread's stack attached.
    pub(crate) fn captured_message(project_id: i32, text: &str) -> CreateErrorEventData {
        // Each message its own SDK event ID, as an SDK sends them.
        let event_id = hex::encode(&Sha256::digest(text.as_bytes())[..16]);
        let raw = json!({
            "event_id": event_id,
            "level": "warning",
            "logentry": {"message": text, "formatted": text, "params": []},
            "threads": {"values": [{"id": 1, "current": true, "stacktrace": {"frames": [
                {"filename": "worker.py", "function": "<module>", "in_app": true},
                {"filename": "worker.py", "function": "sync_inventory", "in_app": true}
            ]}}]}
        });
        let event = <relay_event_schema::protocol::Event as relay_protocol::FromValue>::from_value(
            raw.clone().into(),
        );
        crate::sentry::mapper::convert_sentry_event_to_error_data(
            &event, raw, project_id, None, None,
        )
        .expect("mapped")
    }

    #[test]
    fn messages_sent_from_one_function_with_its_stack_are_keyed_by_their_text() {
        let service =
            ErrorIngestionService::new(Arc::new(sea_orm::DatabaseConnection::Disconnected));
        let timeout = captured_message(1, "Inventory sync timed out after 3021 ms");
        assert!(
            timeout.exceptions[0].stack_trace.is_some(),
            "the thread stack is attached"
        );
        let heartbeat = captured_message(1, "Scanner 3c:22:fb:10:aa:01 missed its heartbeat");
        assert_ne!(
            service.generate_fingerprint(&timeout),
            service.generate_fingerprint(&heartbeat),
            "two messages from one function are two issues"
        );
        assert_eq!(
            service.generate_fingerprint(&timeout),
            service
                .generate_fingerprint(&captured_message(1, "Inventory sync timed out after 87 ms")),
            "the same message with another number is one issue"
        );
        // The key they shared before is the previous key, so an existing
        // issue can keep its own message.
        let (_, previous) = service.generate_fingerprint_versions(&timeout);
        let (_, heartbeat_previous) = service.generate_fingerprint_versions(&heartbeat);
        assert!(previous.is_some());
        assert_eq!(previous, heartbeat_previous);
        assert!(service.message_with_stack(&timeout));

        // An exception with a stack is still keyed by its stack alone.
        let exception = |value: &str| {
            let mut data = timeout.clone();
            data.exceptions[0].exception_type = "TimeoutError".into();
            data.exceptions[0].exception_value = Some(value.into());
            data.raw_sentry_event = Some(json!({"exception": {"values": [
                {"type": "TimeoutError", "value": value}
            ]}}));
            data
        };
        assert!(!service.message_with_stack(&exception("a")));
        assert_eq!(
            service.generate_fingerprint(&exception("Inventory sync timed out")),
            service.generate_fingerprint(&exception("Scanner missed its heartbeat"))
        );
    }

    #[test]
    fn a_spooled_event_keeps_its_receive_time_within_the_dedup_window() {
        let now = Utc::now();
        let at = |offset: chrono::Duration| CreateErrorEventData {
            received_at: Some(now + offset),
            ..Default::default()
        };
        assert_eq!(receive_time(&CreateErrorEventData::default(), now), now);
        let hour_ago = chrono::Duration::hours(-1);
        assert_eq!(receive_time(&at(hour_ago), now), now + hour_ago);
        // A clock that ran ahead never stores an event in the future.
        assert_eq!(receive_time(&at(chrono::Duration::minutes(5)), now), now);
        // Nothing older than the dedup window.
        assert_eq!(
            receive_time(&at(chrono::Duration::days(-30)), now),
            now - chrono::Duration::days(MAX_RECEIVE_AGE_DAYS)
        );
    }

    fn data() -> CreateErrorEventData {
        CreateErrorEventData {
            source: Some("sentry".into()),
            exception_type: Some("SyntheticError".into()),
            exception_value: Some("Synthetic failure".into()),
            stack_trace: Some(
                json!({"frames":[{"filename":"sdk.js","function":"transport","in_app":false},{"filename":"application.js","function":"execute","in_app":true}]}),
            ),
            ..Default::default()
        }
    }
    fn service() -> ErrorIngestionService {
        ErrorIngestionService::new(Arc::new(
            sea_orm::MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        ))
    }
    #[test]
    fn default_token_extends_or_preserves_native_default_and_custom_values_override() {
        let svc = service();
        let mut item = data();
        let default = svc.generate_fingerprint(&item);
        for values in [json!([]), json!(["{{ default }}"]), json!(["{{default}}"])] {
            item.raw_sentry_event = Some(json!({"fingerprint":values}));
            assert_eq!(svc.generate_fingerprint(&item), default);
        }
        item.raw_sentry_event = Some(json!({"fingerprint":["{{ default }}","sample"]}));
        let extended = svc.generate_fingerprint(&item);
        assert_ne!(extended, default);
        item.exception_type = Some("AnotherError".into());
        assert_ne!(svc.generate_fingerprint(&item), extended);
        item.raw_sentry_event = Some(json!({"fingerprint":["custom","sample"]}));
        let custom = svc.generate_fingerprint(&item);
        item.exception_type = Some("DifferentError".into());
        item.exception_value = Some("Different message".into());
        assert_eq!(svc.generate_fingerprint(&item), custom);
        item.raw_sentry_event = Some(json!({"fingerprint":["customsample"]}));
        assert_ne!(svc.generate_fingerprint(&item), custom);
    }
    #[test]
    fn fingerprint_order_repeated_defaults_and_stackless_messages_are_stable() {
        let svc = service();
        let mut item = data();
        let fingerprint = |values: serde_json::Value| {
            let mut event = item.clone();
            event.raw_sentry_event = Some(json!({"fingerprint":values}));
            svc.generate_fingerprint(&event)
        };
        assert_ne!(
            fingerprint(json!(["a", "b"])),
            fingerprint(json!(["b", "a"]))
        );
        assert_ne!(
            fingerprint(json!(["{{ default }}"])),
            fingerprint(json!(["{{ default }}", "{{ default }}"]))
        );
        assert_eq!(
            fingerprint(json!(["", "synthetic"])),
            fingerprint(json!(["", "synthetic"]))
        );
        item.stack_trace = None;
        let first = svc.generate_fingerprint(&item);
        item.exception_value = Some("Synthetic failure 1234".into());
        let second = svc.generate_fingerprint(&item);
        item.exception_value = Some("Synthetic failure 5678".into());
        assert_eq!(svc.generate_fingerprint(&item), second);
        assert_ne!(first, second);
    }

    #[test]
    fn sentry_stack_shapes_use_recent_app_frames_and_ignore_incidental_messages() {
        let svc = service();
        let mut item = data();
        let before = svc.generate_fingerprint(&item);
        item.exception_value = Some("Another incidental message".into());
        assert_eq!(svc.generate_fingerprint(&item), before);
        item.stack_trace.as_mut().unwrap()["frames"][0]["function"] = json!("differentSdkFrame");
        assert_eq!(svc.generate_fingerprint(&item), before);
        item.stack_trace.as_mut().unwrap()["frames"][1]["function"] = json!("anotherOperation");
        assert_ne!(svc.generate_fingerprint(&item), before);
        item.stack_trace = Some(json!({"frames":[{"instruction_addr":"0x1"}]}));
        let missing_symbols = svc.generate_fingerprint(&item);
        item.exception_value = Some("A different failure without symbols".into());
        assert_ne!(svc.generate_fingerprint(&item), missing_symbols);
    }

    #[test]
    fn the_current_normalizer_folds_durations_dates_times_and_mac_addresses() {
        let v2 = |m: &str| normalize_message(m, NormalizerVersion::V2);
        for (a, b, placeholder) in [
            (
                "timed out after 3021ms",
                "timed out after 87ms",
                "<duration>",
            ),
            ("retry in 1.5 s", "retry in 30 s", "<duration>"),
            (
                "lock held for 30 seconds",
                "lock held for 2 minutes",
                "<duration>",
            ),
            ("expired on 2024-03-01", "expired on 2025-11-30", "<date>"),
            (
                "job started 2024-03-01T10:22:31.120Z failed",
                "job started 2026-12-06T23:01:09+02:00 failed",
                "<date>",
            ),
            (
                "invoice 12/31/2024 rejected",
                "invoice 1/2/25 rejected",
                "<date>",
            ),
            (
                "tick at 10:22:31 skipped",
                "tick at 7:00:05.250 skipped",
                "<time>",
            ),
            (
                "device 00:1A:2B:3C:4D:5E unreachable",
                "device a4-5e-60-f1-02-9c unreachable",
                "<mac>",
            ),
        ] {
            assert_eq!(v2(a), v2(b), "{a} / {b}");
            assert!(v2(a).contains(placeholder), "{a} -> {}", v2(a));
        }
        // Words that merely end like a unit are left alone.
        assert_eq!(v2("1st attempt of 3 users"), "1st attempt of 3 users");
    }

    #[test]
    fn the_previous_normalizer_is_unchanged() {
        let v1 = |m: &str| normalize_message(m, NormalizerVersion::V1);
        assert_ne!(v1("timed out after 3021ms"), v1("timed out after 87ms"));
        assert_eq!(
            v1("Resource 550e8400-e29b-41d4-a716-446655440000 not found"),
            "resource <uuid> not found"
        );
        // Messages without the new patterns give the same key either way.
        assert_eq!(
            v1("user 123456 not found"),
            normalize_message("user 123456 not found", NormalizerVersion::V2)
        );
    }

    /// A group created before the normalizer changed is keyed by the
    /// previous fingerprint. An event the current normalizer keys
    /// differently joins it instead of forking a new issue, and the group
    /// gets the current key for the events after it.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_event_matching_a_group_by_its_previous_key_joins_it() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());
        let project_id = crate::services::group_workflow::tests::create_project(db.as_ref()).await;
        let event = |message: &str| CreateErrorEventData {
            source: Some("custom".to_string()),
            exception_type: Some("TimeoutError".to_string()),
            exception_value: Some(message.to_string()),
            project_id,
            ..Default::default()
        };

        // As the previous binary stored it: only the V1 key.
        let old = event("timed out after 3021ms");
        let old_key = service.fingerprint_with(&old, NormalizerVersion::V1);
        let group_id = service
            .process_with_fingerprint(old.clone(), old_key.clone(), None)
            .await
            .expect("ingest with the previous key")
            .group_id;
        let (current, previous) = service.generate_fingerprint_versions(&old);
        assert_eq!(previous.as_deref(), Some(old_key.as_str()));
        assert_ne!(current, old_key);

        let joined = service
            .process_error_event(event("timed out after 3021ms"))
            .await
            .expect("same message after the upgrade");
        assert_eq!(joined, group_id, "the issue does not fork");
        let other_duration = service
            .process_error_event(event("timed out after 87ms"))
            .await
            .expect("another duration");
        assert_eq!(other_duration, group_id, "durations no longer split it");

        let keys: Vec<String> = db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT fingerprint_hash FROM error_group_fingerprints \
                 WHERE project_id = $1 AND error_group_id = $2 ORDER BY fingerprint_hash",
                [project_id.into(), group_id.into()],
            ))
            .await
            .expect("keys")
            .into_iter()
            .map(|row| row.try_get("", "fingerprint_hash").expect("hash"))
            .collect();
        assert!(
            keys.contains(&old_key) && keys.contains(&current),
            "{keys:?}"
        );

        let unrelated = service
            .process_error_event(event("connection refused"))
            .await
            .expect("another error");
        assert_ne!(unrelated, group_id);
    }

    /// Messages one function sent with its stack were all one issue, keyed
    /// by the stack. After the upgrade that issue keeps its own message,
    /// and any other message opens its own issue.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_old_message_issue_keeps_its_message_and_other_messages_leave_it() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = ErrorIngestionService::new(db.clone());
        let project_id = crate::services::group_workflow::tests::create_project(db.as_ref()).await;

        // As the previous binary stored it: only the stack-only key.
        let first = captured_message(project_id, "Inventory sync timed out after 3021 ms");
        let stack_key = service.fingerprint_keyed(&first, NormalizerVersion::CURRENT, false);
        let old_issue = service
            .process_with_fingerprint(first.clone(), stack_key, None)
            .await
            .expect("ingest with the stack-only key")
            .group_id;

        let same = service
            .process_error_event(captured_message(
                project_id,
                "Inventory sync timed out after 87 ms",
            ))
            .await
            .expect("the same message");
        assert_eq!(same, old_issue, "the issue does not fork");

        let other = service
            .process_error_event(captured_message(
                project_id,
                "Scanner 3c:22:fb:10:aa:01 missed its heartbeat",
            ))
            .await
            .expect("another message");
        assert_ne!(other, old_issue, "another message is its own issue");

        // In a batch too.
        let prepared = |data: CreateErrorEventData| {
            let (fingerprint, previous_fingerprint) = service.generate_fingerprint_versions(&data);
            super::batch::PreparedEvent {
                data,
                fingerprint,
                previous_fingerprint,
            }
        };
        let payment = captured_message(project_id, "Payment provider answered slowly");
        let timeout = captured_message(project_id, "Inventory sync timed out after 12 ms");
        let results = service
            .process_batch(vec![prepared(payment), prepared(timeout)])
            .await
            .expect("a batch");
        let group = |index: usize| results[index].as_ref().expect("stored").group_id;
        assert_ne!(group(0), old_issue);
        assert_ne!(group(0), other);
        assert_eq!(group(1), old_issue);
    }
}
