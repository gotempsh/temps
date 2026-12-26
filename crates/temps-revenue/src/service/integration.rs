// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration service: manages per-project revenue integrations.
//!
//! Responsibilities:
//!   * Generate a high-entropy webhook path token (256 bits)
//!   * Encrypt the user-supplied signing secret at rest
//!   * Enforce the "at most one active integration per (project, provider)"
//!     invariant (matches the partial unique index)
//!   * Never leak the stored secret back to callers — only expose a
//!     `has_secret` boolean and the path token

use std::sync::Arc;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, SqlErr, TransactionTrait,
};
use serde::Serialize;
use temps_core::secret_string::SecretString;
use temps_core::EncryptionService;
use temps_entities::revenue_integrations::{
    self, ActiveModel as IntegrationActiveModel, Entity as IntegrationEntity,
    Model as IntegrationModel,
};

use crate::error::RevenueError;
use crate::providers::{ProviderConfig, ProviderRegistry};

/// 32 bytes = 256 bits of entropy before base64url encoding.
const PATH_TOKEN_BYTES: usize = 32;

const STATUS_PENDING: &str = "pending";
const STATUS_ACTIVE: &str = "active";
const STATUS_DISABLED: &str = "disabled";

/// Reported (never stored) for an integration that has no signing secret yet.
/// Whether a secret is stored is the single source of truth, so this state
/// cannot drift from it.
pub const STATUS_AWAITING_SECRET: &str = "awaiting_secret";

#[derive(Debug)]
pub struct CreateIntegrationInput {
    pub project_id: i32,
    pub provider: String,
    /// `None` starts the two-step flow: the webhook URL is issued now and
    /// the secret is set later with
    /// [`RevenueIntegrationService::update_signing_secret`]. Until then every
    /// delivery is refused.
    pub signing_secret: Option<SecretString>,
}

/// What [`RevenueIntegrationService::create`] did.
#[derive(Debug)]
pub enum CreateIntegrationOutcome {
    /// A new integration was stored.
    Created(IntegrationModel),
    /// The project already had this provider waiting for its signing secret,
    /// and the caller asked for exactly that again. Nothing was changed.
    Resumed(IntegrationModel),
}

impl CreateIntegrationOutcome {
    pub fn into_integration(self) -> IntegrationModel {
        match self {
            Self::Created(model) | Self::Resumed(model) => model,
        }
    }
}

/// What [`RevenueIntegrationService::update_signing_secret`] did.
#[derive(Debug)]
pub struct SigningSecretUpdate {
    pub integration: IntegrationModel,
    /// `true` when this was the integration's first secret, `false` when it
    /// replaced one.
    pub was_awaiting_secret: bool,
}

/// Whether `integration` has no signing secret yet.
pub fn is_awaiting_secret(integration: &IntegrationModel) -> bool {
    integration
        .webhook_signing_secret_encrypted
        .trim()
        .is_empty()
}

/// Inserts tried when another create keeps taking the project's slot for the
/// provider and giving it up again.
const CREATE_ATTEMPTS: u32 = 3;

/// A pasted secret without its surrounding whitespace, or a validation error
/// when nothing is left. Both create and update go through here: an empty
/// HMAC key is one anybody can sign with.
fn normalize_signing_secret(secret: &str) -> Result<&str, RevenueError> {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return Err(RevenueError::Validation {
            message: "signing_secret cannot be empty".into(),
        });
    }
    Ok(trimmed)
}

/// API-safe projection of an integration. Never contains the secret.
#[derive(Debug, Clone, Serialize)]
pub struct IntegrationView {
    pub id: i32,
    pub project_id: i32,
    pub provider: String,
    pub webhook_path_token: String,
    pub status: String,
    pub has_secret: bool,
    pub last_event_at: Option<chrono::DateTime<Utc>>,
    pub created_at: chrono::DateTime<Utc>,
    /// Typed provider config (price/product allowlist, metered billing
    /// mode). `None` means no filtering — accept every event as-is. This
    /// is the safe default for brand new integrations.
    pub config: Option<ProviderConfig>,
}

impl From<&IntegrationModel> for IntegrationView {
    fn from(m: &IntegrationModel) -> Self {
        Self {
            id: m.id,
            project_id: m.project_id,
            provider: m.provider.clone(),
            webhook_path_token: m.webhook_path_token.clone(),
            status: if is_awaiting_secret(m) && m.status != STATUS_DISABLED {
                STATUS_AWAITING_SECRET.to_string()
            } else {
                m.status.clone()
            },
            has_secret: !is_awaiting_secret(m),
            last_event_at: m.last_event_at,
            created_at: m.created_at,
            config: ProviderConfig::from_value(m.config.as_ref()),
        }
    }
}

pub struct RevenueIntegrationService {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    providers: ProviderRegistry,
}

impl RevenueIntegrationService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        providers: ProviderRegistry,
    ) -> Self {
        Self {
            db,
            encryption,
            providers,
        }
    }

    pub fn providers(&self) -> &ProviderRegistry {
        &self.providers
    }

    /// Creates a pending integration, with its signing secret or waiting for
    /// it. Asking again for an integration that is still waiting returns it
    /// instead of failing, so an interrupted setup is never a dead end.
    pub async fn create(
        &self,
        input: CreateIntegrationInput,
    ) -> Result<CreateIntegrationOutcome, RevenueError> {
        let signing_secret = input
            .signing_secret
            .as_ref()
            .map(|secret| normalize_signing_secret(secret.expose()))
            .transpose()?;

        if self.providers.get(&input.provider).is_none() {
            return Err(RevenueError::UnknownProvider {
                provider: input.provider.clone(),
            });
        }

        let encrypted = match signing_secret {
            Some(secret) => self
                .encryption
                .encrypt_string_in(
                    "revenue_integrations.webhook_signing_secret_encrypted",
                    secret,
                )
                .map_err(|e| RevenueError::EncryptionFailed {
                    project_id: input.project_id,
                    reason: e.to_string(),
                })?,
            // No ciphertext at all: there is nothing to decrypt, so no code
            // path can obtain a key to verify with.
            None => String::new(),
        };

        let mut attempts_left = CREATE_ATTEMPTS;
        loop {
            // Enforce invariant at the service layer so we can return a
            // typed error before hitting the partial unique index.
            if let Some(existing) = self
                .find_active_integration(input.project_id, &input.provider)
                .await?
            {
                return resume_or_duplicate(existing, signing_secret.is_some());
            }

            let model = IntegrationActiveModel {
                project_id: Set(input.project_id),
                provider: Set(input.provider.clone()),
                webhook_path_token: Set(generate_path_token()?),
                webhook_signing_secret_encrypted: Set(encrypted.clone()),
                status: Set(STATUS_PENDING.to_string()),
                last_event_at: Set(None),
                ..Default::default()
            };

            attempts_left -= 1;
            match model.insert(self.db.as_ref()).await {
                Ok(inserted) => return Ok(CreateIntegrationOutcome::Created(inserted)),
                // A concurrent create won the partial unique index between our
                // check and this insert. Check again: answer as if its row had
                // been there, or insert if it is already deleted.
                Err(error)
                    if attempts_left > 0
                        && matches!(
                            error.sql_err(),
                            Some(SqlErr::UniqueConstraintViolation(_))
                        ) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub async fn list_for_project(
        &self,
        project_id: i32,
    ) -> Result<Vec<IntegrationModel>, RevenueError> {
        let rows = IntegrationEntity::find()
            .filter(revenue_integrations::Column::ProjectId.eq(project_id))
            .order_by_desc(revenue_integrations::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;
        Ok(rows)
    }

    pub async fn get(
        &self,
        project_id: i32,
        integration_id: i32,
    ) -> Result<IntegrationModel, RevenueError> {
        IntegrationEntity::find_by_id(integration_id)
            .filter(revenue_integrations::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(RevenueError::IntegrationNotFound {
                integration_id,
                project_id,
            })
    }

    /// Looks up an integration by its public path token. Used by the
    /// webhook ingestion handler — must stay O(1) via the unique index.
    pub async fn get_by_path_token(&self, token: &str) -> Result<IntegrationModel, RevenueError> {
        IntegrationEntity::find()
            .filter(revenue_integrations::Column::WebhookPathToken.eq(token))
            .one(self.db.as_ref())
            .await?
            .ok_or(RevenueError::IntegrationNotFoundByToken)
    }

    /// The key inbound webhooks are verified with.
    ///
    /// Fails closed: an integration without a secret, or whose stored secret
    /// decrypts to nothing but whitespace, yields
    /// [`RevenueError::SigningSecretMissing`] and never a key. Verifying
    /// against an empty key would accept a signature anyone can compute.
    pub async fn decrypt_signing_secret(
        &self,
        integration: &IntegrationModel,
    ) -> Result<SecretString, RevenueError> {
        if is_awaiting_secret(integration) {
            return Err(RevenueError::SigningSecretMissing {
                integration_id: integration.id,
            });
        }
        let secret = self
            .encryption
            .decrypt_string(&integration.webhook_signing_secret_encrypted)
            .map_err(|e| RevenueError::DecryptionFailed {
                integration_id: integration.id,
                reason: e.to_string(),
            })?;
        if secret.trim().is_empty() {
            return Err(RevenueError::SigningSecretMissing {
                integration_id: integration.id,
            });
        }
        Ok(SecretString::new(secret))
    }

    /// Flips a pending integration to active on the first successful
    /// event ingest. Idempotent for subsequent events.
    pub async fn mark_active(
        &self,
        integration_id: i32,
        event_at: chrono::DateTime<Utc>,
    ) -> Result<(), RevenueError> {
        let Some(row) = IntegrationEntity::find_by_id(integration_id)
            .one(self.db.as_ref())
            .await?
        else {
            return Err(RevenueError::IntegrationNotFoundByToken);
        };

        let mut active: IntegrationActiveModel = row.into();
        active.status = Set(STATUS_ACTIVE.to_string());
        active.last_event_at = Set(Some(event_at));
        active.update(self.db.as_ref()).await?;
        Ok(())
    }

    pub async fn disable(&self, project_id: i32, integration_id: i32) -> Result<(), RevenueError> {
        let row = self.get(project_id, integration_id).await?;
        let mut active: IntegrationActiveModel = row.into();
        active.status = Set(STATUS_DISABLED.to_string());
        active.update(self.db.as_ref()).await?;
        Ok(())
    }

    pub async fn delete(&self, project_id: i32, integration_id: i32) -> Result<(), RevenueError> {
        let row = self.get(project_id, integration_id).await?;
        let _ = IntegrationEntity::delete_by_id(row.id)
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Sets the signing secret: the first one of an integration created
    /// without it, or a replacement when the user rotates theirs in the
    /// provider's dashboard. The path token is left untouched so the
    /// provider-side webhook URL does not need to change. The stored status
    /// is too: it becomes `active` with the first verified event.
    pub async fn update_signing_secret(
        &self,
        project_id: i32,
        integration_id: i32,
        new_secret: &str,
    ) -> Result<SigningSecretUpdate, RevenueError> {
        let new_secret = normalize_signing_secret(new_secret)?;

        let encrypted = self
            .encryption
            .encrypt_string_in(
                "revenue_integrations.webhook_signing_secret_encrypted",
                new_secret,
            )
            .map_err(|e| RevenueError::EncryptionFailed {
                project_id,
                reason: e.to_string(),
            })?;

        // Locked, so that of two concurrent updates only the first to write
        // is reported (and audited) as the integration's first secret.
        let txn = self.db.begin().await?;
        let row = IntegrationEntity::find_by_id(integration_id)
            .filter(revenue_integrations::Column::ProjectId.eq(project_id))
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(RevenueError::IntegrationNotFound {
                integration_id,
                project_id,
            })?;
        let was_awaiting_secret = is_awaiting_secret(&row);
        let mut active: IntegrationActiveModel = row.into();
        active.webhook_signing_secret_encrypted = Set(encrypted);
        let integration = active.update(&txn).await?;
        txn.commit().await?;
        Ok(SigningSecretUpdate {
            integration,
            was_awaiting_secret,
        })
    }

    /// Replaces the typed provider config on an integration.
    ///
    /// Passing `None` clears the config back to the accept-everything
    /// default; passing `Some` validates that the provider tag in the
    /// config matches the integration's provider (so an operator can't
    /// accidentally attach a Stripe config to a LemonSqueezy integration).
    pub async fn update_config(
        &self,
        project_id: i32,
        integration_id: i32,
        config: Option<ProviderConfig>,
    ) -> Result<IntegrationModel, RevenueError> {
        let row = self.get(project_id, integration_id).await?;

        if let Some(ref cfg) = config {
            let tag = match cfg {
                ProviderConfig::Stripe(_) => "stripe",
                ProviderConfig::LemonSqueezy(_) => "lemon_squeezy",
            };
            if tag != row.provider {
                return Err(RevenueError::Validation {
                    message: format!(
                        "config provider '{}' does not match integration provider '{}'",
                        tag, row.provider
                    ),
                });
            }
        }

        let value = match config {
            Some(cfg) => {
                Some(
                    serde_json::to_value(&cfg).map_err(|e| RevenueError::Validation {
                        message: format!("failed to serialize provider config: {}", e),
                    })?,
                )
            }
            None => None,
        };

        let mut active: IntegrationActiveModel = row.into();
        active.config = Set(value);
        self.update_row(project_id, integration_id, active).await
    }

    /// Rotates the webhook path token. Users need to paste the new URL
    /// into their provider's dashboard after rotation.
    pub async fn rotate_path_token(
        &self,
        project_id: i32,
        integration_id: i32,
    ) -> Result<IntegrationModel, RevenueError> {
        let row = self.get(project_id, integration_id).await?;
        let mut active: IntegrationActiveModel = row.into();
        active.webhook_path_token = Set(generate_path_token()?);
        self.update_row(project_id, integration_id, active).await
    }

    /// Write the changed columns of a row read earlier in the request. A row
    /// deleted in between is "not found", not a database failure.
    async fn update_row(
        &self,
        project_id: i32,
        integration_id: i32,
        active: IntegrationActiveModel,
    ) -> Result<IntegrationModel, RevenueError> {
        active
            .update(self.db.as_ref())
            .await
            .map_err(|error| match error {
                DbErr::RecordNotUpdated => RevenueError::IntegrationNotFound {
                    integration_id,
                    project_id,
                },
                other => RevenueError::Database(other),
            })
    }

    async fn find_active_integration(
        &self,
        project_id: i32,
        provider: &str,
    ) -> Result<Option<IntegrationModel>, RevenueError> {
        let row = IntegrationEntity::find()
            .filter(revenue_integrations::Column::ProjectId.eq(project_id))
            .filter(revenue_integrations::Column::Provider.eq(provider))
            .filter(revenue_integrations::Column::Status.ne(STATUS_DISABLED))
            .one(self.db.as_ref())
            .await?;
        Ok(row)
    }
}

/// Answer a create for a provider the project already has.
///
/// Only a create without a secret resumes a waiting integration. One that
/// brings a secret is refused: the secret belongs to whatever endpoint the
/// caller registered, which cannot be this integration's URL if they were
/// expecting a new one.
fn resume_or_duplicate(
    existing: IntegrationModel,
    has_signing_secret: bool,
) -> Result<CreateIntegrationOutcome, RevenueError> {
    if is_awaiting_secret(&existing) {
        if !has_signing_secret {
            return Ok(CreateIntegrationOutcome::Resumed(existing));
        }
        return Err(RevenueError::IntegrationAwaitingSecret {
            project_id: existing.project_id,
            provider: existing.provider,
            existing_integration_id: existing.id,
        });
    }
    Err(RevenueError::DuplicateIntegration {
        project_id: existing.project_id,
        provider: existing.provider,
        existing_integration_id: existing.id,
    })
}

fn generate_path_token() -> Result<String, RevenueError> {
    let mut bytes = [0u8; PATH_TOKEN_BYTES];
    fill_random_bytes_with(
        &mut rand::rngs::SysRng,
        "generating a revenue webhook path token",
        &mut bytes,
    )?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn fill_random_bytes_with<R: rand::TryCryptoRng>(
    rng: &mut R,
    operation: &str,
    bytes: &mut [u8],
) -> Result<(), RevenueError> {
    rng.try_fill_bytes(bytes)
        .map_err(|error| RevenueError::RandomnessFailed {
            operation: operation.to_string(),
            reason: error.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::revenue_integrations;

    struct FailingCryptoRng;

    impl rand::TryRng for FailingCryptoRng {
        type Error = std::io::Error;

        fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
            Err(std::io::Error::other("revenue entropy unavailable"))
        }

        fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
            Err(std::io::Error::other("revenue entropy unavailable"))
        }

        fn try_fill_bytes(&mut self, _dst: &mut [u8]) -> Result<(), Self::Error> {
            Err(std::io::Error::other("revenue entropy unavailable"))
        }
    }

    impl rand::TryCryptoRng for FailingCryptoRng {}

    #[test]
    fn randomness_failure_preserves_revenue_operation_context() {
        let error = fill_random_bytes_with(
            &mut FailingCryptoRng,
            "testing revenue entropy",
            &mut [0u8; PATH_TOKEN_BYTES],
        )
        .unwrap_err();

        assert!(matches!(
            error,
            RevenueError::RandomnessFailed { operation, reason }
                if operation == "testing revenue entropy"
                    && reason.contains("revenue entropy unavailable")
        ));
    }

    fn make_encryption() -> Arc<EncryptionService> {
        Arc::new(
            EncryptionService::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .unwrap(),
        )
    }

    fn sample_model(id: i32, project_id: i32, provider: &str, status: &str) -> IntegrationModel {
        revenue_integrations::Model {
            id,
            project_id,
            provider: provider.to_string(),
            webhook_path_token: "abcdefghij".to_string(),
            webhook_signing_secret_encrypted: "encrypted:bytes".to_string(),
            status: status.to_string(),
            last_event_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            config: None,
        }
    }

    #[test]
    fn path_token_has_expected_entropy() {
        let t1 = generate_path_token().unwrap();
        let t2 = generate_path_token().unwrap();
        assert_ne!(t1, t2);
        // base64url of 32 bytes, no padding = 43 chars
        assert_eq!(t1.len(), 43);
        assert!(t1
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn integration_view_never_contains_secret() {
        let model = sample_model(1, 42, "stripe", "pending");
        let view = IntegrationView::from(&model);
        assert_eq!(view.id, 1);
        assert_eq!(view.project_id, 42);
        assert!(view.has_secret, "should detect non-empty ciphertext");
        // has_secret is a bool — never the plaintext.
        let json = serde_json::to_string(&view).unwrap();
        assert!(
            !json.contains("encrypted"),
            "encrypted ciphertext leaked into JSON"
        );
    }

    #[tokio::test]
    async fn create_rejects_empty_secret() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let svc = RevenueIntegrationService::new(
            db,
            make_encryption(),
            ProviderRegistry::default_registry(),
        );
        let err = svc
            .create(CreateIntegrationInput {
                project_id: 1,
                provider: "stripe".into(),
                signing_secret: Some("   ".into()),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, RevenueError::Validation { .. }));
    }

    #[tokio::test]
    async fn create_rejects_unknown_provider() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let svc = RevenueIntegrationService::new(
            db,
            make_encryption(),
            ProviderRegistry::default_registry(),
        );
        let err = svc
            .create(CreateIntegrationInput {
                project_id: 1,
                provider: "lemonsqueezy".into(),
                signing_secret: Some("whsec_something".into()),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, RevenueError::UnknownProvider { .. }));
    }

    #[tokio::test]
    async fn create_rejects_duplicate_active_integration() {
        // Mock returns an existing active integration for the
        // (project_id, provider) pair — the service must return
        // DuplicateIntegration without even attempting an insert.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![sample_model(7, 42, "stripe", "active")]])
                .into_connection(),
        );
        let svc = RevenueIntegrationService::new(
            db,
            make_encryption(),
            ProviderRegistry::default_registry(),
        );
        let err = svc
            .create(CreateIntegrationInput {
                project_id: 42,
                provider: "stripe".into(),
                signing_secret: Some("whsec_something".into()),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                RevenueError::DuplicateIntegration {
                    project_id: 42,
                    existing_integration_id: 7,
                    ..
                }
            ),
            "got wrong variant: {:?}",
            err
        );
    }

    #[tokio::test]
    async fn get_scoped_to_project() {
        // Mock finds nothing (project_id filter would have filtered it
        // out) — service must return IntegrationNotFound with the
        // requested IDs preserved.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<revenue_integrations::Model>::new()])
                .into_connection(),
        );
        let svc = RevenueIntegrationService::new(
            db,
            make_encryption(),
            ProviderRegistry::default_registry(),
        );
        let err = svc.get(42, 99).await.unwrap_err();
        assert!(
            matches!(
                err,
                RevenueError::IntegrationNotFound {
                    integration_id: 99,
                    project_id: 42
                }
            ),
            "expected tenant-scoped NotFound, got: {:?}",
            err
        );
    }

    #[tokio::test]
    async fn get_by_path_token_404_when_missing() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<revenue_integrations::Model>::new()])
                .into_connection(),
        );
        let svc = RevenueIntegrationService::new(
            db,
            make_encryption(),
            ProviderRegistry::default_registry(),
        );
        let err = svc.get_by_path_token("deadbeef").await.unwrap_err();
        assert!(matches!(err, RevenueError::IntegrationNotFoundByToken));
    }

    #[tokio::test]
    async fn update_signing_secret_rejects_empty() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let svc = RevenueIntegrationService::new(
            db,
            make_encryption(),
            ProviderRegistry::default_registry(),
        );
        let err = svc.update_signing_secret(42, 1, "   ").await.unwrap_err();
        assert!(matches!(err, RevenueError::Validation { .. }));
    }

    #[tokio::test]
    async fn update_signing_secret_scoped_to_project() {
        // Row lookup must apply project filter. Mock returns an empty
        // page so `get` surfaces IntegrationNotFound before the update
        // path ever runs.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<revenue_integrations::Model>::new()])
                .into_connection(),
        );
        let svc = RevenueIntegrationService::new(
            db,
            make_encryption(),
            ProviderRegistry::default_registry(),
        );
        let err = svc
            .update_signing_secret(42, 99, "whsec_new")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            RevenueError::IntegrationNotFound {
                integration_id: 99,
                project_id: 42
            }
        ));
    }

    #[tokio::test]
    async fn decrypt_signing_secret_roundtrips_encrypted_value() {
        let enc = make_encryption();
        let ciphertext = enc.encrypt_string("whsec_live_example").unwrap();
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let svc = RevenueIntegrationService::new(db, enc, ProviderRegistry::default_registry());

        let mut model = sample_model(1, 42, "stripe", "active");
        model.webhook_signing_secret_encrypted = ciphertext;

        let plain = svc.decrypt_signing_secret(&model).await.unwrap();
        assert_eq!(plain.expose(), "whsec_live_example");
    }

    fn service(db: sea_orm::DatabaseConnection) -> RevenueIntegrationService {
        RevenueIntegrationService::new(
            Arc::new(db),
            make_encryption(),
            ProviderRegistry::default_registry(),
        )
    }

    fn create_input(signing_secret: Option<&str>) -> CreateIntegrationInput {
        CreateIntegrationInput {
            project_id: 42,
            provider: "stripe".into(),
            signing_secret: signing_secret.map(SecretString::from),
        }
    }

    fn awaiting_model(id: i32) -> IntegrationModel {
        let mut model = sample_model(id, 42, "stripe", STATUS_PENDING);
        model.webhook_signing_secret_encrypted = String::new();
        model
    }

    fn unique_violation() -> sea_orm::DbErr {
        // The mock backend reports no SQLSTATE, so `sql_err()` cannot see a
        // unique violation here; the real one is covered end to end.
        sea_orm::DbErr::Custom("duplicate key".into())
    }

    /// Values bound by the statements the mock connection ran.
    fn bound_values(db: sea_orm::DatabaseConnection) -> Vec<String> {
        db.into_transaction_log()
            .into_iter()
            .map(|entry| format!("{entry:?}"))
            .collect()
    }

    #[tokio::test]
    async fn create_without_a_secret_stores_no_ciphertext_and_waits() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<revenue_integrations::Model>::new()])
            .append_query_results(vec![vec![awaiting_model(1)]])
            .into_connection();
        let svc = service(db);

        let outcome = svc.create(create_input(None)).await.unwrap();
        let CreateIntegrationOutcome::Created(integration) = outcome else {
            panic!("expected a new integration, got {outcome:?}");
        };
        assert!(is_awaiting_secret(&integration));
        let view = IntegrationView::from(&integration);
        assert_eq!(view.status, STATUS_AWAITING_SECRET);
        assert!(!view.has_secret);
    }

    #[tokio::test]
    async fn create_without_a_secret_resumes_the_waiting_integration() {
        // Only one query is mocked: an insert would fail the test.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![awaiting_model(7)]])
            .into_connection();
        let outcome = service(db).create(create_input(None)).await.unwrap();
        assert!(
            matches!(&outcome, CreateIntegrationOutcome::Resumed(m) if m.id == 7),
            "got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn create_with_a_secret_names_the_waiting_integration() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![awaiting_model(7)]])
            .into_connection();
        let err = service(db)
            .create(create_input(Some("whsec_x")))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                RevenueError::IntegrationAwaitingSecret {
                    project_id: 42,
                    existing_integration_id: 7,
                    ..
                }
            ),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn create_without_a_secret_does_not_take_over_a_connected_integration() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_model(7, 42, "stripe", STATUS_ACTIVE)]])
            .into_connection();
        let err = service(db).create(create_input(None)).await.unwrap_err();
        assert!(
            matches!(
                err,
                RevenueError::DuplicateIntegration {
                    existing_integration_id: 7,
                    ..
                }
            ),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn create_surfaces_a_database_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<revenue_integrations::Model>::new()])
            .append_query_errors(vec![unique_violation()])
            .into_connection();
        let err = service(db).create(create_input(None)).await.unwrap_err();
        assert!(matches!(err, RevenueError::Database(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn a_present_but_blank_secret_is_rejected_not_treated_as_absent() {
        for blank in ["", " ", "\n", "\t \r\n"] {
            let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
            let err = service(db)
                .create(create_input(Some(blank)))
                .await
                .unwrap_err();
            assert!(matches!(err, RevenueError::Validation { .. }), "{blank:?}");

            let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
            let err = service(db)
                .update_signing_secret(42, 1, blank)
                .await
                .unwrap_err();
            assert!(matches!(err, RevenueError::Validation { .. }), "{blank:?}");
        }
    }

    #[test]
    fn pasted_whitespace_around_a_secret_is_removed() {
        assert_eq!(
            normalize_signing_secret(" whsec_abc\r\n").unwrap(),
            "whsec_abc"
        );
    }

    #[tokio::test]
    async fn setting_the_first_secret_reports_it_and_changes_only_the_secret() {
        let enc = make_encryption();
        let mut saved = awaiting_model(1);
        saved.webhook_signing_secret_encrypted = enc.encrypt_string("whsec_first").unwrap();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![awaiting_model(1)]])
                .append_query_results(vec![vec![saved]])
                .into_connection(),
        );
        let svc =
            RevenueIntegrationService::new(db.clone(), enc, ProviderRegistry::default_registry());

        let update = svc
            .update_signing_secret(42, 1, " whsec_first\n")
            .await
            .unwrap();
        assert!(update.was_awaiting_secret);
        // "active" is earned by the first verified event, not by the secret.
        let view = IntegrationView::from(&update.integration);
        assert_eq!(view.status, STATUS_PENDING);
        assert!(view.has_secret);

        drop(svc);
        let log = bound_values(Arc::into_inner(db).unwrap());
        let update_statement = log.last().unwrap();
        let assignments = update_statement
            .split("SET")
            .nth(1)
            .and_then(|rest| rest.split("WHERE").next())
            .unwrap();
        assert!(assignments.contains("webhook_signing_secret_encrypted"));
        assert!(!assignments.contains("status"), "{assignments}");
        assert!(!assignments.contains("webhook_path_token"), "{assignments}");
    }

    #[tokio::test]
    async fn replacing_a_secret_is_not_reported_as_the_first() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_model(1, 42, "stripe", STATUS_ACTIVE)]])
            .append_query_results(vec![vec![sample_model(1, 42, "stripe", STATUS_ACTIVE)]])
            .into_connection();
        let update = service(db)
            .update_signing_secret(42, 1, "whsec_new")
            .await
            .unwrap();
        assert!(!update.was_awaiting_secret);
    }

    #[tokio::test]
    async fn rotating_the_token_of_a_concurrently_deleted_integration_is_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![awaiting_model(9)]])
            .append_query_errors(vec![sea_orm::DbErr::RecordNotUpdated])
            .into_connection();
        let err = service(db).rotate_path_token(42, 9).await.unwrap_err();
        assert!(
            matches!(
                err,
                RevenueError::IntegrationNotFound {
                    integration_id: 9,
                    project_id: 42
                }
            ),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn no_key_is_ever_handed_out_for_a_missing_or_blank_secret() {
        let enc = make_encryption();
        for stored in [
            String::new(),
            "  ".to_string(),
            enc.encrypt_string("").unwrap(),
            enc.encrypt_string(" \n").unwrap(),
        ] {
            let svc = service(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
            let mut model = sample_model(5, 42, "stripe", STATUS_ACTIVE);
            model.webhook_signing_secret_encrypted = stored;
            let err = svc.decrypt_signing_secret(&model).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    RevenueError::SigningSecretMissing { integration_id: 5 }
                ),
                "got {err:?}"
            );
        }
    }

    #[test]
    fn a_disabled_integration_without_a_secret_stays_disabled() {
        let mut model = awaiting_model(1);
        model.status = STATUS_DISABLED.to_string();
        assert_eq!(IntegrationView::from(&model).status, STATUS_DISABLED);
    }

    #[test]
    fn create_input_debug_does_not_print_the_secret() {
        let printed = format!("{:?}", create_input(Some("whsec_super_secret")));
        assert!(!printed.contains("whsec_super_secret"), "{printed}");
    }
}
