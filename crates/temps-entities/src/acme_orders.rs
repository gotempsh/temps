// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr, QueryOrder, QuerySelect};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "acme_orders")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub order_url: String,
    pub domain_id: i32,
    pub email: String,
    pub status: String,
    pub identifiers: Json,
    pub authorizations: Option<Json>,
    pub finalize_url: Option<String>,
    pub certificate_url: Option<String>,
    pub error: Option<String>,
    pub error_type: Option<String>,
    pub token: Option<String>, // For fast HTTP-01 challenge lookups (indexed)
    pub key_authorization: Option<String>, // For fast HTTP-01 challenge lookups
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
    pub expires_at: Option<DBDateTime>,
}

/// `status` of an order that can never be finalized any more.
pub const STATUS_INVALID: &str = "invalid";

/// `status` of an order that gave its certificate. It is only kept while its
/// receipt lists DNS records still to be removed.
pub const STATUS_VALID: &str = "valid";

/// `status` of the orders that can still be finalized.
pub const OPEN_STATUSES: [&str; 2] = ["pending", "ready"];

/// Whether an order with this `status` can still be finalized.
pub fn is_open(status: &str) -> bool {
    OPEN_STATUSES.contains(&status)
}

/// Ends the orders of domain `domain_id` still waiting to be finalized: a
/// certificate was imported for it, and finalizing one of them would put an
/// older one over it. Called in the transaction that stores the import, after
/// the write to the domain's row. The orders stay, invalid, with the receipt
/// of the DNS records published for them.
pub async fn supersede_pending<C: ConnectionTrait>(conn: &C, domain_id: i32) -> Result<u64, DbErr> {
    end_open(
        conn,
        Column::DomainId.eq(domain_id),
        "a certificate was imported for this domain after the order was placed",
    )
    .await
}

/// Ends every open order of domain `domain_id` but the one at `kept`, which
/// replaces them. Called with the domain's row locked.
pub async fn supersede_others<C: ConnectionTrait>(
    conn: &C,
    domain_id: i32,
    kept: &str,
) -> Result<u64, DbErr> {
    end_open(
        conn,
        Column::DomainId
            .eq(domain_id)
            .and(Column::OrderUrl.ne(kept)),
        "a newer order for this domain replaced it",
    )
    .await
}

/// Ends the order of domain `domain_id` at `order_url`, for `reason`, unless
/// it was finalized or ended already.
pub async fn end<C: ConnectionTrait>(
    conn: &C,
    domain_id: i32,
    order_url: &str,
    reason: &str,
) -> Result<u64, DbErr> {
    end_open(
        conn,
        Column::DomainId
            .eq(domain_id)
            .and(Column::OrderUrl.eq(order_url)),
        reason,
    )
    .await
}

async fn end_open<C: ConnectionTrait>(
    conn: &C,
    which: sea_orm::sea_query::SimpleExpr,
    reason: &str,
) -> Result<u64, DbErr> {
    use sea_orm::sea_query::Expr;
    Ok(Entity::update_many()
        .col_expr(Column::Status, Expr::value(STATUS_INVALID))
        .col_expr(Column::Error, Expr::value(reason))
        .col_expr(Column::UpdatedAt, Expr::value(chrono::Utc::now()))
        .filter(which)
        .filter(Column::Status.is_in(OPEN_STATUSES))
        .exec(conn)
        .await?
        .rows_affected)
}

/// The order of domain `domain_id` at `order_url` while it can still be
/// finalized, held until the transaction ends: whatever else is written to it
/// (the receipt of its DNS records) was written before, or finds it done with.
pub async fn open_for_update<C: ConnectionTrait>(
    conn: &C,
    domain_id: i32,
    order_url: &str,
) -> Result<Option<Model>, DbErr> {
    Ok(Entity::find()
        .filter(Column::DomainId.eq(domain_id))
        .filter(Column::OrderUrl.eq(order_url))
        .lock_exclusive()
        .one(conn)
        .await?
        .filter(|order| is_open(&order.status)))
}

/// The newest order of domain `domain_id`, whatever became of it, held until
/// the transaction ends. Called with the domain's row locked.
pub async fn latest_for_update<C: ConnectionTrait>(
    conn: &C,
    domain_id: i32,
) -> Result<Option<Model>, DbErr> {
    Entity::find()
        .filter(Column::DomainId.eq(domain_id))
        .order_by_desc(Column::CreatedAt)
        .lock_exclusive()
        .one(conn)
        .await
}

/// Whether the order of domain `domain_id` at `order_url` can still be
/// finalized: it was not replaced, cancelled, finalized or ended. The answer
/// holds for as long as the domain's row is locked.
pub async fn still_open<C: ConnectionTrait>(
    conn: &C,
    domain_id: i32,
    order_url: &str,
) -> Result<bool, DbErr> {
    Ok(Entity::find()
        .filter(Column::DomainId.eq(domain_id))
        .filter(Column::OrderUrl.eq(order_url))
        .one(conn)
        .await?
        .is_some_and(|order| is_open(&order.status)))
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::domains::Entity",
        from = "Column::DomainId",
        to = "super::domains::Column::Id"
    )]
    Domain,
}

impl Related<super::domains::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Domain.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();

        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}
