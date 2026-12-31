// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The destinations an administrator approved to receive security
//! notifications. Notification routes do not decide it: they can be changed
//! by accounts that may not see who did what on the instance.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "security_notification_destinations")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    /// The approved notification provider; `None` is Temps Cloud, which has
    /// no provider row. Unique, Temps Cloud included.
    pub provider_id: Option<i32>,
    pub approved_by: Option<i32>,
    pub approved_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::notification_providers::Entity",
        from = "Column::ProviderId",
        to = "super::notification_providers::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Provider,
}

impl Related<super::notification_providers::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Provider.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
