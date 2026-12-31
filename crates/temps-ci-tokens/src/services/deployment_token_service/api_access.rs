// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a project's deployments may do in the Temps API, and the send-only
//! token their telemetry travels with.
//!
//! A project chooses between no API token, one limited to the features it
//! uses, and full access. A new project starts with the choice made
//! as it was created, or else the instance's default, which is full access
//! unless changed. One without a stored choice is from before there was one and
//! has full access. The choice applies to the token its running deployments
//! already hold as well as to the ones minted later. It changes what a token may
//! do and never whether it is active, so a token its owner revoked stays revoked.

use sea_orm::sea_query::{CaseStatement, Expr, LockType, SimpleExpr};
use sea_orm::ConnectionTrait;
use temps_entities::deployment_tokens::{
    Column as TokenColumn, MANAGED_API_REPLACED, MANAGED_TELEMETRY, MANAGED_TELEMETRY_REPLACED,
};
use temps_entities::project_deployment_api_access::{
    self as api_access, permissions_for, DeploymentApiAccess, DeploymentApiFeature,
    InvalidDeploymentApiAccess, SetDeploymentApiAccessRequest, DEPLOYMENT_API_ACCESS_SETTING,
};

use super::*;

/// How long a telemetry token lives: longer than anything it is used by. It
/// still has a date, because releases before `auto_injected` hand any token
/// *without* an expiry that may write events to a deployment as its
/// `TEMPS_API_TOKEN`, and after a downgrade must not find this one.
const TELEMETRY_TOKEN_LIFETIME_DAYS: i64 = 36_500;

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
    /// one from before the choice existed.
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

    /// What is left of `stored` once it is held to this choice, or `None` when
    /// it gives nothing beyond it.
    fn held_to(&self, stored: Option<&serde_json::Value>) -> Option<serde_json::Value> {
        let allowed = serde_json::Value::from(self.permissions());
        let given: Vec<DeploymentTokenPermission> = stored?
            .as_array()?
            .iter()
            .filter_map(|name| name.as_str().and_then(DeploymentTokenPermission::from_str))
            .collect();
        if given.iter().all(|one| one.is_granted_by(Some(&allowed))) {
            return None;
        }
        if given.contains(&DeploymentTokenPermission::FullAccess) {
            return Some(allowed);
        }
        Some(
            given
                .iter()
                .filter(|one| one.is_granted_by(Some(&allowed)))
                .map(|one| one.as_str())
                .collect(),
        )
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

/// Whether `token` is, or was until another took its place, the one deploys
/// inject as `TEMPS_API_TOKEN`.
fn is_injected(token: &DeploymentTokenModel) -> bool {
    token.auto_injected || token.managed_purpose.as_deref() == Some(MANAGED_API_REPLACED)
}

/// Refuses a change that would let the project's `TEMPS_API_TOKEN` do more
/// than the project chose for its apps: the next deploy would take it away
/// again. What the token can do already may be sent back.
pub(super) async fn require_within_choice<C: ConnectionTrait>(
    db: &C,
    token: &DeploymentTokenModel,
    requested: &[String],
) -> Result<(), DeploymentTokenServiceError> {
    if !is_injected(token) {
        return Ok(());
    }
    let allowed =
        serde_json::Value::from(api_access_choice(db, token.project_id).await?.permissions());
    let beyond = requested
        .iter()
        .filter_map(|name| DeploymentTokenPermission::from_str(name))
        .find(|one| {
            !one.is_granted_by(Some(&allowed)) && !one.is_granted_by(token.permissions.as_ref())
        });
    match beyond {
        None => Ok(()),
        Some(permission) => Err(DeploymentTokenServiceError::BeyondApiAccess {
            project_id: token.project_id,
            token_id: token.id,
            permission: permission.as_str(),
            setting: DEPLOYMENT_API_ACCESS_SETTING,
        }),
    }
}

/// Refuses a change that would let a telemetry token do more than send
/// telemetry: it is in the environment of every deployment, whatever its
/// project chose.
pub(super) fn require_managed_permissions(
    token: &DeploymentTokenModel,
    requested: &[String],
) -> Result<(), DeploymentTokenServiceError> {
    let only = DeploymentTokenPermission::EventsWrite.as_str();
    let telemetry = matches!(
        token.managed_purpose.as_deref(),
        Some(MANAGED_TELEMETRY | MANAGED_TELEMETRY_REPLACED)
    );
    if telemetry && requested.iter().any(|permission| permission != only) {
        return Err(DeploymentTokenServiceError::ManagedTokenPermissions {
            project_id: token.project_id,
            token_id: token.id,
        });
    }
    Ok(())
}

/// What an injected token may do once the project chose `choice`.
///
/// With no access that is to send telemetry, for a token that can: one its
/// owner narrowed below that is left with nothing. This choice takes access
/// away, so nobody is asked for a second factor, and it may not add any.
fn injected_permissions(choice: &ApiAccessChoice) -> SimpleExpr {
    let chosen = Expr::value(serde_json::Value::from(choice.permissions()));
    match choice.mode {
        DeploymentApiAccess::NoToken => CaseStatement::new()
            .case(
                Expr::cust(
                    r#"permissions::jsonb @> '["events:write"]' OR permissions::jsonb @> '["*"]'"#,
                ),
                chosen,
            )
            .finally(Expr::value(serde_json::json!([])))
            .into(),
        DeploymentApiAccess::Features | DeploymentApiAccess::Full => chosen,
    }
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
    /// Only the tokens deploys inject change, and the ones they injected until
    /// another took their place: one a person made, a workspace's and the
    /// telemetry tokens stay as they are. A token that
    /// was deactivated or has expired stays so.
    pub async fn set_deployment_api_access(
        &self,
        project_id: i32,
        request: SetDeploymentApiAccessRequest,
    ) -> Result<DeploymentApiAccessChange, DeploymentTokenServiceError> {
        let features = request
            .checked_features()
            .map_err(|invalid| match invalid {
                InvalidDeploymentApiAccess::NoFeature => {
                    DeploymentTokenServiceError::NoApiFeatureChosen { project_id }
                }
                InvalidDeploymentApiAccess::FeaturesWithoutFeatureMode { mode } => {
                    DeploymentTokenServiceError::ApiFeaturesWithoutFeatureAccess {
                        project_id,
                        mode,
                    }
                }
            })?;
        let choice = ApiAccessChoice {
            mode: request.mode,
            features,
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
        api_access::store(&txn, project_id, choice.mode, &choice.features, now).await?;
        let updated = DeploymentTokenEntity::update_many()
            .col_expr(TokenColumn::Permissions, injected_permissions(&choice))
            .col_expr(TokenColumn::UpdatedAt, Expr::value(now))
            .filter(TokenColumn::ProjectId.eq(project_id))
            .filter(
                TokenColumn::AutoInjected
                    .eq(true)
                    .or(TokenColumn::ManagedPurpose.eq(MANAGED_API_REPLACED)),
            )
            .exec(&txn)
            .await?;
        txn.commit().await?;

        Ok(DeploymentApiAccessChange {
            previous_mode: previous.mode,
            updated_tokens: updated.rows_affected,
            access,
        })
    }

    /// Take from an injected token what the project's choice does not give.
    /// A choice reaches the tokens there are when it is made, so there is only
    /// something to take from one an older release, which knows of no choice,
    /// minted after a downgrade.
    pub(super) async fn hold_to_choice(
        &self,
        token: DeploymentTokenModel,
        choice: &ApiAccessChoice,
    ) -> Result<DeploymentTokenModel, DeploymentTokenServiceError> {
        if choice.held_to(token.permissions.as_ref()).is_none() {
            return Ok(token);
        }
        // Decided again under the lock a change of the choice takes, on the
        // locked row: neither may have changed in between.
        let txn = self.db.begin().await?;
        lock_project(&txn, token.project_id, LockType::Share).await?;
        let choice = api_access_choice(&txn, token.project_id).await?;
        let Some(current) = DeploymentTokenEntity::find_by_id(token.id)
            .filter(TokenColumn::ProjectId.eq(token.project_id))
            .lock_exclusive()
            .one(&txn)
            .await?
        else {
            return Err(DeploymentTokenServiceError::NotFound(format!(
                "Deployment token {} of project {} was deleted while a deployment was given it",
                token.id, token.project_id
            )));
        };
        let Some(held) = choice.held_to(current.permissions.as_ref()) else {
            return Ok(current);
        };
        let mut narrowed: DeploymentTokenActiveModel = current.into();
        narrowed.permissions = Set(Some(held));
        narrowed.updated_at = Set(Utc::now());
        let narrowed = narrowed.update(&txn).await?;
        txn.commit().await?;
        tracing::warn!(
            project_id = narrowed.project_id,
            token_id = narrowed.id,
            "The injected deployment token could do more than the project allows its apps, as one \
             an older release made can. It is held to the project's choice now"
        );
        Ok(narrowed)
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
    /// still send with it, and it can still do nothing else.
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
        let now = Utc::now();
        let released = DeploymentTokenEntity::update_many()
            .col_expr(
                TokenColumn::ManagedPurpose,
                Expr::value(MANAGED_TELEMETRY_REPLACED),
            )
            .col_expr(TokenColumn::UpdatedAt, Expr::value(now))
            .filter(TokenColumn::Id.eq(token_id))
            .filter(TokenColumn::ProjectId.eq(project_id))
            .filter(TokenColumn::EncryptedToken.eq(stored))
            .filter(TokenColumn::ManagedPurpose.eq(MANAGED_TELEMETRY))
            // Stopped since it was read: that is its owner's decision, and no
            // new token takes its place.
            .filter(TokenColumn::IsActive.eq(true))
            .filter(
                TokenColumn::ExpiresAt
                    .is_null()
                    .or(TokenColumn::ExpiresAt.gt(now)),
            )
            .exec(self.db.as_ref())
            .await?;
        if released.rows_affected == 0 {
            return Ok(());
        }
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
        // Later deploys read it again, so it is stored under the same rule as
        // the API token.
        let encrypted_token = self.seal(project_id, &token)?;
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
