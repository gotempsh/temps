// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a project's deployments may do in the Temps API, and the send-only
//! token their telemetry travels with.
//!
//! A project chooses between no API token, one limited to the features it
//! uses, and full access. A new project starts with the instance's default,
//! full access unless changed, and one without a stored choice has full
//! access. The choice applies to the token its running deployments already hold as well as
//! to the ones minted later. It changes what a token may do and never whether
//! it is active, so a token its owner revoked stays revoked.

use sea_orm::sea_query::{Expr, LockType, OnConflict};
use sea_orm::ConnectionTrait;
use temps_entities::deployment_tokens::{Column as TokenColumn, MANAGED_TELEMETRY};
use temps_entities::project_deployment_api_access::{self as api_access, DeploymentApiAccess};

use super::*;

/// How long a telemetry token lives: longer than anything it is used by. It
/// still has a date, because releases before `auto_injected` hand any token
/// *without* an expiry that may write events to a deployment as its
/// `TEMPS_API_TOKEN`, and after a downgrade must not find this one.
const TELEMETRY_TOKEN_LIFETIME_DAYS: i64 = 36_500;

/// A part of the Temps API a deployed application can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentApiFeature {
    /// Add details to the visitors analytics recorded.
    Visitors,
    /// Read analytics.
    Analytics,
    /// Read error tracking data.
    Errors,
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
}

impl DeploymentApiFeature {
    pub const ALL: [Self; 8] = [
        Self::Visitors,
        Self::Analytics,
        Self::Errors,
        Self::Email,
        Self::Ai,
        Self::Flags,
        Self::Kv,
        Self::Blob,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Visitors => "visitors",
            Self::Analytics => "analytics",
            Self::Errors => "errors",
            Self::Email => "email",
            Self::Ai => "ai",
            Self::Flags => "flags",
            Self::Kv => "kv",
            Self::Blob => "blob",
        }
    }

    /// What a token needs for the feature.
    pub fn permissions(self) -> &'static [DeploymentTokenPermission] {
        use DeploymentTokenPermission as Token;
        match self {
            Self::Visitors => &[Token::VisitorsEnrich],
            Self::Analytics => &[Token::AnalyticsRead],
            Self::Errors => &[Token::ErrorsRead],
            Self::Email => &[Token::EmailsSend],
            Self::Ai => &[Token::AiGatewayExecute],
            Self::Flags => &[Token::FlagsRead],
            Self::Kv => &[Token::KvRead, Token::KvWrite, Token::KvDelete],
            Self::Blob => &[Token::BlobRead, Token::BlobWrite, Token::BlobDelete],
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

/// One feature and what choosing it lets a deployment do.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DeploymentApiFeatureInfo {
    pub feature: DeploymentApiFeature,
    #[schema(example = json!(["flags:read"]))]
    pub permissions: Vec<String>,
}

/// What a project's deployments may do in the Temps API.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DeploymentApiAccessResponse {
    pub project_id: i32,
    pub mode: DeploymentApiAccess,
    /// `false` for a project without a stored choice, which has full access:
    /// one from before the choice existed, or created while full access was
    /// the default for new projects.
    pub chosen: bool,
    /// The features chosen. Empty unless `mode` is `features`.
    pub features: Vec<DeploymentApiFeature>,
    /// What `TEMPS_API_TOKEN` carries. Empty when deployments get none.
    #[schema(example = json!(["flags:read", "events:write"]))]
    pub permissions: Vec<String>,
    /// Features Temps has a record of the project using. Only feature flags,
    /// email and the AI gateway leave one, so another feature missing here
    /// may still be in use.
    pub used_features: Vec<DeploymentApiFeature>,
    /// Every feature that can be chosen.
    pub available_features: Vec<DeploymentApiFeatureInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SetDeploymentApiAccessRequest {
    pub mode: DeploymentApiAccess,
    /// The features the project's applications use. Required with
    /// `features`, refused with the other modes.
    #[serde(default)]
    pub features: Vec<DeploymentApiFeature>,
}

/// What [`DeploymentTokenService::set_deployment_api_access`] changed.
#[derive(Debug)]
pub struct DeploymentApiAccessChange {
    pub previous_mode: DeploymentApiAccess,
    /// Existing tokens given the new permissions.
    pub updated_tokens: u64,
    pub access: DeploymentApiAccessResponse,
}

/// A project's stored choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ApiAccessChoice {
    pub mode: DeploymentApiAccess,
    pub features: Vec<DeploymentApiFeature>,
    pub chosen: bool,
}

impl ApiAccessChoice {
    pub fn permissions(&self) -> Vec<String> {
        permissions_for(self.mode, &self.features)
    }
}

/// The feature names in a stored list. One this release does not know, written
/// by a newer one, is left out: the token then does less, not more.
fn stored_features(value: &serde_json::Value) -> Vec<DeploymentApiFeature> {
    let names: Vec<&str> = value
        .as_array()
        .map(|names| names.iter().filter_map(|name| name.as_str()).collect())
        .unwrap_or_default();
    DeploymentApiFeature::ALL
        .into_iter()
        .filter(|feature| names.contains(&feature.as_str()))
        .collect()
}

pub(super) async fn api_access_choice<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
) -> Result<ApiAccessChoice, DeploymentTokenServiceError> {
    Ok(
        match api_access::Entity::find_by_id(project_id).one(db).await? {
            Some(row) => ApiAccessChoice {
                features: match row.mode {
                    DeploymentApiAccess::Features => stored_features(&row.features),
                    DeploymentApiAccess::NoToken | DeploymentApiAccess::Full => Vec::new(),
                },
                mode: row.mode,
                chosen: true,
            },
            None => ApiAccessChoice {
                mode: DeploymentApiAccess::Full,
                features: Vec::new(),
                chosen: false,
            },
        },
    )
}

/// Lock the project's row until the transaction ends, so a token is not minted
/// with the permissions of a choice that is being changed. `false` when there
/// is no such project.
pub(super) async fn lock_project<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
    lock: LockType,
) -> Result<bool, DeploymentTokenServiceError> {
    use temps_entities::projects::{Column, Entity};
    Ok(Entity::find_by_id(project_id)
        .filter(Column::IsDeleted.eq(false))
        .filter(Column::DeletedAt.is_null())
        .select_only()
        .column(Column::Id)
        .lock(lock)
        .into_tuple::<i32>()
        .one(db)
        .await?
        .is_some())
}

/// Refuses a change that would let a telemetry token do more than send
/// telemetry: it is in the environment of every deployment, whatever its
/// project chose.
pub(super) fn require_managed_permissions(
    token: &DeploymentTokenModel,
    requested: &[String],
) -> Result<(), DeploymentTokenServiceError> {
    let only = DeploymentTokenPermission::EventsWrite.as_str();
    if token.managed_purpose.is_some() && requested.iter().any(|permission| permission != only) {
        return Err(DeploymentTokenServiceError::ManagedTokenPermissions {
            project_id: token.project_id,
            token_id: token.id,
        });
    }
    Ok(())
}

impl DeploymentTokenService {
    /// What the project's deployments may do in the Temps API.
    pub async fn deployment_api_access(
        &self,
        project_id: i32,
    ) -> Result<DeploymentApiAccessResponse, DeploymentTokenServiceError> {
        if !temps_entities::projects::live_project_exists(self.db.as_ref(), project_id).await? {
            return Err(DeploymentTokenServiceError::ProjectNotFound { project_id });
        }
        let choice = api_access_choice(self.db.as_ref(), project_id).await?;
        self.describe(project_id, choice).await
    }

    async fn describe(
        &self,
        project_id: i32,
        choice: ApiAccessChoice,
    ) -> Result<DeploymentApiAccessResponse, DeploymentTokenServiceError> {
        Ok(DeploymentApiAccessResponse {
            project_id,
            permissions: match choice.mode {
                DeploymentApiAccess::NoToken => Vec::new(),
                DeploymentApiAccess::Features | DeploymentApiAccess::Full => choice.permissions(),
            },
            mode: choice.mode,
            chosen: choice.chosen,
            features: choice.features,
            used_features: self.used_features(project_id).await?,
            available_features: DeploymentApiFeature::ALL
                .into_iter()
                .map(|feature| DeploymentApiFeatureInfo {
                    feature,
                    permissions: feature
                        .permissions()
                        .iter()
                        .map(|permission| permission.as_str().to_string())
                        .collect(),
                })
                .collect(),
        })
    }

    /// The features the project left a record of using. Each is an indexed
    /// lookup of one row.
    async fn used_features(
        &self,
        project_id: i32,
    ) -> Result<Vec<DeploymentApiFeature>, DeploymentTokenServiceError> {
        use temps_entities::{ai_usage_logs, emails, feature_flags};
        let db = self.db.as_ref();
        let (flags, email, ai) = tokio::try_join!(
            feature_flags::Entity::find()
                .select_only()
                .column(feature_flags::Column::ProjectId)
                .filter(feature_flags::Column::ProjectId.eq(project_id))
                .limit(1)
                .into_tuple::<i32>()
                .one(db),
            emails::Entity::find()
                .select_only()
                .column(emails::Column::ProjectId)
                .filter(emails::Column::ProjectId.eq(project_id))
                .limit(1)
                .into_tuple::<i32>()
                .one(db),
            ai_usage_logs::Entity::find()
                .select_only()
                .column(ai_usage_logs::Column::ProjectId)
                .filter(ai_usage_logs::Column::ProjectId.eq(project_id))
                .limit(1)
                .into_tuple::<i32>()
                .one(db),
        )?;
        Ok([
            (email.is_some(), DeploymentApiFeature::Email),
            (ai.is_some(), DeploymentApiFeature::Ai),
            (flags.is_some(), DeploymentApiFeature::Flags),
        ]
        .into_iter()
        .filter_map(|(used, feature)| used.then_some(feature))
        .collect())
    }

    /// Store what the project's deployments may do, and give the tokens they
    /// already hold those permissions, together or not at all.
    ///
    /// Only the tokens deploys inject change: one a person made, a
    /// workspace's and the telemetry tokens stay as they are. A token that
    /// was deactivated or has expired stays so.
    pub async fn set_deployment_api_access(
        &self,
        project_id: i32,
        request: SetDeploymentApiAccessRequest,
    ) -> Result<DeploymentApiAccessChange, DeploymentTokenServiceError> {
        match (request.mode, request.features.is_empty()) {
            (DeploymentApiAccess::Features, true) => {
                return Err(DeploymentTokenServiceError::NoApiFeatureChosen { project_id });
            }
            (DeploymentApiAccess::NoToken | DeploymentApiAccess::Full, false) => {
                return Err(
                    DeploymentTokenServiceError::ApiFeaturesWithoutFeatureAccess {
                        project_id,
                        mode: request.mode.as_str(),
                    },
                );
            }
            _ => {}
        }
        let choice = ApiAccessChoice {
            mode: request.mode,
            features: DeploymentApiFeature::ALL
                .into_iter()
                .filter(|feature| request.features.contains(feature))
                .collect(),
            chosen: true,
        };

        // Read before anything is stored: a read that fails afterwards would
        // answer with an error, and skip the audit, for a change that stands.
        let access = self.describe(project_id, choice.clone()).await?;

        let txn = self.db.begin().await?;
        if !lock_project(&txn, project_id, LockType::NoKeyUpdate).await? {
            return Err(DeploymentTokenServiceError::ProjectNotFound { project_id });
        }
        let previous = api_access_choice(&txn, project_id).await?;
        let now = Utc::now();
        api_access::Entity::insert(api_access::ActiveModel {
            project_id: Set(project_id),
            mode: Set(choice.mode),
            features: Set(serde_json::Value::from(
                choice
                    .features
                    .iter()
                    .map(|feature| feature.as_str())
                    .collect::<Vec<_>>(),
            )),
            updated_at: Set(now),
        })
        .on_conflict(
            OnConflict::column(api_access::Column::ProjectId)
                .update_columns([
                    api_access::Column::Mode,
                    api_access::Column::Features,
                    api_access::Column::UpdatedAt,
                ])
                .to_owned(),
        )
        .exec_without_returning(&txn)
        .await?;
        let updated = DeploymentTokenEntity::update_many()
            .col_expr(
                TokenColumn::Permissions,
                Expr::value(serde_json::Value::from(choice.permissions())),
            )
            .col_expr(TokenColumn::UpdatedAt, Expr::value(now))
            .filter(TokenColumn::ProjectId.eq(project_id))
            .filter(TokenColumn::AutoInjected.eq(true))
            .exec(&txn)
            .await?;
        txn.commit().await?;

        Ok(DeploymentApiAccessChange {
            previous_mode: previous.mode,
            updated_tokens: updated.rows_affected,
            access,
        })
    }

    /// The injected token of a scope for a plan made outside a deploy: like
    /// [`Self::find_deployment_token`], which never mints one, but nothing
    /// to inject when the project gives its deployments no token.
    pub async fn find_token_to_inject(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> Result<Option<DeploymentTokenForDeploy>, DeploymentTokenServiceError> {
        let choice = api_access_choice(self.db.as_ref(), project_id).await?;
        if choice.mode == DeploymentApiAccess::NoToken {
            let token = self.injected_token(project_id, environment_id).await?;
            return Ok(token
                .as_ref()
                .and_then(withheld)
                .or(Some(DeploymentTokenForDeploy::TurnedOff)));
        }
        self.find_deployment_token(project_id, environment_id).await
    }

    /// The token a deployment's OTLP exporter authenticates with, minted when
    /// the environment has none. It can only send telemetry. Like the API
    /// token, one its owner deactivated is withheld, not replaced.
    pub async fn get_or_create_telemetry_token(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<DeploymentTokenForDeploy, DeploymentTokenServiceError> {
        // Two deployments can both find none; the unique index lets one of
        // them mint it, and the other then finds that one.
        let mut attempt = 1;
        loop {
            self.release_lost_telemetry_token(project_id, environment_id)
                .await?;
            if let Some(found) = self
                .find_telemetry_token(project_id, environment_id)
                .await?
            {
                return Ok(found);
            }
            match self.mint_telemetry_token(project_id, environment_id).await {
                Err(DeploymentTokenServiceError::DatabaseError(error))
                    if attempt < MAX_TOKEN_CREATE_ATTEMPTS
                        && matches!(
                            error.sql_err(),
                            Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
                        ) =>
                {
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// Make room for a new telemetry token when no encryption key opens the
    /// stored one any more. It is released, not deleted: running deployments
    /// still send with it.
    async fn release_lost_telemetry_token(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<(), DeploymentTokenServiceError> {
        let Some((token_id, stored)) = self
            .telemetry_token(project_id, environment_id)
            .await?
            .filter(|row| withheld(row).is_none())
            .and_then(|row| Some((row.id, row.encrypted_token?)))
            .filter(|(_, stored)| self.encryption_service.decrypt_string(stored).is_err())
        else {
            return Ok(());
        };
        let replaceable = temps_config::replaceable_values(
            self.db.as_ref(),
            &self.encryption_service,
            "deployment_tokens",
            "encrypted_token",
        )
        .await?;
        if !replaceable.allows(&stored) {
            return Ok(());
        }
        DeploymentTokenEntity::update_many()
            .col_expr(
                TokenColumn::ManagedPurpose,
                Expr::value(Option::<String>::None),
            )
            .col_expr(TokenColumn::UpdatedAt, Expr::value(Utc::now()))
            .filter(TokenColumn::Id.eq(token_id))
            .filter(TokenColumn::ProjectId.eq(project_id))
            .filter(TokenColumn::EncryptedToken.eq(stored))
            .exec(self.db.as_ref())
            .await?;
        tracing::warn!(
            project_id,
            environment_id,
            token_id,
            "The telemetry token could not be read with this installation's encryption key, so a \
             new one takes its place. The old one still works for running deployments"
        );
        Ok(())
    }

    async fn telemetry_token(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<Option<DeploymentTokenModel>, DeploymentTokenServiceError> {
        Ok(DeploymentTokenEntity::find()
            .filter(TokenColumn::ProjectId.eq(project_id))
            .filter(TokenColumn::EnvironmentId.eq(environment_id))
            .filter(TokenColumn::ManagedPurpose.eq(MANAGED_TELEMETRY))
            .one(self.db.as_ref())
            .await?)
    }

    /// The environment's telemetry token as it stands, for a caller that must
    /// not mint one.
    pub async fn find_telemetry_token(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<Option<DeploymentTokenForDeploy>, DeploymentTokenServiceError> {
        let Some(row) = self.telemetry_token(project_id, environment_id).await? else {
            return Ok(None);
        };
        if let Some(withheld) = withheld(&row) {
            return Ok(Some(withheld));
        }
        let token = row
            .encrypted_token
            .as_deref()
            .ok_or_else(|| {
                DeploymentTokenServiceError::InternalServerError(format!(
                    "Telemetry token {} of project {project_id} has no stored value; delete it \
                     to have a new one made on the next deploy",
                    row.id
                ))
            })
            .and_then(|encrypted| {
                self.encryption_service
                    .decrypt_string(encrypted)
                    .map_err(|e| {
                        DeploymentTokenServiceError::InternalServerError(format!(
                            "Failed to decrypt telemetry token {} of project {project_id}: {e}",
                            row.id
                        ))
                    })
            })?;
        Ok(Some(DeploymentTokenForDeploy::Issued(
            IssuedDeploymentToken {
                token,
                token_id: row.id,
                can_write_telemetry: token_grants_events_write(row.permissions.as_ref()),
                can_upload_source_maps: false,
            },
        )))
    }

    async fn mint_telemetry_token(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<DeploymentTokenForDeploy, DeploymentTokenServiceError> {
        let token = self.generate_token();
        let encrypted_token = self
            .encryption_service
            .encrypt_string(&token)
            .map_err(|e| {
                DeploymentTokenServiceError::InternalServerError(format!(
                    "Failed to encrypt the telemetry token of project {project_id}, environment \
                     {environment_id}: {e}"
                ))
            })?;
        let name = self
            .free_token_name(
                project_id,
                &format!("Telemetry for environment {environment_id}"),
            )
            .await?;
        let now = Utc::now();
        let inserted = DeploymentTokenActiveModel {
            project_id: Set(project_id),
            environment_id: Set(Some(environment_id)),
            name: Set(name),
            token_hash: Set(self.hash_token(&token)),
            token_prefix: Set(token.chars().take(8).collect()),
            encrypted_token: Set(Some(encrypted_token)),
            permissions: Set(Some(serde_json::json!([
                DeploymentTokenPermission::EventsWrite.as_str()
            ]))),
            is_active: Set(true),
            expires_at: Set(Some(
                now + chrono::Duration::days(TELEMETRY_TOKEN_LIFETIME_DAYS),
            )),
            created_at: Set(now),
            updated_at: Set(now),
            auto_injected: Set(false),
            managed_purpose: Set(Some(MANAGED_TELEMETRY.to_string())),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await?;
        Ok(DeploymentTokenForDeploy::Issued(IssuedDeploymentToken {
            token,
            token_id: inserted.id,
            can_write_telemetry: true,
            can_upload_source_maps: false,
        }))
    }
}
