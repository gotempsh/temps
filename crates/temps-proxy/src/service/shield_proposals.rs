// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an instance admin does with what fleet learning proposes (ADR 066,
//! D9): lists proposals and running bans, approves, rejects or allows them,
//! and previews what automatic bans would do.
//!
//! Decisions are only written here. The snapshot compile picks them up on
//! its next pass, within about half a minute.

use chrono::Utc;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DbErr, EntityTrait, QueryFilter, QuerySelect,
    Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use temps_core::UtcDateTime;
use temps_entities::{environments, projects, shield_observed, shield_operator_entries};
use temps_shield::ShieldMode;
use tracing::info;
use utoipa::{IntoParams, ToSchema};

use super::shield_console_service::{
    capitalize, count_entries, invalid, EntryOwner, EntrySubject, ShieldConsoleError,
    ShieldConsoleService, ShieldEntryResponse, ShieldEntryVerdict, ENTRY_COLUMNS,
    MAX_ENTRIES_PER_SCOPE,
};
use crate::shield::auto_ban;
use crate::storage::shield_stats::OffenderQuery;

/// Proposals per page when the caller does not say, and at most. A botnet
/// can leave thousands live at once, so the list pages rather than caps.
pub const DEFAULT_PROPOSALS_PAGE_SIZE: u64 = 25;
pub const MAX_PROPOSALS_PAGE_SIZE: u64 = 100;
/// Proposals one request may decide: a page of them.
pub const MAX_DECISIONS: usize = MAX_PROPOSALS_PAGE_SIZE as usize;
/// How far back the automatic ban preview looks, and most addresses it
/// counts. Postgres keeps events for as long as this window.
const PREVIEW_DAYS: i64 = 7;
const MAX_PREVIEW_ADDRESSES: u64 = 1_000;
/// The longest search: a subject is at most 64 characters.
const MAX_PROPOSAL_SEARCH_CHARS: usize = 64;

/// Where a learned proposal stands. Only `approved` ones apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShieldProposalStatus {
    /// Waiting for an instance admin.
    Pending,
    /// Applies on every ingress until it expires.
    Approved,
    /// Kept so learning does not propose it again before it expires.
    Rejected,
}

impl ShieldProposalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }
}

/// What a proposal does right now, from its decision and its automatic ban
/// together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShieldProposalState {
    /// Waits for an instance admin; does nothing meanwhile.
    Review,
    /// Applies: approved, or banned automatically.
    Active,
    /// An automatic ban ran out and nothing was seen since.
    Ended,
    /// An admin rejected it, or lifted its ban.
    Rejected,
}

impl ShieldProposalState {
    /// The rows in this state, as a condition on `shield_observed`.
    /// [`ShieldProposalResponse::from_model`] says the same of one row.
    fn condition(self) -> &'static str {
        match self {
            Self::Review => {
                "status = 'pending' AND (banned_until IS NULL \
                 OR (banned_until <= now() AND last_seen > banned_until))"
            }
            Self::Active => {
                "(status = 'approved' OR (status = 'pending' AND banned_until > now()))"
            }
            Self::Ended => {
                "status = 'pending' AND banned_until <= now() AND last_seen <= banned_until"
            }
            Self::Rejected => "status = 'rejected'",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ShieldProposalsQuery {
    /// Only proposals in this state: `review`, `active`, `ended` or
    /// `rejected`; all of them when omitted.
    #[param(value_type = Option<ShieldProposalState>)]
    pub state: Option<ShieldProposalState>,
    /// Only proposals with this decision; all of them when omitted.
    #[param(value_type = Option<ShieldProposalStatus>)]
    pub status: Option<ShieldProposalStatus>,
    /// Only proposals whose address or fingerprint contains this text,
    /// ignoring case.
    pub q: Option<String>,
    /// Page number, from 1 (the default).
    #[param(example = 1)]
    pub page: Option<u64>,
    /// Proposals per page: 25 by default, at most 100.
    #[param(example = 25)]
    pub page_size: Option<u64>,
}

/// One page of proposals, newest evidence first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ShieldProposalPage {
    pub items: Vec<ShieldProposalResponse>,
    pub page: u64,
    pub page_size: u64,
    /// Proposals that match, on every page.
    pub total: u64,
}

/// What a proposal names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShieldProposalKind {
    /// One address.
    Ip,
    /// A JA4 fingerprint.
    Ja4,
}

/// An address or fingerprint fleet learning proposes to challenge or block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ShieldProposalResponse {
    pub id: i64,
    pub kind: ShieldProposalKind,
    /// The address or the fingerprint.
    #[schema(example = "203.0.113.7")]
    pub subject: String,
    /// `challenge` or `block`.
    pub verdict: ShieldEntryVerdict,
    /// The evidence, as learning summarised it.
    pub reason: String,
    /// Events behind it in the last learning window.
    pub hits: i64,
    #[schema(value_type = String, format = DateTime)]
    pub first_seen: UtcDateTime,
    #[schema(value_type = String, format = DateTime)]
    pub last_seen: UtcDateTime,
    /// After this the proposal, and an approval of it, no longer apply.
    #[schema(value_type = String, format = DateTime)]
    pub expires_at: UtcDateTime,
    /// What it does right now.
    pub state: ShieldProposalState,
    /// The admin's decision.
    pub status: ShieldProposalStatus,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub decided_at: Option<UtcDateTime>,
    pub decided_by: Option<i32>,
    /// Its latest automatic ban; `null` when it never had one.
    pub ban: Option<ShieldProposalBan>,
}

/// An automatic ban on a proposal's address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ShieldProposalBan {
    /// `block`, or `challenge` for an address many people share or a client
    /// that looks like a browser.
    pub verdict: ShieldEntryVerdict,
    #[schema(value_type = String, format = DateTime)]
    pub since: UtcDateTime,
    #[schema(value_type = String, format = DateTime)]
    pub until: UtcDateTime,
    /// Bans in a row, this one included; 0 once an admin lifted it.
    pub offences: i32,
}

/// What an admin decides about a proposal. There is no way back to pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShieldProposalDecision {
    Approved,
    Rejected,
}

impl From<ShieldProposalDecision> for ShieldProposalStatus {
    fn from(decision: ShieldProposalDecision) -> Self {
        match decision {
            ShieldProposalDecision::Approved => Self::Approved,
            ShieldProposalDecision::Rejected => Self::Rejected,
        }
    }
}

/// Decide several proposals at once.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DecideShieldProposalsRequest {
    /// The proposals to decide, 1 to 100.
    #[schema(min_items = 1, max_items = 100)]
    pub proposal_ids: Vec<i64>,
    pub status: ShieldProposalDecision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct DecideShieldProposalsResponse {
    pub decided: Vec<ShieldProposalResponse>,
    /// Requested proposals that no longer exist or have expired.
    pub missing: Vec<i64>,
}

/// An address or fingerprint that is let through from now on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AllowShieldProposalResponse {
    pub proposal: ShieldProposalResponse,
    /// The platform entry that allows it.
    pub entry: ShieldEntryResponse,
}

#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ShieldAutoBanPreviewQuery {
    /// Secret probes within an hour that ban, 1 to 1000; the saved setting
    /// when omitted.
    #[param(minimum = 1, maximum = 1000)]
    pub probe_threshold: Option<u32>,
}

/// What automatic bans would have done lately, and where they apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ShieldAutoBanPreview {
    /// How many days back it looked.
    pub days: i64,
    pub probe_threshold: u32,
    /// Addresses that would have been banned at least once. Those a ban
    /// never touches, such as trusted proxies, are left out.
    pub addresses: u64,
    /// There were more than were counted.
    pub truncated: bool,
    /// Environments in `selective` or `attack` mode, where a ban applies.
    pub enforcing_environments: u64,
    pub total_environments: u64,
}

impl ShieldProposalResponse {
    fn from_model(row: shield_observed::Model) -> Result<Self, ShieldConsoleError> {
        let unknown = |column: &str, value: &str| {
            ShieldConsoleError::Database(DbErr::Custom(format!(
                "shield_observed {} has an unknown {column} `{value}`",
                row.id
            )))
        };
        let kind = match row.kind.as_str() {
            "ip" => ShieldProposalKind::Ip,
            "ja4" => ShieldProposalKind::Ja4,
            other => return Err(unknown("kind", other)),
        };
        let verdict = ShieldEntryVerdict::parse(&row.verdict)
            .ok_or_else(|| unknown("verdict", &row.verdict))?;
        let status = ShieldProposalStatus::parse(&row.status)
            .ok_or_else(|| unknown("status", &row.status))?;
        let ban = match (row.banned_at, row.banned_until, row.ban_verdict.as_deref()) {
            (Some(since), Some(until), Some(verdict)) => Some(ShieldProposalBan {
                verdict: ShieldEntryVerdict::parse(verdict)
                    .ok_or_else(|| unknown("ban_verdict", verdict))?,
                since,
                until,
                offences: row.offences,
            }),
            _ => None,
        };
        let state = match (status, &ban) {
            (ShieldProposalStatus::Approved, _) => ShieldProposalState::Active,
            (ShieldProposalStatus::Rejected, _) => ShieldProposalState::Rejected,
            (ShieldProposalStatus::Pending, Some(ban)) if ban.until > Utc::now() => {
                ShieldProposalState::Active
            }
            (ShieldProposalStatus::Pending, Some(ban)) if row.last_seen <= ban.until => {
                ShieldProposalState::Ended
            }
            (ShieldProposalStatus::Pending, _) => ShieldProposalState::Review,
        };
        Ok(Self {
            id: row.id,
            kind,
            state,
            ban,
            subject: row.subject,
            verdict,
            reason: row.reason,
            hits: row.hits,
            first_seen: row.first_seen,
            last_seen: row.last_seen,
            expires_at: row.expires_at,
            status,
            decided_at: row.decided_at,
            decided_by: row.decided_by,
        })
    }
}

impl ShieldConsoleService {
    /// Proposals that have not expired, newest evidence first, a page at a
    /// time.
    pub async fn list_proposals(
        &self,
        query: ShieldProposalsQuery,
    ) -> Result<ShieldProposalPage, ShieldConsoleError> {
        let page = temps_core::pagination::clamp_page(query.page);
        let page_size = query
            .page_size
            .unwrap_or(DEFAULT_PROPOSALS_PAGE_SIZE)
            .clamp(1, MAX_PROPOSALS_PAGE_SIZE);
        let search = query
            .q
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        if search
            .as_ref()
            .is_some_and(|text| text.chars().count() > MAX_PROPOSAL_SEARCH_CHARS)
        {
            return Err(invalid(format!(
                "A search holds at most {MAX_PROPOSAL_SEARCH_CHARS} characters"
            )));
        }
        // Only the filters that are set go into the query, so each shape gets
        // its own plan on the `(status, last_seen, id)` or `(last_seen, id)`
        // index rather than a generic one that sorts every row.
        let mut matches = String::from("expires_at > now()");
        let mut values: Vec<sea_orm::Value> = Vec::new();
        if let Some(status) = query.status {
            values.push(status.as_str().into());
            matches.push_str(&format!(" AND status = ${}", values.len()));
        }
        if let Some(state) = query.state {
            matches.push_str(&format!(" AND {}", state.condition()));
        }
        // `strpos` rather than LIKE, so `%` and `_` in a search are plain text.
        if let Some(search) = search {
            values.push(search.into());
            matches.push_str(&format!(
                " AND strpos(lower(subject), lower(${})) > 0",
                values.len()
            ));
        }
        let offset = (page - 1).saturating_mul(page_size);
        let txn = self.db.begin().await?;
        let total: i64 = txn
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!("SELECT COUNT(*)::bigint AS total FROM shield_observed WHERE {matches}"),
                values.clone(),
            ))
            .await?
            .map(|row| row.try_get("", "total"))
            .transpose()?
            .unwrap_or(0);
        let limit_at = values.len() + 1;
        values.push((page_size as i64).into());
        values.push(i64::try_from(offset).unwrap_or(i64::MAX).into());
        let rows = shield_observed::Entity::find()
            .from_raw_sql(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "SELECT * FROM shield_observed WHERE {matches} \
                     ORDER BY last_seen DESC, id DESC LIMIT ${limit_at} OFFSET ${}",
                    limit_at + 1
                ),
                values,
            ))
            .all(&txn)
            .await?;
        txn.commit().await?;
        Ok(ShieldProposalPage {
            items: rows
                .into_iter()
                .map(ShieldProposalResponse::from_model)
                .collect::<Result<_, _>>()?,
            page,
            page_size,
            total: u64::try_from(total).unwrap_or(0),
        })
    }

    /// Approves or rejects a proposal, or changes an earlier decision. The
    /// snapshot compile picks the change up on its next pass.
    ///
    /// Rejecting also lifts an automatic ban and forgets the earlier ones;
    /// approving keeps the subject banned until the proposal expires. A
    /// subject the rule only challenged is challenged, never blocked.
    pub async fn decide_proposal(
        &self,
        proposal_id: i64,
        status: ShieldProposalStatus,
        decided_by: Option<i32>,
    ) -> Result<ShieldProposalResponse, ShieldConsoleError> {
        self.decide_proposals(&[proposal_id], status, decided_by)
            .await?
            .decided
            .pop()
            .ok_or(ShieldConsoleError::ProposalNotFound { proposal_id })
    }

    /// [`Self::decide_proposal`] for up to [`MAX_DECISIONS`] at once.
    pub async fn decide_proposals(
        &self,
        proposal_ids: &[i64],
        status: ShieldProposalStatus,
        decided_by: Option<i32>,
    ) -> Result<DecideShieldProposalsResponse, ShieldConsoleError> {
        if status == ShieldProposalStatus::Pending {
            return Err(invalid(
                "A proposal is approved or rejected, not set back to pending",
            ));
        }
        if proposal_ids.is_empty() || proposal_ids.len() > MAX_DECISIONS {
            return Err(invalid(format!(
                "Decide between 1 and {MAX_DECISIONS} proposals at once, not {}",
                proposal_ids.len()
            )));
        }
        let rows = decide_rows(self.db.as_ref(), proposal_ids, status, decided_by).await?;
        let missing = proposal_ids
            .iter()
            .copied()
            .filter(|id| !rows.iter().any(|row| row.id == *id))
            .collect();
        info!(
            decided = rows.len(),
            status = status.as_str(),
            "Shield proposals decided"
        );
        Ok(DecideShieldProposalsResponse {
            decided: rows
                .into_iter()
                .map(ShieldProposalResponse::from_model)
                .collect::<Result<_, _>>()?,
            missing,
        })
    }

    /// Rejects a proposal and lets its subject through from now on, with a
    /// platform entry. An entry the subject already has becomes the allow.
    pub async fn allow_proposal(
        &self,
        proposal_id: i64,
        decided_by: Option<i32>,
    ) -> Result<AllowShieldProposalResponse, ShieldConsoleError> {
        let txn = self.db.begin().await?;
        let row = decide_rows(
            &txn,
            &[proposal_id],
            ShieldProposalStatus::Rejected,
            decided_by,
        )
        .await?
        .pop()
        .ok_or(ShieldConsoleError::ProposalNotFound { proposal_id })?;
        let subject = match row.kind.as_str() {
            "ja4" => EntrySubject::parse(None, Some(&row.subject))?,
            _ => EntrySubject::parse(Some(&row.subject), None)?,
        };
        let (network, ja4) = subject.columns();
        let note = format!("Allowed from a Shield proposal: {}", row.reason);
        let updated = shield_operator_entries::Entity::find()
            .from_raw_sql(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE shield_operator_entries \
                     SET verdict = 'allow', note = $1, expires_at = NULL \
                     WHERE scope = 'platform' AND (network = $2::cidr OR ja4 = $3) \
                     RETURNING {ENTRY_COLUMNS}"
                ),
                [
                    note.clone().into(),
                    network.clone().into(),
                    ja4.clone().into(),
                ],
            ))
            .one(&txn)
            .await?;
        let entry = match updated {
            Some(entry) => entry,
            None => {
                let (_, total) = count_entries(&txn, EntryOwner::Platform, &subject).await?;
                if total >= MAX_ENTRIES_PER_SCOPE {
                    return Err(ShieldConsoleError::LimitReached {
                        scope: capitalize(&EntryOwner::Platform.describe()),
                        what: "Shield entries",
                        limit: MAX_ENTRIES_PER_SCOPE,
                    });
                }
                shield_operator_entries::Entity::find()
                    .from_raw_sql(Statement::from_sql_and_values(
                        DatabaseBackend::Postgres,
                        format!(
                            "INSERT INTO shield_operator_entries \
                                 (scope, network, ja4, verdict, note, created_by) \
                             VALUES ('platform', $1::cidr, $2, 'allow', $3, $4) \
                             RETURNING {ENTRY_COLUMNS}"
                        ),
                        [network.into(), ja4.into(), note.into(), decided_by.into()],
                    ))
                    .one(&txn)
                    .await?
                    .ok_or(DbErr::RecordNotInserted)?
            }
        };
        txn.commit().await?;
        info!(proposal_id, entry_id = entry.id, "Shield proposal allowed");
        Ok(AllowShieldProposalResponse {
            proposal: ShieldProposalResponse::from_model(row)?,
            entry: ShieldEntryResponse::from_model(entry)?,
        })
    }

    /// What automatic bans with `probe_threshold` would have done in the last
    /// week, and in how many environments a ban applies.
    pub async fn auto_ban_preview(
        &self,
        probe_threshold: u32,
        trusted_proxies: &[String],
    ) -> Result<ShieldAutoBanPreview, ShieldConsoleError> {
        let allowed = temps_config::ShieldAutoBanSettings::PROBE_THRESHOLD;
        if !allowed.contains(&probe_threshold) {
            return Err(invalid(format!(
                "probe_threshold is {probe_threshold}; it must be between {} and {}",
                allowed.start(),
                allowed.end()
            )));
        }
        let addresses = self
            .stats
            .offenders(&OffenderQuery {
                start: Utc::now() - chrono::Duration::days(PREVIEW_DAYS),
                probe_threshold,
                probe_signatures: auto_ban::probe_signatures(),
                limit: MAX_PREVIEW_ADDRESSES + 1,
            })
            .await
            .map_err(|source| ShieldConsoleError::Preview { source })?;
        let truncated = addresses.len() as u64 > MAX_PREVIEW_ADDRESSES;
        let protected =
            auto_ban::Protected::load(self.db.as_ref(), trusted_proxies, &addresses).await?;
        // The rule only bans what still waits for a decision.
        let decided = auto_ban::decided(self.db.as_ref(), &addresses).await?;
        let banned = addresses
            .iter()
            .take(MAX_PREVIEW_ADDRESSES as usize)
            .filter(|ip| !protected.covers(**ip) && !decided.contains(&ip.to_canonical()))
            .count() as u64;
        let modes = environments::Entity::find()
            .inner_join(projects::Entity)
            .filter(environments::Column::DeletedAt.is_null())
            .filter(projects::Column::IsDeleted.eq(false))
            .select_only()
            .column(environments::Column::ShieldMode)
            .column(environments::Column::AttackMode)
            .column_as(projects::Column::ShieldMode, "project_mode")
            .column_as(projects::Column::AttackMode, "project_attack")
            .into_tuple::<(Option<String>, Option<bool>, String, bool)>()
            .all(self.db.as_ref())
            .await?;
        let enforcing = modes
            .iter()
            .filter(|(mode, attack, project_mode, project_attack)| {
                ShieldMode::effective(mode.as_deref(), project_mode, *attack, *project_attack)
                    .enforces()
            })
            .count();
        Ok(ShieldAutoBanPreview {
            days: PREVIEW_DAYS,
            probe_threshold,
            addresses: banned,
            truncated,
            enforcing_environments: enforcing as u64,
            total_environments: modes.len() as u64,
        })
    }
}

/// Records the decision on the unexpired ones of `proposal_ids`. Rejecting
/// ends a running automatic ban and starts the count of them over.
/// Approving a subject the rule has only challenged, because people may
/// share it, approves a challenge and never the block that was proposed. It
/// does not matter whether that ban still runs: the page an admin decides
/// from may be older than the ban's end. A ban from before this proposal was
/// first seen belongs to an earlier one that expired, and says nothing
/// about what sends the evidence now.
async fn decide_rows<C: ConnectionTrait>(
    conn: &C,
    proposal_ids: &[i64],
    status: ShieldProposalStatus,
    decided_by: Option<i32>,
) -> Result<Vec<shield_observed::Model>, DbErr> {
    let ids = serde_json::to_value(proposal_ids).map_err(|e| DbErr::Custom(e.to_string()))?;
    shield_observed::Entity::find()
        .from_raw_sql(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE shield_observed \
             SET status = $2, decided_at = now(), decided_by = $3, \
                 verdict = CASE WHEN $2 = 'approved' AND ban_verdict = 'challenge' \
                     AND banned_at >= first_seen \
                     THEN 'challenge' ELSE verdict END, \
                 offences = CASE WHEN $2 = 'rejected' THEN 0 ELSE offences END, \
                 banned_until = CASE WHEN $2 = 'rejected' AND banned_until > now() \
                     THEN now() ELSE banned_until END \
             WHERE id IN (SELECT jsonb_array_elements_text($1::jsonb)::bigint) \
               AND expires_at > now() \
             RETURNING *",
            [ids.into(), status.as_str().into(), decided_by.into()],
        ))
        .all(conn)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::shield_console_service::tests::{database, exec, seed, service};

    /// Proposals list by state, a decision can be changed, and an expired
    /// or missing one cannot be decided.
    #[tokio::test]
    async fn proposals_are_listed_and_decided_against_postgres() {
        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.connection_arc();
        exec(
            &db,
            "INSERT INTO shield_observed (id, kind, subject, verdict, reason, first_seen, \
             last_seen, hits, expires_at) VALUES \
             (9101, 'ip', '203.0.113.7', 'block', 'exploit CVE-2021-41773', \
              now() - interval '2 hours', now() - interval '1 hour', 1, now() + interval '6 days'), \
             (9102, 'ja4', 't13d1516h2_8daaf6152771_02713d6af862', 'challenge', \
              'exploits from 20 addresses', now() - interval '2 hours', now(), 20, \
              now() + interval '1 day'), \
             (9103, 'ip', '203.0.113.8', 'challenge', '3 failed challenges', \
              now() - interval '2 days', now() - interval '2 days', 3, now() - interval '1 second')",
            vec![],
        )
        .await;
        let service = service(&test_db);

        // Newest evidence first; the expired one is gone; all start pending.
        let all = service
            .list_proposals(ShieldProposalsQuery::default())
            .await
            .unwrap();
        assert_eq!((all.total, all.page, all.page_size), (2, 1, 25));
        let all = all.items;
        assert_eq!(all.iter().map(|p| p.id).collect::<Vec<_>>(), [9102, 9101]);
        assert!(all
            .iter()
            .all(|p| p.status == ShieldProposalStatus::Pending && p.decided_at.is_none()));
        assert_eq!(all[0].kind, ShieldProposalKind::Ja4);
        assert_eq!(all[1].verdict, ShieldEntryVerdict::Block);

        let approved = service
            .decide_proposal(9101, ShieldProposalStatus::Approved, None)
            .await
            .unwrap();
        assert_eq!(approved.status, ShieldProposalStatus::Approved);
        assert!(approved.decided_at.is_some());
        let pending = service
            .list_proposals(with_status(ShieldProposalStatus::Pending))
            .await
            .unwrap()
            .items;
        assert_eq!(pending.iter().map(|p| p.id).collect::<Vec<_>>(), [9102]);

        // An approval can be withdrawn.
        service
            .decide_proposal(9101, ShieldProposalStatus::Rejected, None)
            .await
            .unwrap();
        let rejected = service
            .list_proposals(with_status(ShieldProposalStatus::Rejected))
            .await
            .unwrap()
            .items;
        assert_eq!(rejected.iter().map(|p| p.id).collect::<Vec<_>>(), [9101]);

        for missing in [9103, 9999] {
            assert!(matches!(
                service
                    .decide_proposal(missing, ShieldProposalStatus::Approved, None)
                    .await,
                Err(ShieldConsoleError::ProposalNotFound { proposal_id }) if proposal_id == missing
            ));
        }
        assert!(matches!(
            service
                .decide_proposal(9102, ShieldProposalStatus::Pending, None)
                .await,
            Err(ShieldConsoleError::Validation { .. })
        ));
    }

    fn with_status(status: ShieldProposalStatus) -> ShieldProposalsQuery {
        ShieldProposalsQuery {
            status: Some(status),
            ..ShieldProposalsQuery::default()
        }
    }

    /// More proposals than one page: each page holds the next newest, the
    /// total counts them all, and the filters, the search and the page
    /// size apply together. A search is plain text, not a pattern.
    #[tokio::test]
    async fn proposals_page_newest_first_and_search_by_subject() {
        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.connection_arc();
        // 130 addresses, 198.51.100.1 seen most recently; every tenth rejected.
        exec(
            &db,
            "INSERT INTO shield_observed (kind, subject, verdict, reason, first_seen, last_seen, \
             hits, expires_at, status) \
             SELECT 'ip', '198.51.100.' || n, 'block', 'exploit CVE-2021-41773', \
                 now() - interval '1 day', now() - n * interval '1 minute', 1, \
                 now() + interval '7 days', \
                 CASE WHEN n % 10 = 0 THEN 'rejected' ELSE 'pending' END \
             FROM generate_series(1, 130) AS n",
            vec![],
        )
        .await;
        let service = service(&test_db);
        let subjects = |page: &ShieldProposalPage| {
            page.items
                .iter()
                .map(|p| p.subject.clone())
                .collect::<Vec<_>>()
        };
        let query = |page: Option<u64>, page_size: Option<u64>| ShieldProposalsQuery {
            page,
            page_size,
            ..ShieldProposalsQuery::default()
        };

        let first = service.list_proposals(query(None, None)).await.unwrap();
        assert_eq!((first.total, first.page, first.page_size), (130, 1, 25));
        assert_eq!(first.items.len(), 25);
        assert_eq!(first.items[0].subject, "198.51.100.1");
        assert!(first
            .items
            .windows(2)
            .all(|pair| pair[0].last_seen >= pair[1].last_seen));

        let second = service.list_proposals(query(Some(2), None)).await.unwrap();
        assert_eq!(second.items[0].subject, "198.51.100.26");
        let last = service.list_proposals(query(Some(6), None)).await.unwrap();
        assert_eq!(subjects(&last).len(), 5);
        assert_eq!(
            subjects(&last).last().map(String::as_str),
            Some("198.51.100.130")
        );
        let past = service.list_proposals(query(Some(9), None)).await.unwrap();
        assert!(past.items.is_empty());
        assert_eq!(past.total, 130);

        // Every proposal turns up exactly once across the pages.
        let mut seen = Vec::new();
        for page in 1..=2 {
            let page = service
                .list_proposals(query(Some(page), Some(100)))
                .await
                .unwrap();
            seen.extend(subjects(&page));
        }
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 130);

        // The page size is bounded; page 0 reads as the first.
        let clamped = service
            .list_proposals(query(Some(0), Some(10_000)))
            .await
            .unwrap();
        assert_eq!(
            (clamped.page, clamped.page_size, clamped.items.len()),
            (1, 100, 100)
        );

        let rejected = service
            .list_proposals(with_status(ShieldProposalStatus::Rejected))
            .await
            .unwrap();
        assert_eq!(rejected.total, 13);
        assert_eq!(rejected.items[0].subject, "198.51.100.10");

        let search = |q: &str, status: Option<ShieldProposalStatus>| ShieldProposalsQuery {
            q: Some(q.to_string()),
            status,
            ..ShieldProposalsQuery::default()
        };
        // 198.51.100.12 and 120 to 129, newest first.
        let found = service
            .list_proposals(search(" 100.12 ", None))
            .await
            .unwrap();
        assert_eq!(found.total, 11);
        assert_eq!(found.items[0].subject, "198.51.100.12");
        let found = service
            .list_proposals(search("100.12", Some(ShieldProposalStatus::Rejected)))
            .await
            .unwrap();
        assert_eq!(subjects(&found), ["198.51.100.120"]);
        for pattern in ["%", "_", "198.51.100.1_"] {
            assert_eq!(
                service
                    .list_proposals(search(pattern, None))
                    .await
                    .unwrap()
                    .total,
                0,
                "{pattern}"
            );
        }
        assert!(matches!(
            service.list_proposals(search(&"a".repeat(65), None)).await,
            Err(ShieldConsoleError::Validation { .. })
        ));
    }

    fn in_state(state: ShieldProposalState) -> ShieldProposalsQuery {
        ShieldProposalsQuery {
            state: Some(state),
            ..ShieldProposalsQuery::default()
        }
    }

    /// One proposal per way it can stand, 9201 to 9207.
    async fn seed_states(db: &sea_orm::DatabaseConnection) {
        exec(
            db,
            "INSERT INTO shield_observed (id, kind, subject, verdict, reason, first_seen, \
             last_seen, hits, expires_at, status, banned_at, banned_until, ban_verdict, offences) \
             SELECT v.id, 'ip', '203.0.113.' || v.id - 9200, 'block', 'probe secrets-probe', \
                 now() - interval '1 day', now() - v.seen, 5, now() + interval '6 days', v.status, \
                 now() - interval '1 day', now() + v.until, 'block', v.offences \
             FROM (VALUES \
                 (9201, interval '1 hour', 'pending', NULL::interval, 0), \
                 (9202, interval '1 hour', 'approved', NULL, 0), \
                 (9203, interval '1 hour', 'rejected', NULL, 0), \
                 (9204, interval '1 hour', 'pending', interval '2 hours', 2), \
                 (9205, interval '3 hours', 'pending', interval '-2 hours', 1), \
                 (9206, interval '1 hour', 'pending', interval '-2 hours', 1), \
                 (9207, interval '1 hour', 'approved', interval '-2 hours', 1) \
             ) AS v(id, seen, status, until, offences) WHERE v.until IS NOT NULL",
            vec![],
        )
        .await;
        exec(
            db,
            "INSERT INTO shield_observed (id, kind, subject, verdict, reason, first_seen, \
             last_seen, hits, expires_at, status) \
             SELECT 9200 + n, 'ip', '203.0.113.' || n, 'block', 'probe secrets-probe', \
                 now() - interval '1 day', now() - interval '1 hour', 5, \
                 now() + interval '6 days', status \
             FROM (VALUES (1, 'pending'), (2, 'approved'), (3, 'rejected')) AS v(n, status)",
            vec![],
        )
        .await;
    }

    /// The filter in SQL and the state in the answer agree on every row.
    #[tokio::test]
    async fn a_proposal_is_in_exactly_one_state() {
        let Some(test_db) = database().await else {
            return;
        };
        seed_states(&test_db.connection_arc()).await;
        let service = service(&test_db);
        for (state, expected) in [
            // 9206 was seen again after its ban ended.
            (ShieldProposalState::Review, vec![9201, 9206]),
            (ShieldProposalState::Active, vec![9202, 9204, 9207]),
            (ShieldProposalState::Ended, vec![9205]),
            (ShieldProposalState::Rejected, vec![9203]),
        ] {
            let page = service.list_proposals(in_state(state)).await.unwrap();
            let mut ids: Vec<i64> = page.items.iter().map(|p| p.id).collect();
            ids.sort_unstable();
            assert_eq!(ids, expected, "{state:?}");
            assert!(page.items.iter().all(|p| p.state == state), "{state:?}");
        }
        let active = service
            .list_proposals(in_state(ShieldProposalState::Active))
            .await
            .unwrap();
        let banned = active.items.iter().find(|p| p.id == 9204).unwrap();
        let ban = banned.ban.as_ref().unwrap();
        assert_eq!((ban.verdict, ban.offences), (ShieldEntryVerdict::Block, 2));
        assert_eq!(banned.status, ShieldProposalStatus::Pending);
    }

    #[tokio::test]
    async fn several_are_decided_at_once_and_a_rejection_lifts_the_ban() {
        let Some(test_db) = database().await else {
            return;
        };
        seed_states(&test_db.connection_arc()).await;
        let service = service(&test_db);
        let outcome = service
            .decide_proposals(&[9201, 9204, 9999], ShieldProposalStatus::Rejected, None)
            .await
            .unwrap();
        assert_eq!(outcome.missing, [9999]);
        assert_eq!(outcome.decided.len(), 2);
        let lifted = outcome.decided.iter().find(|p| p.id == 9204).unwrap();
        assert_eq!(lifted.state, ShieldProposalState::Rejected);
        let ban = lifted.ban.as_ref().unwrap();
        // Both times are the database's, so no clocks are compared.
        assert_eq!(Some(ban.until), lifted.decided_at, "{ban:?}");
        assert_eq!(ban.offences, 0);
        // One never banned stays so.
        let plain = outcome.decided.iter().find(|p| p.id == 9201).unwrap();
        assert_eq!(plain.ban, None);
        // The others were not asked about.
        let active = service
            .list_proposals(in_state(ShieldProposalState::Active))
            .await
            .unwrap();
        assert_eq!(active.total, 2);

        for ids in [vec![], (0..101).collect::<Vec<i64>>()] {
            assert!(matches!(
                service
                    .decide_proposals(&ids, ShieldProposalStatus::Approved, None)
                    .await,
                Err(ShieldConsoleError::Validation { .. })
            ));
        }
    }

    /// The rule only challenges an address people may share. Approving it
    /// approves the challenge, whether the ban still runs or ended while the
    /// page was open; the block that was proposed is approved only where the
    /// rule itself blocked, or never acted.
    #[tokio::test]
    async fn keeping_a_ban_keeps_what_it_does() {
        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.connection_arc();
        exec(
            &db,
            "INSERT INTO shield_observed (id, kind, subject, verdict, reason, first_seen, \
             last_seen, hits, expires_at, status, banned_at, banned_until, ban_verdict, offences) \
             SELECT v.id, 'ip', '203.0.113.' || v.id - 9300, 'block', 'probe secrets-probe', \
                 now() - interval '1 day', now() - interval '1 hour', 5, \
                 now() + interval '6 days', 'pending', now() - interval '1 day', \
                 now() + v.until, v.ban_verdict, 1 \
             FROM (VALUES \
                 (9301, interval '2 hours', 'challenge'), \
                 (9302, interval '2 hours', 'block'), \
                 (9303, interval '-2 hours', 'challenge'), \
                 (9304, interval '-2 hours', 'block') \
             ) AS v(id, until, ban_verdict)",
            vec![],
        )
        .await;
        // One challenged a month ago, whose proposal expired and was made
        // again from what it sent today.
        exec(
            &db,
            "INSERT INTO shield_observed (id, kind, subject, verdict, reason, first_seen, \
             last_seen, hits, expires_at, banned_at, banned_until, ban_verdict, offences) \
             VALUES (9306, 'ip', '203.0.113.6', 'block', 'exploit CVE-2021-41773', \
             now() - interval '2 hours', now() - interval '1 hour', 1, \
             now() + interval '6 days', now() - interval '20 days', \
             now() - interval '19 days', 'challenge', 1)",
            vec![],
        )
        .await;
        // One the rule never acted on.
        exec(
            &db,
            "INSERT INTO shield_observed (id, kind, subject, verdict, reason, first_seen, \
             last_seen, hits, expires_at) VALUES (9305, 'ip', '203.0.113.5', 'block', \
             'probe secrets-probe', now() - interval '1 day', now() - interval '1 hour', 5, \
             now() + interval '6 days')",
            vec![],
        )
        .await;
        let service = service(&test_db);
        let outcome = service
            .decide_proposals(
                &[9301, 9302, 9303, 9304, 9305, 9306],
                ShieldProposalStatus::Approved,
                None,
            )
            .await
            .unwrap();
        let verdict = |id: i64| {
            let proposal = outcome.decided.iter().find(|p| p.id == id).unwrap();
            assert_eq!(proposal.status, ShieldProposalStatus::Approved, "{id}");
            assert_eq!(proposal.state, ShieldProposalState::Active, "{id}");
            proposal.verdict
        };
        assert_eq!(verdict(9301), ShieldEntryVerdict::Challenge);
        assert_eq!(verdict(9302), ShieldEntryVerdict::Block);
        // Its ban ended before the click; it is still only challenged.
        assert_eq!(verdict(9303), ShieldEntryVerdict::Challenge);
        assert_eq!(verdict(9304), ShieldEntryVerdict::Block);
        assert_eq!(verdict(9305), ShieldEntryVerdict::Block);
        // The challenge was for an earlier proposal; this one is a block.
        assert_eq!(verdict(9306), ShieldEntryVerdict::Block);

        // What the proxy is given is the same.
        let enforced = db
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT id, verdict FROM shield_observed WHERE id BETWEEN 9301 AND 9306 \
                 ORDER BY id",
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get::<String>("", "verdict").unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            enforced,
            ["challenge", "block", "challenge", "block", "block", "block"]
        );

        // Withdrawing and approving again does not bring the block back.
        for status in [
            ShieldProposalStatus::Rejected,
            ShieldProposalStatus::Approved,
        ] {
            let again = service.decide_proposal(9301, status, None).await.unwrap();
            assert_eq!(again.verdict, ShieldEntryVerdict::Challenge, "{status:?}");
        }
    }

    #[tokio::test]
    async fn allowing_lifts_the_ban_and_adds_one_entry() {
        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.connection_arc();
        seed_states(&db).await;
        // An older entry for the same address, and a neighbour's.
        exec(
            &db,
            "INSERT INTO shield_operator_entries (scope, network, verdict, expires_at) VALUES \
             ('platform', '203.0.113.4/32', 'block', now() + interval '1 day'), \
             ('platform', '203.0.113.0/24', 'log', NULL)",
            vec![],
        )
        .await;
        let service = service(&test_db);

        let allowed = service.allow_proposal(9201, None).await.unwrap();
        assert_eq!(allowed.proposal.state, ShieldProposalState::Rejected);
        assert_eq!(allowed.entry.verdict, ShieldEntryVerdict::Allow);
        assert_eq!(allowed.entry.network.as_deref(), Some("203.0.113.1/32"));

        // The entry it had becomes the allow, for good.
        let allowed = service.allow_proposal(9204, None).await.unwrap();
        assert_eq!(allowed.entry.verdict, ShieldEntryVerdict::Allow);
        assert_eq!(allowed.entry.expires_at, None);
        let entries = service.list_entries(EntryOwner::Platform).await.unwrap();
        assert_eq!(entries.len(), 3);
        let neighbour = entries
            .iter()
            .find(|e| e.network.as_deref() == Some("203.0.113.0/24"))
            .unwrap();
        assert_eq!(neighbour.verdict, ShieldEntryVerdict::Log);

        assert!(matches!(
            service.allow_proposal(9999, None).await,
            Err(ShieldConsoleError::ProposalNotFound { proposal_id: 9999 })
        ));
    }

    #[tokio::test]
    async fn the_preview_leaves_out_protected_addresses_and_counts_where_bans_apply() {
        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.connection_arc();
        // Three environments, one of them in `selective`.
        seed(&db).await;
        exec(
            &db,
            "INSERT INTO shield_events (timestamp, project_id, environment_id, request_id, kind, \
             ip, verdict, mode, reasons, signature, host, path, user_agent) \
             SELECT now() - interval '2 days', 7101, 7201, 'req', 'verdict', ip, 'log', 'log', \
                 '[]', 'CVE-2021-41773', 'a.test', '/', 'ua' \
             FROM unnest(ARRAY['45.33.40.7', '45.33.40.8', '10.0.0.5', '104.16.0.1', \
                 '45.33.40.9', '45.33.40.10', '45.33.40.11', '45.33.40.12']) AS ip",
            vec![],
        )
        .await;
        // The rule bans only what waits for a decision: not `.9`, rejected,
        // nor `.10`, approved. `.11` was rejected in a proposal that has
        // expired, and `.12` still waits, so both count.
        exec(
            &db,
            "INSERT INTO shield_observed (kind, subject, verdict, reason, first_seen, last_seen, \
             hits, expires_at, status) \
             SELECT 'ip', v.subject, 'block', 'exploit CVE-2021-41773', now() - interval '3 days', \
                 now() - interval '2 days', 1, now() + v.expires, v.status \
             FROM (VALUES \
                 ('45.33.40.9', 'rejected', interval '5 days'), \
                 ('45.33.40.10', 'approved', interval '5 days'), \
                 ('45.33.40.11', 'rejected', interval '-1 hour'), \
                 ('45.33.40.12', 'pending', interval '5 days') \
             ) AS v(subject, status, expires)",
            vec![],
        )
        .await;
        let service = service(&test_db);
        let preview = service
            .auto_ban_preview(5, &["45.33.40.8".to_string()])
            .await
            .unwrap();
        assert_eq!(
            preview,
            ShieldAutoBanPreview {
                days: 7,
                probe_threshold: 5,
                addresses: 3,
                truncated: false,
                enforcing_environments: 1,
                total_environments: 3,
            }
        );
        assert!(matches!(
            service.auto_ban_preview(0, &[]).await,
            Err(ShieldConsoleError::Validation { .. })
        ));
    }
}
