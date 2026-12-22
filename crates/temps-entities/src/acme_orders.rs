// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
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

/// Ends the orders of domain `domain_id` still waiting to be finalized: a
/// certificate was imported for it, and finalizing one of them would put an
/// older one over it. Called in the transaction that stores the import, after
/// the write to the domain's row. The orders stay, invalid, with the receipt
/// of the DNS records published for them.
pub async fn supersede_pending<C: ConnectionTrait>(conn: &C, domain_id: i32) -> Result<u64, DbErr> {
    use sea_orm::sea_query::Expr;
    Ok(Entity::update_many()
        .col_expr(Column::Status, Expr::value(STATUS_INVALID))
        .col_expr(
            Column::Error,
            Expr::value("a certificate was imported for this domain after the order was placed"),
        )
        .col_expr(Column::UpdatedAt, Expr::value(chrono::Utc::now()))
        .filter(Column::DomainId.eq(domain_id))
        .filter(Column::Status.is_in(["pending", "ready"]))
        .exec(conn)
        .await?
        .rows_affected)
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
