// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Checking the chain against the rows it covers.
//!
//! One call checks a bounded page and returns a cursor, so a log of any size is
//! verified with constant memory, no long request and no held connection. A
//! verification is two walks: every link in order, ending at the sealed head,
//! then every row written since the chain began, looking for one without a
//! link. Each statement sees one snapshot of a link, its row and its actor, so
//! retention, account deletion and the sealer can run meanwhile.

use super::encoding::{Hash, SigningKey};
use super::{
    audit_chain_links, audit_chain_state, head_is_sealed, last_link, link_is_authentic, retention,
    statement, ChainError, ChainService, StoredRow, GENESIS, KIND_EXPIRED, STORED_ROW_COLUMNS,
};
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, DbErr, EntityTrait, FromQueryResult, QueryFilter, QueryOrder, QueryResult,
    QuerySelect,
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

/// What to verify: the next page, or the first one, optionally against an
/// entry of a copy kept elsewhere.
#[derive(Debug, Clone, Default)]
pub struct VerificationRequest {
    pub cursor: Option<String>,
    pub copy: Option<CopyReference>,
}

/// An entry of an exported copy: its position and its hash in hex.
#[derive(Debug, Clone)]
pub struct CopyReference {
    pub seq: i64,
    pub hash: String,
}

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
    /// The copy has a different entry at the same position.
    CopyMismatch,
    /// The copy has an entry this log no longer has.
    CopyEntryMissing,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyCheck {
    Match,
    Mismatch,
    Missing,
    /// Retention removed the entry since the copy was made; compare another.
    Expired,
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
    /// Counted on the first page only.
    pub rows_before_chain: Option<i64>,
    /// Rows written and not linked yet.
    pub pending: PendingRows,
    pub head: Option<ChainHead>,
    pub copy: Option<CopyCheck>,
}

/// Where a page starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cursor {
    /// After this position in the chain.
    Entry(i64),
    /// After this audit row, looking for rows without a link.
    Row(i32),
}

impl Cursor {
    fn parse(cursor: &str) -> Result<Self, ChainError> {
        let parsed = match cursor.split_once(':') {
            Some(("entry", seq)) => seq.parse().ok().filter(|seq| *seq >= 0).map(Self::Entry),
            Some(("row", id)) => id.parse().ok().filter(|id| *id >= 0).map(Self::Row),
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
        self.covered = self.covered.max(link.last_seq);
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
    pub async fn verify(
        &self,
        request: VerificationRequest,
    ) -> Result<VerificationPage, ChainError> {
        let _permit = self
            .verifications
            .try_acquire()
            .map_err(|_| ChainError::Busy {
                activity: "verifications",
                limit: super::MAX_CONCURRENT_VERIFICATIONS,
            })?;
        self.verify_within(request, PAGE_LIMITS).await
    }

    pub(super) async fn verify_within(
        &self,
        request: VerificationRequest,
        limits: PageLimits,
    ) -> Result<VerificationPage, ChainError> {
        let started = Instant::now();
        let cursor = request.cursor.as_deref().map(Cursor::parse).transpose()?;
        let copy = request.copy.as_ref().map(parse_copy).transpose()?;
        if copy.is_some() && cursor.is_some() {
            return Err(ChainError::InvalidCopy {
                reason: "it is compared on the first page only; leave out the cursor".to_string(),
            });
        }
        let pending = self.pending_rows().await?;
        let mut findings = Findings::default();

        let state = self.chain_state().await?;
        let last = last_link(self.db.as_ref())
            .await
            .map_err(ChainError::database("read the last link"))?;
        let last_seq = last.as_ref().map_or(0, |link| link.last_seq);
        let key = match &state {
            None => Err(ChainError::StateMissing),
            Some(state) => self.existing_key(state, last_seq),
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
                    rows_before_chain: None,
                    pending,
                    head: None,
                    copy: None,
                });
            }
            (None, Ok(_)) => return Err(ChainError::StateMissing),
        };

        let rows_before_chain = match cursor {
            None => Some(self.rows_before_chain(state.predates_max_id).await?),
            Some(_) => None,
        };
        let copy = match &copy {
            None => None,
            Some((seq, hash)) => Some(self.check_copy(*seq, hash, &mut findings).await?),
        };

        let within = |findings: &Findings, rows: u64| {
            findings.checked + rows < limits.items && started.elapsed() < limits.time
        };
        let mut next = match cursor {
            Some(Cursor::Row(id)) => Some(Cursor::Row(id)),
            Some(Cursor::Entry(seq)) => {
                self.check_links(seq, key.as_ref(), &mut findings, &within)
                    .await?
            }
            None => {
                self.check_links(0, key.as_ref(), &mut findings, &within)
                    .await?
            }
        };
        if let Some(Cursor::Row(id)) = next {
            // The first row to look at is the one after the boundary, which a
            // client cannot move by passing an earlier one.
            next = self
                .check_rows_have_links(id.max(state.predates_max_id), &mut findings, &within)
                .await?;
        }

        let status = if findings.problems > 0 {
            ChainStatus::Broken
        } else if next.is_some() {
            ChainStatus::Incomplete
        } else if last_seq == 0 && state.head_seq == 0 {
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
            head: last.map(|link| ChainHead {
                seq: link.last_seq,
                hash: hex::encode(link.hash),
            }),
            copy,
        })
    }

    /// Walk the links after `seq`, up to and including the sealed head.
    async fn check_links(
        &self,
        seq: i64,
        key: Option<&SigningKey>,
        findings: &mut Findings,
        within: &impl Fn(&Findings, u64) -> bool,
    ) -> Result<Option<Cursor>, ChainError> {
        let Some(key) = key else {
            return Ok(Some(Cursor::Row(0)));
        };
        let hash = if seq == 0 {
            Some(GENESIS.to_vec())
        } else {
            self.link_covering(seq)
                .await?
                .filter(|link| link.last_seq == seq)
                .map(|link| link.hash)
        };
        let mut walk = Walk {
            seq,
            position: Position::at(seq),
            hash,
        };
        loop {
            if !within(findings, 0) {
                return Ok(Some(Cursor::Entry(walk.seq)));
            }
            let links = self.linked_rows_after(walk.position).await?;
            let now = Utc::now();
            for linked in &links {
                walk.check(linked, key, now, findings)?;
            }
            if links.is_empty() && self.check_head(&walk, key, findings).await? {
                return Ok(Some(Cursor::Row(0)));
            }
        }
    }

    /// Compare the end of the walk with the sealed head. `false` when links
    /// were added since the walk read its last batch.
    async fn check_head(
        &self,
        walk: &Walk,
        key: &SigningKey,
        findings: &mut Findings,
    ) -> Result<bool, ChainError> {
        #[derive(FromQueryResult)]
        struct Ending {
            #[sea_orm(nested)]
            state: audit_chain_state::Model,
            last_seq: Option<i64>,
        }
        // One statement, so the head and the last link are of the same moment.
        let ending = Ending::find_by_statement(statement(
            "SELECT s.*, (SELECT last_seq FROM audit_chain_links ORDER BY seq DESC LIMIT 1) \
             AS last_seq FROM audit_chain_state s",
            [],
        ))
        .one(self.db.as_ref())
        .await
        .map_err(ChainError::database("read the head of the chain"))?
        .ok_or(ChainError::StateMissing)?;
        if ending.last_seq.unwrap_or(0) > walk.seq {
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
        &self,
        mut id: i32,
        findings: &mut Findings,
        within: &impl Fn(&Findings, u64) -> bool,
    ) -> Result<Option<Cursor>, ChainError> {
        let mut seen = 0;
        loop {
            if !within(findings, seen) {
                return Ok(Some(Cursor::Row(id)));
            }
            let rows = RowWithoutLink::find_by_statement(statement(
                "SELECT l.id, l.operation_type, l.audit_date, \
                 NOT EXISTS (SELECT 1 FROM audit_chain_links c WHERE c.audit_log_id = l.id) \
                 AND NOT EXISTS (SELECT 1 FROM audit_chain_pending p WHERE p.audit_log_id = l.id) \
                 AS unlinked \
                 FROM (SELECT id, operation_type, audit_date FROM audit_logs \
                       WHERE id > $1 ORDER BY id LIMIT $2) l ORDER BY l.id",
                [id.into(), BATCH_SIZE.into()],
            ))
            .all(self.db.as_ref())
            .await
            .map_err(ChainError::database("look for rows without a link"))?;
            let Some(last) = rows.last() else {
                return Ok(None);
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
        }
    }

    async fn check_copy(
        &self,
        seq: i64,
        hash: &Hash,
        findings: &mut Findings,
    ) -> Result<CopyCheck, ChainError> {
        let covering = self
            .link_covering(seq)
            .await?
            .filter(|link| link.last_seq >= seq);
        let (check, kind, detail) = match covering {
            Some(link) if link.last_seq == seq && link.hash == hash => return Ok(CopyCheck::Match),
            Some(link) if link.last_seq > seq => return Ok(CopyCheck::Expired),
            Some(_) => (
                CopyCheck::Mismatch,
                ChainProblemKind::CopyMismatch,
                format!("Entry {seq} of the copy is not entry {seq} of this log."),
            ),
            None => (
                CopyCheck::Missing,
                ChainProblemKind::CopyEntryMissing,
                format!("The copy holds entry {seq}, which this log no longer has."),
            ),
        };
        findings.report(ChainProblem {
            seq: Some(seq),
            ..chain_problem(kind, detail)
        });
        Ok(check)
    }

    pub(super) async fn chain_state(&self) -> Result<Option<audit_chain_state::Model>, ChainError> {
        audit_chain_state::Entity::find()
            .one(self.db.as_ref())
            .await
            .map_err(ChainError::database("read the head of the chain"))
    }

    pub(super) async fn pending_rows(&self) -> Result<PendingRows, ChainError> {
        Ok(PendingRows::find_by_statement(statement(
            "SELECT count(*) AS count, min(recorded_at) AS oldest FROM audit_chain_pending",
            [],
        ))
        .one(self.db.as_ref())
        .await
        .map_err(ChainError::database("count the rows waiting to be linked"))?
        .unwrap_or(PendingRows {
            count: 0,
            oldest: None,
        }))
    }

    async fn rows_before_chain(&self, predates_max_id: i32) -> Result<i64, ChainError> {
        #[derive(FromQueryResult)]
        struct Count {
            count: i64,
        }
        Ok(Count::find_by_statement(statement(
            "SELECT count(*) AS count FROM audit_logs WHERE id <= $1",
            [predates_max_id.into()],
        ))
        .one(self.db.as_ref())
        .await
        .map_err(ChainError::database(
            "count the rows that predate the chain",
        ))?
        .map_or(0, |row| row.count))
    }

    /// The link at or before `seq`. It covers `seq` if its `last_seq` does.
    async fn link_covering(
        &self,
        seq: i64,
    ) -> Result<Option<audit_chain_links::Model>, ChainError> {
        audit_chain_links::Entity::find()
            .filter(audit_chain_links::Column::Seq.lte(seq))
            .order_by_desc(audit_chain_links::Column::Seq)
            .limit(1)
            .one(self.db.as_ref())
            .await
            .map_err(ChainError::database("read the link a position belongs to"))
    }

    async fn linked_rows_after(&self, position: Position) -> Result<Vec<LinkedRow>, ChainError> {
        LinkedRow::find_by_statement(statement(
            &format!("{} ORDER BY c.seq", linked_rows_sql("", LINKS_AFTER_SQL)),
            position.values(BATCH_SIZE),
        ))
        .all(self.db.as_ref())
        .await
        .map_err(ChainError::database("read links with their rows"))
    }
}

fn parse_copy(copy: &CopyReference) -> Result<(i64, Hash), ChainError> {
    let mut hash: Hash = [0; 32];
    if copy.seq < 1 {
        return Err(ChainError::InvalidCopy {
            reason: format!("entry numbers start at 1, got {}", copy.seq),
        });
    }
    hex::decode_to_slice(&copy.hash, &mut hash).map_err(|_| ChainError::InvalidCopy {
        reason: "the hash must be 64 hexadecimal characters".to_string(),
    })?;
    Ok((copy.seq, hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_survives_the_round_trip_and_anything_else_is_refused() {
        for cursor in [Cursor::Entry(0), Cursor::Entry(i64::MAX), Cursor::Row(7)] {
            assert_eq!(Cursor::parse(&cursor.to_string()).unwrap(), cursor);
        }
        for text in [
            "",
            "7",
            "entry:",
            "entry:-1",
            "row:-1",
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
