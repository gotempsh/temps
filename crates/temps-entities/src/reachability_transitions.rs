// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One change of an address between reachable and not reachable.
//!
//! The newest row of an `(environment_id, address)` is the address's current
//! state. Rows are written only when the state changes.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// `state` and `from_state` of an address visitors can get to.
pub const REACHABLE: &str = "reachable";
/// `state` and `from_state` of an address visitors cannot get to.
pub const NOT_REACHABLE: &str = "not_reachable";

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "reachability_transitions")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub environment_id: i32,
    /// The hostname, without a scheme.
    pub address: String,
    /// How traffic got in when the state was judged (`tunnel:<name>`,
    /// `direct:<node>`); `None` while nothing did.
    pub way_in: Option<String>,
    /// The state it left; `None` the first time the address was judged.
    pub from_state: Option<String>,
    /// [`REACHABLE`] or [`NOT_REACHABLE`].
    pub state: String,
    /// Why, in the words the Domains page shows.
    pub reason: String,
    pub at: DBDateTime,
    /// Who the address was open to when it was last judged reachable, as
    /// `temps_core::environment_address::ReachExtent` names it. The row of
    /// a break keeps who the address was open to before it. `None` on a row
    /// written before this was recorded, and for an address that was never
    /// judged reachable.
    pub extent: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::environments::Entity",
        from = "Column::EnvironmentId",
        to = "super::environments::Column::Id"
    )]
    Environment,
}

impl Related<super::environments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Environment.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
