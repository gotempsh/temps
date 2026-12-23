// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /ai/v1/models` through the router: who may list, and what they see.

use super::*;
use axum::http::Request;
use axum::Extension;
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};
use temps_authz::AuthContext;
use temps_entities::deployment_tokens::DeploymentTokenPermission;
use temps_entities::{ai_gateway_config, ai_provider_keys, ai_provider_models};
use tower::ServiceExt;

fn policy(scope: &str, allowed_models: serde_json::Value) -> ai_gateway_config::Model {
    let now = chrono::Utc::now();
    ai_gateway_config::Model {
        id: 1,
        scope: scope.to_string(),
        allowed_models: Some(allowed_models),
        max_requests_per_minute: None,
        max_cost_per_month_microcents: None,
        created_at: now,
        updated_at: now,
        provider_type: "gateway".to_string(),
        agent_cli_provider_id: None,
        interactive_bridge_enabled: false,
        summary_provider_id: None,
        summary_model: None,
        summary_thinking_level: None,
    }
}

fn provider_key() -> ai_provider_keys::Model {
    let now = chrono::Utc::now();
    ai_provider_keys::Model {
        id: 1,
        provider: "openai".to_string(),
        display_name: "OpenAI".to_string(),
        api_key_encrypted: "encrypted".to_string(),
        base_url: None,
        default_model: None,
        is_active: true,
        trusted_private_address: None,
        trusted_private_address_set_by: None,
        trusted_private_address_set_at: None,
        capabilities: None,
        created_at: now,
        updated_at: now,
    }
}

fn catalog_model(model_id: &str) -> ai_provider_models::Model {
    let now = chrono::Utc::now();
    ai_provider_models::Model {
        id: 1,
        provider_key_id: 1,
        model_id: model_id.to_string(),
        display_name: model_id.to_string(),
        source: "discovered".to_string(),
        is_available: true,
        is_enabled: true,
        owned_by: Some("openai".to_string()),
        metadata: None,
        last_seen_at: None,
        created_at: now,
        updated_at: now,
    }
}

fn token(project_id: i32, permissions: Vec<DeploymentTokenPermission>) -> AuthContext {
    AuthContext::new_deployment_token(
        project_id,
        None,
        None,
        11,
        "workspace token".to_string(),
        permissions,
    )
}

async fn list(db: DatabaseConnection, auth: Option<AuthContext>) -> (StatusCode, String) {
    let state =
        crate::handlers::types::test_app_state(Arc::new(db), Arc::new(temps_core::NoopAuditLogger));
    let router = configure_gateway_routes().with_state(state);
    let router = match auth {
        Some(auth) => router.layer(Extension(auth)),
        None => router,
    };
    let response = router
        .oneshot(
            Request::builder()
                .uri("/ai/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn listed_ids(body: &str) -> Vec<String> {
    let list: ModelListResponse = serde_json::from_str(body).unwrap();
    assert_eq!(list.object, "list");
    list.data.into_iter().map(|model| model.id).collect()
}

#[tokio::test]
async fn a_deployment_token_that_may_use_the_gateway_lists_its_projects_models() {
    // Its project allows one of the two catalog models.
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![policy("project:7", serde_json::json!(["model-b"]))]])
        .append_query_results([vec![provider_key()]])
        .append_query_results([vec![catalog_model("model-a"), catalog_model("model-b")]])
        .into_connection();
    let (status, body) = list(
        db,
        Some(token(7, vec![DeploymentTokenPermission::AiGatewayExecute])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(listed_ids(&body), ["model-b"]);
}

#[tokio::test]
async fn a_full_access_deployment_token_lists_models_too() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<ai_gateway_config::Model>::new()])
        .append_query_results([vec![provider_key()]])
        .append_query_results([vec![catalog_model("model-a")]])
        .into_connection();
    let (status, body) = list(
        db,
        Some(token(7, vec![DeploymentTokenPermission::FullAccess])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(listed_ids(&body), ["model-a"]);
}

#[tokio::test]
async fn a_deployment_token_without_gateway_permission_is_refused() {
    // The database is never reached.
    let (status, body) = list(
        DatabaseConnection::Disconnected,
        Some(token(
            7,
            vec![
                DeploymentTokenPermission::KvRead,
                DeploymentTokenPermission::BlobRead,
            ],
        )),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("ai_gateway:execute"), "{body}");
}

#[tokio::test]
async fn an_operator_still_sees_the_whole_catalog() {
    // No policy lookup: the key and model queries are the only two.
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![provider_key()]])
        .append_query_results([vec![catalog_model("model-a"), catalog_model("model-b")]])
        .into_connection();
    let now = chrono::Utc::now();
    let reader = AuthContext::new_session(
        temps_entities::users::Model {
            id: 7,
            name: "Model Reader".to_string(),
            email: "model-reader@example.com".to_string(),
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
            created_at: now,
            updated_at: now,
        },
        temps_authz::Role::Reader,
    );
    let (status, body) = list(db, Some(reader)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(listed_ids(&body), ["model-a", "model-b"]);
}

#[tokio::test]
async fn an_anonymous_caller_is_refused() {
    let (status, _) = list(DatabaseConnection::Disconnected, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
