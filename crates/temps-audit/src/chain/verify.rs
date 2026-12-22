// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Checking the chain against the rows it covers.
//!
//! One call checks a bounded page and returns a cursor, so a log of any size is
//! verified with constant memory and no long request. A verification is every
//! link in order, ending at the sealed head, then every row written since the
//! chain began, looking for one without a link, then a count of the rows older
//! than the chain. Each statement sees one snapshot of a link, its row and its actor, so
//! retention, account deletion and the sealer can run meanwhile.

use super::encoding::{Hash, SigningKey};
use super::{
    audit_chain_links, audit_chain_state, head_is_sealed, last_link, link_is_authentic, retention,
    row_window, statement, ChainError, ChainService, StoredRow, GENESIS, KIND_EXPIRED,
    STORED_ROW_COLUMNS,
};
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, DatabaseTransaction, DbErr, EntityTrait, FromQueryResult, QueryFilter, QueryOrder,
    QueryResult, QuerySelect,
};
use std::time::{Duration, Instant};

/// Links or rows read per statement.
const BATCH_SIZE: i64 = 1_000;

/// How much one page may check before it returns a cursor.
#[derive(Debug, Clone, Copy)]
pub(super) struct PageLimits {
    pub(super) items: u64,
    pub(super) time: Duration,
}

const PAGE_LIMITS: PageLimits = PageLimits {
    items: 50_000,
    time: Duration::from_secs(5),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainStatus {
    /// Everything was checked and nothing is wrong.
    Intact,
    /// Something was edited, removed or added.
    Broken,
    /// This page is fine; call again with the cursor.
    Incomplete,
    /// No row has been linked yet.
    NotStarted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainProblemKind {
    /// The row's content is not what was linked.
    RowAltered,
    /// The row is gone and retention does not explain it.
    RowMissing,
    /// A row written after the chain began has no link.
    RowUnlinked,
    /// The link itself was changed, or does not follow the one before it.
    EntryAltered,
    /// One or more links are gone.
    EntryMissing,
    /// The record of where the chain ends was changed.
    HeadAltered,
    /// The signing key is gone or cannot be decrypted.
    KeyUnusable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainProblem {
    pub kind: ChainProblemKind,
    pub seq: Option<i64>,
    pub audit_log_id: Option<i32>,
    pub operation_type: Option<String>,
    pub audit_date: Option<DateTime<Utc>>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainHead {
    pub seq: i64,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct PendingRows {
    pub count: i64,
    pub oldest: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct VerificationPage {
    pub status: ChainStatus,
    pub next_cursor: Option<String>,
    /// Entries checked on this page, including those retention removed.
    pub entries_checked: u64,
    pub entries_expired: u64,
    pub problem_count: u64,
    pub first_problem: Option<ChainProblem>,
    pub started_at: Option<DateTime<Utc>>,
    /// Rows written before the chain existed, which it says nothing about.
    /// Those counted on this page: add the pages up.
    pub rows_before_chain: i64,
    /// Rows written and not linked yet.
    pub pending: PendingRows,
    /// The last entry this page checked, or `None` if it checked none. Entries
    /// linked after a verification passed this phase are not part of it.
    pub head: Option<ChainHead>,
}

/// Where a page starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cursor {
    /// After this position in the chain.
    Entry(i64),
    /// After this audit row, looking for rows without a link.
    Row(i32),
    /// After this audit row, counting those older than the chain.
    Before(i32),
}

impl Cursor {
    fn parse(cursor: &str) -> Result<Self, ChainError> {
        let parsed = match cursor.split_once(':') {
            Some(("entry", seq)) => seq.parse().ok().filter(|seq| *seq >= 0).map(Self::Entry),
            Some(("row", id)) => id.parse().ok().filter(|id| *id >= 0).map(Self::Row),
            Some(("before", id)) => id.parse().ok().filter(|id| *id >= 0).map(Self::Before),
            Some(_) | None => None,
        };
        parsed.ok_or_else(|| ChainError::InvalidCursor {
            // Long enough to recognise, short enough to print.
            cursor: cursor.chars().take(64).collect(),
        })
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Entry(seq) => write!(f, "entry:{seq}"),
            Self::Row(id) => write!(f, "row:{id}"),
            Self::Before(id) => write!(f, "before:{id}"),
        }
    }
}

/// A link with its row, and whether the actor's account still exists.
#[derive(Debug)]
pub(super) struct LinkedRow {
    pub(super) link: audit_chain_links::Model,
    row: StoredRow,
    actor_exists: bool,
}

// By hand because the derive does not support two nested structs.
impl FromQueryResult for LinkedRow {
    fn from_query_result(result: &QueryResult, prefix: &str) -> Result<Self, DbErr> {
        Ok(Self {
            link: audit_chain_links::Model::from_query_result(result, prefix)?,
            row: StoredRow::from_query_result(result, prefix)?,
            actor_exists: result.try_get(prefix, "actor_exists")?,
        })
    }
}

/// What became of the row behind a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowState {
    Unchanged,
    Altered,
    Expired,
    Missing,
}

impl LinkedRow {
    pub(super) fn row(&self) -> &StoredRow {
        &self.row
    }

    pub(super) fn row_state(&self, now: DateTime<Utc>) -> RowState {
        if self.link.kind == KIND_EXPIRED {
            return RowState::Expired;
        }
        if self.row.row_id.is_none() {
            return if retention::row_may_be_gone(&self.link, now) {
                RowState::Expired
            } else {
                RowState::Missing
            };
        }
        // Deleting an account clears the row's reference to it. That is only
        // an explanation while the account is really gone.
        let actor = match (self.row.row_user_id, self.link.user_id) {
            (None, Some(user_id)) if !self.actor_exists => Some(user_id),
            (current, _) => current,
        };
        let hash = self.row.content_hash(actor);
        if hash.as_ref().map(Hash::as_slice) == self.link.content_hash.as_deref() {
            RowState::Unchanged
        } else {
            RowState::Altered
        }
    }
}

/// The columns and joins of [`LinkedRow`], for a set of links named `c`.
pub(super) fn linked_rows_sql(columns: &str, links: &str) -> String {
    format!(
        "SELECT c.*, {STORED_ROW_COLUMNS}{columns}, (u.id IS NOT NULL) AS actor_exists \
         FROM ({links}) c \
         LEFT JOIN audit_logs l ON l.id = c.audit_log_id \
         LEFT JOIN ip_geolocations ip ON ip.id = l.ip_address_id \
         LEFT JOIN users u ON u.id = c.user_id"
    )
}

/// How far a walk along the links has read.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Position {
    /// `seq` of the last link read.
    pub(super) seq: i64,
    /// The last position it said it covers.
    pub(super) covered: i64,
}

impl Position {
    pub(super) fn at(seq: i64) -> Self {
        Self { seq, covered: seq }
    }

    pub(super) fn advance(&mut self, link: &audit_chain_links::Model) {
        self.seq = self.seq.max(link.seq);
        // Not the highest so far: an altered link may claim any, and would
        // hide what is merged after it.
        self.covered = link.last_seq;
    }

    pub(super) fn values(self, limit: i64) -> [sea_orm::Value; 3] {
        [self.seq.into(), self.covered.into(), limit.into()]
    }
}

/// The links after a [`Position`]. Retention may have merged the last link read
/// into a longer run since; that run is returned so nothing is skipped.
pub(super) const LINKS_AFTER_SQL: &str = "\
 (SELECT * FROM (SELECT * FROM audit_chain_links WHERE seq <= $1 ORDER BY seq DESC LIMIT 1) run \
  WHERE run.last_seq > $2) \
 UNION ALL \
 (SELECT * FROM audit_chain_links WHERE seq > $1 ORDER BY seq LIMIT $3)";

#[derive(FromQueryResult)]
struct RowWithoutLink {
    id: i32,
    operation_type: String,
    audit_date: DateTime<Utc>,
    unlinked: bool,
}

/// What a walk has found so far.
#[derive(Default)]
struct Findings {
    checked: u64,
    expired: u64,
    problems: u64,
    first: Option<ChainProblem>,
}

impl Findings {
    fn report(&mut self, problem: ChainProblem) {
        self.problems += 1;
        self.first.get_or_insert(problem);
    }
}

/// The walk along the links: what the next one has to be.
struct Walk {
    /// The last position checked.
    seq: i64,
    position: Position,
    /// Its hash, or `None` when it is unknown: a page that resumes inside a
    /// run, or a link already reported as altered.
    hash: Option<Vec<u8>>,
    /// The last entry this walk checked, with the hash it is stored with.
    head: Option<(i64, Vec<u8>)>,
}

impl Walk {
    fn check(
        &mut self,
        linked: &LinkedRow,
        key: &SigningKey,
        now: DateTime<Utc>,
        findings: &mut Findings,
    ) -> Result<(), ChainError> {
        let link = &linked.link;
        if link.seq > self.seq + 1 {
            findings.report(missing_entries(self.seq + 1, link.seq - 1));
            self.hash = None;
        }
        // A run that began before this page: its seal covers all of it.
        let resumed = link.seq <= self.seq;
        let follows = resumed
            || self
                .hash
                .as_ref()
                .is_none_or(|hash| *hash == link.prev_hash);
        let authentic = link_is_authentic(link, key)?;
        // What an altered link claims to cover is not believed.
        let entries = if authentic {
            (link.last_seq - link.seq.max(self.seq + 1) + 1).unsigned_abs()
        } else {
            1
        };
        findings.checked += entries;

        let row = linked.row_state(now);
        if authentic && row == RowState::Expired {
            findings.expired += entries;
        }
        let problem = if !authentic {
            Some((
                ChainProblemKind::EntryAltered,
                "The chain entry is not what this instance wrote.",
            ))
        } else if !follows {
            Some((
                ChainProblemKind::EntryAltered,
                "The chain entry does not follow the entry before it.",
            ))
        } else {
            match row {
                RowState::Unchanged | RowState::Expired => None,
                RowState::Altered => Some((
                    ChainProblemKind::RowAltered,
                    "The audit row was changed after it was linked.",
                )),
                RowState::Missing => Some((
                    ChainProblemKind::RowMissing,
                    "The audit row was deleted, and retention does not explain it.",
                )),
            }
        };
        if let Some((kind, detail)) = problem {
            findings.report(ChainProblem {
                kind,
                seq: Some(link.seq),
                audit_log_id: link.audit_log_id,
                operation_type: Some(link.operation_type.clone()),
                audit_date: Some(link.audit_date),
                detail: detail.to_string(),
            });
        }
        self.seq = if authentic {
            link.last_seq.max(self.seq)
        } else {
            link.seq.max(self.seq)
        };
        self.hash = authentic.then(|| link.hash.clone());
        self.head = Some((self.seq, link.hash.clone()));
        self.position.advance(link);
        Ok(())
    }
}

fn missing_entries(first: i64, last: i64) -> ChainProblem {
    ChainProblem {
        kind: ChainProblemKind::EntryMissing,
        seq: Some(first),
        audit_log_id: None,
        operation_type: None,
        audit_date: None,
        detail: if first == last {
            format!("Chain entry {first} was removed.")
        } else {
            format!("Chain entries {first} to {last} were removed.")
        },
    }
}

fn chain_problem(kind: ChainProblemKind, detail: impl Into<String>) -> ChainProblem {
    ChainProblem {
        kind,
        seq: None,
        audit_log_id: None,
        operation_type: None,
        audit_date: None,
        detail: detail.into(),
    }
}

impl ChainService {
    /// Check the next page of the chain.
    ///
    /// `cursor` is the `next_cursor` of the page before, or `None` to start.
    pub async fn verify(&self, cursor: Option<&str>) -> Result<VerificationPage, ChainError> {
        let _permit = self
            .verifications
            .try_acquire()
            .map_err(|_| ChainError::Busy {
                activity: "verifications",
                limit: super::MAX_CONCURRENT_VERIFICATIONS,
            })?;
        self.within_deadline(
            "checking the audit log",
            self.verify_within(cursor, PAGE_LIMITS),
        )
        .await
    }

    pub(super) async fn verify_within(
        &self,
        cursor: Option<&str>,
        limits: PageLimits,
    ) -> Result<VerificationPage, ChainError> {
        let started = Instant::now();
        let cursor = cursor.map(Cursor::parse).transpose()?;
        let txn = self.begin_read().await?;
        let pending = pending_rows(&txn).await?;
        let mut findings = Findings::default();

        let state = chain_state(&txn).await?;
        let last = last_link(&txn)
            .await
            .map_err(ChainError::database("read the last link"))?;
        let key = match &state {
            None => Err(ChainError::StateMissing),
            Some(state) => self.existing_key(state, last.as_ref()),
        };
        let (state, key) = match (state, key) {
            (Some(state), Ok(key)) => (state, key),
            (state, Err(error)) => {
                // Nothing can be checked without the key, and saying so is the
                // answer: a missing key is what tampering may look like.
                findings.report(chain_problem(
                    ChainProblemKind::KeyUnusable,
                    error.to_string(),
                ));
                return Ok(VerificationPage {
                    status: ChainStatus::Broken,
                    next_cursor: None,
                    entries_checked: 0,
                    entries_expired: 0,
                    problem_count: findings.problems,
                    first_problem: findings.first,
                    started_at: state.map(|state| state.started_at),
                    rows_before_chain: 0,
                    pending,
                    head: None,
                });
            }
            (None, Ok(_)) => return Err(ChainError::StateMissing),
        };

        let within = |findings: &Findings, rows: u64| {
            findings.checked + rows < limits.items && started.elapsed() < limits.time
        };
        let mut next = Some(cursor.unwrap_or(Cursor::Entry(0)));
        let mut head = None;
        if let Some(Cursor::Entry(seq)) = next {
            let (cursor, checked) = self
                .check_links(&txn, seq, key.as_ref(), &mut findings, &within)
                .await?;
            next = Some(cursor);
            head = checked.map(|(seq, hash)| ChainHead {
                seq,
                hash: hex::encode(hash),
            });
        }
        if let Some(Cursor::Row(id)) = next {
            // The first row to look at is the one after the boundary, which a
            // client cannot move by passing an earlier one.
            let id = id.max(state.predates_max_id);
            next = Some(check_rows_have_links(&txn, id, &mut findings, &within).await?);
        }
        let mut rows_before_chain = 0;
        let mut windows = 0;
        while let Some(Cursor::Before(id)) = next {
            let window = row_window(&txn, id, state.predates_max_id).await?;
            rows_before_chain += window.count;
            next = window.last_id.map(Cursor::Before);
            // Counting ids is cheap, so a whole window weighs as one item.
            windows += 1;
            if !within(&findings, windows) {
                break;
            }
        }

        let status = if findings.problems > 0 {
            ChainStatus::Broken
        } else if next.is_some() {
            ChainStatus::Incomplete
        } else if head.is_none() && last.is_none() && state.head_seq == 0 {
            ChainStatus::NotStarted
        } else {
            ChainStatus::Intact
        };
        Ok(VerificationPage {
            status,
            next_cursor: next.map(|cursor| cursor.to_string()),
            entries_checked: findings.checked,
            entries_expired: findings.expired,
            problem_count: findings.problems,
            first_problem: findings.first,
            started_at: Some(state.started_at),
            rows_before_chain,
            pending,
            head,
        })
    }

    /// Walk the links after `seq`, up to and including the sealed head. Returns
    /// where to go on, and the last entry checked.
    async fn check_links(
        &self,
        txn: &DatabaseTransaction,
        seq: i64,
        key: Option<&SigningKey>,
        findings: &mut Findings,
        within: &impl Fn(&Findings, u64) -> bool,
    ) -> Result<(Cursor, Option<(i64, Vec<u8>)>), ChainError> {
        let Some(key) = key else {
            return Ok((Cursor::Row(0), None));
        };
        let mut walk = Walk {
            seq,
            position: Position::at(seq),
            hash: (seq == 0).then(|| GENESIS.to_vec()),
            head: None,
        };
        if let Some(link) = link_covering(txn, seq).await? {
            if link.last_seq == seq {
                walk.hash = Some(link.hash);
            } else if link.seq == seq && !link_is_authentic(&link, key)? {
                // The page before ended with this altered link and reported it.
                walk.position.advance(&link);
            }
        }
        // Every page reads at least one batch, so every cursor moves on.
        loop {
            let links = linked_rows_after(txn, walk.position).await?;
            let now = Utc::now();
            for linked in &links {
                walk.check(linked, key, now, findings)?;
            }
            if links.is_empty() && check_head(txn, &walk, key, findings).await? {
                return Ok((Cursor::Row(0), walk.head));
            }
            if !within(findings, 0) {
                return Ok((Cursor::Entry(walk.seq), walk.head));
            }
        }
    }
}

/// Compare the end of the walk with the sealed head. `false` when links
/// were added since the walk read its last batch.
async fn check_head(
    txn: &DatabaseTransaction,
    walk: &Walk,
    key: &SigningKey,
    findings: &mut Findings,
) -> Result<bool, ChainError> {
    #[derive(FromQueryResult)]
    struct Ending {
        #[sea_orm(nested)]
        state: audit_chain_state::Model,
        link_seq: Option<i64>,
        link_last_seq: Option<i64>,
    }
    // One statement, so the head and the last link are of the same moment.
    let ending = Ending::find_by_statement(statement(
        "SELECT s.*, last.seq AS link_seq, last.last_seq AS link_last_seq \
         FROM audit_chain_state s LEFT JOIN \
         (SELECT seq, last_seq FROM audit_chain_links ORDER BY seq DESC LIMIT 1) last ON true",
        [],
    ))
    .one(txn)
    .await
    .map_err(ChainError::database("read the head of the chain"))?
    .ok_or(ChainError::StateMissing)?;
    // Against what was read, not what was believed: an altered last link
    // may claim to cover more, and reading it again would never end.
    if ending.link_seq.unwrap_or(0) > walk.position.seq
        || ending.link_last_seq.unwrap_or(0) > walk.position.covered
    {
        return Ok(false);
    }
    let state = &ending.state;
    if !head_is_sealed(state, key)? {
        findings.report(chain_problem(
            ChainProblemKind::HeadAltered,
            "The record of where the chain ends is not what this instance wrote, so entries \
             removed from the end cannot be ruled out.",
        ));
    } else if state.head_seq > walk.seq {
        findings.report(missing_entries(walk.seq + 1, state.head_seq));
    } else if state.head_seq < walk.seq
        || walk
            .hash
            .as_ref()
            .is_some_and(|hash| state.head_hash.as_deref().unwrap_or(&GENESIS) != hash)
    {
        findings.report(chain_problem(
            ChainProblemKind::HeadAltered,
            format!(
                "The chain's record says it ends at entry {}, but the last entry is {}.",
                state.head_seq, walk.seq
            ),
        ));
    }
    Ok(true)
}

/// Look for rows after `id` that have no link and are not waiting for one.
async fn check_rows_have_links(
    txn: &DatabaseTransaction,
    mut id: i32,
    findings: &mut Findings,
    within: &impl Fn(&Findings, u64) -> bool,
) -> Result<Cursor, ChainError> {
    let mut seen = 0;
    loop {
        let rows = RowWithoutLink::find_by_statement(statement(
            "SELECT l.id, l.operation_type, l.audit_date, \
             NOT EXISTS (SELECT 1 FROM audit_chain_links c WHERE c.audit_log_id = l.id) \
             AND NOT EXISTS (SELECT 1 FROM audit_chain_pending p WHERE p.audit_log_id = l.id) \
             AS unlinked \
             FROM (SELECT id, operation_type, audit_date FROM audit_logs \
                   WHERE id > $1 ORDER BY id LIMIT $2) l ORDER BY l.id",
            [id.into(), BATCH_SIZE.into()],
        ))
        .all(txn)
        .await
        .map_err(ChainError::database("look for rows without a link"))?;
        let Some(last) = rows.last() else {
            return Ok(Cursor::Before(0));
        };
        id = last.id;
        seen += rows.len() as u64;
        for row in rows.into_iter().filter(|row| row.unlinked) {
            findings.report(ChainProblem {
                kind: ChainProblemKind::RowUnlinked,
                seq: None,
                audit_log_id: Some(row.id),
                operation_type: Some(row.operation_type),
                audit_date: Some(row.audit_date),
                detail: "The audit row was written after the chain began, but no entry \
                         covers it."
                    .to_string(),
            });
        }
        if !within(findings, seen) {
            return Ok(Cursor::Row(id));
        }
    }
}

pub(super) async fn chain_state(
    txn: &DatabaseTransaction,
) -> Result<Option<audit_chain_state::Model>, ChainError> {
    audit_chain_state::Entity::find()
        .one(txn)
        .await
        .map_err(ChainError::database("read the head of the chain"))
}

pub(super) async fn pending_rows(txn: &DatabaseTransaction) -> Result<PendingRows, ChainError> {
    Ok(PendingRows::find_by_statement(statement(
        "SELECT count(*) AS count, min(recorded_at) AS oldest FROM audit_chain_pending",
        [],
    ))
    .one(txn)
    .await
    .map_err(ChainError::database("count the rows waiting to be linked"))?
    .unwrap_or(PendingRows {
        count: 0,
        oldest: None,
    }))
}

/// The link at or before `seq`. It covers `seq` if its `last_seq` does.
async fn link_covering(
    txn: &DatabaseTransaction,
    seq: i64,
) -> Result<Option<audit_chain_links::Model>, ChainError> {
    audit_chain_links::Entity::find()
        .filter(audit_chain_links::Column::Seq.lte(seq))
        .order_by_desc(audit_chain_links::Column::Seq)
        .limit(1)
        .one(txn)
        .await
        .map_err(ChainError::database("read the link a position belongs to"))
}

async fn linked_rows_after(
    txn: &DatabaseTransaction,
    position: Position,
) -> Result<Vec<LinkedRow>, ChainError> {
    LinkedRow::find_by_statement(statement(
        &format!("{} ORDER BY c.seq", linked_rows_sql("", LINKS_AFTER_SQL)),
        position.values(BATCH_SIZE),
    ))
    .all(txn)
    .await
    .map_err(ChainError::database("read links with their rows"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_survives_the_round_trip_and_anything_else_is_refused() {
        for cursor in [
            Cursor::Entry(0),
            Cursor::Entry(i64::MAX),
            Cursor::Row(7),
            Cursor::Before(7),
        ] {
            assert_eq!(Cursor::parse(&cursor.to_string()).unwrap(), cursor);
        }
        for text in [
            "",
            "7",
            "entry:",
            "entry:-1",
            "row:-1",
            "before:-1",
            "row:99999999999",
            "other:1",
        ] {
            assert!(matches!(
                Cursor::parse(text),
                Err(ChainError::InvalidCursor { .. })
            ));
        }
    }
}
