// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Persistence and scheduling adapter for the provider-independent verification crate.
mod automatic;
pub mod handlers;
mod secret_history;
mod transport;
mod variable_history;
use chrono::{DateTime, Duration, Utc};
use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend,
    DatabaseConnection, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Set,
    Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_core::{
    notifications::{
        NotificationData, NotificationPriority, NotificationScope, NotificationService,
        NotificationSource, NotificationType,
    },
    EncryptionService,
};
use temps_credential_checks::{
    Candidate, CatalogDetector, CheckKind, CheckStatus, CredentialDetector, CredentialVerifier,
    ExpirationRule, ExpiringArtifact, HttpCheckMethod, HttpCheckSpec, HttpCheckTransport,
    HttpCredentialVerifier, LocalCheckSpec, LocalVerifier, NumericRule, VerificationResult,
    MAX_LOCAL_INPUT_BYTES,
};
use temps_entities::{env_vars, http_checks, projects, secrets};
use utoipa::ToSchema;
pub use variable_history::{VariableHistoryDetails, VariableHistoryEntry, VariableHistoryList};

#[derive(Debug, thiserror::Error)]
pub enum HttpChecksError {
    #[error("HTTP check {id} was not found in project {project_id}")]
    NotFound { project_id: i32, id: i32 },
    #[error("Project {project_id} not found")]
    ProjectNotFound { project_id: i32 },
    #[error("Invalid HTTP check: {reason}")]
    Invalid { reason: String },
    /// One field of a check is invalid; the message names it and its value.
    #[error("Invalid HTTP check {field}: {reason}")]
    InvalidField { field: &'static str, reason: String },
    #[error("HTTP check {id} is already running or was checked within the last 30 seconds")]
    Busy { id: i32 },
    #[error("Database operation '{operation}' failed for HTTP checks in project {project_id}")]
    Database {
        project_id: i32,
        operation: &'static str,
        #[source]
        source: DbErr,
    },
    #[error("Credential storage operation failed in project {project_id}")]
    Encryption { project_id: i32 },
    #[error("Secret {secret_id} in project {project_id} could not be decrypted")]
    SecretDecryption { project_id: i32, secret_id: i32 },
    #[error("HTTP check {id} contains unreadable stored configuration or results")]
    Stored { id: i32 },
    #[error("History entry {entry_id} for variable {env_var_id} in project {project_id} contains invalid stored details")]
    HistoryStored {
        project_id: i32,
        env_var_id: i32,
        entry_id: i64,
    },
    #[error("Secret {secret_id} was not found in project {project_id}")]
    SecretNotFound { project_id: i32, secret_id: i32 },
    #[error("History entry {entry_id} for secret {secret_id} in project {project_id} contains invalid stored details")]
    SecretHistoryStored {
        project_id: i32,
        secret_id: i32,
        entry_id: i64,
    },
}
fn db_error(project_id: i32, operation: &'static str, source: DbErr) -> HttpChecksError {
    HttpChecksError::Database {
        project_id,
        operation,
        source,
    }
}

/// Credentials and recipe headers are write-only and encrypted at rest.
/// A check reads at most one of `env_var_id`, `secret_id` and `credential`.
///
/// On update (`PUT`) the recipe, kind and credential source are replaced as
/// sent, while an omitted `enabled` or `interval_seconds` keeps its current
/// value. A change to the recipe, kind or credential runs the check again; a
/// change to anything else keeps its last result.
#[derive(Deserialize, ToSchema)]
pub struct SaveHttpCheck {
    /// 1-120 characters (counted as characters, not bytes), trimmed.
    #[schema(min_length = 1, max_length = 120)]
    pub name: String,
    pub env_var_id: Option<i32>,
    /// Project secret to check. HTTP checks may only send a secret to the
    /// provider its value is recognized as; local checks never send it.
    pub secret_id: Option<i32>,
    /// Inline credential, write-only. On update: omit to keep the stored one
    /// (for the same kind of check), `null` to remove it, or a value to
    /// replace it. `has_credential` in the view says whether one is stored.
    #[serde(default, deserialize_with = "temps_core::nullable::deserialize")]
    #[schema(value_type = Option<String>, nullable)]
    pub credential: Option<Option<String>>,
    /// `http` (default) calls an endpoint; `local` reads expiring items
    /// (certificates, SSH certificates, OpenPGP keys, kubeconfigs, JWTs) on this host.
    #[serde(default)]
    pub kind: CheckKind,
    /// HTTP recipe; required for `http` checks and rejected for `local` checks.
    pub spec: Option<HttpCheckSpec>,
    /// Expiry thresholds for `local` checks; defaults to 30, 7 and 1 days.
    pub local: Option<LocalCheckSpec>,
    /// Seconds between checks, 300-604800. Defaults to 86400 on create; an
    /// update that omits it keeps the current interval.
    #[schema(minimum = 300, maximum = 604800)]
    pub interval_seconds: Option<i32>,
    /// Defaults to `true` on create; an update that omits it keeps the
    /// current state.
    pub enabled: Option<bool>,
}
/// Interval of a check created without one.
const DEFAULT_INTERVAL_SECONDS: i32 = 86400;
const MIN_INTERVAL_SECONDS: i32 = 300;
const MAX_INTERVAL_SECONDS: i32 = 604800;
const MAX_NAME_CHARS: usize = 120;

/// An HTTP recipe as returned. Header values may hold secrets and are
/// write-only, so only their names are listed; resend them on update.
#[derive(Debug, Serialize, ToSchema)]
pub struct HttpCheckSpecView {
    /// The URL called. The value of a query parameter whose name suggests a
    /// credential (`api_key`, `token`, `sig`, ...) is shown as `***`, like a
    /// header value: resend the real URL on update.
    pub url: String,
    pub method: HttpCheckMethod,
    /// Names of the headers the recipe sends (values are write-only).
    pub header_names: Vec<String>,
    pub credential_header: Option<String>,
    pub credential_prefix: String,
    pub accepted_statuses: Vec<u16>,
    pub expiration: Option<ExpirationRule>,
    pub numeric_rules: Vec<NumericRule>,
}
impl From<HttpCheckSpec> for HttpCheckSpecView {
    fn from(spec: HttpCheckSpec) -> Self {
        Self {
            url: redact_query_credentials(&spec.url),
            method: spec.method,
            header_names: spec.headers.into_keys().collect(),
            credential_header: spec.credential_header,
            credential_prefix: spec.credential_prefix,
            accepted_statuses: spec.accepted_statuses,
            expiration: spec.expiration,
            numeric_rules: spec.numeric_rules,
        }
    }
}
/// Fragments of a query parameter name that mark its value as a credential.
const CREDENTIAL_QUERY_NAME_PARTS: [&str; 9] = [
    "key",
    "token",
    "secret",
    "pass",
    "pwd",
    "auth",
    "sig",
    "credential",
    "session",
];
/// `url` with the value of every credential-like query parameter replaced by
/// `***`. A URL that does not parse loses its whole query instead, since
/// which part of it is secret cannot be told.
fn redact_query_credentials(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return url.split('?').next().unwrap_or_default().to_string();
    };
    if parsed.query().is_none() {
        return url.to_string();
    }
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(name, value)| {
            let lower = name.to_ascii_lowercase();
            let secret = !value.is_empty()
                && CREDENTIAL_QUERY_NAME_PARTS
                    .iter()
                    .any(|part| lower.contains(part));
            let value = if secret {
                "***".into()
            } else {
                value.into_owned()
            };
            (name.into_owned(), value)
        })
        .collect();
    parsed.query_pairs_mut().clear().extend_pairs(pairs);
    parsed.to_string()
}
#[derive(Debug, Serialize, ToSchema)]
pub struct HttpCheckView {
    pub id: i32,
    pub project_id: i32,
    pub env_var_id: Option<i32>,
    pub secret_id: Option<i32>,
    pub kind: CheckKind,
    pub name: String,
    pub automatic_provider: Option<String>,
    pub enabled: bool,
    pub interval_seconds: i32,
    #[schema(value_type=String,format=DateTime)]
    pub next_check_at: DateTime<Utc>,
    #[schema(value_type=Option<String>,format=DateTime)]
    pub last_checked_at: Option<DateTime<Utc>>,
    pub result: Option<VerificationResult>,
    /// The HTTP recipe of an `http` check (header values omitted).
    pub spec: Option<HttpCheckSpecView>,
    /// The expiry thresholds of a `local` check.
    pub local: Option<LocalCheckSpec>,
    /// Whether an inline credential is stored (it is never returned).
    pub has_credential: bool,
}
impl HttpCheckView {
    /// The view of a row without its recipe; [`HttpChecksService::view`]
    /// adds the decrypted recipe.
    fn from_row(m: http_checks::Model) -> Result<Self, HttpChecksError> {
        let result = m
            .last_result
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| HttpChecksError::Stored { id: m.id })?;
        let kind = CheckKind::from_stored(&m.kind).ok_or(HttpChecksError::Stored { id: m.id })?;
        Ok(Self {
            id: m.id,
            project_id: m.project_id,
            env_var_id: m.env_var_id,
            secret_id: m.secret_id,
            kind,
            name: m.name,
            automatic_provider: m.automatic_provider,
            enabled: m.enabled,
            interval_seconds: m.interval_seconds,
            next_check_at: m.next_check_at,
            last_checked_at: m.last_checked_at,
            result,
            spec: None,
            local: None,
            has_credential: m.encrypted_credential.is_some(),
        })
    }
}
#[derive(Serialize, ToSchema)]
pub struct HttpCheckList {
    pub items: Vec<HttpCheckView>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}
#[derive(Serialize, ToSchema)]
pub struct DetectionView {
    pub env_var_id: i32,
    pub candidates: Vec<Candidate>,
    /// Expiring items a local check would read. Labels and dates only, never
    /// values or token claims.
    pub local_artifacts: Vec<ExpiringArtifact>,
    pub detection_rule_count: usize,
}
#[derive(Serialize, ToSchema)]
pub struct SecretDetectionView {
    pub secret_id: i32,
    pub candidates: Vec<Candidate>,
    /// Expiring items a local check would read. Labels and dates only, never
    /// values or token claims.
    pub local_artifacts: Vec<ExpiringArtifact>,
    pub detection_rule_count: usize,
}

/// A decrypted stored recipe; which variant is determined by `http_checks.kind`.
enum StoredSpec {
    Http(HttpCheckSpec),
    Local(LocalCheckSpec),
}

#[derive(Serialize, ToSchema)]
pub struct HttpChecksCapabilities {
    pub detection_rule_count: usize,
    pub alerts_configured: bool,
    pub alerts_setup_path: String,
}
#[derive(Deserialize, ToSchema)]
pub struct SetHttpCheckEnabled {
    pub enabled: bool,
}

/// `last_notified_fingerprint` of a check whose recovery reached no
/// destination. A finding code is snake_case, so no result's fingerprint
/// equals it: the next healthy run retries the recovery, and the next failure
/// alerts even when it is the failure that was last delivered.
const RECOVERY_PENDING_FINGERPRINT: &str = "pending:recovery";

pub struct HttpChecksService {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    notifications: Arc<dyn NotificationService>,
    detector: CatalogDetector,
    transport: Arc<dyn HttpCheckTransport>,
    permits: Arc<tokio::sync::Semaphore>,
}
impl HttpChecksService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        notifications: Arc<dyn NotificationService>,
    ) -> Result<Self, temps_credential_checks::DetectionError> {
        Ok(Self {
            db,
            encryption,
            notifications,
            detector: CatalogDetector::bundled()?,
            transport: Arc::new(transport::SafeHttpTransport),
            permits: Arc::new(tokio::sync::Semaphore::new(4)),
        })
    }
    /// A row as the API returns it, with its recipe (header values omitted).
    /// A check as returned. A recipe that cannot be decrypted or read (a
    /// rotated key, a damaged row) leaves `spec`/`local` out of that one view
    /// instead of failing every listing that includes the check.
    fn view(&self, row: http_checks::Model) -> Result<HttpCheckView, HttpChecksError> {
        let recipe = self.stored_spec(&row);
        let (check_id, project_id) = (row.id, row.project_id);
        let mut view = HttpCheckView::from_row(row)?;
        match recipe {
            Ok(StoredSpec::Http(spec)) => view.spec = Some(spec.into()),
            Ok(StoredSpec::Local(local)) => view.local = Some(local),
            Err(error) => tracing::warn!(
                check_id,
                project_id,
                %error,
                "HTTP check recipe could not be read; returning the check without it"
            ),
        }
        Ok(view)
    }
    /// What a check of `project_id` can do; `alerts_configured` says whether
    /// its alerts, which carry that project, the HTTP check source and the
    /// severities [`Self::alert_severities`] gives, reach any destination
    /// through the routes' filters and severity ranges.
    pub async fn capabilities(&self, project_id: i32) -> HttpChecksCapabilities {
        HttpChecksCapabilities {
            detection_rule_count: self.detector.rule_count(),
            alerts_configured: self.alerts_reach_a_destination(project_id).await,
            alerts_setup_path: "/settings/notifications".into(),
        }
    }

    /// Whether an alert of some severity a check sends reaches a destination.
    /// A route whose severity range covers none of them (critical only) does
    /// not count. When the service cannot count destinations, falls back to
    /// whether any route accepts the project and source.
    async fn alerts_reach_a_destination(&self, project_id: i32) -> bool {
        let scope = Self::alert_scope(project_id);
        let mut uncounted = false;
        for severity in Self::alert_severities() {
            match self.notifications.destination_count(severity, &scope).await {
                Ok(Some(count)) if count > 0 => return true,
                Ok(Some(_)) => {}
                Ok(None) => uncounted = true,
                Err(error) => tracing::warn!(
                    project_id,
                    severity,
                    %error,
                    "Could not count the destinations of HTTP check alerts"
                ),
            }
        }
        uncounted
            && self
                .notifications
                .is_configured_for(&scope)
                .await
                .unwrap_or(false)
    }

    /// The priority of the alert a check in `status` sends.
    fn alert_priority(status: &CheckStatus) -> NotificationPriority {
        if *status == CheckStatus::Error {
            NotificationPriority::High
        } else {
            NotificationPriority::Normal
        }
    }

    /// The severity the alert of a check in `status` is routed at: its
    /// priority as notifications read it when no severity is set (high is
    /// error, normal is warning).
    fn alert_severity(status: &CheckStatus) -> &'static str {
        match Self::alert_priority(status) {
            NotificationPriority::Low => "info",
            NotificationPriority::Normal => "warning",
            NotificationPriority::High => "error",
            NotificationPriority::Critical => "critical",
        }
    }

    /// The severities a check's alerts are routed at
    /// ([`Self::alert_severity`]), each once.
    fn alert_severities() -> Vec<&'static str> {
        let mut severities: Vec<&'static str> = [
            CheckStatus::Healthy,
            CheckStatus::Error,
            CheckStatus::Warning,
            CheckStatus::Unknown,
        ]
        .iter()
        .map(Self::alert_severity)
        .collect();
        severities.sort_unstable();
        severities.dedup();
        severities
    }

    /// Whether the alert of a check of `project_id` in `status` would reach
    /// a destination now: a route for its severity, project and kind, or
    /// Temps Cloud.
    ///
    /// Asked before the alert is sent, because a send records the alert's
    /// throttle window before it looks for destinations. An alert that
    /// reaches nobody would spend that window, and stay throttled after a
    /// route for it is added. Only a known "none" holds the alert back: an
    /// answer that cannot be established counts as a destination, so a
    /// failed read never makes the alert go quiet.
    async fn alert_has_destination(&self, project_id: i32, status: &CheckStatus) -> bool {
        let scope = Self::alert_scope(project_id);
        let severity = Self::alert_severity(status);
        match self.notifications.destination_count(severity, &scope).await {
            Ok(Some(count)) => count > 0,
            // The service cannot count: whether any route takes the project
            // and kind is the closest it can say.
            Ok(None) => self
                .notifications
                .is_configured_for(&scope)
                .await
                .unwrap_or(true),
            Err(error) => {
                tracing::warn!(
                    project_id,
                    severity,
                    %error,
                    "Could not count the destinations of an HTTP check alert; sending it anyway"
                );
                true
            }
        }
    }

    /// What a check's alert carries, which notification routes match on.
    fn alert_scope(project_id: i32) -> NotificationScope {
        NotificationScope {
            project_id: Some(project_id),
            environment_id: None,
            source: Some(NotificationSource::HttpCheck),
        }
    }
    pub async fn set_enabled(
        &self,
        project_id: i32,
        id: i32,
        enabled: bool,
    ) -> Result<HttpCheckView, HttpChecksError> {
        self.row(project_id, id).await?;
        http_checks::Entity::update_many()
            .col_expr(http_checks::Column::Enabled, Expr::value(enabled))
            .col_expr(http_checks::Column::NextCheckAt, Expr::value(Utc::now()))
            .col_expr(http_checks::Column::LeaseToken, Expr::value(None::<String>))
            .col_expr(
                http_checks::Column::LeaseUntil,
                Expr::value(None::<DateTime<Utc>>),
            )
            .filter(http_checks::Column::Id.eq(id))
            .filter(http_checks::Column::ProjectId.eq(project_id))
            .exec(self.db.as_ref())
            .await
            .map_err(|e| db_error(project_id, "set enabled", e))?;
        let row = self.row(project_id, id).await?;
        self.view(row)
    }
    pub async fn list(
        &self,
        project_id: i32,
        page: u64,
        page_size: u64,
    ) -> Result<HttpCheckList, HttpChecksError> {
        let page = temps_core::pagination::clamp_page(Some(page));
        let page_size = page_size.clamp(1, 100);
        self.require_project(project_id).await?;
        let query = http_checks::Entity::find()
            .filter(http_checks::Column::ProjectId.eq(project_id))
            .order_by_desc(http_checks::Column::CreatedAt)
            .order_by_desc(http_checks::Column::Id)
            .paginate(self.db.as_ref(), page_size);
        let total = query
            .num_items()
            .await
            .map_err(|e| db_error(project_id, "count", e))?;
        let items = query
            .fetch_page(temps_core::config::page_index(page))
            .await
            .map_err(|e| db_error(project_id, "list", e))?
            .into_iter()
            .map(|row| self.view(row))
            .collect::<Result<_, _>>()?;
        Ok(HttpCheckList {
            items,
            total,
            page,
            page_size,
        })
    }
    /// A missing (or deleted) project is a 404 naming it, for a listing as
    /// for a create: not an empty page or a 400.
    async fn require_project(&self, project_id: i32) -> Result<(), HttpChecksError> {
        if projects::live_project_exists(self.db.as_ref(), project_id)
            .await
            .map_err(|e| db_error(project_id, "find project", e))?
        {
            Ok(())
        } else {
            Err(HttpChecksError::ProjectNotFound { project_id })
        }
    }
    /// One check of a project, as listed.
    pub async fn get(&self, project_id: i32, id: i32) -> Result<HttpCheckView, HttpChecksError> {
        let row = self.row(project_id, id).await?;
        self.view(row)
    }
    async fn row(&self, project_id: i32, id: i32) -> Result<http_checks::Model, HttpChecksError> {
        http_checks::Entity::find_by_id(id)
            .filter(http_checks::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await
            .map_err(|e| db_error(project_id, "find", e))?
            .ok_or(HttpChecksError::NotFound { project_id, id })
    }
    async fn env_credential(
        &self,
        project_id: i32,
        id: i32,
    ) -> Result<(String, String, bool), HttpChecksError> {
        let env = env_vars::Entity::find_by_id(id)
            .filter(env_vars::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await
            .map_err(|e| db_error(project_id, "read credential", e))?
            .ok_or(HttpChecksError::Invalid {
                reason: "The environment variable does not belong to this project.".into(),
            })?;
        let value = if env.is_encrypted {
            self.encryption
                .decrypt_string(&env.value)
                .map_err(|_| HttpChecksError::Encryption { project_id })?
        } else {
            env.value
        };
        Ok((env.key, value, env.is_secret))
    }
    // Write-only variables may only go to their value-verified public issuer.
    // Validate again at execution so rotation or legacy saved checks cannot bypass this.
    fn validate_credential_destination(
        &self,
        key: &str,
        value: &str,
        restricted: bool,
        spec: &HttpCheckSpec,
    ) -> Result<(), HttpChecksError> {
        if !restricted {
            return Ok(());
        }
        let preset =
            temps_credential_checks::automatic_preset(&self.detector.detect(key, value), value);
        if preset.is_some_and(|p| {
            p.spec.url == spec.url
                && p.spec.method == spec.method
                && p.spec.credential_header == spec.credential_header
                && p.spec.credential_prefix == spec.credential_prefix
                && p.spec.headers == spec.headers
        }) {
            return Ok(());
        }
        Err(HttpChecksError::Invalid { reason: "Write-only secrets can only be verified using their value-recognized provider's reviewed endpoint and authentication headers. Supply an explicit credential for custom endpoints.".into() })
    }
    async fn find_secret(
        &self,
        project_id: i32,
        id: i32,
    ) -> Result<Option<secrets::Model>, HttpChecksError> {
        secrets::Entity::find_by_id(id)
            .filter(secrets::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await
            .map_err(|e| db_error(project_id, "read secret credential", e))
    }
    fn decrypt_secret(
        &self,
        project_id: i32,
        secret: secrets::Model,
    ) -> Result<(String, String), HttpChecksError> {
        // Secrets are always encrypted at rest.
        let value = self.encryption.decrypt_string(&secret.value).map_err(|_| {
            HttpChecksError::SecretDecryption {
                project_id,
                secret_id: secret.id,
            }
        })?;
        Ok((secret.key, value))
    }
    /// For a secret named in a request body: a foreign or missing one is invalid input.
    async fn secret_credential(
        &self,
        project_id: i32,
        id: i32,
    ) -> Result<(String, String), HttpChecksError> {
        let secret = self
            .find_secret(project_id, id)
            .await?
            .ok_or(HttpChecksError::Invalid {
                reason: format!("Secret {id} does not belong to project {project_id}."),
            })?;
        self.decrypt_secret(project_id, secret)
    }
    fn stored_spec(&self, row: &http_checks::Model) -> Result<StoredSpec, HttpChecksError> {
        let serialized = self
            .encryption
            .decrypt_string(&row.encrypted_spec)
            .map_err(|_| HttpChecksError::Encryption {
                project_id: row.project_id,
            })?;
        let stored = HttpChecksError::Stored { id: row.id };
        match CheckKind::from_stored(&row.kind) {
            Some(CheckKind::Http) => serde_json::from_str(&serialized)
                .map(StoredSpec::Http)
                .map_err(|_| stored),
            Some(CheckKind::Local) => serde_json::from_str(&serialized)
                .map(StoredSpec::Local)
                .map_err(|_| stored),
            None => Err(stored),
        }
    }
    pub async fn detect(
        &self,
        project_id: i32,
        env_var_id: i32,
    ) -> Result<DetectionView, HttpChecksError> {
        let (key, value, _) = self.env_credential(project_id, env_var_id).await?;
        Ok(DetectionView {
            env_var_id,
            candidates: self.detector.detect(&key, &value),
            local_artifacts: temps_credential_checks::inspect(&value).artifacts,
            detection_rule_count: self.detector.rule_count(),
        })
    }
    pub async fn detect_secret(
        &self,
        project_id: i32,
        secret_id: i32,
    ) -> Result<SecretDetectionView, HttpChecksError> {
        let secret = self.find_secret(project_id, secret_id).await?.ok_or(
            HttpChecksError::SecretNotFound {
                project_id,
                secret_id,
            },
        )?;
        let (key, value) = self.decrypt_secret(project_id, secret)?;
        Ok(SecretDetectionView {
            secret_id,
            candidates: self.detector.detect(&key, &value),
            local_artifacts: temps_credential_checks::inspect(&value).artifacts,
            detection_rule_count: self.detector.rule_count(),
        })
    }
    /// Validates the recipe for its kind, and for HTTP checks the destination of a
    /// stored credential. Returns the recipe to encrypt at rest.
    async fn validated_spec(
        &self,
        project_id: i32,
        input: &SaveHttpCheck,
    ) -> Result<String, HttpChecksError> {
        let invalid = |reason: &str| HttpChecksError::Invalid {
            reason: reason.into(),
        };
        let encoded = match input.kind {
            CheckKind::Http => {
                if input.local.is_some() {
                    return Err(invalid("Expiry thresholds only apply to local checks."));
                }
                let spec = input
                    .spec
                    .as_ref()
                    .ok_or_else(|| invalid("HTTP checks require an HTTP recipe in `spec`."))?;
                HttpCredentialVerifier::new(spec.clone()).map_err(|e| {
                    HttpChecksError::Invalid {
                        reason: e.to_string(),
                    }
                })?;
                let url = temps_core::url_validation::validate_external_url(&spec.url)
                    .map_err(|_| invalid("Endpoint must be a public HTTPS URL."))?;
                if !url.username().is_empty()
                    || url.password().is_some()
                    || url.fragment().is_some()
                {
                    return Err(invalid("Put credentials in headers, not the URL."));
                }
                if let Some(env_id) = input.env_var_id {
                    let (key, value, is_secret) = self.env_credential(project_id, env_id).await?;
                    self.validate_credential_destination(&key, &value, is_secret, spec)?;
                }
                if let Some(secret_id) = input.secret_id {
                    let (key, value) = self.secret_credential(project_id, secret_id).await?;
                    self.validate_credential_destination(&key, &value, true, spec)?;
                }
                serde_json::to_string(spec)
            }
            CheckKind::Local => {
                if input.spec.is_some() {
                    return Err(invalid("HTTP recipes only apply to HTTP checks."));
                }
                let spec = input.local.clone().unwrap_or_default();
                LocalVerifier::new(spec.clone()).map_err(|e| HttpChecksError::Invalid {
                    reason: e.to_string(),
                })?;
                // The value never leaves the host, so only ownership is checked.
                if let Some(env_id) = input.env_var_id {
                    self.env_credential(project_id, env_id).await?;
                }
                if let Some(secret_id) = input.secret_id {
                    if self.find_secret(project_id, secret_id).await?.is_none() {
                        return Err(invalid(&format!(
                            "Secret {secret_id} does not belong to project {project_id}."
                        )));
                    }
                }
                serde_json::to_string(&spec)
            }
        };
        encoded.map_err(|_| invalid("Check recipe could not be encoded."))
    }
    pub async fn save(
        &self,
        project_id: i32,
        id: Option<i32>,
        input: SaveHttpCheck,
    ) -> Result<HttpCheckView, HttpChecksError> {
        let name_chars = input.name.trim().chars().count();
        if name_chars == 0 || name_chars > MAX_NAME_CHARS {
            return Err(HttpChecksError::InvalidField {
                field: "name",
                reason: format!("must contain 1-{MAX_NAME_CHARS} characters, got {name_chars}"),
            });
        }
        if let Some(interval) = input.interval_seconds {
            if !(MIN_INTERVAL_SECONDS..=MAX_INTERVAL_SECONDS).contains(&interval) {
                return Err(HttpChecksError::InvalidField {
                    field: "interval_seconds",
                    reason: format!(
                        "must be between {MIN_INTERVAL_SECONDS} and {MAX_INTERVAL_SECONDS} \
                         seconds, got {interval}"
                    ),
                });
            }
        }
        let sources = [
            input.env_var_id.is_some(),
            input.secret_id.is_some(),
            matches!(input.credential, Some(Some(_))),
        ];
        if sources.iter().filter(|set| **set).count() > 1 {
            return Err(HttpChecksError::Invalid {
                reason: "Choose one credential source: an environment variable, a secret, or an inline credential.".into(),
            });
        }
        if let Some(Some(secret)) = &input.credential {
            let acceptable = match input.kind {
                CheckKind::Http => secret.len() <= 16_384 && !secret.contains(['\r', '\n']),
                // Certificates, keys and kubeconfigs are multi-line.
                CheckKind::Local => secret.len() <= MAX_LOCAL_INPUT_BYTES,
            };
            if !acceptable {
                return Err(HttpChecksError::Invalid {
                    reason: "Credential is too long or contains newlines.".into(),
                });
            }
        }
        // A missing project is its 404 (#2097) before the recipe's variable or
        // secret is looked up in it, which would otherwise report a 400.
        self.require_project(project_id).await?;
        let spec = self.validated_spec(project_id, &input).await?;
        let existing = match id {
            Some(id) => Some(self.row(project_id, id).await?),
            None => None,
        };
        let stored_source = input.env_var_id.is_some() || input.secret_id.is_some();
        let credential_changed = input.credential.is_some();
        let credential = match input.credential {
            Some(Some(value)) => Some(
                self.encryption
                    .encrypt_string_in("http_checks.encrypted_credential", &value)
                    .map_err(|_| HttpChecksError::Encryption { project_id })?,
            ),
            // An explicit null removes a stored inline credential.
            Some(None) => None,
            None if stored_source => None,
            // A retained credential was supplied for one kind of check; switching
            // kind (e.g. a pasted certificate bundle into an HTTP recipe) must not
            // carry it to a destination it was never entered for.
            None => existing
                .as_ref()
                .filter(|m| m.kind == input.kind.as_str())
                .and_then(|m| m.encrypted_credential.clone()),
        };
        let needs_credential = match input.kind {
            CheckKind::Http => input
                .spec
                .as_ref()
                .is_some_and(|spec| spec.credential_header.is_some()),
            CheckKind::Local => true,
        };
        if needs_credential && !stored_source && credential.is_none() {
            return Err(HttpChecksError::Invalid {
                reason: "This check requires a credential source.".into(),
            });
        }
        let encrypted_spec = self
            .encryption
            .encrypt_string_in("http_checks.encrypted_spec", &spec)
            .map_err(|_| HttpChecksError::Encryption { project_id })?;
        let now = Utc::now();
        // Whether what the check calls, or with what, changed. Only then is
        // the last result stale; a rename or a new interval keeps it (#2113).
        let rerun = match &existing {
            None => true,
            Some(m) => {
                m.kind != input.kind.as_str()
                    || m.env_var_id != input.env_var_id
                    || m.secret_id != input.secret_id
                    || credential_changed
                    || credential.is_some() != m.encrypted_credential.is_some()
                    || self
                        .encryption
                        .decrypt_string(&m.encrypted_spec)
                        .map_or(true, |stored| stored != spec)
            }
        };
        let enabled = input
            .enabled
            .or(existing.as_ref().map(|m| m.enabled))
            .unwrap_or(true);
        let interval_seconds = input
            .interval_seconds
            .or(existing.as_ref().map(|m| m.interval_seconds))
            .unwrap_or(DEFAULT_INTERVAL_SECONDS);
        // `Some(reschedule)` for a metadata-only save: the schedule moves only
        // when re-enabled or given a new interval, otherwise it stays as stored.
        let kept = existing.as_ref().filter(|_| !rerun).map(|m| {
            if enabled && !m.enabled {
                // Re-enabled: check now, as `PATCH {"enabled": true}` does.
                Some(now)
            } else if interval_seconds != m.interval_seconds {
                Some(
                    m.last_checked_at
                        .map(|at| at + Duration::seconds(i64::from(interval_seconds)))
                        .unwrap_or(now),
                )
            } else {
                None
            }
        });
        let mut model: http_checks::ActiveModel = existing.map(Into::into).unwrap_or_default();
        model.project_id = Set(project_id);
        model.automatic_provider = Set(None);
        model.env_var_id = Set(input.env_var_id);
        model.secret_id = Set(input.secret_id);
        model.kind = Set(input.kind.as_str().into());
        model.name = Set(input.name.trim().into());
        model.encrypted_spec = Set(encrypted_spec);
        model.encrypted_credential = Set(credential);
        model.enabled = Set(enabled);
        model.interval_seconds = Set(interval_seconds);
        if let Some(reschedule) = kept {
            // Metadata only: the last result, and any run in progress, stand.
            // The lease columns are left out of the update entirely, so a
            // claim made since the row was read is not overwritten.
            if let Some(next_check_at) = reschedule {
                model.next_check_at = Set(next_check_at);
            }
        } else {
            model.next_check_at = Set(now);
            model.lease_until = Set(None);
            model.lease_token = Set(None);
            model.last_result = Set(None);
            model.last_checked_at = Set(None);
            model.consecutive_unknowns = Set(0);
        }
        if id.is_none() {
            model.last_notified_fingerprint = Set(String::new());
        }
        model.updated_at = Set(now);
        let saved = if id.is_some() {
            model.update(self.db.as_ref()).await
        } else {
            model.created_at = Set(now);
            model.insert(self.db.as_ref()).await
        }
        .map_err(|e| db_error(project_id, "save", e))?;
        self.view(saved)
    }
    pub async fn delete(&self, project_id: i32, id: i32) -> Result<(), HttpChecksError> {
        let deleted = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "WITH variable_lock AS MATERIALIZED ( \
                     SELECT id FROM env_vars WHERE id = (SELECT env_var_id FROM http_checks WHERE project_id = $1 AND id = $2) FOR NO KEY UPDATE \
                 ), secret_lock AS MATERIALIZED ( \
                     SELECT id FROM secrets WHERE id = (SELECT secret_id FROM http_checks WHERE project_id = $1 AND id = $2) FOR NO KEY UPDATE \
                 ), target AS ( \
                     SELECT checks.id, checks.env_var_id, checks.secret_id, checks.automatic_provider FROM http_checks AS checks \
                     WHERE checks.project_id = $1 AND checks.id = $2 \
                       AND (checks.env_var_id IS NULL OR EXISTS(SELECT 1 FROM variable_lock)) \
                       AND (checks.secret_id IS NULL OR EXISTS(SELECT 1 FROM secret_lock)) \
                     FOR UPDATE OF checks \
                ), suppression AS ( \
                     INSERT INTO env_check_suppressions(env_var_id, automatic_provider) \
                     SELECT env_var_id, automatic_provider FROM target \
                     WHERE env_var_id IS NOT NULL AND automatic_provider IS NOT NULL \
                     ON CONFLICT (env_var_id, automatic_provider) DO NOTHING \
                 ), secret_suppression AS ( \
                     INSERT INTO secret_check_suppressions(secret_id, automatic_provider) \
                     SELECT secret_id, automatic_provider FROM target \
                     WHERE secret_id IS NOT NULL AND automatic_provider IS NOT NULL \
                     ON CONFLICT (secret_id, automatic_provider) DO NOTHING \
                 ) \
                 DELETE FROM http_checks WHERE id IN (SELECT id FROM target) RETURNING id",
                [project_id.into(), id.into()],
            ))
            .await
            .map_err(|e| db_error(project_id, "delete", e))?;
        if deleted.is_none() {
            return Err(HttpChecksError::NotFound { project_id, id });
        }
        Ok(())
    }
    pub async fn run_now(
        &self,
        project_id: i32,
        id: i32,
    ) -> Result<HttpCheckView, HttpChecksError> {
        let _permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| HttpChecksError::Busy { id })?;
        self.row(project_id, id).await?;
        let token = uuid::Uuid::new_v4().to_string();
        let statement=Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "UPDATE http_checks SET lease_until=NOW()+INTERVAL '60 seconds',lease_token=$3 WHERE id=$1 AND project_id=$2 AND (lease_until IS NULL OR lease_until<NOW()) AND (last_checked_at IS NULL OR last_checked_at<NOW()-INTERVAL '30 seconds') RETURNING *", [id.into(),project_id.into(),token.into()]);
        let row = http_checks::Entity::find()
            .from_raw_sql(statement)
            .one(self.db.as_ref())
            .await
            .map_err(|e| db_error(project_id, "claim", e))?
            .ok_or(HttpChecksError::Busy { id })?;
        self.execute(row).await?;
        let row = self.row(project_id, id).await?;
        self.view(row)
    }
    async fn execute(&self, row: http_checks::Model) -> Result<(), HttpChecksError> {
        let now = Utc::now();
        let outcome = self.verify_row(&row, now).await;
        // Storage failures also become an honest unknown result; no error strings from
        // encryption, URLs or providers are persisted or sent in notifications.
        let result=outcome.unwrap_or_else(|error| {
            tracing::warn!(project_id=row.project_id,check_id=row.id,error=%error,"HTTP check could not be verified");
            VerificationResult::single(CheckStatus::Unknown,"check_unavailable","The check could not run. Review its configuration and credential source.",now)
        });
        let unknowns = if result.status == CheckStatus::Unknown {
            row.consecutive_unknowns.saturating_add(1)
        } else {
            0
        };
        let result_json =
            serde_json::to_value(&result).map_err(|_| HttpChecksError::Stored { id: row.id })?;
        let updated = http_checks::Entity::update_many()
            .col_expr(http_checks::Column::LastResult, Expr::value(result_json))
            .col_expr(http_checks::Column::LastCheckedAt, Expr::value(now))
            .col_expr(
                http_checks::Column::ConsecutiveUnknowns,
                Expr::value(unknowns),
            )
            .filter(http_checks::Column::Id.eq(row.id))
            .filter(http_checks::Column::LeaseToken.eq(row.lease_token.clone()))
            .exec(self.db.as_ref())
            .await
            .map_err(|e| db_error(row.project_id, "record result", e))?;
        if updated.rows_affected == 0 {
            return Ok(());
        } // Configuration changed or row was deleted during the request.
        let fingerprint = result.fingerprint();
        let should_notify = fingerprint != row.last_notified_fingerprint
            && (result.status != CheckStatus::Unknown || unknowns >= 2);
        let mut notified = row.last_notified_fingerprint.clone();
        let mut retry = false;
        if should_notify
            && self
                .alert_has_destination(row.project_id, &result.status)
                .await
        {
            let severity = match result.status {
                CheckStatus::Healthy => "recovered",
                CheckStatus::Error => "failed",
                CheckStatus::Warning => "warning",
                CheckStatus::Unknown => "inconclusive",
            };
            let message = result
                .findings
                .iter()
                .filter(|f| {
                    f.status != CheckStatus::Healthy || result.status == CheckStatus::Healthy
                })
                .map(|f| f.message.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            // Human-facing channels render the project by slug; the numeric
            // IDs stay in the metadata for webhook correlation only. The lookup
            // is bounded so a stalled read can't hold the check past its lease,
            // and a failed one falls back to a project reference rather than
            // leaving the alert with no project at all.
            let project_slug = match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                projects::Entity::find_by_id(row.project_id).one(self.db.as_ref()),
            )
            .await
            {
                Ok(Ok(Some(project))) => project.slug,
                Ok(Ok(None)) => {
                    tracing::warn!(
                        project_id = row.project_id,
                        check_id = row.id,
                        "Project not found while resolving slug for HTTP check notification"
                    );
                    format!("project #{}", row.project_id)
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        project_id = row.project_id,
                        check_id = row.id,
                        error = %e,
                        "Failed to look up project slug for HTTP check notification"
                    );
                    format!("project #{}", row.project_id)
                }
                Err(_) => {
                    tracing::warn!(
                        project_id = row.project_id,
                        check_id = row.id,
                        "Project slug lookup for HTTP check notification timed out after 5s"
                    );
                    format!("project #{}", row.project_id)
                }
            };
            let kind_label = match CheckKind::from_stored(&row.kind) {
                Some(CheckKind::Local) => "Expiry",
                Some(CheckKind::Http) | None => "HTTP",
            };
            let notification = NotificationData {
                title: format!("{} check '{}' {severity}", kind_label, row.name),
                message,
                notification_type: if result.status == CheckStatus::Healthy {
                    NotificationType::Info
                } else {
                    NotificationType::Alert
                },
                priority: Self::alert_priority(&result.status),
                metadata: [
                    ("project_id".into(), row.project_id.to_string()),
                    ("project_slug".into(), project_slug),
                    ("http_check_id".into(), row.id.to_string()),
                ]
                .into(),
                project_id: Some(row.project_id),
                source: Some(NotificationSource::HttpCheck),
                ..Default::default()
            };
            match tokio::time::timeout(
                std::time::Duration::from_secs(20),
                self.notifications.send_notification_confirmed(notification),
            )
            .await
            {
                Ok(Ok(true)) => notified = fingerprint.clone(),
                // No route matched or the send was throttled: keep the old fingerprint so the next regular run tries again.
                Ok(Ok(false)) => tracing::debug!(
                    project_id = row.project_id,
                    check_id = row.id,
                    "HTTP check notification reached no destination; it stays pending"
                ),
                Ok(Err(_)) | Err(_) => {
                    retry = true;
                    tracing::warn!(
                        project_id = row.project_id,
                        check_id = row.id,
                        "HTTP check notification failed; retry scheduled"
                    );
                }
            }
        }
        // A recovery no destination took still ends the failure it recovers
        // from: keeping that failure's fingerprint would suppress the next
        // identical failure. Recorded as a pending recovery instead, which the
        // next healthy run sends again and any failure replaces.
        if result.status == CheckStatus::Healthy && notified != fingerprint {
            notified = RECOVERY_PENDING_FINGERPRINT.to_string();
        }
        let regular = !(retry || (result.status == CheckStatus::Unknown && unknowns < 2));
        self.finish_run(&row, notified, regular, now).await
    }
    /// Releases the lease of the run that `row` was claimed for and schedules
    /// the next one: a regular run one interval from `now`, a retry (or an
    /// early unknown) in five minutes. The interval is read from the row as
    /// it is when the result is recorded, not as it was when the run was
    /// claimed: one saved while this run held the lease applies at once.
    async fn finish_run(
        &self,
        row: &http_checks::Model,
        notified: String,
        regular: bool,
        now: DateTime<Utc>,
    ) -> Result<(), HttpChecksError> {
        let next = if regular {
            Expr::cust_with_values(
                r#"$1 + make_interval(secs => "interval_seconds")"#,
                [sea_orm::Value::from(now)],
            )
        } else {
            Expr::value(now + Duration::seconds(300))
        };
        http_checks::Entity::update_many()
            .col_expr(
                http_checks::Column::LastNotifiedFingerprint,
                Expr::value(notified),
            )
            .col_expr(http_checks::Column::NextCheckAt, next)
            .col_expr(
                http_checks::Column::LeaseUntil,
                Expr::value(None::<DateTime<Utc>>),
            )
            .col_expr(http_checks::Column::LeaseToken, Expr::value(None::<String>))
            .filter(http_checks::Column::Id.eq(row.id))
            .filter(http_checks::Column::LeaseToken.eq(row.lease_token.clone()))
            .exec(self.db.as_ref())
            .await
            .map_err(|e| db_error(row.project_id, "finish check", e))?;
        Ok(())
    }
    async fn verify_row(
        &self,
        row: &http_checks::Model,
        now: DateTime<Utc>,
    ) -> Result<VerificationResult, HttpChecksError> {
        let spec = self.stored_spec(row)?;
        let http_spec = match &spec {
            StoredSpec::Http(spec) => Some(spec),
            StoredSpec::Local(_) => None,
        };
        let credential = if let Some(id) = row.env_var_id {
            let (key, value, is_secret) = self.env_credential(row.project_id, id).await?;
            if let Some(spec) = http_spec {
                self.validate_credential_destination(
                    &key,
                    &value,
                    is_secret || row.automatic_provider.is_some(),
                    spec,
                )?;
            }
            Some(value)
        } else if let Some(id) = row.secret_id {
            let (key, value) = self.secret_credential(row.project_id, id).await?;
            // Secrets are write-only: they may only reach their recognized issuer.
            if let Some(spec) = http_spec {
                self.validate_credential_destination(&key, &value, true, spec)?;
            }
            Some(value)
        } else {
            row.encrypted_credential
                .as_ref()
                .map(|s| self.encryption.decrypt_string(s))
                .transpose()
                .map_err(|_| HttpChecksError::Encryption {
                    project_id: row.project_id,
                })?
        };
        if row.env_var_id.is_some() || row.secret_id.is_some() {
            let current = self.row(row.project_id, row.id).await?;
            if current.lease_token != row.lease_token || row.lease_token.is_none() {
                return Err(HttpChecksError::Busy { id: row.id });
            }
        }
        match spec {
            // Local inspection: no transport, so the value never leaves the host.
            StoredSpec::Local(spec) => Ok(LocalVerifier::new(spec)
                .map_err(|_| HttpChecksError::Stored { id: row.id })?
                .verify(credential.as_deref(), now)),
            StoredSpec::Http(spec) => {
                let verifier = HttpCredentialVerifier::new(spec)
                    .map_err(|_| HttpChecksError::Stored { id: row.id })?;
                Ok(match verifier.verify(credential.as_deref(),self.transport.as_ref(),now).await {
                    Ok(result)=>result,
                    Err(_)=>VerificationResult::single(CheckStatus::Unknown,"verification_inconclusive","The HTTP check could not complete. Check the endpoint, permissions, or connection.",now),
                })
            }
        }
    }
    pub fn start(self: Arc<Self>) {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if let Err(error) = self.reconcile_variables().await {
                    tracing::warn!(error=%error,"Automatic credential detection failed");
                }
                if let Err(error) = self.reconcile_secrets().await {
                    tracing::warn!(error=%error,"Automatic secret credential detection failed");
                }
                let Ok(permit) = self.permits.clone().try_acquire_owned() else {
                    continue;
                };
                // One indexed claim per tick, independent of catalog or total row count.
                // Atomic lease is safe across multiple Temps control-plane processes.
                let statement=Statement::from_sql_and_values(DatabaseBackend::Postgres,
                    "UPDATE http_checks SET lease_until=NOW()+INTERVAL '60 seconds',lease_token=$1 WHERE id=(SELECT id FROM http_checks WHERE enabled AND next_check_at<=NOW() AND (lease_until IS NULL OR lease_until<NOW()) ORDER BY next_check_at,id LIMIT 1 FOR UPDATE SKIP LOCKED) RETURNING *", [uuid::Uuid::new_v4().to_string().into()]);
                match http_checks::Entity::find()
                    .from_raw_sql(statement)
                    .one(self.db.as_ref())
                    .await
                {
                    Ok(Some(row)) => {
                        let service = self.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(e) = service.execute(row).await {
                                tracing::error!(error=%e,"Scheduled HTTP check failed");
                            }
                        });
                    }
                    Ok(None) => {}
                    Err(e) => tracing::error!(error=%e,"Could not claim a due HTTP check"),
                }
            }
        });
    }
}

#[cfg(test)]
mod alert_delivery_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use sea_orm::{MockDatabase, MockExecResult};
    use temps_core::notifications::{EmailMessage, NotificationError};
    struct Notifications;
    #[async_trait]
    impl NotificationService for Notifications {
        async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_notification(&self, _: NotificationData) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
    }
    /// Routes only project 1's HTTP check alerts, while some route exists.
    struct RoutedToProjectOne;
    #[async_trait]
    impl NotificationService for RoutedToProjectOne {
        async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_notification(&self, _: NotificationData) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
        async fn is_configured_for(
            &self,
            scope: &NotificationScope,
        ) -> Result<bool, NotificationError> {
            Ok(scope.project_id == Some(1) && scope.source == Some(NotificationSource::HttpCheck))
        }
    }
    /// Counts one destination for the severities in `reached`, none otherwise.
    struct RoutedAt(&'static [&'static str]);
    #[async_trait]
    impl NotificationService for RoutedAt {
        async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_notification(&self, _: NotificationData) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
        async fn is_configured_for(
            &self,
            _: &NotificationScope,
        ) -> Result<bool, NotificationError> {
            Ok(true)
        }
        async fn destination_count(
            &self,
            severity: &str,
            scope: &NotificationScope,
        ) -> Result<Option<usize>, NotificationError> {
            assert_eq!(scope.source, Some(NotificationSource::HttpCheck));
            Ok(Some(usize::from(self.0.contains(&severity))))
        }
    }
    fn routed_service(notifications: impl NotificationService + 'static) -> HttpChecksService {
        HttpChecksService::new(
            Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
            Arc::new(EncryptionService::new_from_password(
                "test-only-not-a-live-credential",
            )),
            Arc::new(notifications),
        )
        .unwrap()
    }
    /// HTTP checks alert at error (a failure) and warning (a warning,
    /// recovery or inconclusive result), so a route that takes only critical
    /// notifications delivers none of them.
    #[tokio::test]
    async fn capabilities_count_only_routes_covering_the_severities_checks_send() {
        assert_eq!(
            HttpChecksService::alert_severities(),
            vec!["error", "warning"]
        );
        assert!(
            !routed_service(RoutedAt(&["critical", "emergency"]))
                .capabilities(1)
                .await
                .alerts_configured,
            "a critical-only route never receives an HTTP check alert"
        );
        assert!(
            routed_service(RoutedAt(&["warning"]))
                .capabilities(1)
                .await
                .alerts_configured
        );
        assert!(
            routed_service(RoutedAt(&["error"]))
                .capabilities(1)
                .await
                .alerts_configured
        );
    }
    #[tokio::test]
    async fn capabilities_report_alerts_for_the_project_being_configured() {
        let service = HttpChecksService::new(
            Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
            Arc::new(EncryptionService::new_from_password(
                "test-only-not-a-live-credential",
            )),
            Arc::new(RoutedToProjectOne),
        )
        .unwrap();
        assert!(service.capabilities(1).await.alerts_configured);
        assert!(
            !service.capabilities(2).await.alerts_configured,
            "a route for another project does not deliver this project's check alerts"
        );
    }
    fn service(db: MockDatabase) -> HttpChecksService {
        HttpChecksService::new(
            Arc::new(db.into_connection()),
            Arc::new(EncryptionService::new_from_password(
                "test-only-not-a-live-credential",
            )),
            Arc::new(Notifications),
        )
        .unwrap()
    }
    #[tokio::test]
    async fn write_only_secrets_reject_custom_destinations_on_save_and_execution() {
        let env = env_vars::Model {
            id: 7,
            project_id: 10,
            environment_id: None,
            key: "GITHUB_TOKEN".into(),
            value: "ghp_abcdefghijklmnopqrstuvwxyz0123456789".into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            include_in_preview: false,
            is_encrypted: false,
            is_secret: true,
            secret_suggestion_dismissed_at: None,
        };
        let s = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![crate::outage::tests::make_project_model(
                    10,
                    "checkout-api",
                )]])
                .append_query_results([vec![env.clone()], vec![env.clone()]]),
        );
        let mut spec = temps_credential_checks::provider_presets().remove(0).spec;
        assert!(s
            .validate_credential_destination(&env.key, &env.value, true, &spec)
            .is_ok());
        assert!(s
            .validate_credential_destination(&env.key, "unrelated-secret", true, &spec)
            .is_err());
        spec.url = "https://example.com/collect".into();
        assert!(s
            .validate_credential_destination(&env.key, &env.value, false, &spec)
            .is_ok());
        assert!(matches!(
            s.save(
                10,
                None,
                SaveHttpCheck {
                    env_var_id: Some(7),
                    ..http_request(spec.clone())
                }
            )
            .await,
            Err(HttpChecksError::Invalid { .. })
        ));
        let mut record = row();
        record.env_var_id = Some(7);
        record.encrypted_spec = s
            .encryption
            .encrypt_string(&serde_json::to_string(&spec).unwrap())
            .unwrap();
        assert!(matches!(
            s.verify_row(&record, Utc::now()).await,
            Err(HttpChecksError::Invalid { .. })
        ));
    }

    fn http_request(spec: HttpCheckSpec) -> SaveHttpCheck {
        SaveHttpCheck {
            name: "Check".into(),
            env_var_id: None,
            secret_id: None,
            credential: None,
            kind: CheckKind::Http,
            spec: Some(spec),
            local: None,
            interval_seconds: Some(86400),
            enabled: Some(true),
        }
    }
    fn local_request() -> SaveHttpCheck {
        SaveHttpCheck {
            kind: CheckKind::Local,
            spec: None,
            ..http_request(temps_credential_checks::provider_presets().remove(0).spec)
        }
    }
    fn certificate_pem(days_left: i64) -> String {
        use chrono::Datelike;
        let expiry = (Utc::now() + Duration::days(days_left)).date_naive();
        let mut params =
            rcgen::CertificateParams::new(vec!["svc.example.test".to_owned()]).unwrap();
        params.not_after =
            rcgen::date_time_ymd(expiry.year(), expiry.month() as u8, expiry.day() as u8);
        params
            .self_signed(&rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap())
            .unwrap()
            .pem()
    }
    fn secret(s: &HttpChecksService, key: &str, value: &str) -> secrets::Model {
        secrets::Model {
            id: 5,
            project_id: 10,
            environment_id: None,
            key: key.into(),
            value: s.encryption.encrypt_string(value).unwrap(),
            include_in_preview: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }
    #[test]
    fn an_unreadable_recipe_leaves_the_check_listed_without_it() {
        let s = service(MockDatabase::new(DatabaseBackend::Postgres));
        let mut damaged = row();
        damaged.encrypted_spec = "not-ciphertext".into();
        let view = s.view(damaged).expect("the check is still returned");
        assert!(view.spec.is_none());
        assert!(view.local.is_none());
    }
    #[tokio::test]
    async fn save_requires_one_credential_source_and_a_recipe_matching_its_kind() {
        // Each save first finds its project, then rejects the request.
        let s = service(
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results(
                (0..7).map(|_| vec![crate::outage::tests::make_project_model(10, "checkout-api")]),
            ),
        );
        let spec = temps_credential_checks::provider_presets().remove(0).spec;
        for request in [
            SaveHttpCheck {
                env_var_id: Some(1),
                secret_id: Some(2),
                ..http_request(spec.clone())
            },
            SaveHttpCheck {
                secret_id: Some(2),
                credential: Some(Some("inline".into())),
                ..http_request(spec.clone())
            },
            SaveHttpCheck {
                spec: None,
                ..http_request(spec.clone())
            },
            SaveHttpCheck {
                local: Some(LocalCheckSpec::default()),
                ..http_request(spec.clone())
            },
            SaveHttpCheck {
                spec: Some(spec.clone()),
                ..local_request()
            },
            SaveHttpCheck {
                local: Some(LocalCheckSpec {
                    warning_days: vec![0],
                }),
                ..local_request()
            },
            SaveHttpCheck {
                credential: Some(Some("x".repeat(MAX_LOCAL_INPUT_BYTES + 1))),
                ..local_request()
            },
        ] {
            assert!(matches!(
                s.save(10, None, request).await,
                Err(HttpChecksError::Invalid { .. })
            ));
        }
    }
    #[tokio::test]
    async fn secrets_only_reach_their_value_recognized_issuer() {
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let probe = service(MockDatabase::new(DatabaseBackend::Postgres));
        let stored = secret(&probe, "DEPLOY_TOKEN", token);
        let s = HttpChecksService {
            db: Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![crate::outage::tests::make_project_model(
                        10,
                        "checkout-api",
                    )]])
                    .append_query_results([vec![stored.clone()], vec![stored]])
                    .into_connection(),
            ),
            ..probe
        };
        let mut spec = temps_credential_checks::provider_presets().remove(0).spec;
        spec.url = "https://example.com/collect".into();
        assert!(matches!(
            s.save(
                10,
                None,
                SaveHttpCheck {
                    secret_id: Some(5),
                    ..http_request(spec.clone())
                }
            )
            .await,
            Err(HttpChecksError::Invalid { .. })
        ));
        let mut record = row();
        record.secret_id = Some(5);
        record.encrypted_credential = None;
        record.encrypted_spec = s
            .encryption
            .encrypt_string(&serde_json::to_string(&spec).unwrap())
            .unwrap();
        assert!(matches!(
            s.verify_row(&record, Utc::now()).await,
            Err(HttpChecksError::Invalid { .. })
        ));
    }
    #[tokio::test]
    async fn changing_kind_never_carries_a_retained_inline_credential() {
        let mut existing = row();
        existing.kind = "local".into();
        let s = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![crate::outage::tests::make_project_model(
                    10,
                    "checkout-api",
                )]])
                .append_query_results([vec![existing]]),
        );
        let spec = temps_credential_checks::provider_presets().remove(0).spec;
        assert!(spec.credential_header.is_some());
        let result = s.save(10, Some(1), http_request(spec)).await;
        assert!(
            matches!(&result, Err(HttpChecksError::Invalid { reason }) if reason.contains("credential source")),
            "{result:?}"
        );
    }
    struct NoNetwork;
    #[async_trait]
    impl HttpCheckTransport for NoNetwork {
        async fn execute(
            &self,
            _: temps_credential_checks::HttpCheckRequest,
        ) -> Result<
            temps_credential_checks::HttpCheckResponse,
            temps_credential_checks::VerificationError,
        > {
            panic!("local checks must never perform network I/O");
        }
    }
    #[tokio::test]
    async fn local_checks_run_without_network_and_name_their_kind_in_alerts() {
        let mut service = service(
            MockDatabase::new(DatabaseBackend::Postgres).append_exec_results([
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
            ]),
        );
        let notifications = Arc::new(RecordingNotifications(Default::default()));
        service.notifications = notifications.clone();
        service.transport = Arc::new(NoNetwork);
        let mut record = row();
        record.kind = "local".into();
        record.encrypted_spec = service
            .encryption
            .encrypt_string(&serde_json::to_string(&LocalCheckSpec::default()).unwrap())
            .unwrap();
        record.encrypted_credential = Some(
            service
                .encryption
                .encrypt_string(&certificate_pem(5))
                .unwrap(),
        );
        record.lease_token = Some("test-lease".into());
        service.execute(record).await.unwrap();
        let sent = notifications.0.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].title, "Expiry check 'Example endpoint' warning");
        assert!(sent[0].message.contains("expires within 7 days"));
        // The mock has no project row queued, so the slug lookup fails: the
        // alert must still go out and still say which project it is about.
        assert_eq!(
            sent[0].metadata.get("project_slug").map(String::as_str),
            Some("project #10")
        );
    }
    #[tokio::test]
    async fn alerts_name_the_project_by_slug_and_keep_ids_for_correlation() {
        let mut service = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![crate::outage::tests::make_project_model(
                    10,
                    "checkout-api",
                )]])
                .append_exec_results([
                    MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                ]),
        );
        let notifications = Arc::new(RecordingNotifications(Default::default()));
        service.notifications = notifications.clone();
        service.transport = Arc::new(NoNetwork);
        let mut record = row();
        record.kind = "local".into();
        record.encrypted_spec = service
            .encryption
            .encrypt_string(&serde_json::to_string(&LocalCheckSpec::default()).unwrap())
            .unwrap();
        record.encrypted_credential = Some(
            service
                .encryption
                .encrypt_string(&certificate_pem(5))
                .unwrap(),
        );
        record.lease_token = Some("test-lease".into());
        service.execute(record).await.unwrap();
        let sent = notifications.0.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let metadata = &sent[0].metadata;
        assert_eq!(
            metadata.get("project_slug").map(String::as_str),
            Some("checkout-api")
        );
        assert_eq!(metadata.get("project_id").map(String::as_str), Some("10"));
        assert_eq!(metadata.get("http_check_id").map(String::as_str), Some("1"));
    }
    #[test]
    fn views_report_kind_and_secret_and_reject_unknown_kinds() {
        let mut record = row();
        record.kind = "local".into();
        record.secret_id = Some(5);
        record.encrypted_credential = None;
        let view = HttpCheckView::from_row(record.clone()).unwrap();
        assert_eq!(view.kind, CheckKind::Local);
        assert_eq!(view.secret_id, Some(5));
        record.kind = "ping".into();
        assert!(matches!(
            HttpCheckView::from_row(record),
            Err(HttpChecksError::Stored { id: 1 })
        ));
    }
    #[tokio::test]
    async fn secret_detection_lists_expiring_items_and_404s_foreign_secrets() {
        let probe = service(MockDatabase::new(DatabaseBackend::Postgres));
        let stored = secret(&probe, "TLS_CERT", &certificate_pem(90));
        let s = HttpChecksService {
            db: Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![stored], Vec::<secrets::Model>::new()])
                    .into_connection(),
            ),
            ..probe
        };
        let view = s.detect_secret(10, 5).await.unwrap();
        assert_eq!(view.local_artifacts.len(), 1);
        assert_eq!(
            view.local_artifacts[0].label,
            "Certificate 'rcgen self signed cert'"
        );
        assert!(!serde_json::to_string(&view).unwrap().contains("BEGIN"));
        assert!(matches!(
            s.detect_secret(10, 5).await,
            Err(HttpChecksError::SecretNotFound {
                project_id: 10,
                secret_id: 5
            })
        ));
    }
    fn row() -> http_checks::Model {
        let now = Utc::now();
        http_checks::Model {
            id: 1,
            project_id: 10,
            env_var_id: None,
            secret_id: None,
            kind: "http".into(),
            name: "Example endpoint".into(),
            automatic_provider: None,
            encrypted_spec: "ciphertext".into(),
            encrypted_credential: Some("ciphertext".into()),
            enabled: true,
            interval_seconds: 86400,
            next_check_at: now,
            lease_until: None,
            lease_token: None,
            last_result: None,
            last_checked_at: None,
            last_notified_fingerprint: String::new(),
            consecutive_unknowns: 0,
            created_at: now,
            updated_at: now,
        }
    }
    #[tokio::test]
    async fn a_missing_project_lists_as_project_not_found() {
        let s = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
                ]),
        );
        assert!(matches!(
            s.list(999_999, 1, 20).await,
            Err(HttpChecksError::ProjectNotFound {
                project_id: 999_999
            })
        ));
    }
    #[tokio::test]
    async fn missing_and_database_failures_remain_typed() {
        let s = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<http_checks::Model>::new()]),
        );
        assert!(matches!(
            s.row(10, 99).await,
            Err(HttpChecksError::NotFound {
                project_id: 10,
                id: 99
            })
        ));
        let s = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("test failure".into())]),
        );
        assert!(matches!(
            s.row(10, 1).await,
            Err(HttpChecksError::Database { project_id: 10, .. })
        ));
    }
    #[tokio::test]
    async fn delete_requires_an_existing_scoped_row() {
        let s = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<http_checks::Model>::new()]),
        );
        assert!(matches!(
            s.delete(10, 2).await,
            Err(HttpChecksError::NotFound { .. })
        ));
        let s = service(
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![row()]]),
        );
        assert!(s.delete(10, 1).await.is_ok());
        let s = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("delete failed".into())]),
        );
        assert!(matches!(
            s.delete(10, 1).await,
            Err(HttpChecksError::Database {
                project_id: 10,
                operation: "delete",
                ..
            })
        ));
    }
    #[test]
    fn credential_query_values_are_redacted_in_the_view() {
        assert_eq!(
            redact_query_credentials(
                "https://status.example.com/health?region=eu&api_key=s3cret&X-Amz-Signature=abc&page=2"
            ),
            "https://status.example.com/health?region=eu&api_key=***&X-Amz-Signature=***&page=2"
        );
        assert_eq!(
            redact_query_credentials("https://status.example.com/health"),
            "https://status.example.com/health"
        );
        assert_eq!(
            redact_query_credentials("https://status.example.com/health?token="),
            "https://status.example.com/health?token=",
            "an empty value has nothing to hide"
        );
        assert_eq!(
            redact_query_credentials("not a url?token=s3cret"),
            "not a url"
        );
        let mut spec = temps_credential_checks::provider_presets().remove(0).spec;
        spec.url = "https://status.example.com/health?access_token=s3cret".into();
        let view = HttpCheckSpecView::from(spec);
        assert!(!view.url.contains("s3cret"), "{}", view.url);
    }
    /// A migrated database, or `None` (the test is skipped) only when no
    /// container runtime is available; any other setup failure fails the test.
    async fn test_database() -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!(
                    "Docker/TimescaleDB unavailable, skipping http check database test: {error}"
                );
                None
            }
            Err(error) => panic!("failed to start the http check test database: {error}"),
        }
    }
    /// A save that lands while a run holds the lease leaves that lease alone,
    /// and the run, when it finishes, schedules from the interval just saved
    /// rather than the one it read when it was claimed.
    #[tokio::test]
    async fn a_save_during_a_run_keeps_its_lease_and_the_new_interval_applies() {
        let Some(db) = test_database().await else {
            return;
        };
        let conn = db.connection_arc();
        let now = Utc::now();
        let project_id = projects::ActiveModel {
            name: Set("checks".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(format!("checks-{}", uuid::Uuid::new_v4())),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(conn.as_ref())
        .await
        .expect("insert project")
        .id;
        let s = HttpChecksService::new(
            conn.clone(),
            Arc::new(EncryptionService::new_from_password(
                "test-only-not-a-live-credential",
            )),
            Arc::new(Notifications),
        )
        .unwrap();
        let spec = temps_credential_checks::provider_presets().remove(0).spec;
        let request = |interval: i32| SaveHttpCheck {
            name: "issuer".into(),
            credential: None,
            interval_seconds: Some(interval),
            enabled: None,
            ..http_request(spec.clone())
        };
        let created = s
            .save(
                project_id,
                None,
                SaveHttpCheck {
                    credential: Some(Some("inline-credential".into())),
                    ..request(86_400)
                },
            )
            .await
            .expect("create");
        let id = created.id;

        // A run claims the check: this row is what that run holds.
        http_checks::Entity::update_many()
            .col_expr(
                http_checks::Column::LeaseToken,
                Expr::value(Some("run-in-progress".to_string())),
            )
            .col_expr(
                http_checks::Column::LeaseUntil,
                Expr::value(Some(now + Duration::seconds(60))),
            )
            .col_expr(http_checks::Column::LastCheckedAt, Expr::value(Some(now)))
            .filter(http_checks::Column::Id.eq(id))
            .exec(conn.as_ref())
            .await
            .unwrap();
        let claimed = s.row(project_id, id).await.expect("claimed row");

        // While it runs, the interval is changed (metadata only).
        s.save(project_id, Some(id), request(300))
            .await
            .expect("interval change");
        let during = s.row(project_id, id).await.expect("row during the run");
        assert_eq!(
            during.lease_token.as_deref(),
            Some("run-in-progress"),
            "a metadata-only save leaves the run's lease alone"
        );
        assert_eq!(during.interval_seconds, 300);

        // The run finishes with the row it claimed (interval 86400).
        s.finish_run(&claimed, String::new(), true, now)
            .await
            .expect("finish");
        let after = s.row(project_id, id).await.expect("row after the run");
        assert!(after.lease_token.is_none(), "the run released its lease");
        let delay = (after.next_check_at - now).num_seconds();
        assert!(
            (299..=301).contains(&delay),
            "next run follows the saved 300s interval, not the claimed 86400s: {delay}s"
        );
    }
    /// #2113: the view returns the recipe without header values; a PUT that
    /// omits `enabled`/`interval_seconds` keeps them; a metadata-only save
    /// keeps the last result; `credential: null` removes the inline one.
    #[tokio::test]
    async fn saves_keep_omitted_settings_and_results_and_views_show_the_recipe() {
        let Some(db) = test_database().await else {
            return;
        };
        let conn = db.connection_arc();
        let now = Utc::now();
        let project_id = projects::ActiveModel {
            name: Set("checks".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(format!("checks-{}", uuid::Uuid::new_v4())),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(conn.as_ref())
        .await
        .expect("insert project")
        .id;
        let s = HttpChecksService::new(
            conn.clone(),
            Arc::new(EncryptionService::new_from_password(
                "test-only-not-a-live-credential",
            )),
            Arc::new(Notifications),
        )
        .unwrap();
        let mut spec = temps_credential_checks::provider_presets().remove(0).spec;
        spec.headers
            .insert("X-Api-Version".into(), "write-only-header-value".into());
        let request = |name: &str, credential: Option<Option<String>>| SaveHttpCheck {
            name: name.into(),
            credential,
            interval_seconds: None,
            enabled: None,
            ..http_request(spec.clone())
        };

        let created = s
            .save(
                project_id,
                None,
                SaveHttpCheck {
                    interval_seconds: Some(3600),
                    ..request("issuer", Some(Some("inline-credential".into())))
                },
            )
            .await
            .expect("create");
        assert!(created.has_credential);
        let recipe = created.spec.as_ref().expect("the recipe is returned");
        assert_eq!(recipe.url, spec.url);
        assert_eq!(recipe.header_names, vec!["X-Api-Version".to_string()]);
        let json = serde_json::to_string(&created).unwrap();
        assert!(!json.contains("write-only-header-value"), "{json}");
        assert!(!json.contains("inline-credential"), "{json}");
        let id = created.id;

        // As if the check had run.
        let result = serde_json::to_value(VerificationResult::single(
            CheckStatus::Healthy,
            "ok",
            "Credential accepted",
            now,
        ))
        .unwrap();
        http_checks::Entity::update_many()
            .col_expr(http_checks::Column::LastResult, Expr::value(result.clone()))
            .col_expr(http_checks::Column::LastCheckedAt, Expr::value(now))
            .filter(http_checks::Column::Id.eq(id))
            .exec(conn.as_ref())
            .await
            .unwrap();
        s.set_enabled(project_id, id, false).await.expect("disable");

        // A rename that omits enabled, interval and credential keeps them all,
        // and keeps the last result.
        let renamed = s
            .save(project_id, Some(id), request("renamed", None))
            .await
            .expect("rename");
        assert_eq!(renamed.name, "renamed");
        assert!(!renamed.enabled, "omitted enabled is kept");
        assert_eq!(renamed.interval_seconds, 3600, "omitted interval is kept");
        assert!(renamed.has_credential);
        assert!(renamed.result.is_some(), "a rename keeps the last result");
        assert!(renamed.last_checked_at.is_some());

        // Changing the recipe runs it again.
        let mut moved = spec.clone();
        moved.accepted_statuses = vec![200, 204];
        let changed = s
            .save(
                project_id,
                Some(id),
                SaveHttpCheck {
                    spec: Some(moved.clone()),
                    ..request("renamed", None)
                },
            )
            .await
            .expect("recipe change");
        assert!(changed.result.is_none(), "a new recipe clears the result");

        // null removes the inline credential, which this recipe needs.
        let refused = s
            .save(
                project_id,
                Some(id),
                SaveHttpCheck {
                    spec: Some(moved.clone()),
                    ..request("renamed", Some(None))
                },
            )
            .await;
        assert!(
            matches!(refused, Err(HttpChecksError::Invalid { .. })),
            "{refused:?}"
        );
        let mut no_credential = moved;
        no_credential.credential_header = None;
        let cleared = s
            .save(
                project_id,
                Some(id),
                SaveHttpCheck {
                    spec: Some(no_credential),
                    ..request("renamed", Some(None))
                },
            )
            .await
            .expect("clear the credential");
        assert!(!cleared.has_credential);
    }
    /// #2113: names count characters, and each invalid field is named with
    /// its value.
    #[tokio::test]
    async fn name_and_interval_errors_name_their_field() {
        let s = service(MockDatabase::new(DatabaseBackend::Postgres));
        let spec = temps_credential_checks::provider_presets().remove(0).spec;
        for (name, interval, field, needle) in [
            ("", 86400, "name", "got 0"),
            (&*"é".repeat(121), 86400, "name", "got 121"),
            ("check", 1, "interval_seconds", "got 1"),
        ] {
            match s
                .save(
                    10,
                    None,
                    SaveHttpCheck {
                        name: name.into(),
                        interval_seconds: Some(interval),
                        ..http_request(spec.clone())
                    },
                )
                .await
            {
                Err(error @ HttpChecksError::InvalidField { field: f, .. }) => {
                    assert_eq!(f, field);
                    assert!(error.to_string().contains(needle), "{error}");
                }
                other => panic!("{name:?}/{interval}: {other:?}"),
            }
        }
        // 61 two-byte characters fit: the limit is in characters.
        let error = s
            .save(
                10,
                None,
                SaveHttpCheck {
                    name: "é".repeat(61),
                    ..http_request(spec.clone())
                },
            )
            .await
            .expect_err("refused later, for the missing credential");
        assert!(
            !matches!(error, HttpChecksError::InvalidField { .. }),
            "{error:?}"
        );
    }
    #[tokio::test]
    async fn save_rejects_invalid_input_before_database_or_network_access() {
        let s = service(MockDatabase::new(DatabaseBackend::Postgres));
        let spec = temps_credential_checks::provider_presets().remove(0).spec;
        for (name, interval) in [("", 86400), ("check", 10)] {
            assert!(matches!(
                s.save(
                    10,
                    None,
                    SaveHttpCheck {
                        name: name.into(),
                        interval_seconds: Some(interval),
                        ..http_request(spec.clone())
                    }
                )
                .await,
                Err(HttpChecksError::InvalidField { .. })
            ));
        }
    }
    #[test]
    fn responses_never_serialize_secrets_and_corrupt_results_fail_closed() {
        let view = HttpCheckView::from_row(row()).unwrap();
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("ciphertext"));
        assert!(!json.contains("encrypted"));
        let mut record = row();
        record.last_result = Some(serde_json::json!({"unexpected":"value"}));
        assert!(matches!(
            HttpCheckView::from_row(record),
            Err(HttpChecksError::Stored { .. })
        ));
    }
    #[tokio::test]
    async fn detection_rejects_cross_project_or_missing_variables() {
        let s = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<env_vars::Model>::new()]),
        );
        assert!(matches!(
            s.detect(10, 99).await,
            Err(HttpChecksError::Invalid { .. })
        ));
    }
    struct RecordingNotifications(std::sync::Mutex<Vec<NotificationData>>);
    #[async_trait]
    impl NotificationService for RecordingNotifications {
        async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_notification(
            &self,
            notification: NotificationData,
        ) -> Result<(), NotificationError> {
            self.0.lock().unwrap().push(notification);
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
    }
    struct UnroutedNotifications(std::sync::Mutex<Vec<NotificationData>>);
    #[async_trait]
    impl NotificationService for UnroutedNotifications {
        async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_notification(
            &self,
            notification: NotificationData,
        ) -> Result<(), NotificationError> {
            self.0.lock().unwrap().push(notification);
            Ok(())
        }
        async fn send_notification_confirmed(
            &self,
            notification: NotificationData,
        ) -> Result<bool, NotificationError> {
            self.0.lock().unwrap().push(notification);
            Ok(false)
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
    }
    struct ResponseTransport(u16);
    #[async_trait]
    impl HttpCheckTransport for ResponseTransport {
        async fn execute(
            &self,
            _: temps_credential_checks::HttpCheckRequest,
        ) -> Result<
            temps_credential_checks::HttpCheckResponse,
            temps_credential_checks::VerificationError,
        > {
            Ok(temps_credential_checks::HttpCheckResponse {
                status: self.0,
                headers: Default::default(),
                body: b"{}".to_vec(),
            })
        }
    }
    #[tokio::test]
    async fn notifications_deduplicate_recover_and_debounce_unknown_results() {
        for (status, previous, unknowns, expected) in [
            (200, "", 0, 0),
            (401, "", 0, 1),
            (401, "authentication_rejected", 0, 0),
            (200, "authentication_rejected", 0, 1),
            (503, "", 0, 0),
            (503, "", 1, 1),
        ] {
            let mut service = service(
                MockDatabase::new(DatabaseBackend::Postgres).append_exec_results([
                    MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                    MockExecResult {
                        last_insert_id: 0,
                        rows_affected: 1,
                    },
                ]),
            );
            let notifications = Arc::new(RecordingNotifications(Default::default()));
            service.notifications = notifications.clone();
            service.transport = Arc::new(ResponseTransport(status));
            let mut record = row();
            let mut spec = temps_credential_checks::provider_presets().remove(0).spec;
            spec.credential_header = None;
            record.encrypted_spec = service
                .encryption
                .encrypt_string(&serde_json::to_string(&spec).unwrap())
                .unwrap();
            record.encrypted_credential = None;
            record.lease_token = Some("test-lease".into());
            record.last_notified_fingerprint = previous.into();
            record.consecutive_unknowns = unknowns;
            service.execute(record).await.unwrap();
            let sent = notifications.0.lock().unwrap();
            assert_eq!(
                sent.len(),
                expected,
                "status={status}, previous={previous}, unknowns={unknowns}"
            );
            if status == 200 && expected == 1 {
                assert!(sent[0].title.contains("recovered"));
            }
        }
    }
    #[tokio::test]
    async fn a_notification_no_route_accepted_is_not_recorded_as_sent() {
        let mut service = service(
            MockDatabase::new(DatabaseBackend::Postgres).append_exec_results([
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
            ]),
        );
        let notifications = Arc::new(UnroutedNotifications(Default::default()));
        service.notifications = notifications.clone();
        service.transport = Arc::new(ResponseTransport(401));
        let mut record = row();
        let mut spec = temps_credential_checks::provider_presets().remove(0).spec;
        spec.credential_header = None;
        record.encrypted_spec = service
            .encryption
            .encrypt_string(&serde_json::to_string(&spec).unwrap())
            .unwrap();
        record.encrypted_credential = None;
        record.lease_token = Some("test-lease".into());
        service.execute(record).await.unwrap();
        assert_eq!(notifications.0.lock().unwrap().len(), 1);
        let db = Arc::try_unwrap(service.db).expect("the test holds the only connection");
        let log = format!("{:?}", db.into_transaction_log());
        let finish = log
            .split("SET \\\"last_notified_fingerprint\\\" = $1")
            .nth(1)
            .expect("the run should be finished");
        assert!(
            finish.contains("values: Some(Values([String(Some(\"\")),"),
            "the fingerprint must stay unsent when no destination accepted it: {finish}"
        );
    }

    /// Runs `row` once against a server answering `status`, with
    /// `notifications`, and returns the fingerprint the run stored.
    async fn run_and_store(
        notifications: Arc<dyn NotificationService>,
        status: u16,
        last_notified: &str,
    ) -> String {
        let mut service = service(
            MockDatabase::new(DatabaseBackend::Postgres).append_exec_results([
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
            ]),
        );
        service.notifications = notifications;
        service.transport = Arc::new(ResponseTransport(status));
        let mut record = row();
        let mut spec = temps_credential_checks::provider_presets().remove(0).spec;
        spec.credential_header = None;
        record.encrypted_spec = service
            .encryption
            .encrypt_string(&serde_json::to_string(&spec).unwrap())
            .unwrap();
        record.encrypted_credential = None;
        record.lease_token = Some("test-lease".into());
        record.last_notified_fingerprint = last_notified.into();
        service.execute(record).await.unwrap();
        let db = Arc::try_unwrap(service.db).expect("the test holds the only connection");
        let log = format!("{:?}", db.into_transaction_log());
        let finish = log
            .split("SET \\\"last_notified_fingerprint\\\" = $1")
            .nth(1)
            .expect("the run should be finished");
        let stored = finish
            .split("values: Some(Values([String(Some(\"")
            .nth(1)
            .and_then(|rest| rest.split("\")").next())
            .expect("the stored fingerprint");
        stored.to_string()
    }

    /// A failure is delivered, the check recovers while no route takes the
    /// recovery, then the same failure comes back: it must alert again, not
    /// be taken for the failure already delivered.
    #[tokio::test]
    async fn a_failure_after_an_undelivered_recovery_alerts_again() {
        let delivered = Arc::new(RecordingNotifications(Default::default()));
        let failed = run_and_store(delivered.clone(), 401, "").await;
        assert_eq!(delivered.0.lock().unwrap().len(), 1);
        assert_eq!(failed, "authentication_rejected");

        let unrouted = Arc::new(UnroutedNotifications(Default::default()));
        let recovered = run_and_store(unrouted.clone(), 200, &failed).await;
        assert_eq!(unrouted.0.lock().unwrap().len(), 1, "the recovery is tried");
        assert_ne!(
            recovered, failed,
            "an undelivered recovery must not keep the failure it recovers from"
        );

        let again = Arc::new(RecordingNotifications(Default::default()));
        run_and_store(again.clone(), 401, &recovered).await;
        {
            let sent = again.0.lock().unwrap();
            assert_eq!(sent.len(), 1, "the returning failure alerts");
            assert!(sent[0].title.contains("failed"), "{}", sent[0].title);
        }

        // Still healthy on the next run: the pending recovery is sent then.
        let later = Arc::new(RecordingNotifications(Default::default()));
        let cleared = run_and_store(later.clone(), 200, &recovered).await;
        assert_eq!(later.0.lock().unwrap().len(), 1);
        assert!(later.0.lock().unwrap()[0].title.contains("recovered"));
        assert_eq!(cleared, "");
    }

    #[tokio::test]
    async fn stale_worker_does_not_notify_after_credential_rotation() {
        let mut service = service(
            MockDatabase::new(DatabaseBackend::Postgres).append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }]),
        );
        let notifications = Arc::new(RecordingNotifications(Default::default()));
        service.notifications = notifications.clone();
        let mut record = row();
        record.consecutive_unknowns = 3;
        service.execute(record).await.unwrap();
        assert!(notifications.0.lock().unwrap().is_empty());
    }
}
