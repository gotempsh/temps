// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /settings/outbound-connections`: every address Temps contacts and
//! what stops it; `PATCH /settings/private-server`: stop the calls it makes on
//! its own.

use axum::{
    extract::{Extension, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, patch},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_auth::{permission_guard, RequireAuth};
use temps_config::private_server::{PrivateServerChange, PrivateServerSettings};
use temps_config::{ConfigService, ConfigServiceError};
use temps_core::error_builder::ErrorBuilder;
use temps_core::outbound::{OutboundDestination, OutboundTrigger};
use temps_core::{
    problemdetails::Problem, AuditContext, AuditLogger, AuditOperation, RequestMetadata,
};
use tracing::error;
use utoipa::{OpenApi, ToSchema};

pub struct OutboundHandlerState {
    pub config_service: Arc<ConfigService>,
    pub audit_service: Arc<dyn AuditLogger>,
}

/// Router state for the outgoing-connection endpoints.
pub type OutboundRouterState = Arc<OutboundHandlerState>;

/// Every address Temps contacts, and whether this server is private.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OutboundConnectionsResponse {
    /// Temps stops the calls marked `stopped_by_private_server`.
    pub private_server: bool,
    /// The address entered for this server, when one is.
    pub public_address: Option<String>,
    /// What Temps contacts, most automatic first.
    pub destinations: Vec<OutboundConnection>,
}

/// One declared destination and whether it can be contacted now.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OutboundConnection {
    /// Stable name.
    pub id: String,
    /// What Temps does there.
    pub title: String,
    pub trigger: OutboundTrigger,
    /// Hostnames contacted. A `*` stands for any one label.
    pub hosts: Vec<String>,
    /// Ports and protocol, e.g. `443/tcp`.
    pub ports: Vec<String>,
    /// Why, and what is lost without it.
    pub purpose: String,
    /// When it happens.
    pub when: String,
    /// What stops it.
    pub stopped_by: String,
    /// Whether the private server setting stops it.
    pub stopped_by_private_server: bool,
    /// The private server setting is on and stops this one.
    pub stopped: bool,
}

impl OutboundConnection {
    fn new(destination: &OutboundDestination, private_server: bool) -> Self {
        Self {
            id: destination.id.clone(),
            title: destination.title.clone(),
            trigger: destination.trigger,
            hosts: destination.hosts.clone(),
            ports: destination.ports.clone(),
            purpose: destination.purpose.clone(),
            when: destination.when.clone(),
            stopped_by: destination.stopped_by.clone(),
            stopped_by_private_server: destination.stopped_by_private_server,
            stopped: private_server && destination.stopped_by_private_server,
        }
    }
}

/// What to change. A field left out stays as it is stored.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdatePrivateServerRequest {
    /// Stop the calls Temps makes on its own.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// The IPv4 or IPv6 address DNS records should point at. `null` forgets
    /// the stored one: a private server then has to be told it wherever it is
    /// needed.
    #[serde(default, deserialize_with = "temps_core::nullable::deserialize")]
    #[schema(value_type = Option<String>, nullable)]
    pub public_address: Option<Option<String>>,
}

impl OutboundConnectionsResponse {
    fn new(settings: PrivateServerSettings) -> Self {
        Self {
            private_server: settings.enabled,
            public_address: settings.public_address,
            destinations: temps_core::outbound::declared()
                .iter()
                .map(|destination| OutboundConnection::new(destination, settings.enabled))
                .collect(),
        }
    }
}

/// The Problem for a failed read or write of the setting.
fn outbound_problem(error: ConfigServiceError) -> Problem {
    if let Some(refused) = error.refusal_problem() {
        return refused;
    }
    if matches!(error, ConfigServiceError::InvalidPublicAddress { .. }) {
        return ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .type_("https://temps.sh/probs/invalid-public-address")
            .title("Invalid Public Address")
            .detail(error.to_string())
            .build();
    }
    error!(%error, "Failed to read or write the private server setting");
    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
        .type_("https://temps.sh/probs/private-server-storage")
        .title("Private Server Setting Unavailable")
        .detail(error.to_string())
        .build()
}

#[derive(Debug, Clone, Serialize)]
struct PrivateServerUpdatedAudit {
    context: AuditContext,
    before: PrivateServerSettings,
    after: PrivateServerSettings,
}

impl AuditOperation for PrivateServerUpdatedAudit {
    fn operation_type(&self) -> String {
        "PRIVATE_SERVER_UPDATED".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(get_outbound_connections, update_private_server),
    components(schemas(
        OutboundConnectionsResponse,
        OutboundConnection,
        OutboundTrigger,
        UpdatePrivateServerRequest
    ))
)]
pub struct OutboundApiDoc;

pub fn configure_outbound_routes() -> Router<OutboundRouterState> {
    Router::new()
        .route(
            "/settings/outbound-connections",
            get(get_outbound_connections),
        )
        .route("/settings/private-server", patch(update_private_server))
}

/// Every address Temps contacts by itself or for something connected to it:
/// what for, when, and what stops it.
///
/// The starting point of a firewall allow-list: add the addresses you entered
/// yourself (a self-hosted Git server, an S3 endpoint, an SMTP server,
/// webhooks), which are not listed.
#[utoipa::path(
    tag = "Settings",
    get,
    path = "/settings/outbound-connections",
    responses(
        (status = 200, description = "The declared destinations", body = OutboundConnectionsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "The setting could not be read")
    ),
    security(("bearer_auth" = []))
)]
async fn get_outbound_connections(
    RequireAuth(auth): RequireAuth,
    State(state): State<OutboundRouterState>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let settings = state
        .config_service
        .get_settings()
        .await
        .map_err(outbound_problem)?;
    Ok(Json(OutboundConnectionsResponse::new(
        settings.private_server,
    )))
}

/// Change the private server setting or the address entered for this server.
///
/// While it is on, Temps does not check for updates, send usage statistics,
/// download lists and databases, or ask a third party for its own address.
/// It applies at once in the process that answers. Other control-plane
/// processes apply it when they hear of the change, normally within a second,
/// and a worker with its next heartbeat. No new check or download starts
/// after that; one already under way may finish, within its own time limit.
/// What an operator connected keeps working.
#[utoipa::path(
    tag = "Settings",
    patch,
    path = "/settings/private-server",
    request_body = UpdatePrivateServerRequest,
    responses(
        (status = 200, description = "The stored setting and what it stops", body = OutboundConnectionsResponse),
        (status = 400, description = "The address is not one this server can be reached at"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "The setting could not be written")
    ),
    security(("bearer_auth" = []))
)]
async fn update_private_server(
    RequireAuth(auth): RequireAuth,
    State(state): State<OutboundRouterState>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdatePrivateServerRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let change = PrivateServerChange {
        enabled: request.enabled,
        public_address: request.public_address,
    };
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    // On its own task, so a client that disconnects after the change was
    // committed does not leave it unaudited.
    let after = tokio::spawn(set_and_audit(state, change, context))
        .await
        .map_err(|error| {
            error!(%error, "Changing the private server setting did not complete");
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .type_("https://temps.sh/probs/private-server-change-interrupted")
                .title("Change Did Not Complete")
                .detail(
                    "Changing the private server setting did not complete. \
                     Check the setting and retry.",
                )
                .build()
        })??;
    Ok(Json(OutboundConnectionsResponse::new(after)))
}

async fn set_and_audit(
    state: OutboundRouterState,
    change: PrivateServerChange,
    context: AuditContext,
) -> Result<PrivateServerSettings, Problem> {
    let (before, after) = state
        .config_service
        .set_private_server(change)
        .await
        .map_err(outbound_problem)?;
    if before != after {
        let audit = PrivateServerUpdatedAudit {
            context,
            before,
            after: after.clone(),
        };
        if let Err(error) = state.audit_service.create_audit_log(&audit).await {
            error!(%error, "Failed to record the private server audit log");
        }
    }
    Ok(after)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{HeaderMap, Request};
    use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase, MockExecResult};
    use std::sync::Mutex;
    use temps_core::settings_refusal::SettingsWriteRefusal;
    use tower::ServiceExt;

    #[derive(Default)]
    struct RecordingAudit {
        records: Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.records
                .lock()
                .expect("audit recorder")
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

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

    fn admin() -> temps_auth::AuthContext {
        temps_auth::AuthContext::new_persisted_session(user(), temps_auth::Role::Admin, 42)
    }

    fn settings_reader() -> temps_auth::AuthContext {
        temps_auth::AuthContext::new_api_key(
            user(),
            None,
            Some(vec![temps_auth::Permission::SettingsRead]),
            "settings-reader".to_string(),
            7,
        )
    }

    /// A key that can read projects and nothing else.
    fn project_reader() -> temps_auth::AuthContext {
        temps_auth::AuthContext::new_api_key(
            user(),
            None,
            Some(vec![temps_auth::Permission::ProjectsRead]),
            "project-reader".to_string(),
            8,
        )
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "203.0.113.9".to_string(),
            user_agent: "outbound-test".to_string(),
            headers: HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://cp.example.com".to_string(),
            scheme: "https".to_string(),
            host: "cp.example.com".to_string(),
            is_secure: true,
        }
    }

    fn settings_row(data: serde_json::Value) -> temps_entities::settings::Model {
        temps_entities::settings::Model {
            id: 1,
            data,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn app(db: DatabaseConnection, audit: Arc<dyn AuditLogger>) -> Router {
        let config = Arc::new(
            temps_config::ServerConfig::new(
                "127.0.0.1:8000".to_string(),
                "postgres://localhost/temps".to_string(),
                None,
                None,
            )
            .expect("valid test server config"),
        );
        configure_outbound_routes().with_state(Arc::new(OutboundHandlerState {
            config_service: Arc::new(ConfigService::new(config, Arc::new(db))),
            audit_service: audit,
        }))
    }

    async fn send(
        app: Router,
        body: Option<serde_json::Value>,
        auth: Option<temps_auth::AuthContext>,
    ) -> (StatusCode, serde_json::Value) {
        let (method, uri) = match body {
            Some(_) => ("PATCH", "/settings/private-server"),
            None => ("GET", "/settings/outbound-connections"),
        };
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .expect("request");
        request.extensions_mut().insert(metadata());
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = app.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    fn empty_db() -> DatabaseConnection {
        MockDatabase::new(DatabaseBackend::Postgres).into_connection()
    }

    #[tokio::test]
    async fn both_endpoints_need_authentication_and_their_own_permission() {
        let private = || Some(serde_json::json!({"enabled": true}));
        for body in [None, private()] {
            let audit = Arc::new(RecordingAudit::default());
            let (status, _) = send(app(empty_db(), audit.clone()), body, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(audit.records.lock().unwrap().is_empty());
        }
        for (request, caller) in [
            (None, project_reader()),
            (private(), project_reader()),
            (private(), settings_reader()),
        ] {
            let audit = Arc::new(RecordingAudit::default());
            let (status, body) = send(app(empty_db(), audit.clone()), request, Some(caller)).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(body.get("title").is_some(), "Problem Details: {body}");
            assert!(audit.records.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn the_list_says_what_is_contacted_and_what_the_setting_stops() {
        let row = settings_row(serde_json::json!({"private_server": {"enabled": false}}));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row.clone()], vec![row]])
            .into_connection();
        let (status, body) = send(
            app(db, Arc::new(RecordingAudit::default())),
            None,
            Some(settings_reader()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["private_server"], false);
        let destinations = body["destinations"].as_array().expect("a list");
        let update = destinations
            .iter()
            .find(|entry| entry["id"] == "update_check")
            .expect("the update check is listed");
        assert_eq!(update["stopped_by_private_server"], true);
        assert_eq!(update["stopped"], false);
        assert_eq!(update["hosts"][0], "api.github.com");
        // Internal to the CI check.
        assert!(update.get("crates").is_none(), "{update}");
    }

    #[test]
    fn a_private_server_stops_its_own_calls_and_nothing_an_operator_connected() {
        let response = OutboundConnectionsResponse::new(PrivateServerSettings {
            enabled: true,
            public_address: None,
        });
        for entry in &response.destinations {
            assert_eq!(
                entry.stopped, entry.stopped_by_private_server,
                "{}",
                entry.id
            );
            if entry.trigger == OutboundTrigger::Automatic {
                assert!(entry.stopped, "{} still runs", entry.id);
            }
        }
    }

    /// A schema that forbids unknown properties next to one that adds
    /// `stopped` would refuse every response.
    #[test]
    fn the_documented_entry_is_one_object_with_every_field_it_returns() {
        let document = serde_json::to_value(OutboundApiDoc::openapi()).expect("document");
        let schema = &document["components"]["schemas"]["OutboundConnection"];
        assert!(schema.get("allOf").is_none(), "{schema}");
        let documented = schema["properties"].as_object().expect("properties");
        let response = OutboundConnectionsResponse::new(PrivateServerSettings::default());
        let entry = serde_json::to_value(&response.destinations[0]).expect("entry");
        for field in entry.as_object().expect("an object").keys() {
            assert!(documented.contains_key(field), "{field} is not documented");
        }
    }

    fn db_storing(document: serde_json::Value) -> DatabaseConnection {
        let stored = settings_row(document);
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored.clone()], vec![stored.clone()], vec![stored]])
            .append_exec_results([MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection()
    }

    /// Stores an address only: publishing `enabled` would reach other tests
    /// of this process.
    #[tokio::test]
    async fn a_change_is_stored_and_audited_with_before_and_after() {
        let db = db_storing(serde_json::json!({"external_url": "https://temps.example.com"}));
        let audit = Arc::new(RecordingAudit::default());
        let (status, body) = send(
            app(db, audit.clone()),
            Some(serde_json::json!({"enabled": false, "public_address": "203.0.113.7"})),
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["public_address"], "203.0.113.7");
        let records = audit.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, "PRIVATE_SERVER_UPDATED");
        assert!(
            records[0].1.contains("\"public_address\":null"),
            "{}",
            records[0].1
        );
        assert!(records[0].1.contains("203.0.113.7"), "{}", records[0].1);
    }

    #[tokio::test]
    async fn an_address_nobody_can_reach_is_a_400_and_writes_nothing() {
        let audit = Arc::new(RecordingAudit::default());
        let (status, body) = send(
            app(empty_db(), audit.clone()),
            Some(serde_json::json!({"enabled": true, "public_address": "127.0.0.1"})),
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["title"], "Invalid Public Address");
        assert!(audit.records.lock().unwrap().is_empty());
    }

    #[test]
    fn a_refused_change_is_a_conflict_with_its_reason() {
        let reason = "This instance stays private.";
        let refusal = SettingsWriteRefusal::Refused {
            reason: reason.to_string(),
        };
        let problem = outbound_problem(ConfigServiceError::ChangeRefused(refusal));
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["detail"], reason);
    }

    #[test]
    fn a_field_left_out_is_not_a_change_and_null_forgets_the_address() {
        let parse = |body: serde_json::Value| {
            serde_json::from_value::<UpdatePrivateServerRequest>(body).expect("a request")
        };
        let request = parse(serde_json::json!({"enabled": true}));
        assert_eq!(request.enabled, Some(true));
        assert_eq!(request.public_address, None);
        let request = parse(serde_json::json!({"public_address": null}));
        assert_eq!(request.enabled, None);
        assert_eq!(request.public_address, Some(None));
    }

    /// Waits to be released before it records.
    #[derive(Default)]
    struct SlowAudit {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        recorded: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl AuditLogger for SlowAudit {
        async fn create_audit_log(
            &self,
            _operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.entered.notify_one();
            self.release.notified().await;
            self.recorded.notify_one();
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_client_that_disconnects_does_not_leave_a_change_unaudited() {
        let audit = Arc::new(SlowAudit::default());
        let request = tokio::spawn(send(
            app(db_storing(serde_json::json!({})), audit.clone()),
            Some(serde_json::json!({"public_address": "203.0.113.7"})),
            Some(admin()),
        ));
        audit.entered.notified().await;
        request.abort();
        assert!(request.await.expect_err("aborted").is_cancelled());
        audit.release.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            audit.recorded.notified(),
        )
        .await
        .expect("the audit is still recorded");
    }
}
