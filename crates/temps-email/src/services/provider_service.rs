// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Provider service for managing email provider configurations

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection,
    EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, TransactionTrait,
};
use std::sync::Arc;
use temps_core::escape::escape_html;
use temps_core::EncryptionService;
use temps_entities::{email_domain_fallbacks, email_domains, email_providers};
use tracing::{debug, error, info};

use crate::errors::EmailError;
use crate::providers::{
    verify_scaleway_credentials, verify_ses_credentials, EmailProvider, EmailProviderType,
    ProviderDomainIdentity, ScalewayCredentials, ScalewayProvider, SesCredentials, SesProvider,
    SmtpCredentials, SmtpProvider,
};

/// Ceiling on one "Send test email" provider call.
///
/// Deliberately a little above `SMTP_OPERATION_TIMEOUT_SECONDS` so an SMTP
/// relay reports its own, more specific endpoint error rather than being cut
/// off by this outer guard; the guard exists for the providers that bring
/// their own HTTP client.
const TEST_EMAIL_TIMEOUT_SECONDS: u64 = 35;

/// Service for managing email providers
#[derive(Clone)]
pub struct ProviderService {
    db: Arc<DatabaseConnection>,
    encryption_service: Arc<EncryptionService>,
}

/// Request to create a new email provider
#[derive(Debug, Clone)]
pub struct CreateProviderRequest {
    pub name: String,
    pub provider_type: EmailProviderType,
    pub region: String,
    pub credentials: ProviderCredentials,
}

/// Provider credentials enum
#[derive(Debug, Clone)]
pub enum ProviderCredentials {
    Ses(SesCredentials),
    Scaleway(ScalewayCredentials),
    Smtp(SmtpCredentials),
}

impl ProviderCredentials {
    /// Get the provider type that owns these credentials.
    pub fn provider_type(&self) -> EmailProviderType {
        match self {
            ProviderCredentials::Ses(_) => EmailProviderType::Ses,
            ProviderCredentials::Scaleway(_) => EmailProviderType::Scaleway,
            ProviderCredentials::Smtp(_) => EmailProviderType::Smtp,
        }
    }
}

/// Request to update an existing email provider. All fields are optional —
/// `None` means "leave this field unchanged". `provider_type` cannot be
/// changed (the stored credentials format is fixed at creation time).
#[derive(Debug, Clone, Default)]
pub struct UpdateProviderRequest {
    pub name: Option<String>,
    pub region: Option<String>,
    /// New credentials. Must match the existing provider's type or the
    /// update is rejected. `None` keeps the encrypted blob as-is — this is
    /// how operators rotate `name`/`region` without re-typing secrets.
    pub credentials: Option<ProviderCredentials>,
    pub is_active: Option<bool>,
}

/// Summary of what changed during an update. Used for audit logging.
#[derive(Debug, Clone)]
pub struct UpdateProviderOutcome {
    pub provider: email_providers::Model,
    pub changed_fields: Vec<String>,
}

/// Result of listing a provider's registered domains for an "import
/// existing domain" picker. See `ProviderService::list_provider_domains`
/// for how `supported` and `error` are distinguished.
#[derive(Debug, Clone)]
pub struct ListProviderDomainsResult {
    pub supported: bool,
    pub domains: Vec<ProviderDomainIdentity>,
    pub error: Option<String>,
}

/// Call `list_identities` and fold "this provider type can't list domains"
/// vs. "listing is supported but this attempt failed" into the typed
/// result. Free function over `&dyn EmailProvider` (rather than a
/// `ProviderService` method) so it's unit-testable against
/// `MockEmailProvider` without a live provider connection — mirroring
/// `refresh_identity_details` in `domain_service.rs`.
async fn collect_provider_domains(provider: &dyn EmailProvider) -> ListProviderDomainsResult {
    match provider.list_identities().await {
        Ok(domains) => ListProviderDomainsResult {
            supported: true,
            domains,
            error: None,
        },
        Err(EmailError::UnsupportedOperation { .. }) => ListProviderDomainsResult {
            supported: false,
            domains: Vec::new(),
            error: None,
        },
        Err(e) => ListProviderDomainsResult {
            supported: true,
            domains: Vec::new(),
            error: Some(e.to_string()),
        },
    }
}

/// Result of sending a test email
#[derive(Debug, Clone)]
pub struct TestEmailResult {
    /// Whether the test email was sent successfully
    pub success: bool,
    /// The email address the test was sent to
    pub recipient_email: String,
    /// Provider message ID if successful
    pub provider_message_id: Option<String>,
    /// Error message if failed
    pub error: Option<String>,
}

impl ProviderService {
    pub fn new(db: Arc<DatabaseConnection>, encryption_service: Arc<EncryptionService>) -> Self {
        Self {
            db,
            encryption_service,
        }
    }

    /// Verify that the given credentials are accepted by the real provider API
    /// before persisting them.
    ///
    /// - Scaleway: performs a read-only `list-domains` call (page_size=1).
    /// - SES: performs a read-only `GetAccount` call (no parameters, no side effects).
    /// - SMTP: no lightweight read-only check is available without opening an
    ///   actual SMTP session; verification is skipped and credentials are saved
    ///   as supplied. Use the "Send test email" button after creating an SMTP
    ///   provider to confirm the credentials work end-to-end.
    async fn verify_provider_credentials(
        &self,
        credentials: &ProviderCredentials,
        region: &str,
    ) -> Result<(), EmailError> {
        match credentials {
            ProviderCredentials::Ses(creds) => verify_ses_credentials(creds, region).await,
            ProviderCredentials::Scaleway(creds) => {
                verify_scaleway_credentials(creds, region).await
            }
            ProviderCredentials::Smtp(_) => Ok(()), // skipped — see doc comment
        }
    }

    /// Create a new email provider
    pub async fn create(
        &self,
        request: CreateProviderRequest,
    ) -> Result<email_providers::Model, EmailError> {
        self.create_with_sns_topic(request, None).await
    }

    /// Create a provider with its non-secret SNS authorization binding.
    pub async fn create_with_sns_topic(
        &self,
        request: CreateProviderRequest,
        sns_topic_arn: Option<String>,
    ) -> Result<email_providers::Model, EmailError> {
        debug!(
            "Creating email provider: {} ({})",
            request.name, request.provider_type
        );
        validate_sns_topic_binding(
            &request.provider_type,
            &request.region,
            sns_topic_arn.as_deref(),
        )?;

        // Verify credentials against the real provider API before persisting.
        // This catches typos in keys/secrets/project IDs at save time rather
        // than failing silently later when a domain is first created or an
        // email is first sent.
        self.verify_provider_credentials(&request.credentials, &request.region)
            .await?;

        // Serialize credentials to JSON
        let credentials_json = match &request.credentials {
            ProviderCredentials::Ses(creds) => serde_json::to_string(creds)?,
            ProviderCredentials::Scaleway(creds) => serde_json::to_string(creds)?,
            ProviderCredentials::Smtp(creds) => serde_json::to_string(creds)?,
        };

        // Encrypt credentials
        let encrypted_credentials = self
            .encryption_service
            .encrypt_string(&credentials_json)
            .map_err(|e| EmailError::Encryption(e.to_string()))?;

        let provider = email_providers::ActiveModel {
            name: Set(request.name),
            provider_type: Set(request.provider_type.to_string()),
            region: Set(request.region),
            credentials: Set(encrypted_credentials),
            sns_topic_arn: Set(sns_topic_arn),
            is_active: Set(true),
            ..Default::default()
        };

        let result = provider.insert(self.db.as_ref()).await?;

        debug!("Created email provider with id: {}", result.id);

        Ok(result)
    }

    /// Get a provider by ID
    pub async fn get(&self, id: i32) -> Result<email_providers::Model, EmailError> {
        email_providers::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or(EmailError::ProviderNotFound(id))
    }

    /// List all providers
    pub async fn list(&self) -> Result<Vec<email_providers::Model>, EmailError> {
        let providers = email_providers::Entity::find()
            .order_by_desc(email_providers::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;

        Ok(providers)
    }

    /// List only active providers
    pub async fn list_active(&self) -> Result<Vec<email_providers::Model>, EmailError> {
        let providers = email_providers::Entity::find()
            .filter(email_providers::Column::IsActive.eq(true))
            .order_by_desc(email_providers::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;

        Ok(providers)
    }

    /// Record a successful SNS subscription confirmation for every active
    /// SES provider bound to `topic_arn`. Called from the tracking webhook
    /// after a `SubscriptionConfirmation` is validated and confirmed, so the
    /// setup UI can show "subscription confirmed" instead of leaving the
    /// operator to infer pipeline health from the absence of events.
    pub async fn mark_sns_subscription_confirmed(&self, topic_arn: &str) -> Result<(), EmailError> {
        use sea_orm::sea_query::Expr;

        email_providers::Entity::update_many()
            .col_expr(
                email_providers::Column::SnsSubscriptionConfirmedAt,
                Expr::value(chrono::Utc::now()),
            )
            .filter(email_providers::Column::ProviderType.eq("ses"))
            .filter(email_providers::Column::IsActive.eq(true))
            .filter(email_providers::Column::SnsTopicArn.eq(topic_arn))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Resolve SNS authorization from live provider configuration. This is
    /// intentionally queried per webhook so provider rotation/deactivation
    /// takes effect without restarting Temps.
    pub async fn is_sns_topic_authorized(&self, topic_arn: &str) -> Result<bool, EmailError> {
        let count = email_providers::Entity::find()
            .filter(email_providers::Column::ProviderType.eq("ses"))
            .filter(email_providers::Column::IsActive.eq(true))
            .filter(email_providers::Column::SnsTopicArn.eq(topic_arn))
            .count(self.db.as_ref())
            .await?;
        Ok(count > 0)
    }

    /// Delete a provider
    /// Refused (`ReceivingStillConfigured`) while a receiving domain uses the
    /// provider, since the database would delete its stored mail with it.
    pub async fn delete(&self, id: i32) -> Result<(), EmailError> {
        let provider = self.get(id).await?;

        // Lock, check and delete in one transaction: see
        // `refuse_while_receiving`.
        use sea_orm::QuerySelect;
        let txn = self.db.begin().await?;
        email_providers::Entity::find_by_id(provider.id)
            .lock_exclusive()
            .one(&txn)
            .await?;
        crate::services::refuse_while_receiving(
            &txn,
            "email provider",
            id,
            temps_entities::email_inbound_domains::Column::ProviderId,
        )
        .await?;
        email_providers::Entity::delete_by_id(provider.id)
            .exec(&txn)
            .await?;
        txn.commit().await?;

        debug!("Deleted email provider with id: {}", id);

        Ok(())
    }

    /// Update provider active status
    pub async fn set_active(
        &self,
        id: i32,
        is_active: bool,
    ) -> Result<email_providers::Model, EmailError> {
        let provider = self.get(id).await?;

        let mut active_model: email_providers::ActiveModel = provider.into();
        active_model.is_active = Set(is_active);

        let result = active_model.update(self.db.as_ref()).await?;

        debug!(
            "Updated email provider {} active status to: {}",
            id, is_active
        );

        Ok(result)
    }

    /// Update an existing provider. Returns the updated row plus the list of
    /// fields that actually changed (used by handlers for audit logging).
    ///
    /// `provider_type` is immutable. If `request.credentials` is `Some` and the
    /// variant doesn't match the existing provider's type, the call fails with
    /// `EmailError::Validation` rather than silently corrupting the row.
    pub async fn update(
        &self,
        id: i32,
        request: UpdateProviderRequest,
    ) -> Result<UpdateProviderOutcome, EmailError> {
        self.update_with_sns_topic(id, request, None).await
    }

    /// Update a provider and, when supplied, rotate its SNS topic binding
    /// without requiring the encrypted AWS credentials to be re-entered.
    pub async fn update_with_sns_topic(
        &self,
        id: i32,
        request: UpdateProviderRequest,
        sns_topic_arn: Option<Option<String>>,
    ) -> Result<UpdateProviderOutcome, EmailError> {
        debug!("Updating email provider {}", id);

        let existing = self.get(id).await?;
        let existing_type = EmailProviderType::from_str(&existing.provider_type)?;
        let effective_region = request
            .region
            .as_deref()
            .unwrap_or(&existing.region)
            .to_owned();
        let effective_sns_topic = sns_topic_arn
            .as_ref()
            .map(|topic| topic.as_deref())
            .unwrap_or(existing.sns_topic_arn.as_deref());
        validate_sns_topic_binding(&existing_type, &effective_region, effective_sns_topic)?;
        let mut changed_fields: Vec<String> = Vec::new();

        let mut active: email_providers::ActiveModel = existing.clone().into();

        if let Some(name) = request.name {
            if name.trim().is_empty() {
                return Err(EmailError::Validation(
                    "Provider name cannot be empty".to_string(),
                ));
            }
            if name != existing.name {
                active.name = Set(name);
                changed_fields.push("name".to_string());
            }
        }

        if let Some(region) = request.region {
            if region != existing.region {
                active.region = Set(region);
                changed_fields.push("region".to_string());
            }
        }

        if let Some(is_active) = request.is_active {
            if is_active != existing.is_active {
                active.is_active = Set(is_active);
                changed_fields.push("is_active".to_string());
            }
        }

        if let Some(topic_arn) = sns_topic_arn {
            if existing.sns_topic_arn != topic_arn {
                active.sns_topic_arn = Set(topic_arn);
                // A subscription confirmation vouches only for the topic it
                // happened on — rotating or clearing the topic invalidates it.
                active.sns_subscription_confirmed_at = Set(None);
                changed_fields.push("sns_topic_arn".to_string());
            }
        }

        if let Some(new_credentials) = request.credentials {
            let new_type = new_credentials.provider_type();
            if new_type != existing_type {
                return Err(EmailError::Validation(format!(
                    "Cannot change provider type from {} to {} on existing provider (id={})",
                    existing_type, new_type, id
                )));
            }
            // Verify the new credentials against the real provider API before
            // persisting. `effective_region` already incorporates any
            // region change in this same update request.
            self.verify_provider_credentials(&new_credentials, &effective_region)
                .await?;
            let credentials_json = match &new_credentials {
                ProviderCredentials::Ses(c) => serde_json::to_string(c)?,
                ProviderCredentials::Scaleway(c) => serde_json::to_string(c)?,
                ProviderCredentials::Smtp(c) => serde_json::to_string(c)?,
            };
            let encrypted = self
                .encryption_service
                .encrypt_string(&credentials_json)
                .map_err(|e| EmailError::Encryption(e.to_string()))?;
            active.credentials = Set(encrypted);
            changed_fields.push("credentials".to_string());
        }

        // Skip the DB roundtrip if nothing changed.
        if changed_fields.is_empty() {
            return Ok(UpdateProviderOutcome {
                provider: existing,
                changed_fields,
            });
        }

        // The credential rotation and the domain-verification reset below
        // must land together: if the reset failed after the credentials had
        // already been committed, domains would keep a stale `verified`
        // status scoped to the old provider account, letting a later send
        // skip the local verification gate and fail against the provider
        // instead of being caught locally. A transaction makes that
        // impossible — either both writes land or neither does.
        let txn = self.db.begin().await?;
        let updated = active.update(&txn).await?;
        debug!(
            "Updated email provider {} (changed fields: {:?})",
            id, changed_fields
        );

        // A domain's "verified" status was earned against whatever
        // account/project the *old* credentials pointed at — e.g. Scaleway's
        // "checked domain" state is scoped to a `project_id`, so rotating the
        // API key/project silently repoints every domain at a project where
        // none of them were ever checked. Leaving the stale `verified` status
        // in place would let `EmailService::send` skip its local verification
        // gate and call the provider directly, which then rejects the send
        // with a raw provider error (e.g. Scaleway's "Email must be sent from
        // a checked domain") instead of the graceful "domain not verified"
        // capture path. Forcing re-verification keeps the local status honest.
        if changed_fields.contains(&"credentials".to_string()) {
            Self::invalidate_domain_verification(&txn, id).await?;
        }
        // A provider verifies a domain in one region at a time.
        if changed_fields
            .iter()
            .any(|field| field == "credentials" || field == "region")
        {
            Self::invalidate_fallback_verification(&txn, id).await?;
        }

        txn.commit().await?;

        Ok(UpdateProviderOutcome {
            provider: updated,
            changed_fields,
        })
    }

    /// Reset every domain bound to `provider_id` back to `pending`, clearing the
    /// last-verified timestamp and any administrator's confirmation, so it must
    /// be verified again before Temps will send through this provider. Called after a provider's
    /// credentials change, in the same transaction as that change, so the
    /// writes commit or roll back together; see the call site for why that's
    /// necessary. The database clears a domain's own confirmation too (trigger
    /// `email_domains_trust_needs_verified`), for releases that do not know the
    /// column.
    async fn invalidate_domain_verification(
        conn: &impl ConnectionTrait,
        provider_id: i32,
    ) -> Result<(), EmailError> {
        use sea_orm::sea_query::Expr;

        let reset = email_domains::Entity::update_many()
            .col_expr(email_domains::Column::Status, Expr::value("pending"))
            .col_expr(
                email_domains::Column::VerificationError,
                Expr::value(Some(
                    "Provider credentials changed; domain must be re-verified".to_string(),
                )),
            )
            .col_expr(
                email_domains::Column::LastVerifiedAt,
                Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
            )
            .col_expr(
                email_domains::Column::TrustConfirmedAt,
                Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
            )
            .filter(email_domains::Column::ProviderId.eq(provider_id))
            .filter(email_domains::Column::Status.ne("pending"))
            .exec(conn)
            .await?;

        if reset.rows_affected > 0 {
            info!(
                "Reset {} domain(s) for provider {} to pending after credential change",
                reset.rows_affected, provider_id
            );
        }

        Ok(())
    }

    /// The same for every domain that falls back to `provider_id`.
    async fn invalidate_fallback_verification(
        conn: &impl ConnectionTrait,
        provider_id: i32,
    ) -> Result<(), EmailError> {
        let reset = email_domain_fallbacks::Entity::update_many()
            .set(email_domain_fallbacks::ActiveModel {
                status: Set("pending".to_string()),
                verification_error: Set(Some(
                    "Provider credentials or region changed; domain must be re-verified"
                        .to_string(),
                )),
                last_verified_at: Set(None),
                trust_confirmed_at: Set(None),
                updated_at: Set(chrono::Utc::now()),
                ..Default::default()
            })
            .filter(email_domain_fallbacks::Column::ProviderId.eq(provider_id))
            .filter(email_domain_fallbacks::Column::Status.ne("pending"))
            .exec(conn)
            .await?;

        if reset.rows_affected > 0 {
            info!(
                provider_id,
                fallbacks = reset.rows_affected,
                "Reset the fallbacks to a changed email provider to pending"
            );
        }

        Ok(())
    }

    /// Decrypt and parse a provider's stored SES credentials. Fails for
    /// non-SES providers. Keeps decryption encapsulated here so callers
    /// (e.g. the event-tracking setup service) never touch the
    /// EncryptionService directly.
    pub fn ses_credentials(
        &self,
        provider: &email_providers::Model,
    ) -> Result<SesCredentials, EmailError> {
        if EmailProviderType::from_str(&provider.provider_type)? != EmailProviderType::Ses {
            return Err(EmailError::Validation(format!(
                "Provider {} is not an SES provider",
                provider.id
            )));
        }
        let credentials_json = self
            .encryption_service
            .decrypt_string(&provider.credentials)
            .map_err(|e| EmailError::Decryption(e.to_string()))?;
        Ok(serde_json::from_str(&credentials_json)?)
    }

    /// Create an email provider instance from a database model
    pub async fn create_provider_instance(
        &self,
        provider: &email_providers::Model,
    ) -> Result<Box<dyn EmailProvider>, EmailError> {
        // Decrypt credentials
        let credentials_json = self
            .encryption_service
            .decrypt_string(&provider.credentials)
            .map_err(|e| EmailError::Decryption(e.to_string()))?;

        let provider_type = EmailProviderType::from_str(&provider.provider_type)?;

        match provider_type {
            EmailProviderType::Ses => {
                let credentials: SesCredentials = serde_json::from_str(&credentials_json)?;
                let ses_provider = SesProvider::new(&credentials, &provider.region)
                    .await
                    .map_err(|e| {
                        error!("Failed to create SES provider: {}", e);
                        e
                    })?;
                Ok(Box::new(ses_provider))
            }
            EmailProviderType::Scaleway => {
                let credentials: ScalewayCredentials = serde_json::from_str(&credentials_json)?;
                let scaleway_provider = ScalewayProvider::new(&credentials, &provider.region)
                    .map_err(|e| {
                        error!("Failed to create Scaleway provider: {}", e);
                        e
                    })?;
                Ok(Box::new(scaleway_provider))
            }
            EmailProviderType::Smtp => {
                let credentials: SmtpCredentials = serde_json::from_str(&credentials_json)?;
                let smtp_provider = SmtpProvider::new(&credentials).map_err(|e| {
                    error!("Failed to create SMTP provider: {}", e);
                    e
                })?;
                Ok(Box::new(smtp_provider))
            }
        }
    }

    /// List domain identities registered on a provider's side, for
    /// populating an "import existing domain" picker.
    ///
    /// Never returns `Err` for "this provider type can't list domains" or
    /// "the live fetch failed" -- both are folded into the typed result so
    /// callers (the frontend) can render an honest fallback instead of a
    /// bare error: `supported: false` means this provider type has no
    /// listing API at all (SMTP) and manual entry is the only option;
    /// `error: Some(_)` means listing is supported but this particular
    /// attempt failed (network, revoked credentials), which is also a
    /// manual-entry fallback but worth surfacing as a warning rather than
    /// silently pretending nothing is available. Only a genuine failure to
    /// resolve the provider itself (not found, undecryptable credentials)
    /// still propagates as `Err`.
    pub async fn list_provider_domains(
        &self,
        provider_id: i32,
    ) -> Result<ListProviderDomainsResult, EmailError> {
        let provider = self.get(provider_id).await?;
        let provider_instance = self.create_provider_instance(&provider).await?;
        Ok(collect_provider_domains(provider_instance.as_ref()).await)
    }

    /// Send a test email to verify provider configuration
    ///
    /// This sends a simple test email to the specified recipient to verify
    /// that the provider credentials are valid and the provider can send emails.
    ///
    /// Note: This bypasses domain verification and sends directly through the provider.
    /// The provider must have the ability to send from any address (e.g., SES sandbox mode
    /// may require verified sender addresses).
    ///
    /// # Arguments
    /// * `provider_id` - The ID of the provider to test
    /// * `recipient_email` - The email address to send the test email to
    /// * `from_address` - The sender email address (must be verified with the provider)
    /// * `from_name` - Optional sender display name
    pub async fn send_test_email(
        &self,
        provider_id: i32,
        recipient_email: &str,
        from_address: &str,
        from_name: Option<&str>,
    ) -> Result<TestEmailResult, EmailError> {
        use crate::providers::SendEmailRequest as ProviderSendRequest;

        debug!(
            "Sending test email from provider {} ({}) to {}",
            provider_id, from_address, recipient_email
        );

        // Get the provider
        let provider = self.get(provider_id).await?;

        // Create provider instance
        let provider_instance = self.create_provider_instance(&provider).await?;

        // Create a branded test email matching the notification provider design.
        let timestamp = chrono::Utc::now()
            .format("%Y-%m-%d %H:%M:%S UTC")
            .to_string();
        let provider_type_label = pretty_provider_type(&provider.provider_type);
        let test_request = ProviderSendRequest {
            from: from_address.to_string(),
            from_name: from_name.map(|s| s.to_string()),
            to: vec![recipient_email.to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: format!("[Temps] Email provider test — {}", provider.name),
            html: Some(render_test_email_html(
                &provider.name,
                &provider_type_label,
                &provider.region,
                &timestamp,
            )),
            text: Some(render_test_email_text(
                &provider.name,
                &provider_type_label,
                &provider.region,
                &timestamp,
            )),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
        };

        // Try to send the email. Every provider gets the same ceiling here:
        // SmtpProvider enforces its own, but an SDK or HTTP client whose
        // timeouts are mis-set must not be able to hold the request open
        // either -- a "Send test" button that never answers is the worst
        // possible result of a connectivity check.
        let attempt = tokio::time::timeout(
            std::time::Duration::from_secs(TEST_EMAIL_TIMEOUT_SECONDS),
            provider_instance.send(&test_request),
        )
        .await
        .unwrap_or_else(|_elapsed| {
            Err(EmailError::ProviderTimeout {
                provider: provider.provider_type.clone(),
                operation: format!(
                    "sending a test email through provider {} ('{}')",
                    provider.id, provider.name
                ),
                timeout_secs: TEST_EMAIL_TIMEOUT_SECONDS,
            })
        });

        match attempt {
            Ok(response) => {
                debug!(
                    "Test email sent successfully, message_id: {}",
                    response.message_id
                );
                Ok(TestEmailResult {
                    success: true,
                    recipient_email: recipient_email.to_string(),
                    provider_message_id: Some(response.message_id),
                    error: None,
                })
            }
            Err(e) => {
                error!("Failed to send test email: {}", e);
                Ok(TestEmailResult {
                    success: false,
                    recipient_email: recipient_email.to_string(),
                    provider_message_id: None,
                    error: Some(e.to_string()),
                })
            }
        }
    }

    /// Get decrypted credentials for a provider (for display purposes, masked)
    pub fn get_masked_credentials(
        &self,
        provider: &email_providers::Model,
    ) -> Result<serde_json::Value, EmailError> {
        let credentials_json = self
            .encryption_service
            .decrypt_string(&provider.credentials)
            .map_err(|e| EmailError::Decryption(e.to_string()))?;

        let provider_type = EmailProviderType::from_str(&provider.provider_type)?;

        match provider_type {
            EmailProviderType::Ses => {
                let credentials: SesCredentials = serde_json::from_str(&credentials_json)?;
                Ok(serde_json::json!({
                    "access_key_id": mask_string(&credentials.access_key_id),
                    "secret_access_key": "***"
                }))
            }
            EmailProviderType::Scaleway => {
                let credentials: ScalewayCredentials = serde_json::from_str(&credentials_json)?;
                Ok(serde_json::json!({
                    "api_key": "***",
                    "project_id": credentials.project_id
                }))
            }
            EmailProviderType::Smtp => {
                let credentials: SmtpCredentials = serde_json::from_str(&credentials_json)?;
                Ok(serde_json::json!({
                    "host": credentials.host,
                    "port": credentials.port,
                    "username": credentials
                        .username
                        .as_deref()
                        .map(mask_string)
                        .unwrap_or_default(),
                    "password": credentials.password.as_ref().map(|_| "***".to_string()),
                    "encryption": credentials.encryption,
                    "accept_invalid_certs": credentials.accept_invalid_certs,
                }))
            }
        }
    }
}

/// Mask a string, showing only first 4 and last 4 characters
fn validate_sns_topic_binding(
    provider_type: &EmailProviderType,
    region: &str,
    topic_arn: Option<&str>,
) -> Result<(), EmailError> {
    let Some(topic_arn) = topic_arn else {
        return Ok(());
    };
    if *provider_type != EmailProviderType::Ses {
        return Err(EmailError::Validation(
            "sns_topic_arn is only valid for SES providers".to_string(),
        ));
    }
    let parts: Vec<&str> = topic_arn.split(':').collect();
    let valid_partition = parts
        .get(1)
        .is_some_and(|partition| matches!(*partition, "aws" | "aws-us-gov" | "aws-cn"));
    if parts.len() != 6
        || parts[0] != "arn"
        || !valid_partition
        || parts[2] != "sns"
        || parts[3] != region
        || parts[4].len() != 12
        || !parts[4].bytes().all(|byte| byte.is_ascii_digit())
        || parts[5].is_empty()
    {
        return Err(EmailError::Validation(format!(
            "sns_topic_arn must be an SNS topic ARN for provider region {region}"
        )));
    }
    Ok(())
}

fn mask_string(s: &str) -> String {
    if s.len() <= 8 {
        "***".to_string()
    } else {
        format!("{}...{}", &s[..4], &s[s.len() - 4..])
    }
}

/// Human-readable label for a stored provider_type string. Falls back to the
/// uppercased raw value for unknown variants so future additions still render.
fn pretty_provider_type(raw: &str) -> String {
    match raw.to_lowercase().as_str() {
        "ses" => "AWS SES".to_string(),
        "scaleway" => "Scaleway".to_string(),
        "smtp" => "SMTP".to_string(),
        other => other.to_uppercase(),
    }
}

/// Render the HTML body of the "test email provider" message. Visually
/// matches the notification template (header bar, success badge, title,
/// details table, footer) so it looks like a real Temps email rather than
/// a debug ping. Kept as a free function so unit tests can call it without
/// a `ProviderService` instance.
pub(crate) fn render_test_email_html(
    provider_name: &str,
    provider_type_label: &str,
    region: &str,
    timestamp: &str,
) -> String {
    // "Success" palette — same accent/background as a positive notification.
    let accent_color = "#16a34a";
    let bg_color = "#ecfdf5";
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Email provider test</title>
</head>
<body style="margin: 0; padding: 0; background-color: #f3f4f6; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif; -webkit-font-smoothing: antialiased;">
    <table width="100%" cellpadding="0" cellspacing="0" style="background-color: #f3f4f6; padding: 32px 16px; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;">
        <tr><td align="center">
            <table width="600" cellpadding="0" cellspacing="0" style="max-width: 600px; width: 100%;">
                <!-- Header -->
                <tr><td style="padding: 24px 32px; background: #0f172a; border-radius: 8px 8px 0 0;">
                    <table width="100%" cellpadding="0" cellspacing="0">
                        <tr>
                            <td style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 18px; font-weight: 700; color: #ffffff; letter-spacing: -0.02em;">Temps</td>
                            <td align="right" style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #94a3b8;">{timestamp}</td>
                        </tr>
                    </table>
                </td></tr>

                <!-- Status Badge -->
                <tr><td style="padding: 24px 32px 0; background: #ffffff;">
                    <table cellpadding="0" cellspacing="0">
                        <tr><td style="padding: 4px 12px; background: {bg_color}; border: 1px solid {accent_color}22; border-radius: 100px;">
                            <span style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; font-weight: 600; color: {accent_color};">&#10003; Test email</span>
                        </td></tr>
                    </table>
                </td></tr>

                <!-- Title -->
                <tr><td style="padding: 12px 32px 0; background: #ffffff;">
                    <h1 style="margin: 0; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 20px; font-weight: 600; color: #111827; line-height: 1.4;">Email provider is working</h1>
                </td></tr>

                <!-- Message -->
                <tr><td style="padding: 16px 32px 8px; background: #ffffff;">
                    <p style="margin: 0; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 14px; color: #374151; line-height: 1.7;">
                        Your Temps email provider just delivered this message successfully. The provider is configured correctly and ready to send transactional and notification email. No action is required.
                    </p>
                </td></tr>

                <!-- Provider details -->
                <tr><td style="padding: 12px 32px 24px; background: #ffffff;">
                    <table width="100%" cellpadding="0" cellspacing="0" style="background: #f9fafb; border: 1px solid #e5e7eb; border-radius: 6px;">
                        <tr>
                            <td style="padding: 10px 14px; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #6b7280; white-space: nowrap; vertical-align: top; width: 130px;">Provider name</td>
                            <td style="padding: 10px 14px; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 13px; color: #111827; font-weight: 600; word-break: break-all;">{provider_name}</td>
                        </tr>
                        <tr>
                            <td style="padding: 10px 14px; border-top: 1px solid #e5e7eb; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #6b7280; white-space: nowrap; vertical-align: top;">Provider type</td>
                            <td style="padding: 10px 14px; border-top: 1px solid #e5e7eb; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 13px; color: #111827; font-weight: 600;">{provider_type_label}</td>
                        </tr>
                        <tr>
                            <td style="padding: 10px 14px; border-top: 1px solid #e5e7eb; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #6b7280; white-space: nowrap; vertical-align: top;">Region</td>
                            <td style="padding: 10px 14px; border-top: 1px solid #e5e7eb; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-size: 13px; color: #111827; word-break: break-all;">{region}</td>
                        </tr>
                        <tr>
                            <td style="padding: 10px 14px; border-top: 1px solid #e5e7eb; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #6b7280; white-space: nowrap; vertical-align: top;">Test time</td>
                            <td style="padding: 10px 14px; border-top: 1px solid #e5e7eb; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-size: 13px; color: #111827;">{timestamp}</td>
                        </tr>
                    </table>
                </td></tr>

                <!-- Footer -->
                <tr><td style="padding: 16px 32px; background: #f9fafb; border-top: 1px solid #e5e7eb; border-radius: 0 0 8px 8px;">
                    <table width="100%" cellpadding="0" cellspacing="0">
                        <tr>
                            <td style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #9ca3af;">Sent by Temps &middot; Self-hosted PaaS</td>
                            <td align="right" style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #9ca3af;">Email provider test</td>
                        </tr>
                    </table>
                </td></tr>
            </table>
        </td></tr>
    </table>
</body>
</html>"#,
        provider_name = escape_html(provider_name),
        provider_type_label = escape_html(provider_type_label),
        region = escape_html(region),
        timestamp = escape_html(timestamp),
        accent_color = accent_color,
        bg_color = bg_color,
    )
}

/// Plain-text alternative for the test email. Kept terse on purpose —
/// the HTML body carries the full design; the plaintext is the fallback.
pub(crate) fn render_test_email_text(
    provider_name: &str,
    provider_type_label: &str,
    region: &str,
    timestamp: &str,
) -> String {
    format!(
        "Email provider test successful\n\
         \n\
         Your Temps email provider just delivered this message successfully. \
         The provider is configured correctly and ready to send transactional \
         and notification email. No action is required.\n\
         \n\
         Provider name:  {provider_name}\n\
         Provider type:  {provider_type_label}\n\
         Region:         {region}\n\
         Test time:      {timestamp}\n\
         \n\
         Sent by Temps · Self-hosted PaaS\n",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ses_test_endpoint;
    use sea_orm::{DatabaseBackend, MockDatabase, Value};
    use std::collections::BTreeMap;
    use temps_test_utils::TestDatabase;

    // Helper to create a test encryption service
    fn create_test_encryption_service() -> Arc<EncryptionService> {
        // 32-byte hex key for testing
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        Arc::new(EncryptionService::new(key).unwrap())
    }

    // Helper to setup test environment with real database
    async fn setup_test_env() -> Option<(TestDatabase, ProviderService)> {
        let db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) {
                    eprintln!("Skipping Docker-dependent email provider test: {error}");
                    return None;
                }
                panic!("Email provider test database or migrations failed: {error}");
            }
        };
        let encryption_service = create_test_encryption_service();
        let service = ProviderService::new(db.db.clone(), encryption_service);
        Some((db, service))
    }

    // Helper to create a test domain directly in the database (bypasses the
    // provider's create_identity, which needs real credentials).
    async fn create_test_domain(
        db: &Arc<sea_orm::DatabaseConnection>,
        provider_id: i32,
        domain_name: &str,
    ) -> email_domains::Model {
        let domain = email_domains::ActiveModel {
            provider_id: Set(provider_id),
            domain: Set(domain_name.to_string()),
            status: Set("pending".to_string()),
            provider_identity_id: Set(Some(format!("mock-identity-{}", domain_name))),
            ..Default::default()
        };

        domain.insert(db.as_ref()).await.unwrap()
    }

    // ========== Unit Tests (no database required) ==========

    /// SMTP credential verification is deliberately skipped (returns Ok
    /// immediately) because there is no lightweight read-only SMTP call that
    /// proves credentials without opening a real connection. Verify the skip
    /// path returns Ok without making any network calls.
    #[tokio::test]
    async fn smtp_credentials_skip_verification() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = ProviderService::new(Arc::new(db), create_test_encryption_service());

        let smtp_creds = ProviderCredentials::Smtp(crate::providers::SmtpCredentials {
            host: "smtp.example.com".to_string(),
            port: 587,
            username: Some("user@example.com".to_string()),
            password: Some("s3cr3t".to_string()),
            encryption: crate::providers::SmtpEncryption::Starttls,
            accept_invalid_certs: false,
        });

        // This must complete without making any network calls or returning an error.
        let result = service
            .verify_provider_credentials(&smtp_creds, "smtp.example.com")
            .await;
        assert!(
            result.is_ok(),
            "SMTP credential verification must always return Ok: {result:?}"
        );
    }

    #[test]
    fn test_mask_string() {
        assert_eq!(mask_string("short"), "***");
        assert_eq!(mask_string("AKIAIOSFODNN7EXAMPLE"), "AKIA...MPLE");
        assert_eq!(mask_string("12345678"), "***"); // Exactly 8 chars
        assert_eq!(mask_string("123456789"), "1234...6789"); // 9 chars
    }

    #[test]
    fn test_pretty_provider_type() {
        assert_eq!(pretty_provider_type("ses"), "AWS SES");
        assert_eq!(pretty_provider_type("SES"), "AWS SES");
        assert_eq!(pretty_provider_type("scaleway"), "Scaleway");
        assert_eq!(pretty_provider_type("smtp"), "SMTP");
        // Unknown variants render as uppercase — future providers still look OK.
        assert_eq!(pretty_provider_type("postmark"), "POSTMARK");
    }

    #[test]
    fn test_escape_html_handles_dangerous_characters() {
        assert_eq!(
            escape_html("<script>alert('x')</script>"),
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"
        );
        assert_eq!(escape_html("AT&T \"prod\""), "AT&amp;T &quot;prod&quot;");
        // Plain ASCII passes through unchanged.
        assert_eq!(escape_html("us-east-1"), "us-east-1");
    }

    #[test]
    fn test_render_test_email_html_is_branded_and_safe() {
        let html = render_test_email_html(
            "Production SES",
            "AWS SES",
            "eu-west-1",
            "2026-05-27 12:23:51 UTC",
        );

        // Brand: header bar + footer attribution must be present so it looks
        // like a real Temps email rather than a debug ping.
        assert!(html.contains(">Temps<"), "expected Temps header");
        assert!(
            html.contains("Sent by Temps"),
            "expected footer attribution"
        );
        assert!(html.contains("Email provider is working"), "expected title");
        assert!(html.contains("Test email"), "expected success badge");

        // Provider details surface — operator needs all four lines.
        assert!(html.contains("Production SES"));
        assert!(html.contains("AWS SES"));
        assert!(html.contains("eu-west-1"));
        assert!(html.contains("2026-05-27 12:23:51 UTC"));

        // Inline-styled <table> layout — Outlook-safe.
        assert!(html.contains("<table"));
        assert!(!html.contains("display: flex"));
        assert!(!html.contains("display: grid"));
    }

    #[test]
    fn test_render_test_email_html_escapes_provider_name() {
        let html = render_test_email_html(
            "<script>alert(1)</script>",
            "SMTP",
            "us-east-1",
            "2026-05-27 12:00:00 UTC",
        );
        // The raw script tag must never appear in the body — would otherwise
        // execute in any email client that renders HTML inline (most don't,
        // but we don't rely on that).
        assert!(
            !html.contains("<script>alert(1)</script>"),
            "raw user-controlled HTML must be escaped"
        );
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }

    #[test]
    fn test_render_test_email_text_includes_provider_details() {
        let text = render_test_email_text(
            "Production SES",
            "AWS SES",
            "eu-west-1",
            "2026-05-27 12:23:51 UTC",
        );
        assert!(text.contains("Email provider test successful"));
        assert!(text.contains("Production SES"));
        assert!(text.contains("AWS SES"));
        assert!(text.contains("eu-west-1"));
        assert!(text.contains("2026-05-27 12:23:51 UTC"));
        assert!(text.contains("Sent by Temps"));
    }

    #[test]
    fn test_create_provider_request_ses() {
        let credentials = ProviderCredentials::Ses(SesCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            endpoint_url: None,
        });

        let request = CreateProviderRequest {
            name: "My SES Provider".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials,
        };

        assert_eq!(request.name, "My SES Provider");
        assert_eq!(request.provider_type, EmailProviderType::Ses);
        assert_eq!(request.region, "us-east-1");
    }

    #[test]
    fn test_create_provider_request_scaleway() {
        let credentials = ProviderCredentials::Scaleway(ScalewayCredentials {
            api_key: "scw-api-key-example".to_string(),
            project_id: "project-123".to_string(),
        });

        let request = CreateProviderRequest {
            name: "My Scaleway Provider".to_string(),
            provider_type: EmailProviderType::Scaleway,
            region: "fr-par".to_string(),
            credentials,
        };

        assert_eq!(request.name, "My Scaleway Provider");
        assert_eq!(request.provider_type, EmailProviderType::Scaleway);
        assert_eq!(request.region, "fr-par");
    }

    #[test]
    fn test_email_provider_type_display() {
        assert_eq!(format!("{}", EmailProviderType::Ses), "ses");
        assert_eq!(format!("{}", EmailProviderType::Scaleway), "scaleway");
    }

    #[test]
    fn test_email_provider_type_from_str() {
        assert_eq!(
            EmailProviderType::from_str("ses").unwrap(),
            EmailProviderType::Ses
        );
        assert_eq!(
            EmailProviderType::from_str("scaleway").unwrap(),
            EmailProviderType::Scaleway
        );
        assert!(EmailProviderType::from_str("invalid").is_err());
    }

    #[tokio::test]
    async fn sns_topic_authorization_requires_active_ses_provider_and_exact_topic() {
        let topic_arn = "arn:aws:sns:us-east-1:123456789012:temps-events";
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![BTreeMap::from([(
                "num_items",
                Value::BigInt(Some(1)),
            )])]])
            .into_connection();
        let db = Arc::new(db);
        let service = ProviderService::new(db.clone(), create_test_encryption_service());

        assert!(service.is_sns_topic_authorized(topic_arn).await.unwrap());

        drop(service);
        let db = Arc::try_unwrap(db).expect("provider service released DB");
        let log = db.into_transaction_log();
        let sql = log[0].statements()[0].sql.to_lowercase();
        assert!(sql.contains("provider_type"));
        assert!(sql.contains("is_active"));
        assert!(sql.contains("sns_topic_arn"));
    }

    #[tokio::test]
    async fn sns_topic_authorization_rejects_unmatched_topic() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![BTreeMap::from([(
                "num_items",
                Value::BigInt(Some(0)),
            )])]])
            .into_connection();
        let service = ProviderService::new(Arc::new(db), create_test_encryption_service());

        assert!(!service
            .is_sns_topic_authorized("arn:aws:sns:us-east-1:123456789012:wrong")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn changing_region_revalidates_preserved_sns_topic() {
        let provider = email_providers::Model {
            id: 1,
            name: "Test SES".to_string(),
            provider_type: "ses".to_string(),
            region: "us-east-1".to_string(),
            credentials: "encrypted".to_string(),
            sns_topic_arn: Some("arn:aws:sns:us-east-1:123456789012:temps-events".to_string()),
            sns_subscription_confirmed_at: None,
            is_active: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[provider]])
            .into_connection();
        let service = ProviderService::new(Arc::new(db), create_test_encryption_service());

        let result = service
            .update_with_sns_topic(
                1,
                UpdateProviderRequest {
                    region: Some("eu-west-1".to_string()),
                    ..Default::default()
                },
                None,
            )
            .await;

        assert!(matches!(result, Err(EmailError::Validation(_))));
    }

    #[tokio::test]
    async fn explicit_null_clears_sns_topic_binding() {
        let provider = email_providers::Model {
            id: 1,
            name: "Test SES".to_string(),
            provider_type: "ses".to_string(),
            region: "us-east-1".to_string(),
            credentials: "encrypted".to_string(),
            sns_topic_arn: Some("arn:aws:sns:us-east-1:123456789012:temps-events".to_string()),
            sns_subscription_confirmed_at: None,
            is_active: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let mut cleared = provider.clone();
        cleared.sns_topic_arn = None;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[provider], [cleared]])
            .into_connection();
        let service = ProviderService::new(Arc::new(db), create_test_encryption_service());

        let outcome = service
            .update_with_sns_topic(1, UpdateProviderRequest::default(), Some(None))
            .await
            .unwrap();

        assert_eq!(outcome.provider.sns_topic_arn, None);
        assert_eq!(outcome.changed_fields, ["sns_topic_arn"]);
    }

    #[test]
    fn test_get_masked_credentials_ses() {
        let encryption_service = create_test_encryption_service();

        // Create and encrypt real credentials
        let credentials = SesCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            endpoint_url: None,
        };
        let credentials_json = serde_json::to_string(&credentials).unwrap();
        let encrypted = encryption_service
            .encrypt_string(&credentials_json)
            .unwrap();

        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = ProviderService::new(Arc::new(db), encryption_service);

        let provider = email_providers::Model {
            id: 1,
            name: "Test".to_string(),
            provider_type: "ses".to_string(),
            region: "us-east-1".to_string(),
            credentials: encrypted,
            sns_topic_arn: None,
            sns_subscription_confirmed_at: None,
            is_active: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        let result = service.get_masked_credentials(&provider);

        assert!(result.is_ok());
        let masked = result.unwrap();
        assert_eq!(masked["access_key_id"], "AKIA...MPLE");
        assert_eq!(masked["secret_access_key"], "***");
    }

    #[test]
    fn test_get_masked_credentials_scaleway() {
        let encryption_service = create_test_encryption_service();

        // Create and encrypt real credentials
        let credentials = ScalewayCredentials {
            api_key: "scw-api-key-example-12345".to_string(),
            project_id: "project-123".to_string(),
        };
        let credentials_json = serde_json::to_string(&credentials).unwrap();
        let encrypted = encryption_service
            .encrypt_string(&credentials_json)
            .unwrap();

        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = ProviderService::new(Arc::new(db), encryption_service);

        let provider = email_providers::Model {
            id: 1,
            name: "Test".to_string(),
            provider_type: "scaleway".to_string(),
            region: "fr-par".to_string(),
            credentials: encrypted,
            sns_topic_arn: None,
            sns_subscription_confirmed_at: None,
            is_active: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        let result = service.get_masked_credentials(&provider);

        assert!(result.is_ok());
        let masked = result.unwrap();
        assert_eq!(masked["api_key"], "***");
        assert_eq!(masked["project_id"], "project-123");
    }

    // ========== Integration Tests (require Docker) ==========

    #[tokio::test]
    async fn test_create_provider() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        let request = CreateProviderRequest {
            name: "Test SES Provider".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
                endpoint_url: Some(ses_test_endpoint()),
            }),
        };

        let result = service.create(request).await;

        assert!(result.is_ok());
        let provider = result.unwrap();
        assert!(provider.id > 0);
        assert_eq!(provider.name, "Test SES Provider");
        assert_eq!(provider.provider_type, "ses");
        assert_eq!(provider.region, "us-east-1");
        assert!(provider.is_active);
    }

    #[tokio::test]
    async fn test_get_provider() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        // Create a provider first
        let request = CreateProviderRequest {
            name: "Test Provider".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
                endpoint_url: Some(ses_test_endpoint()),
            }),
        };
        let created = service.create(request).await.unwrap();

        // Get the provider
        let result = service.get(created.id).await;

        assert!(result.is_ok());
        let provider = result.unwrap();
        assert_eq!(provider.id, created.id);
        assert_eq!(provider.name, "Test Provider");
    }

    #[tokio::test]
    async fn test_get_provider_not_found() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        let result = service.get(999999).await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            EmailError::ProviderNotFound(999999)
        ));
    }

    #[tokio::test]
    async fn test_list_providers() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        // Create multiple providers
        let request1 = CreateProviderRequest {
            name: "Provider 1".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
                endpoint_url: Some(ses_test_endpoint()),
            }),
        };
        service.create(request1).await.unwrap();

        // SMTP, not Scaleway: verify_provider_credentials makes a real network
        // call to Scaleway's API for a Scaleway provider (no test seam exists
        // to stub it), so a fake API key like this test previously used gets
        // a definitive 401 in any environment with internet access and fails
        // this unrelated "does list() return everything created" assertion.
        // SMTP is the one provider type documented to skip verification
        // entirely (see verify_provider_credentials's doc comment).
        let request2 = CreateProviderRequest {
            name: "Provider 2".to_string(),
            provider_type: EmailProviderType::Smtp,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Smtp(crate::providers::SmtpCredentials {
                host: "smtp.example.com".to_string(),
                port: 587,
                username: None,
                password: None,
                encryption: crate::providers::SmtpEncryption::Starttls,
                accept_invalid_certs: false,
            }),
        };
        service.create(request2).await.unwrap();

        // List all providers
        let result = service.list().await;

        assert!(result.is_ok());
        let providers = result.unwrap();
        assert_eq!(providers.len(), 2);
    }

    #[tokio::test]
    async fn test_list_active_providers() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        // Create a provider
        let request = CreateProviderRequest {
            name: "Active Provider".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
                endpoint_url: Some(ses_test_endpoint()),
            }),
        };
        let created = service.create(request).await.unwrap();

        // Create another and deactivate it
        let request2 = CreateProviderRequest {
            name: "Inactive Provider".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-west-2".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "AKIAIOSFODNN7EXAMPLE2".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY2".to_string(),
                endpoint_url: Some(ses_test_endpoint()),
            }),
        };
        let created2 = service.create(request2).await.unwrap();
        service.set_active(created2.id, false).await.unwrap();

        // List only active providers
        let result = service.list_active().await;

        assert!(result.is_ok());
        let providers = result.unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, created.id);
        assert!(providers[0].is_active);
    }

    #[tokio::test]
    async fn test_delete_provider() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        // Create a provider
        let request = CreateProviderRequest {
            name: "To Delete".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
                endpoint_url: Some(ses_test_endpoint()),
            }),
        };
        let created = service.create(request).await.unwrap();

        // Delete it
        let result = service.delete(created.id).await;
        assert!(result.is_ok());

        // Verify it's gone
        let get_result = service.get(created.id).await;
        assert!(get_result.is_err());
    }

    #[tokio::test]
    async fn test_set_active() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        // Create a provider (active by default)
        let request = CreateProviderRequest {
            name: "Test Provider".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
                endpoint_url: Some(ses_test_endpoint()),
            }),
        };
        let created = service.create(request).await.unwrap();
        assert!(created.is_active);

        // Deactivate it
        let result = service.set_active(created.id, false).await;
        assert!(result.is_ok());
        let updated = result.unwrap();
        assert!(!updated.is_active);

        // Reactivate it
        let result = service.set_active(created.id, true).await;
        assert!(result.is_ok());
        let updated = result.unwrap();
        assert!(updated.is_active);
    }

    // ========== Tests for update() ==========

    fn ses_creds() -> ProviderCredentials {
        ProviderCredentials::Ses(SesCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            endpoint_url: Some(ses_test_endpoint()),
        })
    }

    #[test]
    fn test_provider_credentials_type_helper() {
        assert_eq!(ses_creds().provider_type(), EmailProviderType::Ses);
        assert_eq!(
            ProviderCredentials::Scaleway(ScalewayCredentials {
                api_key: "k".to_string(),
                project_id: "p".to_string(),
            })
            .provider_type(),
            EmailProviderType::Scaleway,
        );
        assert_eq!(
            ProviderCredentials::Smtp(crate::providers::SmtpCredentials {
                host: "h".to_string(),
                port: 587,
                username: None,
                password: None,
                encryption: crate::providers::SmtpEncryption::Starttls,
                accept_invalid_certs: false,
            })
            .provider_type(),
            EmailProviderType::Smtp,
        );
    }

    #[tokio::test]
    async fn test_update_renames_provider() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };
        let created = service
            .create(CreateProviderRequest {
                name: "Original".to_string(),
                provider_type: EmailProviderType::Ses,
                region: "us-east-1".to_string(),
                credentials: ses_creds(),
            })
            .await
            .unwrap();

        let outcome = service
            .update(
                created.id,
                UpdateProviderRequest {
                    name: Some("Renamed".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(outcome.provider.name, "Renamed");
        assert_eq!(outcome.changed_fields, vec!["name".to_string()]);
        // Credentials blob must not change when only name is updated.
        assert_eq!(outcome.provider.credentials, created.credentials);
    }

    #[tokio::test]
    async fn test_update_with_no_changes_is_noop() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };
        let created = service
            .create(CreateProviderRequest {
                name: "Same".to_string(),
                provider_type: EmailProviderType::Ses,
                region: "us-east-1".to_string(),
                credentials: ses_creds(),
            })
            .await
            .unwrap();

        let outcome = service
            .update(
                created.id,
                UpdateProviderRequest {
                    name: Some("Same".to_string()),
                    region: Some("us-east-1".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(outcome.changed_fields.is_empty());
        assert_eq!(outcome.provider.id, created.id);
    }

    #[tokio::test]
    async fn test_update_rejects_empty_name() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };
        let created = service
            .create(CreateProviderRequest {
                name: "Original".to_string(),
                provider_type: EmailProviderType::Ses,
                region: "us-east-1".to_string(),
                credentials: ses_creds(),
            })
            .await
            .unwrap();

        let err = service
            .update(
                created.id,
                UpdateProviderRequest {
                    name: Some("   ".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, EmailError::Validation(_)));
    }

    #[tokio::test]
    async fn test_update_rejects_provider_type_mismatch() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };
        let created = service
            .create(CreateProviderRequest {
                name: "SES provider".to_string(),
                provider_type: EmailProviderType::Ses,
                region: "us-east-1".to_string(),
                credentials: ses_creds(),
            })
            .await
            .unwrap();

        // Try to swap SES credentials for Scaleway ones — must fail.
        let err = service
            .update(
                created.id,
                UpdateProviderRequest {
                    credentials: Some(ProviderCredentials::Scaleway(ScalewayCredentials {
                        api_key: "k".to_string(),
                        project_id: "p".to_string(),
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, EmailError::Validation(_)));
    }

    #[tokio::test]
    async fn test_update_rotates_credentials_when_supplied() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };
        let created = service
            .create(CreateProviderRequest {
                name: "SES".to_string(),
                provider_type: EmailProviderType::Ses,
                region: "us-east-1".to_string(),
                credentials: ses_creds(),
            })
            .await
            .unwrap();

        let new_creds = ProviderCredentials::Ses(SesCredentials {
            access_key_id: "AKIAROTATEDKEY123456".to_string(),
            secret_access_key: "newsecretrotatedvaluevaluevaluevaluevalue".to_string(),
            endpoint_url: Some(ses_test_endpoint()),
        });

        let outcome = service
            .update(
                created.id,
                UpdateProviderRequest {
                    credentials: Some(new_creds),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(outcome.changed_fields, vec!["credentials".to_string()]);
        assert_ne!(
            outcome.provider.credentials, created.credentials,
            "rotated credentials should re-encrypt to a different ciphertext"
        );

        // The masked response should expose the new prefix.
        let masked = service.get_masked_credentials(&outcome.provider).unwrap();
        assert_eq!(masked["access_key_id"], "AKIA...3456");
    }

    #[tokio::test]
    async fn test_update_preserves_credentials_when_omitted() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };
        let created = service
            .create(CreateProviderRequest {
                name: "SES".to_string(),
                provider_type: EmailProviderType::Ses,
                region: "us-east-1".to_string(),
                credentials: ses_creds(),
            })
            .await
            .unwrap();

        let outcome = service
            .update(
                created.id,
                UpdateProviderRequest {
                    region: Some("eu-west-1".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(outcome.changed_fields.contains(&"region".to_string()));
        assert!(
            !outcome.changed_fields.contains(&"credentials".to_string()),
            "credentials must not be listed when caller didn't supply them"
        );
        assert_eq!(
            outcome.provider.credentials, created.credentials,
            "encrypted blob must be byte-identical when caller omits credentials"
        );
    }

    /// Reproduces the reported bug: a domain verified against a provider's old
    /// credentials keeps showing `verified` after the credentials are rotated
    /// to point at a different account/project, so `EmailService::send` skips
    /// its local gate and lets a genuinely unchecked domain reach the
    /// provider — which is exactly how a live Scaleway send ends up rejected
    /// with "Email must be sent from a checked domain" while Temps still
    /// displays the domain as verified. Rotating credentials must reset any
    /// domain bound to that provider back to `pending`.
    #[tokio::test]
    async fn test_update_credentials_resets_verified_domains_to_pending() {
        let Some((db, service)) = setup_test_env().await else {
            return;
        };

        // SMTP, not Scaleway/SES: verify_provider_credentials makes a real
        // network call for those provider types (see test_list_providers's
        // comment above), so SMTP is used here to exercise the credential
        // rotation path without depending on network access.
        let created = service
            .create(CreateProviderRequest {
                name: "SMTP".to_string(),
                provider_type: EmailProviderType::Smtp,
                region: "us-east-1".to_string(),
                credentials: ProviderCredentials::Smtp(crate::providers::SmtpCredentials {
                    host: "smtp.old-account.example.com".to_string(),
                    port: 587,
                    username: None,
                    password: None,
                    encryption: crate::providers::SmtpEncryption::Starttls,
                    accept_invalid_certs: false,
                }),
            })
            .await
            .unwrap();

        let verified_domain = create_test_domain(&db.db, created.id, "verified.example.com").await;
        let mut active: email_domains::ActiveModel = verified_domain.clone().into();
        active.status = Set("verified".to_string());
        active.last_verified_at = Set(Some(chrono::Utc::now()));
        active.update(db.db.as_ref()).await.unwrap();

        // A domain that was never verified must not be reported as "reset" —
        // only genuinely stale verified domains are the bug being fixed here.
        let pending_domain = create_test_domain(&db.db, created.id, "pending.example.com").await;
        assert_eq!(pending_domain.status, "pending");

        // A domain of another provider that falls back to this one, and one
        // that falls back to a provider whose credentials stay.
        let other = email_providers::ActiveModel {
            name: Set("Other".to_string()),
            provider_type: Set("smtp".to_string()),
            region: Set("us-east-1".to_string()),
            credentials: Set("unused".to_string()),
            is_active: Set(true),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        let elsewhere = create_test_domain(&db.db, other.id, "elsewhere.example.com").await;
        for (domain_id, provider_id) in [(elsewhere.id, created.id), (verified_domain.id, other.id)]
        {
            email_domain_fallbacks::ActiveModel {
                domain_id: Set(domain_id),
                provider_id: Set(provider_id),
                position: Set(0),
                status: Set("verified".to_string()),
                dns_records: Set(serde_json::json!([])),
                last_verified_at: Set(Some(chrono::Utc::now())),
                trust_confirmed_at: Set(Some(chrono::Utc::now())),
                ..Default::default()
            }
            .insert(db.db.as_ref())
            .await
            .unwrap();
        }

        let outcome = service
            .update(
                created.id,
                UpdateProviderRequest {
                    credentials: Some(ProviderCredentials::Smtp(
                        crate::providers::SmtpCredentials {
                            host: "smtp.new-account.example.com".to_string(),
                            port: 587,
                            username: None,
                            password: None,
                            encryption: crate::providers::SmtpEncryption::Starttls,
                            accept_invalid_certs: false,
                        },
                    )),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome.changed_fields, vec!["credentials".to_string()]);

        let refreshed = email_domains::Entity::find_by_id(verified_domain.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            refreshed.status, "pending",
            "a previously-verified domain must be forced back to pending after credential rotation"
        );
        assert!(refreshed.verification_error.is_some());
        assert!(refreshed.last_verified_at.is_none());

        let fallback = |domain_id, provider_id| {
            let db = db.db.clone();
            async move {
                email_domain_fallbacks::Entity::find_by_id((domain_id, provider_id))
                    .one(db.as_ref())
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let reset = fallback(elsewhere.id, created.id).await;
        assert_eq!(reset.status, "pending");
        assert!(reset.verification_error.is_some());
        assert_eq!(
            (reset.last_verified_at, reset.trust_confirmed_at),
            (None, None)
        );
        let kept = fallback(verified_domain.id, other.id).await;
        assert_eq!(kept.status, "verified");
        assert!(kept.trust_confirmed_at.is_some());

        // Another region is another place to verify the domain at.
        service
            .update(
                other.id,
                UpdateProviderRequest {
                    region: Some("eu-west-1".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let reset = fallback(verified_domain.id, other.id).await;
        assert_eq!(reset.status, "pending");
        assert!(reset.trust_confirmed_at.is_none());

        let refreshed_pending = email_domains::Entity::find_by_id(pending_domain.id)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refreshed_pending.status, "pending");
    }

    // ========== Unit Tests for TestEmailResult ==========

    #[test]
    fn test_email_result_success() {
        let result = TestEmailResult {
            success: true,
            recipient_email: "test@example.com".to_string(),
            provider_message_id: Some("msg-123".to_string()),
            error: None,
        };

        assert!(result.success);
        assert_eq!(result.recipient_email, "test@example.com");
        assert_eq!(result.provider_message_id, Some("msg-123".to_string()));
        assert!(result.error.is_none());
    }

    #[test]
    fn test_email_result_failure() {
        let result = TestEmailResult {
            success: false,
            recipient_email: "test@example.com".to_string(),
            provider_message_id: None,
            error: Some("Connection refused".to_string()),
        };

        assert!(!result.success);
        assert_eq!(result.recipient_email, "test@example.com");
        assert!(result.provider_message_id.is_none());
        assert_eq!(result.error, Some("Connection refused".to_string()));
    }

    // ========== Integration Tests for send_test_email ==========

    #[tokio::test]
    async fn test_send_test_email_provider_not_found() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        // Attempt to send test email for non-existent provider
        let result = service
            .send_test_email(
                999999,
                "test@example.com",
                "sender@example.com",
                Some("Test Sender"),
            )
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            EmailError::ProviderNotFound(999999)
        ));
    }

    #[tokio::test]
    async fn test_send_test_email_with_invalid_credentials() {
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        // Create a provider with fake credentials
        let request = CreateProviderRequest {
            name: "Test Provider".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
                endpoint_url: Some(ses_test_endpoint()),
            }),
        };
        let provider = service.create(request).await.unwrap();

        // Attempt to send test email - this will create a provider instance
        // but the send will fail because the credentials are fake
        // The function should return a result with success=false, not an error
        let result = service
            .send_test_email(
                provider.id,
                "test@example.com",
                "sender@example.com",
                Some("Test Sender"),
            )
            .await;

        // The function should succeed (return Ok) but the result should indicate failure
        // This is because we gracefully handle send errors as failed test results
        assert!(result.is_ok());
        let test_result = result.unwrap();
        assert!(!test_result.success); // Email send failed due to invalid credentials
        assert_eq!(test_result.recipient_email, "test@example.com");
        assert!(test_result.error.is_some()); // Should have an error message
    }

    // ========== LocalStack Integration Tests ==========
    //
    // These tests use LocalStack to test actual AWS SES integration without
    // requiring a real AWS account. They require Docker to be running.
    //
    // To run these tests:
    //   cargo test --lib -p temps-email test_localstack -- --nocapture
    //
    // The tests will be skipped if Docker is not available.

    /// Helper to check if Docker is available
    fn is_docker_available() -> bool {
        std::process::Command::new("docker")
            .arg("info")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Helper struct to hold LocalStack container and connection details
    struct LocalStackTestEnv {
        _container: testcontainers::ContainerAsync<testcontainers::GenericImage>,
        endpoint_url: String,
        #[allow(dead_code)] // kept with the container it describes
        port: u16,
    }

    impl LocalStackTestEnv {
        async fn new() -> anyhow::Result<Self> {
            use temps_test_containers::TestContainerExt;
            use testcontainers::{runners::AsyncRunner, GenericImage, ImageExt};

            // Start LocalStack container with SES service
            let container = GenericImage::new("localstack/localstack", "latest")
                .with_env_var("SERVICES", "ses")
                .with_env_var("DEBUG", "1")
                .with_env_var("LOCALSTACK_HOST", "localhost.localstack.cloud")
                .with_test_labels()
                .start()
                .await?;

            // Get the mapped port for LocalStack (default internal port is 4566)
            let port = container.get_host_port_ipv4(4566).await?;
            let endpoint_url = format!("http://localhost:{}", port);

            // Poll LocalStack's health endpoint until the SES service reports
            // ready, rather than a fixed sleep: a blind delay let a container
            // that starts but never actually serves SES (e.g. `latest` now
            // gates the `ses` service behind a Pro license and the container
            // exits within ~2-3s of boot) look "ready" anyway, producing a
            // connection-refused panic deep in the test instead of the
            // graceful "Failed to start LocalStack" skip this error type
            // exists for. 10s comfortably covers a genuine slow start while
            // failing fast on the always-broken case above.
            let health_url = format!("{}/_localstack/health", endpoint_url);
            let client = temps_core::http_client::client();
            let ready_deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(10);
            loop {
                if let Ok(response) = client.get(&health_url).send().await {
                    if let Ok(body) = response.json::<serde_json::Value>().await {
                        let ses_status = body
                            .get("services")
                            .and_then(|s| s.get("ses"))
                            .and_then(|v| v.as_str());
                        if matches!(ses_status, Some("running") | Some("available")) {
                            break;
                        }
                    }
                }
                if tokio::time::Instant::now() >= ready_deadline {
                    anyhow::bail!(
                        "LocalStack SES service did not become ready within 10s (health check: {})",
                        health_url
                    );
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
            }

            Ok(Self {
                _container: container,
                endpoint_url,
                port,
            })
        }
    }

    /// Test sending email via LocalStack SES
    ///
    /// This test verifies that the SES provider can send emails through LocalStack.
    /// LocalStack simulates SES and accepts all emails without validation.
    #[tokio::test]
    async fn test_localstack_ses_send_email() {
        // Skip if Docker is not available
        if !is_docker_available() {
            eprintln!("Skipping test_localstack_ses_send_email: Docker not available");
            return;
        }

        // Start LocalStack
        let localstack = match LocalStackTestEnv::new().await {
            Ok(env) => env,
            Err(e) => {
                eprintln!("Skipping test: Failed to start LocalStack: {}", e);
                return;
            }
        };

        // Setup test database and provider service
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        // Create a provider pointing to LocalStack
        let request = CreateProviderRequest {
            name: "LocalStack SES Provider".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                // LocalStack accepts any credentials
                access_key_id: "test".to_string(),
                secret_access_key: "test".to_string(),
                endpoint_url: Some(localstack.endpoint_url.clone()),
            }),
        };
        let provider = service.create(request).await.unwrap();

        // Verify the provider was created
        assert!(provider.id > 0);
        assert_eq!(provider.name, "LocalStack SES Provider");
        assert_eq!(provider.provider_type, "ses");

        // LocalStack requires email identity to be verified first
        // Let's verify an identity before sending
        let provider_model = service.get(provider.id).await.unwrap();
        let provider_instance = service
            .create_provider_instance(&provider_model)
            .await
            .unwrap();

        // Create/verify a test identity (LocalStack auto-verifies)
        let domain = "test.example.com";
        match provider_instance.create_identity(domain).await {
            Ok(_identity) => {
                debug!("Created identity for {}", domain);
            }
            Err(e) => {
                // LocalStack might not support all SES operations
                debug!("Could not create identity (may be expected): {}", e);
            }
        }

        // Send a test email
        let result = service
            .send_test_email(
                provider.id,
                "recipient@test.example.com",
                "sender@test.example.com",
                Some("Test Sender"),
            )
            .await;

        // Verify the result
        assert!(result.is_ok(), "send_test_email should not return error");
        let test_result = result.unwrap();

        // LocalStack should accept the email
        // Note: The result depends on LocalStack's SES implementation
        // Some versions may return success, others may return specific errors
        println!(
            "LocalStack test email result: success={}, error={:?}",
            test_result.success, test_result.error
        );

        assert_eq!(test_result.recipient_email, "recipient@test.example.com");
    }

    /// Test creating SES provider with LocalStack endpoint
    ///
    /// This test verifies that the SES provider can be created with a custom
    /// endpoint URL pointing to LocalStack.
    #[tokio::test]
    async fn test_localstack_ses_provider_creation() {
        // Skip if Docker is not available
        if !is_docker_available() {
            eprintln!("Skipping test_localstack_ses_provider_creation: Docker not available");
            return;
        }

        // Start LocalStack
        let localstack = match LocalStackTestEnv::new().await {
            Ok(env) => env,
            Err(e) => {
                eprintln!("Skipping test: Failed to start LocalStack: {}", e);
                return;
            }
        };

        // Setup test database and provider service
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        // Create a provider with LocalStack endpoint
        let request = CreateProviderRequest {
            name: "LocalStack Test Provider".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "test-key".to_string(),
                secret_access_key: "test-secret".to_string(),
                endpoint_url: Some(localstack.endpoint_url.clone()),
            }),
        };

        // Create the provider
        let result = service.create(request).await;
        assert!(result.is_ok());
        let provider = result.unwrap();

        // Verify provider was stored correctly
        assert!(provider.id > 0);
        assert_eq!(provider.name, "LocalStack Test Provider");
        assert_eq!(provider.provider_type, "ses");
        assert_eq!(provider.region, "us-east-1");
        assert!(provider.is_active);

        // Verify we can retrieve it
        let retrieved = service.get(provider.id).await;
        assert!(retrieved.is_ok());
        let retrieved_provider = retrieved.unwrap();
        assert_eq!(retrieved_provider.id, provider.id);

        // Verify we can create a provider instance (which creates the AWS client)
        let instance_result = service.create_provider_instance(&retrieved_provider).await;
        assert!(
            instance_result.is_ok(),
            "Should be able to create provider instance: {:?}",
            instance_result.err()
        );

        // Verify the provider instance has the correct type
        let instance = instance_result.unwrap();
        assert_eq!(instance.provider_type(), EmailProviderType::Ses);
    }

    /// Test SES identity operations with LocalStack
    ///
    /// This test verifies that the SES provider can create and verify domain
    /// identities through LocalStack.
    #[tokio::test]
    async fn test_localstack_ses_identity_operations() {
        // Skip if Docker is not available
        if !is_docker_available() {
            eprintln!("Skipping test_localstack_ses_identity_operations: Docker not available");
            return;
        }

        // Start LocalStack
        let localstack = match LocalStackTestEnv::new().await {
            Ok(env) => env,
            Err(e) => {
                eprintln!("Skipping test: Failed to start LocalStack: {}", e);
                return;
            }
        };

        // Setup test database and provider service
        let Some((_db, service)) = setup_test_env().await else {
            return;
        };

        // Create a provider with LocalStack endpoint
        let request = CreateProviderRequest {
            name: "LocalStack Identity Test".to_string(),
            provider_type: EmailProviderType::Ses,
            region: "us-east-1".to_string(),
            credentials: ProviderCredentials::Ses(SesCredentials {
                access_key_id: "test-key".to_string(),
                secret_access_key: "test-secret".to_string(),
                endpoint_url: Some(localstack.endpoint_url.clone()),
            }),
        };
        let provider = service.create(request).await.unwrap();

        // Get provider instance
        let provider_model = service.get(provider.id).await.unwrap();
        let provider_instance = service
            .create_provider_instance(&provider_model)
            .await
            .unwrap();

        // Test domain identity creation
        let test_domain = "localstack-test.example.com";
        let identity_result = provider_instance.create_identity(test_domain).await;

        // LocalStack should accept the identity creation
        // The result depends on LocalStack's SES implementation
        match identity_result {
            Ok(identity) => {
                println!("Created identity for {}: {:?}", test_domain, identity);
                assert_eq!(identity.provider_identity_id, test_domain);

                // Verify the identity (LocalStack auto-verifies)
                let verify_result = provider_instance.verify_identity(test_domain, None).await;
                match verify_result {
                    Ok(status) => {
                        println!("Verification status for {}: {:?}", test_domain, status);
                        // LocalStack may return different statuses
                    }
                    Err(e) => {
                        println!("Verification check failed (may be expected): {}", e);
                    }
                }

                // Clean up - delete the identity
                let delete_result = provider_instance.delete_identity(test_domain, None).await;
                match delete_result {
                    Ok(_) => println!("Deleted identity for {}", test_domain),
                    Err(e) => println!("Delete failed (may be expected): {}", e),
                }
            }
            Err(e) => {
                // Some LocalStack versions may not fully support SESv2
                println!("Identity creation failed (may be expected): {}", e);
            }
        }
    }

    // ── collect_provider_domains ─────────────────────────────────────────────

    #[tokio::test]
    async fn collect_provider_domains_returns_domains_when_supported() {
        let mock = crate::providers::MockEmailProvider::new().with_list_identities_response(vec![
            ProviderDomainIdentity {
                domain: "example.com".to_string(),
                provider_identity_id: "example.com".to_string(),
                status: crate::providers::VerificationStatus::Verified,
            },
        ]);

        let result = collect_provider_domains(&mock).await;

        assert!(result.supported);
        assert!(result.error.is_none());
        assert_eq!(result.domains.len(), 1);
        assert_eq!(result.domains[0].domain, "example.com");
    }

    /// The picker's fallback path: a provider type with no listing API
    /// (SMTP, mimicked here) must report `supported: false` with no error —
    /// this is a permanent "not available for this provider type", not a
    /// transient failure worth retrying or alarming the operator about.
    #[tokio::test]
    async fn collect_provider_domains_reports_unsupported_without_error() {
        let mock = crate::providers::MockEmailProvider::new().with_list_identities_unsupported();

        let result = collect_provider_domains(&mock).await;

        assert!(!result.supported);
        assert!(result.error.is_none());
        assert!(result.domains.is_empty());
    }

    /// A supported provider whose live fetch still fails (network, revoked
    /// credentials) must fall back the same way as "unsupported" — empty
    /// domains, never an `Err` bubbling to the caller — but with `error` set
    /// so the UI can show *why*, distinct from "this provider type can
    /// never do this".
    #[tokio::test]
    async fn collect_provider_domains_falls_back_with_reason_on_failure() {
        let result = collect_provider_domains(&FailingListProvider).await;

        assert!(result.supported);
        assert!(result.error.is_some());
        assert!(result.domains.is_empty());
    }

    /// Minimal `EmailProvider` whose `list_identities` always fails with a
    /// generic provider error (not `UnsupportedOperation`), to exercise the
    /// "supported but this attempt failed" branch of `collect_provider_domains`.
    struct FailingListProvider;

    #[async_trait::async_trait]
    impl EmailProvider for FailingListProvider {
        async fn create_identity(
            &self,
            _domain: &str,
        ) -> Result<crate::providers::DomainIdentity, EmailError> {
            unimplemented!()
        }
        async fn verify_identity(
            &self,
            _domain: &str,
            _provider_identity_id: Option<&str>,
        ) -> Result<crate::providers::VerificationStatus, EmailError> {
            unimplemented!()
        }
        async fn get_identity_details(
            &self,
            _domain: &str,
            _provider_identity_id: Option<&str>,
        ) -> Result<crate::providers::DomainIdentityDetails, EmailError> {
            unimplemented!()
        }
        async fn delete_identity(
            &self,
            _domain: &str,
            _provider_identity_id: Option<&str>,
        ) -> Result<(), EmailError> {
            unimplemented!()
        }
        async fn send(
            &self,
            _email: &crate::providers::SendEmailRequest,
        ) -> Result<crate::providers::SendEmailResponse, EmailError> {
            unimplemented!()
        }
        fn provider_type(&self) -> EmailProviderType {
            EmailProviderType::Smtp
        }
        async fn list_identities(&self) -> Result<Vec<ProviderDomainIdentity>, EmailError> {
            Err(EmailError::ProviderError(
                "simulated network failure".to_string(),
            ))
        }
    }
}
