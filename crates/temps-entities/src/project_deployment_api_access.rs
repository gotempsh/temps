// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a project's deployments may do in the Temps API.
//!
//! A project without a row has [`DeploymentApiAccess::Full`]: it is from before
//! the choice existed. One created since has a row, written by the insert
//! trigger on `projects`.

use crate::deployment_tokens::DeploymentTokenPermission;
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::OnConflict;
use sea_orm::Set;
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

/// Where a person chooses it, for messages to somebody whose app was refused.
pub const DEPLOYMENT_API_ACCESS_SETTING: &str =
    "'Access to the Temps API' in the project's Settings, Deployment tokens";

/// A part of the Temps API a deployed application can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentApiFeature {
    /// Add details to the visitors analytics recorded.
    Visitors,
    /// Read analytics.
    Analytics,
    /// Send email.
    Email,
    /// Call models through the AI gateway.
    Ai,
    /// Read feature flags.
    Flags,
    /// Use the KV store.
    Kv,
    /// Use blob storage.
    Blob,
    /// Upload source maps and other release files while building.
    SourceMaps,
}

impl DeploymentApiFeature {
    pub const ALL: [Self; 8] = [
        Self::Visitors,
        Self::Analytics,
        Self::Email,
        Self::Ai,
        Self::Flags,
        Self::Kv,
        Self::Blob,
        Self::SourceMaps,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Visitors => "visitors",
            Self::Analytics => "analytics",
            Self::Email => "email",
            Self::Ai => "ai",
            Self::Flags => "flags",
            Self::Kv => "kv",
            Self::Blob => "blob",
            Self::SourceMaps => "source_maps",
        }
    }

    /// What a token needs for the feature.
    pub fn permissions(self) -> &'static [DeploymentTokenPermission] {
        use DeploymentTokenPermission as Token;
        match self {
            Self::Visitors => &[Token::VisitorsEnrich],
            Self::Analytics => &[Token::AnalyticsRead],
            Self::Email => &[Token::EmailsSend],
            Self::Ai => &[Token::AiGatewayExecute],
            Self::Flags => &[Token::FlagsRead],
            Self::Kv => &[Token::KvRead, Token::KvWrite, Token::KvDelete],
            Self::Blob => &[Token::BlobRead, Token::BlobWrite, Token::BlobDelete],
            Self::SourceMaps => &[Token::SourceMapsWrite],
        }
    }
}

/// The permissions a deployment's token carries under `mode`.
///
/// Sending telemetry is always among them. Deployments made before telemetry
/// had a token of its own send it with this one, and would fall silent.
pub fn permissions_for(
    mode: DeploymentApiAccess,
    features: &[DeploymentApiFeature],
) -> Vec<String> {
    let telemetry = DeploymentTokenPermission::EventsWrite.as_str().to_string();
    match mode {
        DeploymentApiAccess::Full => vec![DeploymentTokenPermission::FullAccess.as_str().into()],
        DeploymentApiAccess::NoToken => vec![telemetry],
        DeploymentApiAccess::Features => DeploymentApiFeature::ALL
            .into_iter()
            .filter(|feature| features.contains(feature))
            .flat_map(|feature| feature.permissions())
            .map(|permission| permission.as_str().to_string())
            .chain([telemetry])
            .collect(),
    }
}

/// The access a project's deployments are given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SetDeploymentApiAccessRequest {
    pub mode: DeploymentApiAccess,
    /// The features the project's applications use. Required with
    /// `features`, refused with the other modes.
    #[serde(default)]
    pub features: Vec<DeploymentApiFeature>,
}

/// Why a [`SetDeploymentApiAccessRequest`] means nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidDeploymentApiAccess {
    #[error("Deployment API access 'features' needs at least one feature")]
    NoFeature,
    #[error("Deployment API access '{mode}' takes no features; use 'features' to choose some")]
    FeaturesWithoutFeatureMode { mode: &'static str },
}

impl SetDeploymentApiAccessRequest {
    /// The features asked for, each once and in the order of
    /// [`DeploymentApiFeature::ALL`].
    pub fn checked_features(
        &self,
    ) -> Result<Vec<DeploymentApiFeature>, InvalidDeploymentApiAccess> {
        match (self.mode, self.features.is_empty()) {
            (DeploymentApiAccess::Features, true) => Err(InvalidDeploymentApiAccess::NoFeature),
            (DeploymentApiAccess::NoToken | DeploymentApiAccess::Full, false) => {
                Err(InvalidDeploymentApiAccess::FeaturesWithoutFeatureMode {
                    mode: self.mode.as_str(),
                })
            }
            (
                DeploymentApiAccess::Features
                | DeploymentApiAccess::NoToken
                | DeploymentApiAccess::Full,
                _,
            ) => Ok(DeploymentApiFeature::ALL
                .into_iter()
                .filter(|feature| self.features.contains(feature))
                .collect()),
        }
    }
}

/// Store `access` as what the project's deployments may do, over the choice it
/// has. `features` come from [`SetDeploymentApiAccessRequest::checked_features`].
/// It leaves the tokens that exist alone.
pub async fn store<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
    mode: DeploymentApiAccess,
    features: &[DeploymentApiFeature],
    now: DBDateTime,
) -> Result<(), DbErr> {
    Entity::insert(ActiveModel {
        project_id: Set(project_id),
        mode: Set(mode),
        features: Set(Json::from(
            features
                .iter()
                .map(|feature| feature.as_str())
                .collect::<Vec<_>>(),
        )),
        updated_at: Set(now),
    })
    .on_conflict(
        OnConflict::column(Column::ProjectId)
            .update_columns([Column::Mode, Column::Features, Column::UpdatedAt])
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(())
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
