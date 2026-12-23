// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Counts over received mail: how much arrived and how much failed SES'
//! spam, virus, SPF, DKIM and DMARC checks, per day and per sender domain.
//! Read from the verdicts stored with each message; nothing new is recorded.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, EntityTrait, FromQueryResult, QueryFilter,
    QueryOrder, QuerySelect,
};
use temps_entities::{email_inbound_messages, email_inbound_unrouted};

use crate::error::InboundError;

/// Default and maximum length of the stats window, in days.
pub const DEFAULT_STATS_DAYS: u32 = 30;
pub const MAX_STATS_DAYS: u32 = 90;
/// How many sender domains the breakdown lists.
pub const TOP_SENDERS: u64 = 10;
/// How long the unrouted log keeps entries (see `RetentionService`).
const UNROUTED_RETENTION_DAYS: i64 = 7;

/// SES' verdict for a failed check.
const FAIL: &str = "FAIL";

/// Which messages a list keeps, by their SES verdicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictFilter {
    /// Failed the spam, virus or DMARC check.
    Suspicious,
    /// Failed none of the spam, virus and DMARC checks.
    Clean,
    Spam,
    Virus,
    DmarcFail,
    SpfFail,
    DkimFail,
}

impl VerdictFilter {
    /// The condition on `email_inbound_messages` that keeps matching rows.
    pub fn condition(self) -> Condition {
        use email_inbound_messages::Column as C;
        let failed = |c: C| Condition::all().add(c.eq(FAIL));
        // A missing verdict did not fail.
        let not_failed = |c: C| Condition::any().add(c.is_null()).add(c.ne(FAIL));
        match self {
            Self::Suspicious => Condition::any()
                .add(failed(C::SpamVerdict))
                .add(failed(C::VirusVerdict))
                .add(failed(C::DmarcVerdict)),
            Self::Clean => Condition::all()
                .add(not_failed(C::SpamVerdict))
                .add(not_failed(C::VirusVerdict))
                .add(not_failed(C::DmarcVerdict)),
            Self::Spam => failed(C::SpamVerdict),
            Self::Virus => failed(C::VirusVerdict),
            Self::DmarcFail => failed(C::DmarcVerdict),
            Self::SpfFail => failed(C::SpfVerdict),
            Self::DkimFail => failed(C::DkimVerdict),
        }
    }
}

/// Which mail the stats cover.
#[derive(Debug, Clone, Default)]
pub struct StatsFilter {
    pub project_id: Option<i32>,
    pub inbound_domain_id: Option<i32>,
    pub address_id: Option<i32>,
    /// Projects the caller may not see (team-based access).
    pub exclude_project_ids: Vec<i32>,
    /// Window length in days, clamped to 1..=`MAX_STATS_DAYS`.
    pub days: Option<u32>,
    /// Count the unrouted log too. It belongs to no project, so only for a
    /// caller who may read domain-level data and is not filtering by project
    /// or address.
    pub include_unrouted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, FromQueryResult)]
pub struct VerdictCounts {
    pub received: i64,
    pub suspicious: i64,
    pub spam: i64,
    pub virus: i64,
    pub dmarc_fail: i64,
    pub spf_fail: i64,
    pub dkim_fail: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyCount {
    /// Start of the UTC day.
    pub day: DateTime<Utc>,
    pub received: i64,
    pub suspicious: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct SenderCount {
    /// The part of the sender address after `@`, lowercase.
    pub domain: String,
    pub received: i64,
    pub suspicious: i64,
    pub spf_fail: i64,
    pub dkim_fail: i64,
    pub dmarc_fail: i64,
}

#[derive(Debug, Clone)]
pub struct InboundStats {
    /// Start of the window: midnight UTC, `days - 1` days before today.
    pub since: DateTime<Utc>,
    pub days: u32,
    pub totals: VerdictCounts,
    /// One entry per day in the window, oldest first, zero when none.
    pub daily: Vec<DailyCount>,
    /// The busiest sender domains, most mail first.
    pub senders: Vec<SenderCount>,
    /// Mail to addresses nobody created, within the window and the 7 days
    /// the log keeps. `None` when not requested.
    pub unrouted: Option<u64>,
}

const SUSPICIOUS_SQL: &str =
    "(spam_verdict = 'FAIL' OR virus_verdict = 'FAIL' OR dmarc_verdict = 'FAIL')";

fn count_where(predicate: &str) -> sea_orm::sea_query::SimpleExpr {
    Expr::cust(format!("COUNT(*) FILTER (WHERE {predicate})"))
}

pub struct InboundStatsService {
    db: Arc<DatabaseConnection>,
}

impl InboundStatsService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    pub async fn stats(&self, filter: StatsFilter) -> Result<InboundStats, InboundError> {
        self.stats_at(filter, Utc::now()).await
    }

    /// `stats` as of `now`, for tests.
    pub(crate) async fn stats_at(
        &self,
        filter: StatsFilter,
        now: DateTime<Utc>,
    ) -> Result<InboundStats, InboundError> {
        use email_inbound_messages::Column as C;
        let days = filter
            .days
            .unwrap_or(DEFAULT_STATS_DAYS)
            .clamp(1, MAX_STATS_DAYS);
        let today = now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .map(|t| t.and_utc())
            .unwrap_or(now);
        let since = today - Duration::days(i64::from(days) - 1);

        let mut condition = Condition::all().add(C::ReceivedAt.gte(since));
        if let Some(id) = filter.project_id {
            condition = condition.add(C::ProjectId.eq(id));
        }
        if let Some(id) = filter.inbound_domain_id {
            condition = condition.add(C::InboundDomainId.eq(id));
        }
        if let Some(id) = filter.address_id {
            condition = condition.add(C::AddressId.eq(id));
        }
        if !filter.exclude_project_ids.is_empty() {
            condition = condition.add(C::ProjectId.is_not_in(filter.exclude_project_ids.clone()));
        }
        let base = email_inbound_messages::Entity::find().filter(condition);
        let with_counts = |query: sea_orm::Select<email_inbound_messages::Entity>| {
            query
                .column_as(Expr::cust("COUNT(*)"), "received")
                .column_as(count_where(SUSPICIOUS_SQL), "suspicious")
        };

        let totals = with_counts(base.clone().select_only())
            .column_as(count_where("spam_verdict = 'FAIL'"), "spam")
            .column_as(count_where("virus_verdict = 'FAIL'"), "virus")
            .column_as(count_where("dmarc_verdict = 'FAIL'"), "dmarc_fail")
            .column_as(count_where("spf_verdict = 'FAIL'"), "spf_fail")
            .column_as(count_where("dkim_verdict = 'FAIL'"), "dkim_fail")
            .into_model::<VerdictCounts>()
            .one(self.db.as_ref())
            .await?
            .unwrap_or_default();

        #[derive(FromQueryResult)]
        struct DayRow {
            day: DateTime<Utc>,
            received: i64,
            suspicious: i64,
        }
        let by_day: HashMap<DateTime<Utc>, DayRow> = with_counts(
            base.clone()
                .select_only()
                .column_as(Expr::cust("date_trunc('day', received_at, 'UTC')"), "day"),
        )
        .group_by(Expr::cust("date_trunc('day', received_at, 'UTC')"))
        .into_model::<DayRow>()
        .all(self.db.as_ref())
        .await?
        .into_iter()
        .map(|row| (row.day, row))
        .collect();
        let daily = (0..i64::from(days))
            .map(|offset| {
                let day = since + Duration::days(offset);
                let row = by_day.get(&day);
                DailyCount {
                    day,
                    received: row.map_or(0, |r| r.received),
                    suspicious: row.map_or(0, |r| r.suspicious),
                }
            })
            .collect();

        let sender_domain = "lower(split_part(from_address, '@', 2))";
        let senders = with_counts(
            base.select_only()
                .column_as(Expr::cust(sender_domain), "domain"),
        )
        .column_as(count_where("spf_verdict = 'FAIL'"), "spf_fail")
        .column_as(count_where("dkim_verdict = 'FAIL'"), "dkim_fail")
        .column_as(count_where("dmarc_verdict = 'FAIL'"), "dmarc_fail")
        .group_by(Expr::cust(sender_domain))
        .order_by_desc(Expr::cust("COUNT(*)"))
        .order_by_asc(Expr::cust(sender_domain))
        .limit(TOP_SENDERS)
        .into_model::<SenderCount>()
        .all(self.db.as_ref())
        .await?;

        let unrouted = if filter.include_unrouted {
            use email_inbound_unrouted::Column as U;
            let from = since.max(now - Duration::days(UNROUTED_RETENTION_DAYS));
            let mut query = email_inbound_unrouted::Entity::find().filter(U::ReceivedAt.gte(from));
            if let Some(id) = filter.inbound_domain_id {
                query = query.filter(U::InboundDomainId.eq(id));
            }
            Some(sea_orm::PaginatorTrait::count(query, self.db.as_ref()).await?)
        } else {
            None
        };

        Ok(InboundStats {
            since,
            days,
            totals,
            daily,
            senders,
            unrouted,
        })
    }
}

#[cfg(test)]
mod tests;
