// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /settings/encryption-key`: whether this server runs with the encryption
//! key its stored secrets were encrypted with, and where it read the key from.

pub mod keep;
pub mod refused_saves;

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::get, Json, Router};
use serde::Serialize;
use temps_auth::{permission_guard, RequireAuth};
use temps_config::data_keys::DataKeys;
use temps_config::{ConfigService, InstallationKeyStatus, SecretSource, Unclear};
use temps_core::error_builder::ErrorBuilder;
use temps_core::key_provider::KeyProvider;
use temps_core::problemdetails::Problem;
use temps_core::saves::Saves;
use temps_core::EncryptionService;
use tracing::error;
use utoipa::{OpenApi, ToSchema};

pub struct EncryptionKeyHandlerState {
    pub config_service: Arc<ConfigService>,
    pub encryption_service: Arc<temps_core::EncryptionService>,
    /// What this server judged at its start. The standalone proxy judges no key.
    pub data_keys: Option<Arc<DataKeys>>,
}

pub type EncryptionKeyRouterState = Arc<EncryptionKeyHandlerState>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionKeyState {
    /// It is on record as the one this installation uses.
    Confirmed,
    /// No start has judged it yet.
    NotConfirmed,
    /// It is in doubt, because it does not open every stored secret, or another
    /// one is on record. Temps encrypts nothing stored on its own.
    DoesNotFit,
}

/// The encryption key this server runs with. Never the key itself.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EncryptionKeyResponse {
    pub state: EncryptionKeyState,
    /// The fingerprint of the key, which keeping it asks for.
    #[schema(example = "local:0123456789abcdef")]
    pub key: String,
    /// Whether an administrator can keep it although it does not fit. Not when
    /// another key is on record.
    pub can_be_kept: bool,
    /// Whether new secrets are refused: it opens none of those people entered, or
    /// another key was put on record while this server ran.
    pub refuses_secrets: bool,
    /// Whether another key is on record and an operator started the server in
    /// spite of that, with `--start-with-unopened-data-keys`. What is saved is
    /// then encrypted with this key.
    pub started_in_spite_of_the_record: bool,
    /// Where the key is read from: a file, or an environment variable.
    #[schema(example = "/var/lib/temps/encryption_key")]
    pub source: Option<String>,
    /// Since when it does not fit (ISO 8601).
    #[schema(value_type = Option<String>, format = DateTime)]
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    /// How many of the secrets it was tried on it opened.
    pub secrets_opened: i32,
    /// How many it was tried on, once it did not fit. None when another key is
    /// on record.
    pub secrets_tried: i32,
    /// Some of the columns with secrets it does not open.
    #[schema(example = json!(["project_mcp_definitions.config"]))]
    pub unopened: Vec<String>,
    /// Some of the places with values nobody can judge: they may not be encrypted
    /// at all, or are outside the database.
    #[schema(example = json!(["git_providers.auth_config"]))]
    pub not_judged: Vec<String>,
}

impl EncryptionKeyResponse {
    /// `unclear` is what this server found at its start.
    fn new(
        status: InstallationKeyStatus,
        source: Option<SecretSource>,
        encryption: &EncryptionService,
        unclear: Option<&Unclear>,
    ) -> Self {
        let key = encryption.local_key_provider().key_ref().to_string();
        let refuses_secrets = match encryption.saves() {
            Saves::Open | Saves::OnRecord | Saves::InSpiteOfTheRecord => false,
            Saves::OnlyMadeByTemps | Saves::Nothing => true,
        };
        let source = source.map(|source| source.location());
        let state = |state| Self {
            state,
            key: key.clone(),
            can_be_kept: false,
            refuses_secrets,
            started_in_spite_of_the_record: encryption.saves() == Saves::InSpiteOfTheRecord,
            source: source.clone(),
            since: None,
            secrets_opened: 0,
            secrets_tried: 0,
            unopened: Vec::new(),
            not_judged: Vec::new(),
        };
        match status {
            InstallationKeyStatus::Confirmed => state(EncryptionKeyState::Confirmed),
            InstallationKeyStatus::NotConfirmed => state(EncryptionKeyState::NotConfirmed),
            InstallationKeyStatus::DoesNotFit(None) => state(EncryptionKeyState::DoesNotFit),
            InstallationKeyStatus::DoesNotFit(Some(doubt)) => {
                let keys: Vec<String> = serde_json::from_value(doubt.key_refs).unwrap_or_default();
                let answer = Self {
                    can_be_kept: keys.contains(&key),
                    since: Some(doubt.noted_at),
                    ..state(EncryptionKeyState::DoesNotFit)
                };
                let count = |number: usize| i32::try_from(number).unwrap_or(i32::MAX);
                match unclear {
                    Some(unclear) => Self {
                        secrets_opened: count(unclear.opened),
                        secrets_tried: count(unclear.tried),
                        unopened: unclear.columns.clone(),
                        not_judged: unclear.not_judged.clone(),
                        ..answer
                    },
                    // Every server notes there what it found, so with several keys it
                    // may not be about this one.
                    None if keys == [key.clone()] => Self {
                        secrets_opened: doubt.values_opened,
                        secrets_tried: doubt.values_tried,
                        unopened: serde_json::from_value(doubt.unopened_columns)
                            .unwrap_or_default(),
                        not_judged: serde_json::from_value(doubt.not_judged).unwrap_or_default(),
                        ..answer
                    },
                    None => answer,
                }
            }
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(get_encryption_key, keep::keep_encryption_key),
    components(schemas(
        EncryptionKeyResponse,
        EncryptionKeyState,
        keep::KeepEncryptionKeyRequest
    ))
)]
pub struct EncryptionKeyApiDoc;

pub fn configure_encryption_key_routes() -> Router<EncryptionKeyRouterState> {
    Router::new().route("/settings/encryption-key", get(get_encryption_key))
}

/// Get whether the server runs with the right encryption key.
///
/// The key is tried on the stored secrets once at every start, before Temps
/// encrypts anything. While it does not open them, Temps encrypts no stored
/// value on its own, so putting the original key back loses nothing.
#[utoipa::path(
    tag = "Settings",
    get,
    path = "/settings/encryption-key",
    responses(
        (status = 200, description = "What is known about the encryption key", body = EncryptionKeyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "It could not be read")
    ),
    security(("bearer_auth" = []))
)]
async fn get_encryption_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<EncryptionKeyRouterState>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let status = state
        .config_service
        .encryption_key_status(&state.encryption_service)
        .await
        .map_err(|error| {
            error!(%error, "Failed to read what is known about the encryption key");
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .type_("https://temps.sh/probs/encryption-key-status")
                .title("Encryption Key Status Unavailable")
                .detail("What is known about the encryption key could not be read. Try again.")
                .build()
        })?;
    Ok(Json(EncryptionKeyResponse::new(
        status,
        source(&state.config_service),
        &state.encryption_service,
        state.data_keys.as_ref().and_then(|keys| keys.unclear()),
    )))
}

/// Where the key is read from. The rest of the answer counts, and the start already
/// read the key from there.
fn source(config_service: &ConfigService) -> Option<SecretSource> {
    temps_config::installation_key_source(&config_service.data_dir()).unwrap_or_else(|error| {
        error!(%error, "Failed to find out where the encryption key is read from");
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use sea_orm::{DatabaseBackend, IntoMockRow, MockDatabase, MockRow};
    use std::collections::BTreeMap;
    use temps_auth::{AuthContext, Permission, Role};
    use temps_entities::encryption_key_doubts;
    use tower::ServiceExt;

    fn user() -> temps_entities::users::Model {
        temps_entities::users::Model {
            id: 1,
            name: "Admin".to_string(),
            email: "admin@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn admin() -> Option<AuthContext> {
        Some(AuthContext::new_persisted_session(user(), Role::Admin, 42))
    }

    /// Asks with a database that answers each query with one of `answers`.
    async fn ask(answers: Vec<Vec<MockRow>>, auth: Option<AuthContext>) -> (StatusCode, String) {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(answers)
            .into_connection();
        let config = temps_config::ServerConfig::new(
            "127.0.0.1:0".to_string(),
            "postgresql://test@localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let app =
            configure_encryption_key_routes().with_state(Arc::new(EncryptionKeyHandlerState {
                config_service: Arc::new(ConfigService::new(Arc::new(config), Arc::new(db))),
                encryption_service: Arc::new(
                    temps_core::EncryptionService::new(&"1".repeat(64)).unwrap(),
                ),
                data_keys: None,
            }));
        let mut request = Request::builder()
            .uri("/settings/encryption-key")
            .body(Body::empty())
            .unwrap();
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    fn on_record(key_ref: String) -> Vec<MockRow> {
        vec![BTreeMap::from([("key_ref", sea_orm::Value::from(key_ref))]).into_mock_row()]
    }

    fn doubt() -> encryption_key_doubts::Model {
        encryption_key_doubts::Model {
            id: encryption_key_doubts::ROW_ID,
            key_refs: serde_json::json!(["local:0123"]),
            judged_by: serde_json::json!([
                { "table": "webhooks", "column": "secret", "starts": ["start-of-a-secret"] }
            ]),
            unopened_columns: serde_json::json!(["webhooks.secret"]),
            values_opened: 1,
            values_tried: 4,
            remembers_all: true,
            not_judged: serde_json::json!(["git_providers.auth_config"]),
            noted_at: "2026-01-15T12:30:00Z".parse().unwrap(),
            last_start_at: "2026-01-16T12:30:00Z".parse().unwrap(),
        }
    }

    #[tokio::test]
    async fn a_key_that_does_not_fit_is_reported_with_what_it_does_not_open() {
        let own = EncryptionService::new(&"1".repeat(64)).unwrap();
        let own = own.local_key_provider().key_ref().to_string();
        let about = |keys: &[&str]| {
            vec![encryption_key_doubts::Model {
                key_refs: serde_json::json!(keys),
                ..doubt()
            }
            .into_mock_row()]
        };
        let (status, body) = ask(vec![vec![], about(&[&own])], admin()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(answer["state"], "does_not_fit");
        assert_eq!(answer["since"], "2026-01-15T12:30:00Z");
        assert_eq!(answer["secrets_opened"], 1);
        assert_eq!(answer["secrets_tried"], 4);
        assert_eq!(answer["unopened"], serde_json::json!(["webhooks.secret"]));
        assert_eq!(
            answer["not_judged"],
            serde_json::json!(["git_providers.auth_config"])
        );
        assert!(!body.contains("start-of-a-secret"), "{body}");
        assert_eq!(answer["key"], own);
        assert_eq!(answer["can_be_kept"], true);
        assert_eq!(answer["refuses_secrets"], false);

        // About another server's key, or perhaps about that one.
        for (keys, can_be_kept) in [
            (vec!["local:0123"], false),
            (vec!["local:0123", own.as_str()], true),
        ] {
            let (_, body) = ask(vec![vec![], about(&keys)], admin()).await;
            let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(answer["can_be_kept"], can_be_kept);
            assert_eq!(answer["secrets_tried"], 0, "{body}");
            assert_eq!(answer["unopened"], serde_json::json!([]));
            assert_eq!(answer["not_judged"], serde_json::json!([]));
        }
    }

    #[tokio::test]
    async fn a_key_is_confirmed_once_it_is_on_record() {
        let own = temps_core::EncryptionService::new(&"1".repeat(64)).unwrap();
        let own = own.local_key_provider().key_ref().to_string();
        for (answers, expected) in [
            (vec![on_record(own)], "confirmed"),
            (vec![vec![], vec![]], "not_confirmed"),
            (vec![on_record("local:0123".to_string())], "does_not_fit"),
        ] {
            let (status, body) = ask(answers, admin()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(answer["state"], expected);
            assert_eq!(answer["since"], serde_json::Value::Null);
        }
    }

    #[test]
    fn the_file_that_belongs_there_is_named() {
        let source = |source| {
            let key = EncryptionService::new(&"1".repeat(64)).unwrap();
            let status = InstallationKeyStatus::Confirmed;
            EncryptionKeyResponse::new(status, Some(source), &key, None).source
        };
        let path = std::path::PathBuf::from("/data/encryption_key");
        assert_eq!(
            source(SecretSource::DataDir { path }).as_deref(),
            Some("/data/encryption_key")
        );
        let variable = "TEMPS_ENCRYPTION_KEY";
        assert_eq!(
            source(SecretSource::Environment { variable }).as_deref(),
            Some(variable)
        );
    }

    #[tokio::test]
    async fn only_who_may_read_the_settings_is_answered() {
        let (status, _) = ask(vec![], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let key = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::ProjectsRead]),
            "ci".to_string(),
            7,
        );
        let (status, _) = ask(vec![], Some(key)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_failing_database_is_a_500_without_its_message() {
        let (status, body) = ask(vec![], admin()).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body.contains("Encryption Key Status Unavailable"), "{body}");
    }
}
