// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a project's deployments may do in the Temps API.
//!
//! A project without a row has [`DeploymentApiAccess::Full`], what every
//! project had before the choice existed.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;
use utoipa::ToSchema;

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    ToSchema,
    DeriveActiveEnum,
    EnumIter,
    Default,
)]
#[sea_orm(rs_type = "String", db_type = "Text")]
#[serde(rename_all = "snake_case")]
pub enum DeploymentApiAccess {
    /// Deployments get no `TEMPS_API_TOKEN`.
    #[sea_orm(string_value = "none")]
    #[serde(rename = "none")]
    NoToken,
    /// Their token covers only the features chosen for the project.
    #[sea_orm(string_value = "features")]
    Features,
    /// Their token may do everything a deployment token can.
    #[default]
    #[sea_orm(string_value = "full")]
    Full,
}

impl DeploymentApiAccess {
    pub fn as_str(&self) -> &'static str {
        match self {
            DeploymentApiAccess::NoToken => "none",
            DeploymentApiAccess::Features => "features",
            DeploymentApiAccess::Full => "full",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_deployment_api_access")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project_id: i32,
    pub mode: DeploymentApiAccess,
    /// The feature names chosen, read only with `Features`.
    pub features: Json,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
